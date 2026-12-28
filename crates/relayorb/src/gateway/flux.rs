//! Black Forest Labs, which takes a request for an image and has the result a little later.

use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use axum::http::{HeaderMap, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use super::{
    config::RouteSettings,
    extras,
    media::dimensions,
    platforms::{is_own, json_response},
    replicate::download,
    upstream::SendError,
};

const EACH: Duration = Duration::from_millis(500);
/// How long it may fail to answer about an image that it already makes.
const PATIENCE: Duration = Duration::from_secs(60);
const LONGEST: Duration = Duration::from_secs(10 * 60);
const DOMAIN: &str = "bfl.ai";

pub fn validate(model: &str) -> Result<()> {
    ensure!(
        model == "*"
            || model.starts_with("flux")
                && model
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-.*".contains(&byte)),
        "for black_forest_labs, model is a name such as flux-2-pro"
    );
    Ok(())
}

/// Writes a request in OpenAI's format as Black Forest Labs wants it.
pub fn request(route: &RouteSettings, body: &Value) -> Result<Value> {
    let mut sent = json!({});
    for (name, value) in body.as_object().context("expected a JSON object")? {
        match (name.as_str(), value) {
            (_, Value::Null) | ("model" | "user" | "response_format", _) => {}
            ("size" | "quality" | "background" | "moderation", value) if value == "auto" => {}
            ("stream", value) if value == false => {}
            ("prompt" | "output_format", value) => sent[name] = value.clone(),
            ("n", value) => ensure!(
                value == 1 || value == "1",
                "Black Forest Labs makes one image at a time"
            ),
            ("size", value) => {
                let size = value.as_str().unwrap_or_default();
                let (width, height) = dimensions(size)
                    .with_context(|| format!("size {size} isn't a width and height"))?;
                // These take a shape instead.
                if ["kontext", "ultra"]
                    .iter()
                    .any(|kind| route.model.contains(kind))
                {
                    let shared = (1..=width.min(height))
                        .rev()
                        .find(|part| width % part == 0 && height % part == 0)
                        .unwrap_or(1);
                    let shape = format!("{}:{}", width / shared, height / shared);
                    sent["aspect_ratio"] = json!(shape);
                } else {
                    sent["width"] = json!(width);
                    sent["height"] = json!(height);
                }
            }
            (name, value) if extras::passes(route, name) => sent[name] = value.clone(),
            (name, _) => bail!("Black Forest Labs doesn't take {name} from this gateway"),
        }
    }
    ensure!(sent["prompt"].is_string(), "prompt is required");
    Ok(sent)
}

pub async fn run(
    client: &reqwest::Client,
    url: &str,
    route: &RouteSettings,
    body: &Value,
    headers: HeaderMap,
) -> Result<reqwest::Response, SendError> {
    let sent = request(route, body)
        .map_err(|_| SendError::NotSent("RelayOrb could not build the provider request."))?;
    let asked = client.post(url).headers(headers.clone()).json(&sent);
    let response = asked.send().await?;
    if !response.status().is_success() {
        return Ok(response);
    }
    let task: Value = response.json().await?;
    let address = task["polling_url"].as_str().unwrap_or_default();
    // The key goes along, so only to the provider itself.
    if !is_own(url, address, DOMAIN) {
        return Err(SendError::Lost { timed_out: false });
    }
    let started = Instant::now();
    // Since when it hasn't said how far the image is.
    let mut silent: Option<Instant> = None;
    let mut wait = EACH;
    loop {
        if started.elapsed() > LONGEST || silent.is_some_and(|since| since.elapsed() > PATIENCE) {
            return Err(SendError::Lost { timed_out: true });
        }
        tokio::time::sleep(wait).await;
        let asked = client
            .get(address)
            .headers(headers.clone())
            .timeout(Duration::from_secs(30));
        let state = match asked.send().await {
            Ok(response) if response.status().is_success() => {
                response.json::<Value>().await.unwrap_or_default()
            }
            _ => Value::Null,
        };
        let refused = |status, message: &str| {
            let error = json!({"error":{"message":message,"type":"provider_error"}});
            Ok(json_response(status, &error))
        };
        match state["status"].as_str() {
            Some("Pending" | "Reasoning" | "Generating") => (silent, wait) = (None, EACH),
            Some("Ready") => {
                let samples = match &state["result"]["samples"] {
                    Value::Array(samples) => samples.iter().collect(),
                    _ => vec![&state["result"]["sample"]],
                };
                let mut images = Vec::new();
                for url_ in samples.into_iter().filter_map(Value::as_str) {
                    let data = match body["response_format"] == "b64_json" {
                        true => download(client, url, url_, DOMAIN).await,
                        false => None,
                    };
                    images.push(match data {
                        Some(data) => json!({"b64_json":STANDARD.encode(data)}),
                        None => json!({"url":url_}),
                    });
                }
                let created = crate::store::now_ms() / 1_000;
                let answer = json!({"created":created,"data":images});
                return Ok(json_response(StatusCode::OK, &answer));
            }
            Some(status @ ("Request Moderated" | "Content Moderated")) => {
                let message = format!("Black Forest Labs refused this image: {status}.");
                return refused(StatusCode::BAD_REQUEST, &message);
            }
            Some("Error") => {
                return refused(
                    StatusCode::BAD_GATEWAY,
                    "Black Forest Labs couldn't make this image.",
                )
            }
            _ => {
                silent.get_or_insert_with(Instant::now);
                wait = (wait * 3 / 2).min(Duration::from_secs(5));
            }
        }
    }
}

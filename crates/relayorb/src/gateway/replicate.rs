//! Replicate, where each model has fields of its own and answers with a prediction that may take
//! a while. Clients keep using OpenAI's endpoints.

use std::{
    collections::BTreeMap,
    sync::{Arc, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{
    config::{Api, RouteSettings},
    extras,
    media::dimensions,
    platforms::{event, event_response, json_response, root, Platform},
    upstream::SendError,
};

/// How long what a model takes is remembered.
const KNOWN_FOR: Duration = Duration::from_secs(3_600);
/// The longest that a prediction may take, with the time in which its machine starts.
const LONGEST: Duration = Duration::from_secs(15 * 60);
const MOST_IMAGE_BYTES: usize = 50 * 1024 * 1024;

const DEPLOYMENTS: &str = "deployments/";

pub fn validate(model: &str) -> Result<()> {
    let name = model.strip_prefix(DEPLOYMENTS).unwrap_or(model);
    let (name, version) = match name.split_once(':') {
        Some((name, version)) => (name, Some(version)),
        None => (name, None),
    };
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    ensure!(
        name.split('/').count() == 2
            && name.split('/').all(plain)
            && version.is_none_or(|version| {
                !model.starts_with(DEPLOYMENTS)
                    && version.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && version.len() == 64
            }),
        "for replicate, model is OWNER/NAME, OWNER/NAME:VERSION or deployments/OWNER/NAME"
    );
    Ok(())
}

/// Refuses what no model there can do through this gateway.
pub fn check(api: Api, body: &Value) -> Result<()> {
    let has = |name: &str| match &body[name] {
        Value::Null | Value::Bool(false) => false,
        Value::Array(items) => !items.is_empty(),
        _ => true,
    };
    if api == Api::Images {
        ensure!(!has("stream"), "Replicate's images can't be streamed");
        return Ok(());
    }
    ensure!(
        !has("tools") && !has("functions"),
        "Replicate's models don't call tools"
    );
    ensure!(
        !has("response_format") || body["response_format"]["type"] == "text",
        "Replicate's models don't take response_format"
    );
    ensure!(
        body["n"].as_u64().unwrap_or(1) == 1,
        "Replicate's models give one answer at a time"
    );
    Ok(())
}

/// What a model takes, and where its predictions are made.
pub struct Model {
    fields: Map<String, Value>,
    /// The definitions that the fields refer to.
    schemas: Value,
    path: String,
    version: Option<String>,
}

/// What models take, by address and name.
#[derive(Default)]
pub struct Models(std::sync::Mutex<BTreeMap<String, (Arc<Model>, Instant)>>);

impl Models {
    fn get(&self, name: &str) -> Option<Arc<Model>> {
        let known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (model, since) = known.get(name)?;
        (since.elapsed() < KNOWN_FOR).then(|| model.clone())
    }

    fn put(&self, name: String, model: Arc<Model>) {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        known.retain(|_, (_, since)| since.elapsed() < KNOWN_FOR);
        known.insert(name, (model, Instant::now()));
    }
}

impl Model {
    fn parse(version: &Value, path: String, by_version: bool) -> Option<Self> {
        let schemas = version["openapi_schema"]["components"]["schemas"].clone();
        Some(Self {
            fields: schemas["Input"]["properties"].as_object()?.clone(),
            schemas,
            path,
            version: match by_version {
                true => Some(version["id"].as_str()?.to_owned()),
                false => None,
            },
        })
    }

    fn has(&self, name: &str) -> bool {
        self.fields.contains_key(name)
    }

    fn first<'a>(&self, names: &[&'a str]) -> Option<&'a str> {
        names.iter().find(|name| self.has(name)).copied()
    }

    fn is_list(&self, name: &str) -> bool {
        self.fields[name]["type"] == "array"
    }

    /// The values that a field allows, if it allows only some.
    fn choices(&self, name: &str) -> Vec<&str> {
        let Some(field) = self.fields.get(name) else {
            return Vec::new();
        };
        let referred = field["allOf"][0]["$ref"]
            .as_str()
            .or(field["$ref"].as_str())
            .and_then(|reference| reference.rsplit('/').next())
            .map(|name| &self.schemas[name]["enum"]);
        let listed = field["enum"]
            .as_array()
            .or(referred.and_then(Value::as_array));
        let listed = listed.into_iter().flatten();
        listed.filter_map(Value::as_str).collect()
    }
}

/// A refusal in OpenAI's words, so that a setting which only tunes the answer can be left out.
fn unsupported(name: &str) -> anyhow::Error {
    anyhow::Error::new(Unsupported(name.to_owned()))
}

#[derive(Debug)]
struct Unsupported(String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(out, "This model on Replicate doesn't take {}.", self.0)
    }
}

impl std::error::Error for Unsupported {}

fn refusal(error: &anyhow::Error) -> reqwest::Response {
    let field = error.downcast_ref::<Unsupported>().map(|field| &field.0);
    let code = field.map(|_| "unsupported_parameter");
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"error":{"message":error.to_string(),"type":"invalid_request_error",
            "param":field,"code":code}}),
    )
}

/// The text of a message, with the images that go with it.
fn read(content: &Value, images: &mut Vec<Value>) -> Result<String> {
    let mut text = String::new();
    match content {
        Value::String(whole) => text.push_str(whole),
        Value::Array(parts) => {
            for part in parts {
                if let Some(more) = part["text"].as_str() {
                    text.push_str(more);
                } else if part["type"] == "image_url" {
                    let url = &part["image_url"];
                    let url = if url.is_string() { url } else { &url["url"] };
                    images.push(url.clone());
                } else {
                    bail!("Replicate's models take only text and images");
                }
            }
        }
        _ => {}
    }
    Ok(text)
}

fn chat_input(model: &Model, route: &RouteSettings, body: &Value) -> Result<Value> {
    let mut input = Map::new();
    let messages = body["messages"]
        .as_array()
        .context("messages must be a list")?;
    if model.has("messages") {
        input.insert("messages".into(), json!(messages));
    } else {
        let (mut system, mut turns, mut images) = (Vec::new(), Vec::new(), Vec::new());
        for message in messages {
            let text = read(&message["content"], &mut images)?;
            match message["role"].as_str() {
                Some("system" | "developer") => system.push(text),
                Some("assistant") => turns.push(("Assistant", text)),
                Some("user") => turns.push(("User", text)),
                _ => bail!("Replicate's models don't call tools"),
            }
        }
        // The model's own template goes around the prompt, which has no place for earlier turns.
        let mut prompt = match turns.as_slice() {
            [("User", only)] => only.clone(),
            _ => {
                let turns = turns.iter();
                let said = turns.map(|(who, text)| format!("{who}: {text}\n\n"));
                said.collect::<String>() + "Assistant:"
            }
        };
        let system = system.join("\n\n");
        if !system.is_empty() {
            match model.first(&["system_prompt", "system_instruction"]) {
                Some(field) => {
                    input.insert(field.into(), json!(system));
                }
                None => prompt = format!("{system}\n\n{prompt}"),
            }
        }
        ensure!(
            model.has("prompt"),
            "this model on Replicate takes no prompt, so it can't chat"
        );
        input.insert("prompt".into(), json!(prompt));
        if !images.is_empty() {
            let field = model.first(&["image_input", "images", "image"]);
            let field = field.context("this model on Replicate takes no images")?;
            let value = if model.is_list(field) {
                json!(images)
            } else {
                ensure!(
                    images.len() == 1,
                    "this model on Replicate takes one image at a time"
                );
                images.remove(0)
            };
            input.insert(field.into(), value);
        }
    }
    let limit = body["max_tokens"]
        .as_u64()
        .context("the request has no limit for its output")?;
    // Without one, an answer could cost more than was reserved for it.
    let field = model
        .first(&[
            "max_completion_tokens",
            "max_tokens",
            "max_output_tokens",
            "max_new_tokens",
        ])
        .context(
            "this model on Replicate has no limit for its output, so its cost can't be bounded",
        )?;
    let least = model.fields[field]["minimum"].as_u64().unwrap_or(1);
    ensure!(
        limit >= least,
        "this model on Replicate writes at least {least} tokens, so ask for that many or more"
    );
    let most = model.fields[field]["maximum"].as_u64().unwrap_or(limit);
    input.insert(field.into(), json!(limit.min(most)));

    let fields = body.as_object().into_iter().flatten();
    for (name, value) in fields.filter(|(_, value)| !value.is_null()) {
        match name.as_str() {
            "model"
            | "messages"
            | "stream"
            | "max_tokens"
            | "user"
            | "n"
            | "tools"
            | "tool_choice"
            | "parallel_tool_calls"
            | "response_format"
            | "metadata"
            | "store"
            | "stream_options" => {}
            "stop" if model.has("stop") && model.is_list("stop") => {
                let stops = if value.is_array() {
                    value.clone()
                } else {
                    json!([value])
                };
                input.insert("stop".into(), stops);
            }
            "stop" if model.has("stop_sequences") => {
                let stops = value
                    .as_array()
                    .map_or(vec![value], |all| all.iter().collect());
                let stops: Vec<&str> = stops.into_iter().filter_map(Value::as_str).collect();
                ensure!(
                    stops.iter().all(|stop| !stop.contains(',')),
                    "this model on Replicate can't stop at a comma"
                );
                input.insert("stop_sequences".into(), json!(stops.join(",")));
            }
            "temperature" | "top_p" | "top_k" | "min_p" | "seed" | "presence_penalty"
            | "frequency_penalty" | "repetition_penalty" | "reasoning_effort" | "verbosity"
                if model.has(name) =>
            {
                input.insert(name.clone(), value.clone());
            }
            _ if extras::passes(route, name) => {
                input.insert(name.clone(), value.clone());
            }
            _ => return Err(unsupported(name)),
        }
    }
    Ok(Value::Object(input))
}

fn image_input(model: &Model, route: &RouteSettings, body: &Value) -> Result<Value> {
    ensure!(
        model.has("prompt"),
        "this model on Replicate takes no prompt, so it can't make images from one"
    );
    let mut input = Map::new();
    let count = match &body["n"] {
        Value::String(text) => text.parse().ok(),
        value => value.as_u64(),
    }
    .unwrap_or(1);
    match model.first(&["num_outputs", "num_images", "number_of_images"]) {
        // Some make several when nobody says how many, and each costs the same.
        Some(field) => {
            let most = model.fields[field]["maximum"].as_u64().unwrap_or(count);
            ensure!(
                count <= most,
                "this model on Replicate makes up to {most} images at a time"
            );
            input.insert(field.into(), json!(count));
        }
        None => ensure!(
            count == 1,
            "this model on Replicate makes one image at a time"
        ),
    }
    let fields = body.as_object().into_iter().flatten();
    for (name, value) in fields.filter(|(_, value)| !value.is_null()) {
        match name.as_str() {
            "model" | "n" | "user" | "response_format" | "stream" => {}
            "size" | "quality" | "background" | "moderation" if value == "auto" => {}
            "prompt" => {
                input.insert(name.clone(), value.clone());
            }
            "size" => {
                let size = value.as_str().context("size must be text")?;
                image_size(model, size, &mut input)?;
            }
            "output_format" if model.has("output_format") => {
                let asked = value.as_str().unwrap_or_default();
                let choices = model.choices("output_format");
                let same =
                    |choice: &&&str| **choice == asked || asked == "jpeg" && **choice == "jpg";
                let choice = choices.iter().find(same).copied();
                ensure!(
                    choice.is_some() || choices.is_empty(),
                    "this model on Replicate makes images as {}",
                    choices.join(", ")
                );
                input.insert(name.clone(), json!(choice.unwrap_or(asked)));
            }
            "output_compression" if model.has("output_quality") => {
                input.insert("output_quality".into(), value.clone());
            }
            "quality" | "background" | "style" if model.has(name) => {
                input.insert(name.clone(), value.clone());
            }
            _ if extras::passes(route, name) => {
                input.insert(name.clone(), value.clone());
            }
            _ => return Err(unsupported(name)),
        }
    }
    Ok(Value::Object(input))
}

/// Asks for a size in the way that the model has.
fn image_size(model: &Model, size: &str, input: &mut Map<String, Value>) -> Result<()> {
    let (width, height) =
        dimensions(size).with_context(|| format!("size {size} isn't a width and height"))?;
    for field in ["size", "resolution"] {
        if model.choices(field).contains(&size) {
            input.insert(field.into(), json!(size));
            return Ok(());
        }
    }
    if model.has("width") && model.has("height") {
        for (field, wanted) in [("width", width), ("height", height)] {
            let limit = |name: &str| model.fields[field][name].as_u64();
            ensure!(
                limit("minimum").is_none_or(|least| wanted >= least)
                    && limit("maximum").is_none_or(|most| wanted <= most),
                "this model on Replicate doesn't make images of {size}"
            );
            input.insert(field.into(), json!(wanted));
        }
        for field in ["aspect_ratio", "size"] {
            if model.choices(field).contains(&"custom") {
                input.insert(field.into(), json!("custom"));
            }
        }
        return Ok(());
    }
    // Only the shape can be asked for. 1792x1024 is what OpenAI calls 16:9.
    let asked = width as f64 / height as f64;
    let ratio = |choice: &str| {
        let (width, height) = choice.split_once(':')?;
        Some(width.parse::<f64>().ok()? / height.parse::<f64>().ok()?)
    };
    let near = model
        .choices("aspect_ratio")
        .into_iter()
        .find(|choice| ratio(choice).is_some_and(|ratio| (ratio / asked - 1.0).abs() < 0.03));
    let near = near.with_context(|| {
        format!("this model on Replicate doesn't make images of {size}. Leave size out for its own")
    })?;
    input.insert("aspect_ratio".into(), json!(near));
    Ok(())
}

/// Where and how to call Replicate for one route.
#[derive(Clone)]
struct Caller {
    client: reqwest::Client,
    root: String,
    headers: HeaderMap,
}

impl Caller {
    async fn get(&self, path: &str) -> Result<(StatusCode, Value), reqwest::Error> {
        let request = self.client.get(format!("{}{path}", self.root));
        let response = request
            .headers(self.headers.clone())
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        let status = response.status();
        Ok((status, response.json().await.unwrap_or_default()))
    }

    /// What the model takes, or Replicate's own answer when it doesn't say.
    async fn model(&self, name: &str) -> Result<Result<Model, reqwest::Response>, reqwest::Error> {
        let (path, by_version) = match (name.strip_prefix(DEPLOYMENTS), name.split_once(':')) {
            (Some(name), _) => {
                let (status, reply) = self.get(&format!("/deployments/{name}")).await?;
                let release = &reply["current_release"];
                let version = release["model"].as_str().zip(release["version"].as_str());
                let Some((model, version)) = version else {
                    return Ok(Err(unknown(status, &reply)));
                };
                (format!("/models/{model}/versions/{version}"), false)
            }
            (None, Some((name, version))) => (format!("/models/{name}/versions/{version}"), true),
            (None, None) => (format!("/models/{name}"), false),
        };
        let (status, reply) = self.get(&path).await?;
        let is_own = reply["is_official"] == true;
        let (version, predictions, by_version) =
            match name.contains(':') || path.contains("/versions/") {
                true if by_version => (&reply, "/predictions".to_owned(), true),
                true => (&reply, format!("/{name}/predictions"), false),
                false if is_own => (
                    &reply["latest_version"],
                    format!("/models/{name}/predictions"),
                    false,
                ),
                false => (&reply["latest_version"], "/predictions".to_owned(), true),
            };
        Ok(Model::parse(version, predictions, by_version).ok_or_else(|| unknown(status, &reply)))
    }
}

fn unknown(status: StatusCode, reply: &Value) -> reqwest::Response {
    if status.is_success() {
        let message = "Replicate doesn't say what this model takes.";
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error":{"message":message,"type":"invalid_request_error"}}),
        );
    }
    json_response(status, reply)
}

/// A prediction that is cancelled when nobody waits for it any more, because it costs money.
struct Running {
    caller: Caller,
    path: String,
    ended: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let request = self
            .caller
            .client
            .post(format!("{}{}/cancel", self.caller.root, self.path))
            .headers(self.caller.headers.clone())
            .timeout(Duration::from_secs(30));
        runtime.spawn(async move {
            let _ = request.send().await;
        });
    }
}

fn has_ended(prediction: &Value) -> bool {
    ["succeeded", "failed", "canceled", "aborted"]
        .iter()
        .any(|status| prediction["status"] == *status)
}

impl Running {
    /// Asks for the prediction until it has ended. None if it took too long or can't be reached.
    async fn end(&mut self, mut prediction: Value) -> Option<Value> {
        let started = Instant::now();
        let mut wait = Duration::from_millis(400);
        let mut failures = 0;
        while !has_ended(&prediction) {
            if started.elapsed() > LONGEST || failures > 5 {
                return None;
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 3 / 2).min(Duration::from_secs(3));
            match self.caller.get(&self.path).await {
                Ok((status, reply)) if status.is_success() && reply["status"].is_string() => {
                    prediction = reply;
                    failures = 0;
                }
                _ => failures += 1,
            }
        }
        self.ended = true;
        Some(prediction)
    }
}

fn written(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().map(written).collect(),
        Value::Object(fields) => match fields.get("text").and_then(Value::as_str) {
            Some(text) => text.to_owned(),
            None => output.to_string(),
        },
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The tokens that Replicate bills, which only models with a price for tokens report.
fn usage(prediction: &Value) -> Option<Value> {
    let count = |name: &str| prediction["metrics"][name].as_f64().map(|n| n as u64);
    let input = count("input_token_count").or_else(|| count("token_input_count"))?;
    let output = count("output_token_count").or_else(|| count("token_output_count"))?;
    Some(json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":input + output}))
}

fn stopped(usage: Option<&Value>, limit: &Value) -> &'static str {
    let output = usage.and_then(|usage| usage["completion_tokens"].as_u64());
    match output.zip(limit.as_u64()) {
        Some((output, limit)) if output >= limit => "length",
        _ => "stop",
    }
}

/// Why a prediction has no answer, or None if it has one.
fn failure(prediction: &Value) -> Option<Value> {
    if prediction["status"] == "succeeded" {
        return None;
    }
    let status = prediction["status"].as_str().unwrap_or("failed");
    let message = match prediction["error"].as_str() {
        Some(message) if !message.is_empty() => message.to_owned(),
        _ => format!("The prediction on Replicate was {status}."),
    };
    Some(json!({"error":{"message":message,"type":"provider_error"}}))
}

/// Runs a request in OpenAI's format as a prediction, and answers in the same format.
pub async fn run(
    client: &reqwest::Client,
    known: &Models,
    route: &RouteSettings,
    api: Api,
    body: &Value,
    headers: HeaderMap,
) -> Result<reqwest::Response, SendError> {
    const UNKNOWN: SendError =
        SendError::NotSent("RelayOrb could not ask Replicate what the model takes.");
    let caller = Caller {
        client: client.clone(),
        root: root(Platform::Replicate, route),
        headers,
    };
    let name = format!("{} {}", caller.root, route.model);
    let model = match known.get(&name) {
        Some(model) => model,
        None => match caller.model(&route.model).await.map_err(|_| UNKNOWN)? {
            Ok(model) => {
                let model = Arc::new(model);
                known.put(name, model.clone());
                model
            }
            Err(answer) => return Ok(answer),
        },
    };
    let input = match api {
        Api::Images => image_input(&model, route, body),
        _ => chat_input(&model, route, body),
    };
    let input = match input {
        Ok(input) => input,
        Err(error) => return Ok(refusal(&error)),
    };
    let mut payload = json!({"input":input});
    if let Some(version) = &model.version {
        payload["version"] = json!(version);
    }
    let streams = body["stream"] == true;
    let mut request = client
        .post(format!("{}{}", caller.root, model.path))
        .headers(caller.headers.clone())
        .json(&payload);
    if !streams {
        request = request.header("prefer", "wait=60");
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        return Ok(response);
    }
    let prediction: Value = response.json().await?;
    let id = prediction["id"].as_str().filter(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    let Some(id) = id else {
        return Err(SendError::Lost { timed_out: false });
    };
    let mut running = Running {
        path: format!("/predictions/{id}"),
        caller,
        ended: has_ended(&prediction),
    };
    let created = crate::store::now_ms() / 1_000;
    if streams {
        let about =
            json!({"id":id,"object":"chat.completion.chunk","created":created,"model":route.model});
        let limit = body["max_tokens"].clone();
        let (send, receive) = mpsc::channel(8);
        tokio::spawn(async move {
            tokio::select! {
                () = follow(&mut running, prediction, about, limit, &send) => {}
                // Dropping what runs cancels it.
                () = send.closed() => {}
            }
        });
        return Ok(event_response(ReceiverStream::new(receive)));
    }
    let Some(prediction) = running.end(prediction).await else {
        return Err(SendError::Lost { timed_out: true });
    };
    if let Some(failure) = failure(&prediction) {
        return Ok(json_response(StatusCode::BAD_GATEWAY, &failure));
    }
    if api == Api::Images {
        let mut images = Vec::new();
        let outputs = match &prediction["output"] {
            Value::Array(outputs) => outputs.iter().collect(),
            Value::Null => Vec::new(),
            only => vec![only],
        };
        for output in outputs {
            let url = output.as_str().unwrap_or_default();
            let inside = url
                .strip_prefix("data:")
                .and_then(|url| url.split_once(','));
            images.push(match inside {
                Some((_, data)) => json!({"b64_json":data}),
                None if body["response_format"] == "b64_json" => {
                    match download(&running.caller, url).await {
                        Some(data) => json!({"b64_json":STANDARD.encode(data)}),
                        // It was made and is paid for, so the client gets the link instead.
                        None => json!({"url":url}),
                    }
                }
                None => json!({"url":url}),
            });
        }
        return Ok(json_response(
            StatusCode::OK,
            &json!({"created":created,"data":images}),
        ));
    }
    let usage = usage(&prediction);
    let mut answer = json!({"id":prediction["id"],"object":"chat.completion","created":created,
        "model":route.model,"choices":[{"index":0,
            "message":{"role":"assistant","content":written(&prediction["output"])},
            "finish_reason":stopped(usage.as_ref(), &body["max_tokens"])}]});
    if let Some(usage) = usage {
        answer["usage"] = usage;
    }
    Ok(json_response(StatusCode::OK, &answer))
}

/// Whether an address that Replicate sent is one of its own.
fn is_own(root: &str, address: &str, domain: &str) -> bool {
    let (Ok(root), Ok(url)) = (reqwest::Url::parse(root), reqwest::Url::parse(address)) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let same = root.host_str() == Some(host)
        && root.port_or_known_default() == url.port_or_known_default()
        && root.scheme() == url.scheme();
    let below = host
        .strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
    same || url.scheme() == "https" && below
}

async fn download(caller: &Caller, url: &str) -> Option<Vec<u8>> {
    if !is_own(&caller.root, url, "replicate.delivery") {
        return None;
    }
    let request = caller.client.get(url).timeout(Duration::from_secs(60));
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut data = Vec::new();
    let mut parts = response.bytes_stream();
    while let Some(part) = parts.next().await {
        data.extend_from_slice(&part.ok()?);
        if data.len() > MOST_IMAGE_BYTES {
            return None;
        }
    }
    Some(data)
}

type Sender = mpsc::Sender<std::io::Result<Bytes>>;

/// Passes on the text as the model writes it, and then what it cost.
async fn follow(
    running: &mut Running,
    prediction: Value,
    about: Value,
    limit: Value,
    send: &Sender,
) {
    let chunk = |choices: Value| {
        let mut chunk = about.clone();
        chunk["choices"] = choices;
        chunk
    };
    let says = |text: &str| {
        let delta = json!({"role":"assistant","content":text});
        chunk(json!([{"index":0,"delta":delta,"finish_reason":null}])).to_string()
    };
    let mut sent = String::new();
    let address = prediction["urls"]["stream"].as_str();
    if let Some(address) =
        address.filter(|address| is_own(&running.caller.root, address, "replicate.com"))
    {
        let request = running
            .caller
            .client
            .get(address)
            .headers(running.caller.headers.clone())
            .header("accept", "text/event-stream");
        let response = request.send().await.ok();
        if let Some(response) = response.filter(|response| response.status().is_success()) {
            let mut events = response.bytes_stream().eventsource();
            while let Some(Ok(event_)) = events.next().await {
                match event_.event.as_str() {
                    "output" if !event_.data.is_empty() => {
                        sent.push_str(&event_.data);
                        if send.send(Ok(event(&says(&event_.data)))).await.is_err() {
                            return;
                        }
                    }
                    // The prediction itself says why.
                    "error" | "done" => break,
                    _ => {}
                }
            }
        }
    }
    let Some(prediction) = running.end(prediction).await else {
        return;
    };
    if let Some(failure) = failure(&prediction) {
        let _ = send.send(Ok(event(&failure.to_string()))).await;
        return;
    }
    // A stream that broke off, or that the model doesn't have, leaves some of the text.
    let whole = written(&prediction["output"]);
    let mut last = Vec::new();
    if let Some(rest) = whole.strip_prefix(&sent).filter(|rest| !rest.is_empty()) {
        last.push(says(rest));
    }
    let usage = usage(&prediction);
    let reason = stopped(usage.as_ref(), &limit);
    last.push(chunk(json!([{"index":0,"delta":{},"finish_reason":reason}])).to_string());
    if let Some(usage) = usage {
        let mut end = chunk(json!([]));
        end["usage"] = usage;
        last.push(end.to_string());
    }
    last.push("[DONE]".to_owned());
    for data in last {
        if send.send(Ok(event(&data))).await.is_err() {
            return;
        }
    }
}

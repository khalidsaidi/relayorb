//! Webhooks and Slack.
//!
//! Webhooks follow the Standard Webhooks specification, so receivers can check the signature with
//! one of its libraries: base64(HMAC-SHA256(secret, "{webhook-id}.{webhook-timestamp}.{body}")).

use std::{collections::HashSet, sync::Arc};

use anyhow::{Context, Result};
use axum::http::{HeaderValue, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::hmac;
use serde_json::{json, Value};

use super::{
    alerts::{Alert, Channel},
    deliver::{Call, Sink, TIMEOUT},
    otlp::json_headers,
    secret,
    settings::{address, Slack, Webhook},
    Env, Event,
};
use crate::{gateway::config::digest, store::now_ms};

fn webhook_advice(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 | 403 => "Check that the receiver has the same secret, and that its clock is right",
        404 | 405 | 410 => "Check the address, and that it accepts POST",
        300..=399 => "Use the address that it redirects to",
        _ => "",
    }
}

/// Signs `body`. A repeated delivery has the same ID.
fn signed(url: &reqwest::Url, key: &hmac::Key, id: &str, body: &Value) -> Result<Call> {
    let body = serde_json::to_vec(body)?;
    let time = (now_ms() / 1_000).to_string();
    let mut content = format!("{id}.{time}.").into_bytes();
    content.extend_from_slice(&body);
    let signature = STANDARD.encode(hmac::sign(key, &content));
    let mut headers = json_headers();
    headers.insert("webhook-id", HeaderValue::try_from(id)?);
    headers.insert("webhook-timestamp", HeaderValue::try_from(time)?);
    headers.insert(
        "webhook-signature",
        HeaderValue::try_from(format!("v1,{signature}"))?,
    );
    Ok(Call {
        url: url.clone(),
        headers,
        body: body.into(),
        timeout: TIMEOUT,
    })
}

pub fn webhook(
    settings: &Webhook,
    names: &mut HashSet<String>,
    env: Env,
) -> Result<(Option<Sink<Event>>, Option<Channel>)> {
    let url = address("a webhook's url", &settings.url)?;
    let secret = secret(env, &settings.secret_env)?;
    let key = match secret.strip_prefix("whsec_") {
        Some(encoded) => STANDARD
            .decode(encoded)
            .with_context(|| format!("{} must have base64 after whsec_", settings.secret_env))?,
        None => secret.into_bytes(),
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let host = format!("webhook {}", url.host_str().unwrap_or_default());
    let name = (1..)
        .map(|count| match count {
            1 => host.clone(),
            count => format!("{host} {count}"),
        })
        .find(|name| names.insert(name.clone()))
        .unwrap_or(host);
    let requests = settings.requests.then(|| {
        let (url, key) = (url.clone(), key.clone());
        Sink {
            name: name.clone(),
            render: Arc::new(move |events: &[Arc<Event>]| {
                let first = events.first().map_or("", |event| &event.id);
                let id = format!("evt_{first}");
                let events: Vec<Value> = events.iter().map(|event| event.json()).collect();
                let time = super::timestamp(super::now_nanos());
                let body = json!({"type":"requests","timestamp":time,"data":events});
                signed(&url, &key, &id, &body)
            }),
            wants: Arc::new(|_| true),
            advice: webhook_advice,
        }
    });
    let alerts = settings.alerts.then(|| Channel {
        name,
        render: Arc::new(move |alert: &Alert| {
            // The same for every gateway that could send it, so a receiver can drop a repeat.
            let id = format!("alert_{}", hex::encode(&digest(&alert.id)[..12]));
            let time = super::timestamp(super::now_nanos());
            let body = json!({"type":"alert","timestamp":time,"data":alert.json()});
            signed(&url, &key, &id, &body)
        }),
        advice: webhook_advice,
    });
    Ok((requests, alerts))
}

pub fn slack(settings: &Slack, env: Env) -> Result<Channel> {
    let url = address(&settings.webhook_env, &secret(env, &settings.webhook_env)?)?;
    Ok(Channel {
        name: "slack".to_owned(),
        render: Arc::new(move |alert: &Alert| {
            let escape = |text: &str| {
                text.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            };
            let text = format!("*{}*\n{}", escape(&alert.title), escape(&alert.text));
            Ok(Call {
                url: url.clone(),
                headers: json_headers(),
                body: serde_json::to_vec(&json!({"text":text}))?.into(),
                timeout: TIMEOUT,
            })
        }),
        advice: |status| match status.as_u16() {
            400 | 403 | 404 | 410 => {
                "The webhook may have been removed or its channel archived. Create a new incoming \
                 webhook in Slack and use its whole address, which starts with \
                 https://hooks.slack.com/services/"
            }
            _ => "",
        },
    })
}

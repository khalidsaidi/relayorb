//! Webhooks, and chats and pagers that take alerts through one.
//!
//! Webhooks follow the Standard Webhooks specification, so receivers can check the signature with
//! one of its libraries: base64(HMAC-SHA256(secret, "{webhook-id}.{webhook-timestamp}.{body}")).

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::hmac;
use serde_json::json;

use super::{
    alerts::{Alert, Channel, Delivery},
    deliver::{batch, Call, Pace, Sink, TIMEOUT},
    otlp::{add_headers, json_headers},
    secret,
    settings::{address, MicrosoftTeams, PagerDuty, Slack, Webhook},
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

/// A call that is signed each time it's sent, because receivers refuse old timestamps. A repeated
/// delivery has the same ID.
fn signed(
    url: &reqwest::Url,
    key: &hmac::Key,
    own: &HeaderMap,
    id: String,
    body: Vec<u8>,
) -> Result<Call> {
    let mut headers = json_headers();
    headers.extend(own.clone());
    headers.insert("webhook-id", HeaderValue::try_from(&id)?);
    let key = key.clone();
    Ok(Call {
        method: Method::POST,
        url: url.clone(),
        headers,
        body: body.into(),
        timeout: TIMEOUT,
        sign: Some(Arc::new(move |body, headers| {
            let time = now_ms() / 1_000;
            let mut context = hmac::Context::with_key(&key);
            context.update(format!("{id}.{time}.").as_bytes());
            context.update(body);
            let signature = format!("v1,{}", STANDARD.encode(context.sign()));
            headers.insert("webhook-timestamp", HeaderValue::from(time));
            headers.insert("webhook-signature", HeaderValue::try_from(signature)?);
            Ok(())
        })),
    })
}

pub fn webhook(settings: &Webhook, env: Env) -> Result<(Option<Sink<Event>>, Option<Channel>)> {
    let url = address("a webhook's url", &settings.url)?;
    let signing = secret(env, &settings.secret_env)?;
    let key = match signing.strip_prefix("whsec_") {
        Some(encoded) => STANDARD
            .decode(encoded)
            .with_context(|| format!("{} must have base64 after whsec_", settings.secret_env))?,
        None => signing.into_bytes(),
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let mut own = HeaderMap::new();
    if let Some(variable) = &settings.headers_env {
        let pairs = env(variable).with_context(|| format!("set the {variable} variable"))?;
        add_headers(&mut own, &pairs, variable)?;
    }
    let name = format!("webhook {}", url.host_str().unwrap_or_default());
    let requests = settings.requests.then(|| {
        let (url, key, own) = (url.clone(), key.clone(), own.clone());
        Sink {
            name: name.clone(),
            render: Arc::new(move |events: &[Arc<Event>]| {
                let first = events.first().map_or("", |event| &event.id);
                let id = format!("evt_{first}");
                let time = super::timestamp(super::now_nanos());
                let before = format!(r#"{{"type":"requests","timestamp":"{time}","data":["#);
                let body = batch(&before, events.iter().map(|event| event.json()), "]}")?;
                signed(&url, &key, &own, id, body)
            }),
            wants: Arc::new(|_| true),
            pace: Pace::default(),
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
            Ok(Delivery::Web(signed(
                &url,
                &key,
                &own,
                id,
                serde_json::to_vec(&body)?,
            )?))
        }),
        advice: webhook_advice,
        audience: settings.audience(),
    });
    Ok((requests, alerts))
}

fn post(url: &reqwest::Url, body: &serde_json::Value) -> Result<Delivery> {
    Ok(Delivery::Web(Call {
        method: Method::POST,
        url: url.clone(),
        headers: json_headers(),
        body: serde_json::to_vec(body)?.into(),
        timeout: TIMEOUT,
        sign: None,
    }))
}

/// A channel in Microsoft Teams, through the workflow that posts what a webhook receives.
pub fn microsoft_teams(settings: &MicrosoftTeams, env: Env) -> Result<Channel> {
    let url = address(&settings.webhook_env, &secret(env, &settings.webhook_env)?)?;
    Ok(Channel {
        name: settings.audience().name("microsoft teams"),
        render: Arc::new(move |alert: &Alert| {
            // Cards read Markdown in this, and names can hold anything.
            let plain = |text: &str| {
                text.replace('\\', "\\\\")
                    .replace('[', "\\[")
                    .replace('*', "\\*")
                    .replace('_', "\\_")
            };
            let card = json!({
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.4",
                "body": [
                    {"type":"TextBlock","text":plain(&alert.title),"weight":"Bolder",
                        "size":"Medium","wrap":true},
                    {"type":"TextBlock","text":plain(&alert.text),"wrap":true},
                ],
            });
            let body = json!({"type":"message","attachments":[{
                "contentType":"application/vnd.microsoft.card.adaptive","contentUrl":null,
                "content":card}]});
            post(&url, &body)
        }),
        advice: |status| match status.as_u16() {
            400..=499 => {
                "The workflow may be turned off or gone. In the channel's Workflows, use the one \
                 that posts when a webhook request is received, and copy its whole address"
            }
            _ => "",
        },
        audience: settings.audience(),
    })
}

pub fn pagerduty(settings: &PagerDuty, env: Env) -> Result<Channel> {
    let url = address("logging.pagerduty.url", &settings.url)?;
    let key = secret(env, &settings.routing_key_env)?;
    Ok(Channel {
        name: settings.audience().name("pagerduty"),
        render: Arc::new(move |alert: &Alert| {
            let summary: String = alert.title.chars().take(1_000).collect();
            let severity = if alert.is_urgent() {
                "critical"
            } else {
                "warning"
            };
            // The same for every gateway that could send it, so that it opens one incident.
            let id = format!("relayorb_{}", hex::encode(&digest(&alert.id)[..12]));
            let body = json!({"routing_key":key,"event_action":"trigger","dedup_key":id,
                "client":"RelayOrb","payload":{"summary":summary,"source":"relayorb",
                "severity":severity,"class":alert.kind,"custom_details":alert.json()}});
            post(&url, &body)
        }),
        advice: |status| match status.as_u16() {
            400 | 403 => {
                "Use the integration key of a service's Events API v2 integration. Accounts in \
                 Europe also need \"url\": \"https://events.eu.pagerduty.com/v2/enqueue\""
            }
            _ => "",
        },
        audience: settings.audience(),
    })
}

pub fn slack(settings: &Slack, env: Env) -> Result<Channel> {
    let url = address(&settings.webhook_env, &secret(env, &settings.webhook_env)?)?;
    Ok(Channel {
        name: settings.audience().name("slack"),
        render: Arc::new(move |alert: &Alert| {
            let escape = |text: &str| {
                text.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            };
            let text = format!("*{}*\n{}", escape(&alert.title), escape(&alert.text));
            post(&url, &json!({"text":text}))
        }),
        advice: |status| match status.as_u16() {
            400 | 403 | 404 | 410 => {
                "The webhook may have been removed or its channel archived. Create a new incoming \
                 webhook in Slack and use its whole address, which starts with \
                 https://hooks.slack.com/services/"
            }
            _ => "",
        },
        audience: settings.audience(),
    })
}

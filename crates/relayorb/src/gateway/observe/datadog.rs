//! Datadog: requests as spans of LLM Observability, which makes its own metrics of their cost,
//! tokens and duration, and the rest as metrics.

use std::{
    collections::HashMap,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use serde_json::{json, Value};

use super::{
    content,
    deliver::{batch, Call, Exporter, Pace, Sink, TIMEOUT},
    metrics::{Points, Snapshot},
    otlp::{json_headers, provider_name, span_id, trace_id},
    secret,
    settings::Datadog,
    Env, Event,
};
use crate::{gateway::config::Api, store::now_ms};

const INTERVAL: Duration = Duration::from_secs(60);
/// Datadog takes at most 500 kB of metrics at once. One is well below 500 bytes.
const SERIES: usize = 800;

fn advice(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 | 403 => {
            "Check the API key, and that logging.datadog.site is the site you sign in to, \
             such as datadoghq.eu"
        }
        _ => "",
    }
}

pub fn datadog(settings: &Datadog, env: Env) -> Result<(Sink<Event>, Exporter)> {
    let mut headers = json_headers();
    let mut key = HeaderValue::try_from(secret(env, &settings.api_key_env)?)?;
    key.set_sensitive(true);
    headers.insert("dd-api-key", key);
    let base = format!("https://api.{}", settings.site);
    #[cfg(test)]
    let base = settings.base.clone().unwrap_or(base);
    let url = |path: &str| reqwest::Url::parse(&format!("{base}{path}"));
    let (spans_url, series_url) = (
        url("/api/intake/llm-obs/v1/trace/spans")?,
        url("/api/v2/series")?,
    );
    let call = |url: &reqwest::Url, headers: &HeaderMap, body: Vec<u8>| Call {
        method: Method::POST,
        url: url.clone(),
        headers: headers.clone(),
        body: body.into(),
        timeout: TIMEOUT,
        sign: None,
    };
    let (ml_app, span_headers) = (settings.ml_app.to_lowercase(), headers.clone());
    let sink = Sink {
        name: "datadog".to_owned(),
        render: Arc::new(move |events: &[Arc<Event>]| {
            let app = json!(ml_app);
            let before = format!(
                r#"{{"data":{{"type":"span","attributes":{{"ml_app":{app},"tags":["service:relayorb"],"spans":["#
            );
            let body = batch(&before, events.iter().map(|event| span(event)), "]}}}")?;
            Ok(call(&spans_url, &span_headers, body))
        }),
        wants: Arc::new(|_| true),
        pace: Pace::default(),
        advice,
    };
    let exporter = Exporter {
        name: "datadog",
        interval: INTERVAL,
        render: Box::new(move |snapshot, previous| {
            series(snapshot, previous)
                .chunks(SERIES)
                .map(|part| {
                    let (part, counters): (Vec<_>, Vec<_>) = part.iter().cloned().unzip();
                    let body = serde_json::to_vec(&json!({"series":part}))?;
                    let call = call(&series_url, &headers, body);
                    Ok((call, counters.into_iter().flatten().collect()))
                })
                .collect()
        }),
        previous: Mutex::default(),
        failing: AtomicBool::new(false),
        advice,
    };
    Ok((sink, exporter))
}

fn span(event: &Event) -> Value {
    let route = event.route.as_deref();
    let kind = match event.api {
        Api::Embeddings => "embedding",
        Api::Search | Api::Moderations | Api::PassThrough | Api::Tool => "tool",
        Api::Agent => "agent",
        Api::Rerank | Api::RerankV2 => "retrieval",
        _ => "llm",
    };
    let (retries, fallbacks) = event.retries_and_fallbacks();
    let mut tags = vec![
        format!("key:{}", event.key),
        format!("api:{}", event.api.name()),
        format!("outcome:{}", event.outcome),
    ];
    for (name, value) in [
        ("team", &event.team),
        ("user", &event.user),
        ("customer", &event.customer),
        ("route", &route.map(|route| route.alias.clone())),
    ] {
        if let Some(value) = value {
            tags.push(format!("{name}:{value}"));
        }
    }
    tags.extend(event.tags.iter().map(|tag| format!("tag:{tag}")));
    let mut meta = json!({
        "kind": kind,
        "metadata": {
            "request_id": event.id,
            "status": f64::from(event.status),
            "stream": event.streamed,
            "cached": event.cached(),
            "retries": retries as f64,
            "fallbacks": fallbacks as f64,
        },
    });
    if let Some(route) = route {
        meta["model_name"] = json!(route.model);
        meta["model_provider"] = json!(provider_name(route));
    }
    if let Some(reserved) = event.reserved() {
        meta["metadata"]["reserved_usd"] = json!(reserved as f64 / 1e6);
    }
    let error = event.error();
    if let Some(error) = &error {
        meta["error"] = json!({"type":error,"message":event.outcome});
    }
    if let Some(content) = &event.content {
        for (name, messages) in [("input", &content.input), ("output", &content.output)] {
            if messages.is_empty() {
                continue;
            }
            // Only spans of models have messages.
            meta[name] = if kind == "llm" {
                json!({"messages":messages_of(messages)})
            } else {
                json!({"value":content::plain(messages).to_string()})
            };
        }
    }
    let mut metrics = json!({"total_cost": event.cost() as f64 / 1e6});
    if let Some(usage) = event.usage() {
        let written = usage.cache_write.saturating_add(usage.cache_write_1h);
        for (name, count) in [
            ("input_tokens", usage.total_input()),
            ("non_cached_input_tokens", usage.input),
            ("cache_read_input_tokens", usage.cache_read),
            ("cache_write_input_tokens", written),
            ("output_tokens", usage.output),
            ("total_tokens", usage.total_tokens()),
        ] {
            metrics[name] = json!(count as f64);
        }
    }
    if let Some(time) = event.first_token {
        metrics["time_to_first_token"] = json!(time.as_secs_f64());
    }
    json!({
        "name": route.map_or(event.api.name(), |route| &route.alias),
        "trace_id": trace_id(event),
        "span_id": span_id(event),
        "parent_id": event.parent.as_ref().map_or("undefined", |parent| &parent.span),
        "start_ns": event.started,
        "duration": event.duration.as_nanos() as f64,
        "status": if error.is_some() { "error" } else { "ok" },
        "meta": meta,
        "metrics": metrics,
        "tags": tags,
    })
}

fn messages_of(messages: &[content::Message]) -> Value {
    let mut messages = content::plain(messages);
    for call in messages
        .as_array_mut()
        .into_iter()
        .flatten()
        .filter_map(|message| message.get_mut("tool_calls")?.as_array_mut())
        .flatten()
    {
        // Datadog wants an object here, whatever the model wrote.
        if !call["arguments"].is_object() {
            call["arguments"] = json!({"value":call["arguments"]});
        }
        call["tool_id"] = call["id"].take();
        call["type"] = json!("function");
        if let Some(call) = call.as_object_mut() {
            call.remove("id");
        }
    }
    messages
}

/// Counters as what they grew by since `previous`, each with its name and value now, and gauges as
/// they are.
fn series(
    snapshot: &Snapshot,
    previous: &HashMap<String, f64>,
) -> Vec<(Value, Option<(String, f64)>)> {
    let timestamp = now_ms() / 1_000;
    let mut series = Vec::new();
    for family in &snapshot.families {
        let (points, counts) = match &family.points {
            Points::Counter(points) => (points, true),
            Points::Gauge(points) => (points, false),
            // LLM Observability measures durations itself.
            Points::Histogram(_) => continue,
        };
        for (labels, value) in points {
            let tags: Vec<String> = labels
                .iter()
                .filter(|(_, value)| !value.is_empty())
                .map(|(name, value)| format!("{name}:{value}"))
                .collect();
            let mut point = json!({
                "metric": family.name,
                "type": if counts { 1 } else { 3 },
                "points": [{"timestamp":timestamp,"value":value}],
                "tags": tags,
            });
            let mut counter = None;
            if counts {
                let id = format!("{} {}", family.name, tags.join(","));
                let more = value - previous.get(&id).copied().unwrap_or(0.0);
                if more <= 0.0 {
                    continue;
                }
                point["points"][0]["value"] = json!(more);
                point["interval"] = json!(INTERVAL.as_secs());
                counter = Some((id, *value));
            }
            series.push((point, counter));
        }
    }
    series
}

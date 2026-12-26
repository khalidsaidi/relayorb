//! OpenTelemetry traces and metrics over OTLP/HTTP, and Langfuse, which takes the same traces.
//!
//! Names follow the GenAI semantic conventions v0.1.0 of November 2026. What they don't cover is
//! under `relayorb.`. Everything is sent as JSON, which OTLP servers accept as well as protobuf.

use std::{
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use base64::Engine;
use serde_json::{json, Value};

use super::{
    content,
    deliver::{Call, Exporter, Sink, TIMEOUT},
    metrics::{Histogram, Labels, Points, Snapshot, Unit, BUCKETS},
    now_nanos, secret,
    settings::{address, Langfuse, OpenTelemetry},
    timestamp, Env, Event, RouteInfo,
};
use crate::gateway::config::{digest, Api};

/// Where one signal goes.
#[derive(Clone)]
struct Target {
    url: reqwest::Url,
    headers: HeaderMap,
    timeout: Duration,
}

impl Target {
    /// Reads a signal's address from the config or the standard variables. None if it's turned off.
    fn read(settings: &OpenTelemetry, env: Env, signal: &str) -> Result<Option<Self>> {
        let upper = signal.to_uppercase();
        let set = |name: &str| env(name).filter(|value| !value.is_empty());
        let exporter = set(&format!("OTEL_{upper}_EXPORTER"));
        if exporter.as_deref() == Some("none")
            || set("OTEL_SDK_DISABLED").is_some_and(|value| value.eq_ignore_ascii_case("true"))
        {
            return Ok(None);
        }
        let variable = |name: &str| {
            set(&format!("OTEL_EXPORTER_OTLP_{upper}_{name}"))
                .or_else(|| set(&format!("OTEL_EXPORTER_OTLP_{name}")))
        };
        ensure!(
            variable("PROTOCOL").as_deref() != Some("grpc"),
            "RelayOrb sends OpenTelemetry data over HTTP, not gRPC. Set OTEL_EXPORTER_OTLP_PROTOCOL \
             to http/json and use the collector's HTTP port, usually 4318"
        );
        let own = set(&format!("OTEL_EXPORTER_OTLP_{upper}_ENDPOINT"));
        let url = match (&settings.endpoint, own) {
            (None, Some(exact)) => {
                address(&format!("OTEL_EXPORTER_OTLP_{upper}_ENDPOINT"), &exact)?
            }
            (configured, _) => {
                let base = configured
                    .clone()
                    .or_else(|| set("OTEL_EXPORTER_OTLP_ENDPOINT"))
                    .unwrap_or_else(|| "http://localhost:4318".to_owned());
                let full = format!("{}/v1/{signal}", base.trim_end_matches('/'));
                address("the OpenTelemetry endpoint", &full)?
            }
        };
        let mut headers = json_headers();
        for pair in variable("HEADERS").unwrap_or_default().split(',') {
            if pair.trim().is_empty() {
                continue;
            }
            // The value can be a secret, so the message leaves it out.
            let (name, value) = pair
                .split_once('=')
                .and_then(|(name, value)| {
                    let mut value = HeaderValue::from_str(&decode(value.trim())).ok()?;
                    value.set_sensitive(true);
                    Some((HeaderName::try_from(name.trim()).ok()?, value))
                })
                .context("OTEL_EXPORTER_OTLP_HEADERS must look like name=value,name2=value2")?;
            headers.insert(name, value);
        }
        let timeout = variable("TIMEOUT")
            .and_then(|value| value.parse().ok())
            .map_or(TIMEOUT, Duration::from_millis);
        Ok(Some(Self {
            url,
            headers,
            timeout,
        }))
    }

    fn call(&self, body: &Value) -> Result<Call> {
        Ok(Call {
            url: self.url.clone(),
            headers: self.headers.clone(),
            body: serde_json::to_vec(body)?.into(),
            timeout: self.timeout,
        })
    }
}

pub fn json_headers() -> HeaderMap {
    HeaderMap::from_iter([(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )])
}

/// Undoes percent encoding.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let code = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|code| u8::from_str_radix(code, 16).ok());
        out.push(code.unwrap_or(bytes[at]));
        at += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Which share of the traces to send.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sampler {
    share: f64,
    /// Whether a caller that decided for its own trace decides here too.
    follows_parent: bool,
}

impl Sampler {
    fn read(env: Env) -> Result<Self> {
        let name = env("OTEL_TRACES_SAMPLER").filter(|name| !name.is_empty());
        let name = name.as_deref().unwrap_or("parentbased_always_on");
        let root = name.strip_prefix("parentbased_").unwrap_or(name);
        let share = match root {
            "always_on" => 1.0,
            "always_off" => 0.0,
            "traceidratio" => env("OTEL_TRACES_SAMPLER_ARG")
                .filter(|share| !share.is_empty())
                .map_or(Ok(1.0), |share| share.parse())
                .ok()
                .filter(|share| (0.0..=1.0).contains(share))
                .context("OTEL_TRACES_SAMPLER_ARG must be a number from 0 to 1")?,
            _ => bail!("RelayOrb doesn't know the OTEL_TRACES_SAMPLER {name}"),
        };
        Ok(Self {
            share,
            follows_parent: root != name,
        })
    }

    fn wants(self, event: &Event) -> bool {
        if let Some(parent) = event.parent.as_ref().filter(|_| self.follows_parent) {
            return parent.sampled;
        }
        // The last 56 bits of a trace ID are random. Every service that looks at them decides
        // the same way.
        let random = u64::from_str_radix(&trace_id(event)[18..], 16).unwrap_or(0);
        random as f64 >= (1.0 - self.share) * (1_u64 << 56) as f64
    }
}

/// The caller's trace, or else one with the same digits as the request ID.
pub fn trace_id(event: &Event) -> String {
    match &event.parent {
        Some(parent) => parent.trace.clone(),
        None => event.id.replace('-', ""),
    }
}

/// Stays the same when an event is sent again.
pub fn span_id(event: &Event) -> String {
    hex::encode(&digest(&event.id)[..8])
}

pub fn opentelemetry(
    settings: &OpenTelemetry,
    env: Env,
) -> Result<(Option<Sink<Event>>, Option<Exporter>)> {
    let resource = resource(env);
    let sampler = Sampler::read(env)?;
    let advice = |status: StatusCode| match status.as_u16() {
        401 | 403 => "Check the key in OTEL_EXPORTER_OTLP_HEADERS",
        404 | 405 => "Check the address: it needs OTLP over HTTP, usually on port 4318",
        400 | 415 => "Check that the server accepts OTLP as JSON",
        _ => "",
    };
    let traces = Target::read(settings, env, "traces")?.map(|target| {
        let resource = resource.clone();
        Sink {
            name: "opentelemetry".to_owned(),
            render: Arc::new(move |events| {
                target.call(&spans(&resource, events, genai_attributes))
            }),
            wants: Arc::new(move |event: &Event| sampler.wants(event)),
            advice,
        }
    });
    let interval = env("OTEL_METRIC_EXPORT_INTERVAL")
        .and_then(|value| value.parse().ok())
        .filter(|millis| *millis > 0)
        .unwrap_or(60_000);
    let metrics = Target::read(settings, env, "metrics")?.map(|target| {
        let began = now_nanos();
        Exporter {
            name: "opentelemetry",
            interval: Duration::from_millis(interval),
            render: Box::new(move |snapshot, _| {
                let body = metrics(&resource, snapshot, began);
                Ok((vec![target.call(&body)?], Default::default()))
            }),
            previous: Mutex::default(),
            failing: AtomicBool::new(false),
            advice,
        }
    });
    Ok((traces, metrics))
}

pub fn langfuse(settings: &Langfuse, env: Env) -> Result<Sink<Event>> {
    let base = settings.url.trim_end_matches('/');
    let mut headers = json_headers();
    let key = secret(env, &settings.secret_key_env)?;
    let login =
        base64::engine::general_purpose::STANDARD.encode(format!("{}:{key}", settings.project));
    let mut login = HeaderValue::try_from(format!("Basic {login}"))?;
    login.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, login);
    // Without this, new data can take ten minutes to show.
    headers.insert(
        "x-langfuse-ingestion-version",
        HeaderValue::from_static("4"),
    );
    let target = Target {
        url: address(
            "logging.langfuse.url",
            &format!("{base}/api/public/otel/v1/traces"),
        )?,
        headers,
        timeout: TIMEOUT,
    };
    let resource = own_resource("relayorb");
    Ok(Sink {
        name: "langfuse".to_owned(),
        render: Arc::new(move |events| target.call(&spans(&resource, events, langfuse_attributes))),
        wants: Arc::new(|_| true),
        advice: |status| {
            match status.as_u16() {
            401 | 403 => "Check the project and the secret key, and that the address is of the region where the project is",
            404 | 405 => "Check the address. A server of your own needs Langfuse 3.22 or later",
            _ => "",
        }
        },
    })
}

fn attribute(name: &str, value: Value) -> Value {
    let value = match value {
        Value::Bool(value) => json!({"boolValue":value}),
        // OTLP's JSON writes whole numbers as text.
        Value::Number(number) => match number.as_i64() {
            Some(whole) => json!({"intValue":whole.to_string()}),
            None => json!({"doubleValue":number}),
        },
        Value::String(text) => json!({"stringValue":text}),
        Value::Array(items) => {
            let values: Vec<Value> = items
                .into_iter()
                .map(|item| attribute("", item)["value"].take())
                .collect();
            json!({"arrayValue":{"values":values}})
        }
        other => json!({"stringValue":other.to_string()}),
    };
    json!({"key":name,"value":value})
}

fn own_resource(service: &str) -> Vec<Value> {
    vec![
        attribute("service.name", json!(service)),
        attribute("service.version", json!(env!("CARGO_PKG_VERSION"))),
        attribute(
            "service.instance.id",
            json!(uuid::Uuid::new_v4().to_string()),
        ),
    ]
}

/// Describes this gateway, with what OTEL_SERVICE_NAME and OTEL_RESOURCE_ATTRIBUTES say about it.
fn resource(env: Env) -> Vec<Value> {
    let given = env("OTEL_RESOURCE_ATTRIBUTES").unwrap_or_default();
    let given: Vec<(String, String)> = given
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| (name.trim().to_owned(), decode(value.trim())))
        .collect();
    let service = env("OTEL_SERVICE_NAME").filter(|name| !name.is_empty());
    let named = given
        .iter()
        .find(|(name, _)| name == "service.name")
        .map(|(_, value)| value.clone());
    let mut all = own_resource(&service.or(named).unwrap_or_else(|| "relayorb".to_owned()));
    for (name, value) in given {
        if name != "service.name" {
            all.retain(|attribute| attribute["key"] != name.as_str());
            all.push(attribute(&name, json!(value)));
        }
    }
    all
}

fn scope() -> Value {
    json!({"name":"relayorb","version":env!("CARGO_PKG_VERSION")})
}

type Attributes = Vec<(&'static str, Value)>;

fn spans(resource: &[Value], events: &[Arc<Event>], attributes: fn(&Event) -> Attributes) -> Value {
    let spans: Vec<Value> = events
        .iter()
        .map(|event| span(event, attributes(event)))
        .collect();
    json!({"resourceSpans":[{
        "resource":{"attributes":resource},
        "scopeSpans":[{"scope":scope(),"spans":spans}],
    }]})
}

fn span(event: &Event, attributes: Attributes) -> Value {
    let name = match &event.route {
        Some(route) => format!("{} {}", operation(event.api), route.model),
        None => operation(event.api).to_owned(),
    };
    let nanos = |time: Duration| u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
    let attributes: Vec<Value> = attributes
        .into_iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(name, value)| attribute(name, value))
        .collect();
    let mut span = json!({
        "traceId": trace_id(event),
        "spanId": span_id(event),
        "name": name,
        // A client of the provider.
        "kind": 3,
        "startTimeUnixNano": event.started.to_string(),
        "endTimeUnixNano": event.started.saturating_add(nanos(event.duration)).to_string(),
        "attributes": attributes,
    });
    if let Some(parent) = &event.parent {
        span["parentSpanId"] = json!(parent.span);
        // Says whether the caller's trace is sampled, and that its parent is in another process.
        span["flags"] = json!(0x300 | u32::from(parent.sampled));
    }
    if let Some(error) = event.error() {
        span["status"] = json!({"code":2,"message":error});
    }
    span
}

fn operation(api: Api) -> &'static str {
    match api {
        Api::Chat | Api::Responses | Api::Messages => "chat",
        Api::Embeddings => "embeddings",
        Api::Search => "web_search",
        Api::Images | Api::ImageEdits => "image_generation",
        Api::Speech => "text_to_speech",
        Api::Transcriptions | Api::Translations => "speech_to_text",
        Api::Rerank | Api::RerankV2 => "rerank",
    }
}

/// The conventions' name for a provider. An OpenAI-style server is known by its address.
pub fn provider_name(route: &RouteInfo) -> &str {
    let host = route.server.as_ref().map_or("", |(host, _)| host.as_str());
    let known = [
        ("groq.com", "groq"),
        ("deepseek.com", "deepseek"),
        ("mistral.ai", "mistral"),
        ("x.ai", "x_ai"),
        ("cohere.com", "cohere"),
        ("cohere.ai", "cohere"),
        ("perplexity.ai", "perplexity"),
        ("moonshot.ai", "moonshot_ai"),
        ("openrouter.ai", "openrouter"),
        ("generativelanguage.googleapis.com", "gcp.gemini"),
    ];
    let by_host = known.iter().find(|(domain, _)| {
        host.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    });
    match (by_host, route.provider) {
        (Some((_, name)), _) => name,
        (None, "azure") => "azure.ai.openai",
        (None, "bedrock") => "aws.bedrock",
        (None, "vertex") => "gcp.vertex_ai",
        (None, name) => name,
    }
}

fn dollars(micros: i64) -> Value {
    json!(micros as f64 / 1_000_000.0)
}

/// What both kinds of trace say under `relayorb.`.
fn own_attributes(event: &Event) -> Attributes {
    let (retries, fallbacks) = event.retries_and_fallbacks();
    vec![
        ("relayorb.request.id", json!(event.id)),
        ("relayorb.key", json!(event.key)),
        ("relayorb.team", json!(event.team)),
        (
            "relayorb.route",
            json!(event.route.as_ref().map(|route| &route.alias)),
        ),
        ("relayorb.api", json!(event.api.name())),
        ("relayorb.outcome", json!(event.outcome)),
        ("relayorb.retries", json!(retries)),
        ("relayorb.fallbacks", json!(fallbacks)),
        (
            "relayorb.reserved_usd",
            event.reserved().map_or(Value::Null, dollars),
        ),
        ("relayorb.cost_usd", dollars(event.cost())),
        ("http.response.status_code", json!(event.status)),
    ]
}

fn genai_attributes(event: &Event) -> Attributes {
    let route = event.route.as_deref();
    let server = route.and_then(|route| route.server.as_ref());
    let nonzero = |count: u64| (count > 0).then_some(count);
    let mut all = own_attributes(event);
    all.extend([
        ("gen_ai.operation.name", json!(operation(event.api))),
        (
            // A request that never got a route was answered by RelayOrb itself.
            "gen_ai.provider.name",
            json!(route.map_or("relayorb", provider_name)),
        ),
        (
            "gen_ai.request.model",
            json!(route.map(|route| &route.model)),
        ),
        ("server.address", json!(server.map(|(host, _)| host))),
        ("server.port", json!(server.map(|(_, port)| port))),
        ("error.type", json!(event.error())),
        ("user.name", json!(event.user)),
    ]);
    if event.streamed {
        all.push(("gen_ai.request.stream", json!(true)));
    }
    if event.cached() {
        all.push(("gen_ai.response.cached", json!(true)));
    }
    if let Some(time) = event.first_token {
        all.push((
            "gen_ai.response.time_to_first_chunk",
            json!(time.as_secs_f64()),
        ));
    }
    if let Some(usage) = event.usage() {
        let written = usage.cache_write.saturating_add(usage.cache_write_1h);
        all.extend([
            ("gen_ai.usage.input_tokens", json!(usage.total_input())),
            ("gen_ai.usage.output_tokens", json!(usage.output)),
            (
                "gen_ai.usage.cache_read.input_tokens",
                json!(nonzero(usage.cache_read)),
            ),
            (
                "gen_ai.usage.cache_write.input_tokens",
                json!(nonzero(written)),
            ),
        ]);
    }
    if let Some(content) = &event.content {
        for (name, messages) in [
            ("gen_ai.input.messages", &content.input),
            ("gen_ai.output.messages", &content.output),
        ] {
            if !messages.is_empty() {
                all.push((name, json!(content::genai(messages).to_string())));
            }
        }
    }
    all
}

fn langfuse_attributes(event: &Event) -> Attributes {
    let route = event.route.as_deref();
    let kind = match event.api {
        Api::Embeddings => "embedding",
        Api::Search => "tool",
        Api::Rerank | Api::RerankV2 => "retriever",
        _ => "generation",
    };
    let name = match route {
        Some(route) => format!("{} {}", event.api.name(), route.alias),
        None => event.api.name().to_owned(),
    };
    let level = if event.error().is_some() {
        "ERROR"
    } else {
        "DEFAULT"
    };
    let first_token = event.first_token.map(|time| {
        let nanos = u64::try_from(time.as_nanos()).unwrap_or(0);
        timestamp(event.started.saturating_add(nanos))
    });
    let (retries, fallbacks) = event.retries_and_fallbacks();
    let mut all = vec![
        ("langfuse.observation.type", json!(kind)),
        ("langfuse.observation.level", json!(level)),
        ("langfuse.observation.status_message", json!(event.error())),
        ("langfuse.trace.name", json!(name)),
        ("langfuse.user.id", json!(event.user)),
        (
            "langfuse.observation.model.name",
            json!(route.map(|route| &route.model)),
        ),
        (
            "langfuse.observation.completion_start_time",
            json!(first_token),
        ),
        (
            "langfuse.observation.cost_details",
            json!(json!({"total":dollars(event.cost())}).to_string()),
        ),
        ("langfuse.observation.metadata.request_id", json!(event.id)),
        ("langfuse.observation.metadata.key", json!(event.key)),
        ("langfuse.observation.metadata.team", json!(event.team)),
        (
            "langfuse.observation.metadata.route",
            json!(route.map(|route| &route.alias)),
        ),
        (
            "langfuse.observation.metadata.provider",
            json!(route.map(provider_name)),
        ),
        (
            "langfuse.observation.metadata.outcome",
            json!(event.outcome),
        ),
        (
            "langfuse.observation.metadata.status",
            json!(event.status.to_string()),
        ),
        (
            "langfuse.observation.metadata.retries",
            json!(retries.to_string()),
        ),
        (
            "langfuse.observation.metadata.fallbacks",
            json!(fallbacks.to_string()),
        ),
    ];
    if let Some(usage) = event.usage() {
        // Langfuse adds up every kind, so none of these includes another.
        let usage = json!({
            "input": usage.input,
            "input_cache_read": usage.cache_read,
            "input_cache_write": usage.cache_write.saturating_add(usage.cache_write_1h),
            "output": usage.output,
        });
        all.push((
            "langfuse.observation.usage_details",
            json!(usage.to_string()),
        ));
    }
    if let Some(content) = &event.content {
        for (name, messages) in [
            ("langfuse.observation.input", &content.input),
            ("langfuse.observation.output", &content.output),
        ] {
            if !messages.is_empty() {
                all.push((name, json!(content::plain(messages).to_string())));
            }
        }
    }
    all
}

/// A metric's points with their labels, before they get the form of a sum, gauge or histogram.
struct Written {
    began: String,
    now: String,
}

impl Written {
    fn number(&self, labels: &[(&str, Value)], value: f64) -> Value {
        json!({
            "attributes": attributes(labels),
            "startTimeUnixNano": self.began,
            "timeUnixNano": self.now,
            "asDouble": value,
        })
    }

    fn histogram(&self, labels: &[(&str, Value)], histogram: &Histogram) -> Value {
        let counts: Vec<String> = histogram.counts.iter().map(u64::to_string).collect();
        json!({
            "attributes": attributes(labels),
            "startTimeUnixNano": self.began,
            "timeUnixNano": self.now,
            "count": histogram.count().to_string(),
            "sum": histogram.sum,
            "bucketCounts": counts,
            "explicitBounds": BUCKETS,
        })
    }
}

fn attributes(labels: &[(&str, Value)]) -> Vec<Value> {
    labels
        .iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(name, value)| attribute(name, value.clone()))
        .collect()
}

fn sum(points: Vec<Value>) -> Value {
    json!({"dataPoints":points,"aggregationTemporality":2,"isMonotonic":true})
}

fn metrics(resource: &[Value], snapshot: &Snapshot, began: u64) -> Value {
    let written = Written {
        began: began.to_string(),
        now: now_nanos().to_string(),
    };
    let mut metrics = genai_metrics(&written, snapshot);
    for family in &snapshot.families {
        // The conventions have their own names for durations and tokens.
        if family.name == "relayorb.tokens" {
            continue;
        }
        let points = |points: &[(Labels, f64)]| -> Vec<Value> {
            points
                .iter()
                .map(|(labels, value)| {
                    let labels: Vec<_> = labels
                        .iter()
                        .map(|(name, value)| (*name, json!(value)))
                        .collect();
                    written.number(&labels, *value)
                })
                .collect()
        };
        let (kind, data) = match &family.points {
            Points::Counter(found) if !found.is_empty() => ("sum", sum(points(found))),
            Points::Gauge(found) if !found.is_empty() => {
                ("gauge", json!({"dataPoints":points(found)}))
            }
            _ => continue,
        };
        let unit = match family.unit {
            Unit::None => "1",
            Unit::Seconds => "s",
            Unit::Dollars => "{USD}",
        };
        metrics.push(json!({"name":family.name,"description":family.help,"unit":unit,kind:data}));
    }
    json!({"resourceMetrics":[{
        "resource":{"attributes":resource},
        "scopeMetrics":[{"scope":scope(),"metrics":metrics}],
    }]})
}

fn genai_metrics(written: &Written, snapshot: &Snapshot) -> Vec<Value> {
    let (mut durations, mut embeddings, mut first) = (Vec::new(), Vec::new(), Vec::new());
    let mut tokens: [Vec<Value>; 4] = Default::default();
    for (kind, requests) in &snapshot.registry.requests {
        let route = &kind.route;
        let server = route.server.as_ref();
        let chat = [Api::Chat, Api::Responses, Api::Messages]
            .iter()
            .any(|api| api.name() == kind.api);
        let operation = if chat { "chat" } else { kind.api };
        let mut labels = vec![
            ("gen_ai.operation.name", json!(operation)),
            ("gen_ai.provider.name", json!(provider_name(route))),
            ("gen_ai.request.model", json!(route.model)),
            ("server.address", json!(server.map(|(host, _)| host))),
            ("server.port", json!(server.map(|(_, port)| port))),
            ("relayorb.route", json!(route.alias)),
            ("relayorb.api", json!(kind.api)),
            ("relayorb.outcome", json!(kind.outcome)),
        ];
        if requests.first_token.count() > 0 {
            first.push(written.histogram(&labels, &requests.first_token));
        }
        labels.push(("error.type", json!(kind.error)));
        let mut duration = labels.clone();
        if kind.outcome == "cached" {
            duration.push(("gen_ai.response.cached", json!(true)));
        }
        let duration = written.histogram(&duration, &requests.duration);
        if !chat {
            if kind.api == Api::Embeddings.name() {
                embeddings.push(duration);
            }
            continue;
        }
        durations.push(duration);
        labels.push(("gen_ai.token.modality", json!("text")));
        let [input, read, write, output] = requests.tokens;
        for (points, count) in tokens
            .iter_mut()
            .zip([input + read + write, read, write, output])
        {
            if count > 0 {
                points.push(written.number(&labels, count as f64));
            }
        }
    }
    let histogram = |points: Vec<Value>| json!({"dataPoints":points,"aggregationTemporality":2});
    let [input, read, write, output] = tokens;
    let mut all = Vec::new();
    for (name, unit, kind, points) in [
        (
            "gen_ai.client.inference.duration",
            "s",
            "histogram",
            durations,
        ),
        (
            "gen_ai.client.embeddings.duration",
            "s",
            "histogram",
            embeddings,
        ),
        (
            "gen_ai.client.inference.time_to_first_chunk",
            "s",
            "histogram",
            first,
        ),
        (
            "gen_ai.client.inference.usage.input_tokens",
            "{token}",
            "sum",
            input,
        ),
        (
            "gen_ai.client.inference.usage.cache_read.input_tokens",
            "{token}",
            "sum",
            read,
        ),
        (
            "gen_ai.client.inference.usage.cache_write.input_tokens",
            "{token}",
            "sum",
            write,
        ),
        (
            "gen_ai.client.inference.usage.output_tokens",
            "{token}",
            "sum",
            output,
        ),
    ] {
        if !points.is_empty() {
            let data = if kind == "sum" {
                sum(points)
            } else {
                histogram(points)
            };
            all.push(json!({"name":name,"unit":unit,kind:data}));
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_variables_choose_where_and_how_to_send() {
        let env = |pairs: &'static [(&str, &str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(known, _)| *known == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let none = OpenTelemetry { endpoint: None };
        let read = |env: Env, signal| Target::read(&none, env, signal);
        let target = read(&env(&[]), "traces").unwrap().unwrap();
        assert_eq!(target.url.as_str(), "http://localhost:4318/v1/traces");

        let set = env(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318/base/"),
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "https://traces.example.com/x",
            ),
            (
                "OTEL_EXPORTER_OTLP_HEADERS",
                "authorization=Bearer%20abc, x-team = a=b",
            ),
            ("OTEL_EXPORTER_OTLP_METRICS_TIMEOUT", "2500"),
        ]);
        let traces = read(&set, "traces").unwrap().unwrap();
        assert_eq!(traces.url.as_str(), "https://traces.example.com/x");
        assert_eq!(traces.headers["authorization"], "Bearer abc");
        assert_eq!(traces.headers["x-team"], "a=b");
        let metrics = read(&set, "metrics").unwrap().unwrap();
        assert_eq!(
            metrics.url.as_str(),
            "http://collector:4318/base/v1/metrics"
        );
        assert_eq!(metrics.timeout, Duration::from_millis(2_500));
        // The config wins over the environment.
        let own = OpenTelemetry {
            endpoint: Some("http://other:4318".to_owned()),
        };
        let target = Target::read(&own, &set, "traces").unwrap().unwrap();
        assert_eq!(target.url.as_str(), "http://other:4318/v1/traces");

        assert!(read(&env(&[("OTEL_METRICS_EXPORTER", "none")]), "metrics")
            .unwrap()
            .is_none());
        assert!(read(&env(&[("OTEL_SDK_DISABLED", "true")]), "traces")
            .unwrap()
            .is_none());
        assert!(read(&env(&[("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")]), "traces").is_err());
    }

    #[test]
    fn sampling_follows_the_caller_or_the_chosen_share() {
        let read = |name: &'static str, share: &'static str| {
            Sampler::read(&move |variable: &str| match variable {
                "OTEL_TRACES_SAMPLER" => Some(name.to_owned()),
                "OTEL_TRACES_SAMPLER_ARG" => Some(share.to_owned()),
                _ => None,
            })
        };
        let mut event = Event::sample(false);
        assert!(read("", "").unwrap().wants(&event));
        assert!(!read("always_off", "").unwrap().wants(&event));
        assert!(read("traceidratio", "2").is_err());
        assert!(read("jaeger_remote", "").is_err());
        let quarter = read("parentbased_traceidratio", "0.25").unwrap();
        let kept = (0..4_000)
            .filter(|_| {
                event.id = uuid::Uuid::new_v4().to_string();
                quarter.wants(&event)
            })
            .count();
        assert!((850..1_150).contains(&kept), "{kept}");
        event.parent = Some(crate::gateway::observe::TraceParent {
            trace: "0".repeat(31) + "1",
            span: "0".repeat(15) + "1",
            sampled: true,
        });
        assert!(quarter.wants(&event));
        event.parent.as_mut().unwrap().sampled = false;
        assert!(!read("", "").unwrap().wants(&event));
    }
}

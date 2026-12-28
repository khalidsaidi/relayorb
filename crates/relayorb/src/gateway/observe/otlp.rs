//! OpenTelemetry traces and metrics over OTLP/HTTP, and Langfuse, which takes the same traces.
//!
//! Names follow the GenAI semantic conventions v0.1.0 of November 2026. What they don't cover is
//! under `relayorb.`. Everything is sent as JSON, which OTLP servers accept as well as protobuf.

use std::{
    borrow::Cow,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use base64::Engine;
use serde::{ser::SerializeMap, Serialize, Serializer};
use serde_json::{json, Value};

use super::{
    content,
    deliver::{batch, Call, Exporter, Pace, Sink, TIMEOUT},
    metrics::{Family, Histogram, Kind, Labels, Points, Registry, Snapshot, Unit, BUCKETS},
    now_nanos, secret,
    settings::{address, Langfuse, OpenTelemetry},
    timestamp, Env, Event, RouteInfo,
};
use crate::gateway::config::Api;

/// RelayOrb's own metrics that the conventions have names for, as far as chats go.
const USAGE: [&str; 2] = ["relayorb.tokens", "relayorb.request.duration"];

/// Where one signal goes.
#[derive(Clone)]
pub struct Target {
    pub url: reqwest::Url,
    pub headers: HeaderMap,
    pub timeout: Duration,
}

impl Target {
    /// Reads a signal's address from the config or the standard variables. None if it's turned off.
    fn read(
        settings: &OpenTelemetry,
        env: Env,
        signal: &str,
        shares_headers: bool,
    ) -> Result<Option<Self>> {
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
        let own = settings.headers_env.as_deref();
        let pairs = match own {
            Some(name) => Some(env(name).with_context(|| format!("set the {name} variable"))?),
            None => variable("HEADERS").filter(|_| shares_headers),
        };
        let from = own.unwrap_or("OTEL_EXPORTER_OTLP_HEADERS");
        add_headers(&mut headers, &pairs.unwrap_or_default(), from)?;
        let timeout = variable("TIMEOUT")
            .and_then(|value| value.parse().ok())
            .map_or(TIMEOUT, Duration::from_millis);
        Ok(Some(Self {
            url,
            headers,
            timeout,
        }))
    }

    pub fn call(&self, body: Vec<u8>) -> Call {
        Call {
            method: Method::POST,
            url: self.url.clone(),
            headers: self.headers.clone(),
            body: body.into(),
            timeout: self.timeout,
            sign: None,
        }
    }
}

pub fn json_headers() -> HeaderMap {
    HeaderMap::from_iter([(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )])
}

/// Reads headers written as `name=value,name2=value2` in the variable `from`.
pub fn add_headers(headers: &mut HeaderMap, pairs: &str, from: &str) -> Result<()> {
    for pair in pairs.split(',').filter(|pair| !pair.trim().is_empty()) {
        // The value can be a secret, so the message leaves it out.
        let (name, value) = pair
            .split_once('=')
            .and_then(|(name, value)| {
                let mut value = HeaderValue::from_str(&decode(value.trim())).ok()?;
                value.set_sensitive(true);
                Some((HeaderName::try_from(name.trim()).ok()?, value))
            })
            .with_context(|| format!("{from} must look like name=value,name2=value2"))?;
        headers.insert(name, value);
    }
    Ok(())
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
        let random = trace_id(event)
            .get(18..)
            .and_then(|digits| u64::from_str_radix(digits, 16).ok())
            .unwrap_or(0);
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
    crate::gateway::a2a::chain::span_of(&event.id)
}

/// Whether a destination is the server that the standard variables are about.
pub fn is_usual_server(settings: &OpenTelemetry, env: Env) -> bool {
    let Some(own) = &settings.endpoint else {
        return true;
    };
    let origin = |url: &str| Some(reqwest::Url::parse(url).ok()?.origin());
    let usual = env("OTEL_EXPORTER_OTLP_ENDPOINT").and_then(|usual| origin(&usual));
    usual.is_some() && usual == origin(own)
}

/// `shares_headers` says whether the headers in the standard variables are for this one.
pub fn opentelemetry(
    settings: &OpenTelemetry,
    env: Env,
    shares_headers: bool,
) -> Result<(Option<Sink<Event>>, Option<Exporter>)> {
    let resource = resource(env);
    let sampler = Sampler::read(env)?;
    let advice = |status: StatusCode| match status.as_u16() {
        401 | 403 => "Check the key in OTEL_EXPORTER_OTLP_HEADERS",
        404 | 405 => "Check the address: it needs OTLP over HTTP, usually on port 4318",
        400 | 415 => "Check that the server accepts OTLP as JSON",
        _ => "",
    };
    let traces = Target::read(settings, env, "traces", shares_headers)?.map(|target| {
        let resource = resource.clone();
        Sink {
            name: "opentelemetry".to_owned(),
            render: Arc::new(move |events| {
                Ok(target.call(spans(&resource, events, genai_attributes)?))
            }),
            wants: Arc::new(move |event: &Event| sampler.wants(event)),
            pace: Pace::default(),
            advice,
        }
    });
    let interval = env("OTEL_METRIC_EXPORT_INTERVAL")
        .and_then(|value| value.parse().ok())
        .filter(|millis| *millis > 0)
        .unwrap_or(60_000);
    let metrics = Target::read(settings, env, "metrics", shares_headers)?.map(|target| {
        let began = now_nanos();
        Exporter {
            name: "opentelemetry",
            interval: Duration::from_millis(interval),
            render: Box::new(move |snapshot, _| {
                let body = metrics(&resource, snapshot, began);
                let call = target.call(serde_json::to_vec(&body)?);
                Ok(vec![(call, Default::default())])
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
        render: Arc::new(move |events| {
            Ok(target.call(spans(&resource, events, langfuse_attributes)?))
        }),
        wants: Arc::new(|_| true),
        pace: Pace::default(),
        advice: |status| {
            match status.as_u16() {
            401 | 403 => "Check the project and the secret key, and that the address is of the region where the project is",
            404 | 405 => "Check the address. A server of your own needs Langfuse 3.22 or later",
            _ => "",
        }
        },
    })
}

/// The value of an attribute, borrowed from its event where possible.
pub enum Field<'a> {
    /// Leaves the attribute out.
    Missing,
    Flag(bool),
    Whole(u64),
    Real(f64),
    Text(Cow<'a, str>),
}

impl From<bool> for Field<'_> {
    fn from(value: bool) -> Self {
        Self::Flag(value)
    }
}

impl From<u64> for Field<'_> {
    fn from(value: u64) -> Self {
        Self::Whole(value)
    }
}

impl From<u16> for Field<'_> {
    fn from(value: u16) -> Self {
        Self::Whole(value.into())
    }
}

impl From<usize> for Field<'_> {
    fn from(value: usize) -> Self {
        Self::Whole(value as u64)
    }
}

impl From<f64> for Field<'_> {
    fn from(value: f64) -> Self {
        Self::Real(value)
    }
}

impl<'a> From<&'a str> for Field<'a> {
    fn from(value: &'a str) -> Self {
        Self::Text(value.into())
    }
}

impl<'a> From<&'a String> for Field<'a> {
    fn from(value: &'a String) -> Self {
        Self::Text(value.into())
    }
}

impl From<String> for Field<'_> {
    fn from(value: String) -> Self {
        Self::Text(value.into())
    }
}

impl<'a, T: Into<Field<'a>>> From<Option<T>> for Field<'a> {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Missing, Into::into)
    }
}

impl Serialize for Field<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            Self::Missing => {}
            Self::Flag(value) => map.serialize_entry("boolValue", value)?,
            // OTLP's JSON writes whole numbers as text.
            Self::Whole(value) => map.serialize_entry("intValue", &value.to_string())?,
            Self::Real(value) => map.serialize_entry("doubleValue", value)?,
            Self::Text(value) => map.serialize_entry("stringValue", value)?,
        }
        map.end()
    }
}

#[derive(Serialize)]
pub struct Attribute<'a> {
    pub key: &'static str,
    pub value: Field<'a>,
}

/// The attributes that have a value.
pub struct Attributes<'a>(Vec<Attribute<'a>>);

impl<'a> Attributes<'a> {
    pub fn add(&mut self, key: &'static str, value: impl Into<Field<'a>>) {
        let value = value.into();
        if !matches!(value, Field::Missing) {
            self.0.push(Attribute { key, value });
        }
    }
}

fn attribute(name: &str, value: &str) -> Value {
    json!({"key":name,"value":{"stringValue":value}})
}

pub fn own_resource(service: &str) -> Vec<Value> {
    vec![
        attribute("service.name", service),
        attribute("service.version", env!("CARGO_PKG_VERSION")),
        attribute("service.instance.id", &uuid::Uuid::new_v4().to_string()),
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
            all.push(attribute(&name, &value));
        }
    }
    all
}

fn scope() -> Value {
    json!({"name":"relayorb","version":env!("CARGO_PKG_VERSION")})
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Span<'a> {
    pub trace_id: String,
    pub span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u32>,
    pub name: String,
    pub kind: u8,
    pub start_time_unix_nano: String,
    pub end_time_unix_nano: String,
    pub attributes: Vec<Attribute<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
}

#[derive(Serialize)]
pub struct Status {
    pub code: u8,
    pub message: String,
}

type Describe = for<'a> fn(&'a Event, &mut Attributes<'a>);

fn spans(resource: &[Value], events: &[Arc<Event>], describe: Describe) -> Result<Vec<u8>> {
    let (resource, scope) = (json!({"attributes":resource}), scope());
    batch(
        &format!(
            r#"{{"resourceSpans":[{{"resource":{resource},"scopeSpans":[{{"scope":{scope},"spans":["#
        ),
        events.iter().map(|event| span(event, describe)),
        "]}]}]}",
    )
}

pub fn span<'a>(event: &'a Event, describe: impl Fn(&'a Event, &mut Attributes<'a>)) -> Span<'a> {
    let mut attributes = Attributes(Vec::with_capacity(32));
    describe(event, &mut attributes);
    let nanos = |time: Duration| u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
    let parent = event.parent.as_ref();
    Span {
        trace_id: trace_id(event),
        span_id: span_id(event),
        parent_span_id: parent
            .map(|parent| parent.span.as_str())
            .filter(|span| !span.is_empty()),
        // Says whether the caller's trace is sampled, and that its parent is in another process.
        flags: parent.map(|parent| 0x300 | u32::from(parent.sampled)),
        name: match &event.route {
            Some(route) => format!("{} {}", operation(event.api), route.model),
            None => operation(event.api).to_owned(),
        },
        // A client of the provider.
        kind: 3,
        start_time_unix_nano: event.started.to_string(),
        end_time_unix_nano: event
            .started
            .saturating_add(nanos(event.duration))
            .to_string(),
        attributes: attributes.0,
        status: event.error().map(|message| Status { code: 2, message }),
    }
}

fn operation(api: Api) -> &'static str {
    match api {
        Api::Chat | Api::Responses | Api::Messages | Api::Gemini | Api::Realtime => "chat",
        Api::Completions => "text_completion",
        Api::Moderations => "moderation",
        Api::Embeddings => "embeddings",
        Api::Search => "web_search",
        Api::Images | Api::ImageEdits => "image_generation",
        Api::Videos => "video_generation",
        Api::Speech => "text_to_speech",
        Api::Transcriptions | Api::Translations => "speech_to_text",
        Api::Rerank | Api::RerankV2 => "rerank",
        Api::Ocr => "ocr",
        Api::Tool => "execute_tool",
        Api::Agent => "invoke_agent",
        Api::PassThrough => "pass_through",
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

pub fn dollars(micros: i64) -> f64 {
    micros as f64 / 1_000_000.0
}

pub fn genai_attributes<'a>(event: &'a Event, all: &mut Attributes<'a>) {
    let (retries, fallbacks) = event.retries_and_fallbacks();
    let route = event.route.as_deref();
    let server = route.and_then(|route| route.server.as_ref());
    let nonzero = |count: u64| (count > 0).then_some(count);
    all.add("relayorb.request.id", &event.id);
    all.add("relayorb.key", &event.key);
    all.add("relayorb.team", event.team.as_ref());
    all.add("relayorb.customer", event.customer.as_ref());
    all.add("relayorb.chain", event.chain.as_ref());
    all.add(
        "relayorb.tags",
        (!event.tags.is_empty()).then(|| event.tags.join(",")),
    );
    all.add("relayorb.route", route.map(|route| &route.alias));
    all.add("relayorb.api", event.api.name());
    all.add("relayorb.outcome", event.outcome);
    all.add("relayorb.retries", retries);
    all.add("relayorb.fallbacks", fallbacks);
    all.add("relayorb.reserved_usd", event.reserved().map(dollars));
    all.add("relayorb.cost_usd", dollars(event.cost()));
    all.add("http.response.status_code", event.status);
    all.add("gen_ai.operation.name", operation(event.api));
    // A request that never got a route was answered by RelayOrb itself.
    let provider = route.map_or("relayorb", provider_name);
    all.add("gen_ai.provider.name", provider);
    all.add("gen_ai.request.model", route.map(|route| &route.model));
    all.add("server.address", server.map(|(host, _)| host));
    all.add("server.port", server.map(|(_, port)| *port));
    all.add("error.type", event.error());
    all.add("user.name", event.user.as_ref());
    all.add("gen_ai.request.stream", event.streamed.then_some(true));
    all.add("gen_ai.response.cached", event.cached().then_some(true));
    all.add(
        "gen_ai.response.time_to_first_chunk",
        event.first_token.map(|time| time.as_secs_f64()),
    );
    if let Some(usage) = event.usage() {
        let written = usage.cache_write.saturating_add(usage.cache_write_1h);
        all.add("gen_ai.usage.input_tokens", usage.total_input());
        all.add("gen_ai.usage.output_tokens", usage.output);
        all.add(
            "gen_ai.usage.cache_read.input_tokens",
            nonzero(usage.cache_read),
        );
        all.add("gen_ai.usage.cache_write.input_tokens", nonzero(written));
    }
    if let Some(content) = &event.content {
        for (name, messages) in [
            ("gen_ai.input.messages", &content.input),
            ("gen_ai.output.messages", &content.output),
        ] {
            if !messages.is_empty() {
                all.add(name, content::genai(messages).to_string());
            }
        }
    }
}

fn langfuse_attributes<'a>(event: &'a Event, all: &mut Attributes<'a>) {
    let route = event.route.as_deref();
    let (retries, fallbacks) = event.retries_and_fallbacks();
    let error = event.error();
    let kind = match event.api {
        Api::Embeddings => "embedding",
        Api::Search | Api::Moderations | Api::PassThrough | Api::Tool => "tool",
        Api::Agent => "agent",
        Api::Rerank | Api::RerankV2 => "retriever",
        _ => "generation",
    };
    let level = if error.is_some() { "ERROR" } else { "DEFAULT" };
    all.add("langfuse.observation.type", kind);
    all.add("langfuse.observation.level", level);
    all.add("langfuse.observation.status_message", error);
    all.add(
        "langfuse.trace.name",
        match route {
            Some(route) => format!("{} {}", event.api.name(), route.alias),
            None => event.api.name().to_owned(),
        },
    );
    all.add("langfuse.user.id", event.user.as_ref());
    all.add(
        "langfuse.observation.model.name",
        route.map(|route| &route.model),
    );
    all.add(
        "langfuse.observation.completion_start_time",
        event.first_token.map(|time| {
            let nanos = u64::try_from(time.as_nanos()).unwrap_or(0);
            timestamp(event.started.saturating_add(nanos))
        }),
    );
    all.add(
        "langfuse.observation.cost_details",
        format!(r#"{{"total":{}}}"#, dollars(event.cost())),
    );
    if let Some(usage) = event.usage() {
        // Langfuse adds up every kind, so none of these includes another.
        all.add(
            "langfuse.observation.usage_details",
            format!(
                r#"{{"input":{},"input_cache_read":{},"input_cache_write":{},"output":{}}}"#,
                usage.input,
                usage.cache_read,
                usage.cache_write.saturating_add(usage.cache_write_1h),
                usage.output
            ),
        );
    }
    all.add("langfuse.observation.metadata.request_id", &event.id);
    all.add("langfuse.observation.metadata.key", &event.key);
    all.add("langfuse.observation.metadata.team", event.team.as_ref());
    all.add(
        "langfuse.observation.metadata.route",
        route.map(|route| &route.alias),
    );
    all.add(
        "langfuse.observation.metadata.provider",
        route.map(provider_name),
    );
    all.add("langfuse.observation.metadata.outcome", event.outcome);
    all.add("langfuse.observation.metadata.status", event.status);
    all.add("langfuse.observation.metadata.retries", retries);
    all.add("langfuse.observation.metadata.fallbacks", fallbacks);
    if let Some(content) = &event.content {
        for (name, messages) in [
            ("langfuse.observation.input", &content.input),
            ("langfuse.observation.output", &content.output),
        ] {
            if !messages.is_empty() {
                all.add(name, content::plain(messages).to_string());
            }
        }
    }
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
    let value = |value: &Value| match value {
        Value::Bool(flag) => json!({"boolValue":flag}),
        Value::Number(number) => json!({"intValue":number.to_string()}),
        value => json!({"stringValue":value}),
    };
    labels
        .iter()
        .filter(|(_, label)| !label.is_null())
        .map(|(name, label)| json!({"key":name,"value":value(label)}))
        .collect()
}

fn sum(points: Vec<Value>) -> Value {
    json!({"dataPoints":points,"aggregationTemporality":2,"isMonotonic":true})
}

fn histograms(points: Vec<Value>) -> Value {
    json!({"dataPoints":points,"aggregationTemporality":2})
}

fn metrics(resource: &[Value], snapshot: &Snapshot, began: u64) -> Value {
    let written = Written {
        began: began.to_string(),
        now: now_nanos().to_string(),
    };
    let mut metrics = genai_metrics(&written, snapshot);
    let others = other_usage(&snapshot.registry);
    let families = snapshot.families.iter().filter(|family| {
        // The conventions have their own names for what chats use.
        !USAGE.contains(&family.name) && family.name != "relayorb.time_to_first_token"
    });
    for family in families.chain(&others) {
        let named = |labels: &Labels| -> Vec<_> {
            labels
                .iter()
                .map(|(name, value)| (*name, json!(value)))
                .collect()
        };
        let points = |points: &[(Labels, f64)]| -> Vec<Value> {
            points
                .iter()
                .map(|(labels, value)| written.number(&named(labels), *value))
                .collect()
        };
        let (kind, data) = match &family.points {
            Points::Counter(found) if !found.is_empty() => ("sum", sum(points(found))),
            Points::Gauge(found) if !found.is_empty() => {
                ("gauge", json!({"dataPoints":points(found)}))
            }
            Points::Histogram(found) if !found.is_empty() => {
                let points = found
                    .iter()
                    .map(|(labels, value)| written.histogram(&named(labels), value));
                ("histogram", histograms(points.collect()))
            }
            _ => continue,
        };
        let unit = match family.unit {
            Unit::None => "",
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

fn is_chat(kind: &Kind) -> bool {
    [Api::Chat, Api::Responses, Api::Messages, Api::Gemini]
        .iter()
        .any(|api| api.name() == kind.api)
}

/// Tokens and durations that the conventions have no name for: those of everything but chats,
/// except for the duration of embeddings.
fn other_usage(registry: &Registry) -> Vec<Family> {
    let mut others = Registry::default();
    for (kind, requests) in registry.requests.iter().filter(|(kind, _)| !is_chat(kind)) {
        let mut requests = requests.clone();
        if kind.api == Api::Embeddings.name() {
            requests.duration = Histogram::default();
        }
        others.requests.insert(kind.clone(), requests);
    }
    let mut families = others.families();
    families.retain(|family| USAGE.contains(&family.name));
    families
}

fn genai_metrics(written: &Written, snapshot: &Snapshot) -> Vec<Value> {
    let (mut durations, mut embeddings, mut first) = (Vec::new(), Vec::new(), Vec::new());
    let mut tokens: [Vec<Value>; 4] = Default::default();
    for (kind, requests) in &snapshot.registry.requests {
        let route = &kind.route;
        let server = route.server.as_ref();
        let chat = is_chat(kind);
        let operation = match kind.api {
            _ if chat => "chat",
            api if api == Api::Tool.name() => "execute_tool",
            api if api == Api::Agent.name() => "invoke_agent",
            api => api,
        };
        let mut labels = vec![
            ("gen_ai.operation.name", json!(operation)),
            ("gen_ai.provider.name", json!(provider_name(route))),
            ("gen_ai.request.model", json!(route.model)),
            ("server.address", json!(server.map(|(host, _)| host))),
            ("server.port", json!(server.map(|(_, port)| port))),
            ("relayorb.route", json!(route.alias)),
            ("relayorb.api", json!(kind.api)),
            ("relayorb.outcome", json!(kind.outcome)),
            ("error.type", json!(kind.error)),
        ];
        if requests.first_token.count() > 0 {
            first.push(written.histogram(&labels, &requests.first_token));
        }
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
                histograms(points)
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
        let none = OpenTelemetry::default();
        let read = |env: Env, signal| Target::read(&none, env, signal, true);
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
            ..OpenTelemetry::default()
        };
        let target = Target::read(&own, &set, "traces", true).unwrap().unwrap();
        assert_eq!(target.url.as_str(), "http://other:4318/v1/traces");
        assert_eq!(target.headers["authorization"], "Bearer abc");
        // With others next to it, the shared headers stay with the shared server.
        assert!(!is_usual_server(&own, &set));
        let alone = Target::read(&own, &set, "traces", false).unwrap().unwrap();
        assert!(alone.headers.get("authorization").is_none());
        let same = OpenTelemetry {
            endpoint: Some("http://collector:4318/team".to_owned()),
            ..OpenTelemetry::default()
        };
        assert!(is_usual_server(&same, &set) && is_usual_server(&none, &set));

        assert!(read(&env(&[("OTEL_METRICS_EXPORTER", "none")]), "metrics")
            .unwrap()
            .is_none());
        assert!(read(&env(&[("OTEL_SDK_DISABLED", "true")]), "traces")
            .unwrap()
            .is_none());
        assert!(read(&env(&[("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")]), "traces").is_err());
    }

    #[test]
    fn metrics_cover_every_api_without_repeating_a_point() {
        let mut registry = Registry::default();
        let mut record = |api, status| {
            let mut event = Event::sample(false);
            event.api = api;
            event.attempts[0].status = Some(status);
            if api != Api::Chat {
                event.first_token = None;
            }
            registry.record(&event);
        };
        record(Api::Chat, 200);
        record(Api::Chat, 503);
        record(Api::Embeddings, 200);
        record(Api::Rerank, 200);
        let snapshot = Snapshot {
            families: registry.families(),
            registry,
        };
        let body = metrics(&[], &snapshot, 0);
        let all = body["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
            .as_array()
            .unwrap();
        let points = |name: &str| -> Vec<String> {
            let mut found = all.iter().filter(|metric| metric["name"] == name);
            let metric = found.next().unwrap_or_else(|| panic!("no {name}"));
            assert!(found.next().is_none(), "{name}");
            let data = ["sum", "gauge", "histogram"]
                .iter()
                .find_map(|kind| metric[kind]["dataPoints"].as_array());
            let labels = data.unwrap().iter().map(|point| &point["attributes"]);
            labels.map(Value::to_string).collect()
        };
        for metric in all {
            let name = metric["name"].as_str().unwrap();
            let mut labels = points(name);
            let count = labels.len();
            labels.sort();
            labels.dedup();
            assert_eq!(labels.len(), count, "{name}");
        }
        assert_eq!(
            points("gen_ai.client.inference.time_to_first_chunk").len(),
            2
        );
        // Input and output, of embeddings and reranking together.
        assert_eq!(points("relayorb.tokens").len(), 2);
        let durations = points("relayorb.request.duration");
        assert!(
            durations.len() == 1 && durations[0].contains("rerank"),
            "{durations:?}"
        );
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
        event.id.clear();
        assert!(!quarter.wants(&event));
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

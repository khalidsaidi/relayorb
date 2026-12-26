//! One attempt at a provider: credentials, sending, streaming, and settling the cost.

use std::{
    collections::BTreeMap,
    io,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    body::{Body, Bytes},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{sse::Event, IntoResponse, Response, Sse},
    Json,
};
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use reqwest::multipart::{Form, Part};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{
    cache,
    cloud::{AwsKeys, EventStream, GoogleTokens},
    config::{self, Api, Config, Demand, Provider, Route, RouteSettings, Usage, Wire},
    http::{error, internal, Gateway},
    ledger::{Finish, Grant, Ledger},
    media_requests,
    observe::{self, Listener},
    provider::{self, prompt_too_long, Estimate, Step},
    translate,
    uploads::Upload,
};

#[derive(Clone)]
pub struct Credentials {
    keys: BTreeMap<String, HeaderValue>,
    aws: Option<Arc<AwsKeys>>,
    google: Option<Arc<GoogleTokens>>,
}

impl Credentials {
    pub fn load(config: &Config, client: &reqwest::Client) -> Result<Self> {
        let mut all = Self {
            keys: BTreeMap::new(),
            aws: None,
            google: None,
        };
        for (alias, route) in &config.routes {
            all.add(route, client).with_context(|| {
                let provider = route.provider.name();
                format!("route {alias} has no {provider} key")
            })?;
        }
        Ok(all)
    }

    /// Reads what a route needs, unless it's already there.
    pub fn add(&mut self, route: &RouteSettings, client: &reqwest::Client) -> Result<()> {
        if let Some(name) = route.key_variable() {
            if !self.keys.contains_key(name) {
                let mut key = HeaderValue::from_str(&config::secret(name)?)?;
                key.set_sensitive(true);
                self.keys.insert(name.to_owned(), key);
            }
        } else if route.provider == Provider::Bedrock && self.aws.is_none() {
            self.aws = Some(Arc::new(AwsKeys::from_env()?));
        } else if route.provider == Provider::Vertex && self.google.is_none() {
            self.google = Some(Arc::new(GoogleTokens::from_env(client.clone())?));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn for_test(keys: BTreeMap<String, HeaderValue>) -> Self {
        Self {
            keys,
            aws: None,
            google: None,
        }
    }

    async fn authorize(
        &self,
        route: &RouteSettings,
        url: &reqwest::Url,
        body: &[u8],
        headers: &mut HeaderMap,
    ) -> Result<()> {
        let key = route
            .key_variable()
            .map(|name| self.keys.get(name).context("the route's key isn't loaded"))
            .transpose()?;
        let bearer = |key: &HeaderValue| {
            let mut value = HeaderValue::from_bytes(&[b"Bearer ", key.as_bytes()].concat())?;
            value.set_sensitive(true);
            anyhow::Ok(value)
        };
        match (route.provider, key) {
            (Provider::Openai | Provider::Bedrock | Provider::Named(_), Some(key)) => {
                headers.insert(header::AUTHORIZATION, bearer(key)?);
            }
            (Provider::Anthropic, Some(key)) => {
                headers.insert("x-api-key", key.clone());
            }
            (Provider::Azure, Some(key)) => {
                headers.insert("api-key", key.clone());
            }
            (Provider::Bedrock, None) => {
                if let Some(aws) = &self.aws {
                    let region = route.region.as_deref().unwrap_or_default();
                    headers.extend(aws.sign(
                        "POST",
                        url,
                        region,
                        "bedrock",
                        body,
                        crate::store::now_ms(),
                    )?);
                }
            }
            (Provider::Vertex, _) => {
                if let Some(google) = &self.google {
                    headers.insert(header::AUTHORIZATION, google.authorization().await?);
                }
            }
            (_, None) => {}
        }
        Ok(())
    }
}

/// Where a finished response is remembered.
#[derive(Clone)]
pub struct CacheSlot {
    pub key: cache::Key,
    pub ttl: Duration,
    pub route: String,
    pub left_out: Option<String>,
}

impl CacheSlot {
    pub fn for_route(mut self, route: &str, left_out: Option<String>) -> Self {
        route.clone_into(&mut self.route);
        self.left_out = left_out;
        self
    }
}

/// An admitted attempt whose cost isn't known yet.
#[derive(Clone)]
pub struct Charge {
    ledger: Ledger,
    grant: Grant,
    pub(super) route: Route,
    reserve: i64,
    pub(super) demand: Demand,
    pub(super) started: Instant,
    observed: observe::Try,
}

impl Charge {
    pub fn new(
        ledger: Ledger,
        grant: Grant,
        route: Route,
        reserve: i64,
        demand: Demand,
        observed: observe::Try,
    ) -> Self {
        Self {
            ledger,
            grant,
            route,
            reserve,
            demand,
            started: Instant::now(),
            observed,
        }
    }

    /// Records the reported usage, or a high estimate when the provider reported none.
    pub(super) fn settle(
        &self,
        outcome: &'static str,
        usage: Option<Usage>,
        estimate: Estimate,
    ) -> Result<()> {
        let exact = usage.and_then(|usage| Some((usage, self.route.prices.cost(usage).ok()?)));
        let (outcome, usage, cost) = match exact {
            Some((usage, cost)) if cost > self.reserve => ("over_reservation", Some(usage), cost),
            Some((usage, cost)) => (outcome, Some(usage), cost),
            None => {
                let output = estimate.output_tokens.min(self.demand.output_tokens.into());
                let tokens = u64::from(self.demand.input_tokens) + output;
                let (usage, cost) = self.estimate(estimate);
                let outcome = if outcome == "completed" {
                    "completed_estimate"
                } else {
                    "interrupted_estimate"
                };
                let tokens = usage.map_or(tokens, Usage::total_tokens);
                return self.finish(outcome, usage, tokens, cost);
            }
        };
        self.finish(outcome, usage, usage.map_or(0, Usage::total_tokens), cost)
    }

    fn finish(
        &self,
        outcome: &'static str,
        usage: Option<Usage>,
        tokens: u64,
        cost: i64,
    ) -> Result<()> {
        self.ledger.finish(Finish {
            id: self.grant.id.clone(),
            outcome,
            usage,
            tokens,
            cost,
            counts_for: self.grant.counts_for.clone(),
        })?;
        self.observed.settled(outcome, usage, cost);
        Ok(())
    }

    fn estimate(&self, seen: Estimate) -> (Option<Usage>, i64) {
        let output_tokens = seen.output_tokens.min(self.demand.output_tokens.into());
        // Searching rereads the prompt, so input reported before a search isn't the total.
        if let Some(mut usage) = seen.input.filter(|_| seen.web_searches == 0) {
            usage.output = usage.output.max(output_tokens);
            if let Ok(cost) = self.route.prices.cost(usage) {
                return (Some(usage), cost.min(self.reserve));
            }
        }
        let cost = self.route.prices.reserve(Demand {
            output_tokens: u32::try_from(output_tokens).unwrap_or(u32::MAX),
            web_searches: seen.web_searches.min(self.demand.web_searches),
            ..self.demand
        });
        (None, cost.unwrap_or(self.reserve).min(self.reserve))
    }

    fn not_charged(&self, outcome: &'static str) -> Result<()> {
        self.finish(outcome, None, 0, 0)
    }

    fn annotate(&self, status: StatusCode, headers: &HeaderMap) -> Result<()> {
        self.observed.status(status.as_u16());
        let field = match self.route.provider {
            Provider::Anthropic => "request-id",
            Provider::Bedrock => "x-amzn-requestid",
            _ => "x-request-id",
        };
        let upstream_id = headers
            .get(field)
            .and_then(|value| value.to_str().ok())
            .filter(|value| {
                value.len() <= 128
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            })
            .map(str::to_owned);
        self.ledger
            .note_provider(&self.grant.id, status.as_u16(), upstream_id)
    }
}

pub struct Attempt {
    pub response: Response,
    /// Set when the failure is temporary and another attempt could succeed.
    pub retry: Option<Retry>,
    /// Set when the model takes this request only through the Responses API.
    pub needs_bridge: bool,
    /// Set when the model refuses this field's value, and works without it.
    pub unwanted: Option<&'static str>,
}

pub struct Retry {
    pub after: Option<Duration>,
    pub same_route: bool,
    /// Whether the route itself is in trouble, and not only this request.
    pub cool_down: bool,
}

impl From<Response> for Attempt {
    fn from(response: Response) -> Self {
        Self {
            response,
            retry: None,
            needs_bridge: false,
            unwanted: None,
        }
    }
}

fn retryable(status: StatusCode, headers: &HeaderMap) -> Option<Retry> {
    // 424 is how Bedrock reports a failure inside the model.
    if !matches!(
        status.as_u16(),
        408 | 409 | 424 | 429 | 500 | 502 | 503 | 504 | 529
    ) {
        return None;
    }
    let header = |name| {
        headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
    };
    Some(Retry {
        after: header("retry-after")
            .and_then(|value| value.parse().ok())
            .map(Duration::from_secs),
        same_route: header("x-should-retry") != Some("false"),
        cool_down: true,
    })
}

fn endpoint(state: &Gateway, route: &RouteSettings, api: Api, stream: bool) -> String {
    #[cfg(test)]
    if let Some(url) = state
        .endpoints
        .as_ref()
        .filter(|_| route.base_url.is_none())
        .and_then(|endpoints| endpoints.get(route.provider.name()))
    {
        return url.clone();
    }
    let _ = state;
    route.endpoint(api, stream)
}

pub(super) enum SendError {
    /// The provider can't have seen the request.
    NotSent(&'static str),
    /// The connection failed after the request may have arrived.
    Lost { timed_out: bool },
}

impl From<reqwest::Error> for SendError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_connect() {
            Self::NotSent("RelayOrb could not complete the connection to the model provider.")
        } else {
            Self::Lost {
                timed_out: err.is_timeout(),
            }
        }
    }
}

impl SendError {
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::NotSent(reason) => reason,
            Self::Lost { .. } => "The connection to the model provider was lost.",
        }
    }
}

/// Puts a request into the form its platform expects and sends it.
async fn send(
    state: &Gateway,
    route: &RouteSettings,
    mut url: String,
    mut body: Value,
    files: &[Upload],
    client: &HeaderMap,
    waits_for_whole_reply: bool,
) -> Result<reqwest::Response, SendError> {
    const NO_CREDENTIALS: SendError =
        SendError::NotSent("RelayOrb could not get credentials for the model provider.");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if route.wire() == Wire::Anthropic {
        let beta: Vec<&HeaderValue> = client.get_all("anthropic-beta").iter().collect();
        match route.provider {
            Provider::Bedrock => {
                if let Some(fields) = body.as_object_mut() {
                    fields.shift_remove("model");
                    fields.shift_remove("stream");
                    fields.insert("anthropic_version".into(), json!("bedrock-2023-05-31"));
                    let names: Vec<&str> = beta
                        .iter()
                        .filter_map(|value| value.to_str().ok())
                        .flat_map(|value| value.split(','))
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .collect();
                    if !names.is_empty() {
                        fields.insert("anthropic_beta".into(), json!(names));
                    }
                }
            }
            Provider::Vertex => {
                if let Some(fields) = body.as_object_mut() {
                    fields.shift_remove("model");
                    fields.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
                }
                for value in beta {
                    headers.append("anthropic-beta", value.clone());
                }
            }
            _ => {
                // Anthropic SDKs mark beta requests in the query as well as the header.
                if !beta.is_empty() {
                    url.push_str("?beta=true");
                }
                anthropic_headers(client, &mut headers);
            }
        }
    }
    let (Ok(url), Ok(bytes)) = (reqwest::Url::parse(&url), serde_json::to_vec(&body)) else {
        return Err(SendError::NotSent(
            "RelayOrb could not build the provider request.",
        ));
    };
    if let Err(err) = state
        .live()
        .credentials
        .authorize(route, &url, &bytes, &mut headers)
        .await
    {
        eprintln!("relayorb gateway: {err}");
        return Err(NO_CREDENTIALS);
    }
    let http = if waits_for_whole_reply {
        &state.patient_client
    } else {
        &state.client
    };
    let request = if files.is_empty() {
        http.post(url).headers(headers).body(bytes)
    } else {
        headers.remove(header::CONTENT_TYPE);
        http.post(url).headers(headers).multipart(form(body, files))
    };
    request.send().await.map_err(SendError::from)
}

/// Calls another endpoint of a route's provider, such as the ones for files and batches.
pub async fn call(
    state: &Gateway,
    route: &RouteSettings,
    method: Method,
    url: &str,
    client: &HeaderMap,
    body: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, SendError> {
    const NOT_SENT: SendError =
        SendError::NotSent("RelayOrb could not build the provider request.");
    let mut headers = HeaderMap::new();
    if route.wire() == Wire::Anthropic {
        anthropic_headers(client, &mut headers);
    }
    let url = reqwest::Url::parse(url).map_err(|_| NOT_SENT)?;
    let credentials = state.live().credentials.clone();
    credentials
        .authorize(route, &url, &[], &mut headers)
        .await
        .map_err(|_| SendError::NotSent("RelayOrb has no working key for this provider."))?;
    let request = state.patient_client.request(method, url).headers(headers);
    body(request).send().await.map_err(SendError::from)
}

fn anthropic_headers(client: &HeaderMap, headers: &mut HeaderMap) {
    for (name, value) in client {
        if name.as_str().starts_with("anthropic-") {
            headers.append(name, value.clone());
        }
    }
    headers
        .entry("anthropic-version")
        .or_insert(HeaderValue::from_static("2023-06-01"));
}

/// Writes a request's fields and files as a form.
fn form(body: Value, files: &[Upload]) -> Form {
    let mut form = Form::new();
    let fields = match body {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    for (name, value) in fields {
        let values = match value {
            Value::Null => continue,
            Value::Array(values) => values,
            value => vec![value],
        };
        for value in values {
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            form = form.text(name.clone(), text);
        }
    }
    for file in files {
        let length = file.data.len() as u64;
        let part = |name: &str| {
            Part::stream_with_length(file.data.clone(), length).file_name(name.to_owned())
        };
        let typed = file
            .content_type
            .as_deref()
            .and_then(|kind| part(&file.filename).mime_str(kind).ok());
        let part = typed.unwrap_or_else(|| part(&file.filename));
        form = form.part(file.field.clone(), part);
    }
    form
}

pub async fn count_tokens(
    state: &Gateway,
    route: &RouteSettings,
    mut body: Value,
    client: &HeaderMap,
) -> Option<(StatusCode, Bytes)> {
    provider::target_messages(&mut body, route).ok()?;
    // Other providers' reasoning, which Anthropic would refuse.
    translate::remove_sealed(&mut body);
    let url = format!(
        "{}/count_tokens",
        endpoint(state, route, Api::Messages, false)
    );
    let counted = async {
        let response = send(state, route, url, body, &[], client, false)
            .await
            .ok()?;
        Some((response.status(), response.bytes().await.ok()?))
    };
    tokio::time::timeout(Duration::from_secs(60), counted)
        .await
        .ok()?
}

pub async fn attempt(
    state: &std::sync::Arc<Gateway>,
    client: &HeaderMap,
    api: Api,
    prepared: &provider::Request,
    files: &[Upload],
    charge: Charge,
    slot: Option<CacheSlot>,
) -> Attempt {
    let started = charge.started;
    let wire = charge.route.wire();
    // What the provider speaks, when that isn't the client's format.
    let translation = prepared.translation.as_ref();
    let upstream_api = translation.map_or(api, |translation| translation.sent);
    let retry = |same_route| {
        Some(Retry {
            after: None,
            same_route,
            cool_down: true,
        })
    };
    let url = endpoint(state, &charge.route, upstream_api, prepared.stream);
    let body = prepared.body.clone();
    let sending = send(
        state,
        &charge.route,
        url,
        body,
        files,
        client,
        !prepared.stream,
    );
    let sent = match charge.route.timeout_seconds {
        Some(limit) => tokio::time::timeout(Duration::from_secs(limit.into()), sending)
            .await
            .unwrap_or(Err(SendError::Lost { timed_out: true })),
        None => sending.await,
    };
    let response = match sent {
        Ok(response) => response,
        Err(failure) => {
            // A request that already ran out of time would only run out, and be charged, again.
            let same_route = !matches!(failure, SendError::Lost { timed_out: true });
            let (settled, message) = match failure {
                SendError::NotSent(message) => (charge.not_charged("upstream_error"), message),
                SendError::Lost { .. } => (
                    charge.settle(
                        "interrupted",
                        None,
                        if same_route {
                            Estimate::hidden(&charge.route, started, prepared.demand)
                        } else {
                            Estimate::all(prepared.demand)
                        },
                    ),
                    if same_route {
                        "RelayOrb lost the connection to the model provider."
                    } else {
                        "The model provider took too long to answer."
                    },
                ),
            };
            if settled.is_err() {
                return internal(api).into();
            }
            return Attempt {
                response: error(api, StatusCode::BAD_GATEWAY, "upstream_connection", message),
                retry: retry(same_route),
                needs_bridge: false,
                unwanted: None,
            };
        }
    };
    let mut status = response.status();
    if charge.annotate(status, response.headers()).is_err() {
        return internal(api).into();
    }
    if status.is_success() && api.is_media() {
        return media_requests::respond(response, charge, prepared, api)
            .await
            .into();
    }
    let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
    let failed = retryable(status, response.headers());
    let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
    let streams = content_type
        .as_ref()
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.starts_with("text/event-stream")
                || value.starts_with("application/vnd.amazon.eventstream")
        });
    if status.is_success() && prepared.stream && streams {
        return stream(state.clone(), response, charge, prepared, api, slot).into();
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => {
            let settled = charge.settle(
                "interrupted",
                None,
                Estimate::hidden(&charge.route, started, prepared.demand),
            );
            if settled.is_err() {
                return internal(api).into();
            }
            return Attempt {
                response: error(
                    api,
                    StatusCode::BAD_GATEWAY,
                    "upstream_body",
                    "The model provider response was interrupted.",
                ),
                // A successful status means the provider did the work and may have charged for it.
                retry: retry(true).filter(|_| !status.is_success()),
                needs_bridge: false,
                unwanted: None,
            };
        }
    };
    let json = serde_json::from_slice::<Value>(&bytes).ok();
    let message = json.as_ref().and_then(provider::error_message);
    // Gemini and xAI answer a wrong key with 400, which clients read as their own mistake.
    if status == StatusCode::BAD_REQUEST
        && charge.route.named().is_some()
        && message.is_some_and(|text| {
            text.contains("valid API key") || text.contains("Incorrect API key")
        })
    {
        status = StatusCode::UNAUTHORIZED;
        charge.observed.status(status.as_u16());
    }
    let failed = failed.or_else(|| {
        let too_long = status.is_client_error() && json.as_ref().is_some_and(prompt_too_long);
        too_long.then_some(Retry {
            after: None,
            same_route: false,
            cool_down: false,
        })
    });
    let answered = json.as_ref().is_some_and(|value| {
        value["error"].is_null()
            && (value["status"].is_null() || value["status"] == "completed")
            && (api == Api::Search
                || ["choices", "content", "output", "data"]
                    .iter()
                    .any(|field| {
                        value[*field]
                            .as_array()
                            .is_some_and(|list| !list.is_empty())
                    }))
    });
    let usage = match (&json, api) {
        // This endpoint reports no usage, so the cost is the fee for each query sent.
        (Some(_), Api::Search) => status.is_success().then(|| Usage {
            web_searches: prepared.demand.web_searches.into(),
            ..Usage::default()
        }),
        (Some(json), _) => provider::reported_usage(wire, upstream_api, json),
        (None, _) => None,
    };
    if let Some(json) = json.as_ref().filter(|_| status.is_success()) {
        charge.observed.answered(|answer| answer.read(json));
    }
    let unwanted = json
        .as_ref()
        .filter(|_| status == StatusCode::BAD_REQUEST && api == Api::Chat && translation.is_none())
        .and_then(|reply| translate::unwanted_sampling(reply, &charge.route));
    let settlement = if status.is_success() {
        let mut estimate = Estimate::hidden(&charge.route, started, prepared.demand);
        estimate.output_tokens = estimate.output_tokens.max(bytes.len() as u64);
        charge.settle("completed", usage, estimate)
    } else if usage.is_some() {
        charge.settle(
            "provider_error",
            usage,
            Estimate::hidden(&charge.route, started, prepared.demand),
        )
    } else if status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT
        || status.as_u16() == 529
    {
        // The provider refused the request before running the model.
        charge.not_charged(match unwanted {
            Some(_) => "setting_refused",
            None => "provider_rejected",
        })
    } else if json.is_some() && status != StatusCode::GATEWAY_TIMEOUT {
        // The provider's own error reply, with no usage to bill.
        charge.not_charged("provider_error")
    } else {
        // A timeout, or a proxy's error page: the model may have run.
        charge.settle(
            "interrupted",
            None,
            Estimate::hidden(&charge.route, started, prepared.demand),
        )
    };
    if settlement.is_err() {
        return internal(api).into();
    }
    if status.is_success() && prepared.stream {
        return error(
            api,
            StatusCode::BAD_GATEWAY,
            "upstream_stream",
            "The model provider returned an unexpected stream format.",
        )
        .into();
    }
    if status.is_success() {
        let body = if wire == Wire::Anthropic && upstream_api == Api::Chat || translation.is_some()
        {
            let completion = json
                .and_then(|value| match wire {
                    Wire::Anthropic => provider::claude_completion(&value, usage).ok(),
                    Wire::Openai => Some(value),
                })
                .and_then(|value| match translation {
                    Some(translation) => translation.whole(&value, usage),
                    None => Some(value),
                });
            let Some(completion) = completion else {
                return error(
                    api,
                    StatusCode::BAD_GATEWAY,
                    "upstream_body",
                    "The model provider returned an invalid completion.",
                )
                .into();
            };
            Bytes::from(completion.to_string())
        } else {
            bytes
        };
        let content_type = HeaderValue::from_static("application/json");
        if let Some(slot) = slot.filter(|_| answered) {
            state.cache.insert(
                slot.key,
                slot.ttl,
                &slot.route,
                slot.left_out,
                content_type.clone(),
                body.clone(),
            );
        }
        let mut output = (status, Body::from(body)).into_response();
        output
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
        return output.into();
    }
    let needs_bridge = status == StatusCode::BAD_REQUEST
        && api == Api::Chat
        && translation.is_none()
        && translate::is_openai(&charge.route)
        && message.is_some_and(translate::tools_conflict);
    // Keep a provider's error as it is when it has the shape clients expect.
    let mut output = match json {
        Some(value) if api == Api::Messages && translation.is_some() => {
            let message =
                provider::error_message(&value).unwrap_or("The model provider returned an error.");
            let message = match translation {
                Some(translation) if prompt_too_long(&value) => translation.too_long(message),
                _ => message.to_owned(),
            };
            // Claude Code takes a 413 for Anthropic's limit in bytes, and hides these words. Groq
            // means tokens per minute.
            let status = match status {
                StatusCode::PAYLOAD_TOO_LARGE => StatusCode::BAD_REQUEST,
                status => status,
            };
            error(api, status, "provider_error", &message)
        }
        Some(value)
            if value["error"].is_object() && (api != Api::Messages || value["type"] == "error") =>
        {
            (status, Json(value)).into_response()
        }
        value => {
            let message = value
                .as_ref()
                .and_then(provider::error_message)
                .unwrap_or("The model provider returned an error.");
            error(api, status, "provider_error", message)
        }
    };
    if let Some(value) = retry_after {
        output.headers_mut().insert(header::RETRY_AFTER, value);
    }
    Attempt {
        response: output,
        retry: failed,
        needs_bridge,
        unwanted,
    }
}

pub(super) type Events = Pin<Box<dyn Stream<Item = Result<(String, String)>> + Send>>;

/// Reads (event name, data) pairs from server-sent events or Bedrock's binary framing.
pub(super) fn events(response: reqwest::Response, provider: Provider) -> Events {
    if provider != Provider::Bedrock {
        return response
            .bytes_stream()
            .eventsource()
            .map(|event| {
                let event = event?;
                Ok((event.event, event.data))
            })
            .boxed();
    }
    let state = (response.bytes_stream(), EventStream::default());
    futures_util::stream::try_unfold(state, |(mut bytes, mut frames)| async move {
        loop {
            if let Some(data) = frames.next()? {
                let name = serde_json::from_str::<Value>(&data)?["type"]
                    .as_str()
                    .unwrap_or("message")
                    .to_owned();
                return Ok(Some(((name, data), (bytes, frames))));
            }
            match bytes.next().await {
                Some(part) => frames.push(&part?),
                None => return Ok(None),
            }
        }
    })
    .boxed()
}

fn stream(
    state: std::sync::Arc<Gateway>,
    response: reqwest::Response,
    charge: Charge,
    prepared: &provider::Request,
    api: Api,
    slot: Option<CacheSlot>,
) -> Response {
    // These clients dispatch on the event name.
    let named = matches!(api, Api::Messages | Api::Responses);
    let include_usage = prepared.include_usage;
    let translation = prepared.translation.clone();
    let sent = translation
        .as_ref()
        .map_or(api, |translation| translation.sent);
    let (send, receive) = mpsc::channel::<Result<Event, io::Error>>(4);
    tokio::spawn(async move {
        let mut codec =
            provider::Stream::new(charge.route.wire(), sent, include_usage, charge.started);
        let mut reply = translation
            .as_ref()
            .map(|translation| translate::Reply::new(translation, include_usage));
        let mut events = events(response, charge.route.provider);
        let mut transcript = slot.as_ref().map(|_| String::new());
        let mut listener = Listener::new(charge.observed.clone());
        loop {
            let next = tokio::select! {
                _ = send.closed() => {
                    charge.observed.client_left();
                    break;
                }
                next = events.next() => next,
            };
            let Some(Ok((name, data))) = next else {
                break;
            };
            let mut step = codec.read(data);
            if let Some(reply) = &mut reply {
                step = step.map(|step| reply.step(step, codec.usage()));
            }
            let name = |data: &str| match &reply {
                Some(_) => translate::event_name(data),
                None => name.clone(),
            };
            let emit = |data: String| {
                let event = Event::default();
                if named {
                    event.event(name(&data)).data(data)
                } else {
                    event.data(data)
                }
            };
            if let (Some(transcript), Ok(Step::Data(events) | Step::Done(events))) =
                (&mut transcript, &step)
            {
                for data in events {
                    if named {
                        transcript.push_str(&format!("event: {}\n", name(data)));
                    }
                    transcript.push_str(&format!("data: {data}\n\n"));
                }
            }
            if let Ok(Step::Data(events) | Step::Done(events)) = &step {
                listener.hear(events, codec.has_output());
            }
            match step {
                Ok(Step::Data(events)) => {
                    for event in events {
                        if send.send(Ok(emit(event))).await.is_err() {
                            charge.observed.client_left();
                            let _ = charge.settle(
                                "interrupted",
                                codec.usage(),
                                codec.estimate(&charge.route),
                            );
                            return;
                        }
                    }
                }
                Ok(Step::Done(events)) => {
                    if charge
                        .settle("completed", codec.usage(), codec.estimate(&charge.route))
                        .is_err()
                    {
                        let _ = send
                            .send(Err(io::Error::other("ledger settlement failed")))
                            .await;
                        return;
                    }
                    if let Some((slot, transcript)) = slot.zip(transcript) {
                        state.cache.insert(
                            slot.key,
                            slot.ttl,
                            &slot.route,
                            slot.left_out,
                            HeaderValue::from_static("text/event-stream"),
                            transcript.into(),
                        );
                    }
                    for event in events {
                        if send.send(Ok(emit(event))).await.is_err() {
                            break;
                        }
                    }
                    return;
                }
                Ok(Step::UpstreamError(event)) => {
                    let _ = charge.settle(
                        "provider_error",
                        codec.usage(),
                        codec.estimate(&charge.route),
                    );
                    let _ = send
                        .send(Ok(Event::default()
                            .event(if named {
                                name(&event)
                            } else {
                                "error".to_owned()
                            })
                            .data(event)))
                        .await;
                    return;
                }
                Err(_) => break,
            }
        }
        let _ = charge.settle("interrupted", codec.usage(), codec.estimate(&charge.route));
        if let Some(reply) = &mut reply {
            // A stream that was built here can still end in a way that clients understand.
            let event = reply.fail("The model provider's answer was cut off. Try again.", false);
            let name = match named {
                true => translate::event_name(&event),
                false => "error".to_owned(),
            };
            let _ = send
                .send(Ok(Event::default().event(name).data(event)))
                .await;
            return;
        }
        let _ = send
            .send(Err(io::Error::other("upstream stream interrupted")))
            .await;
    });
    Sse::new(ReceiverStream::new(receive)).into_response()
}

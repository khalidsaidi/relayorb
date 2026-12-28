//! One attempt at a provider: credentials, sending, streaming, and settling the cost.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, OnceLock},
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
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

use super::{
    balance::{Running, Traffic},
    cache,
    cloud::{AwsAccount, EventStream, GoogleTokens, IbmTokens, ToSign},
    config::{self, Api, Config, Demand, Prices, Provider, Route, RouteSettings, Usage, Wire},
    extras, files, flux,
    guard::{self, Guard},
    http::{error, internal, Gateway},
    ledger::{Finish, Grant, Ledger},
    media_requests,
    observe::{self, Listener},
    platforms::{self, Platform},
    provider::{self, against_policy, prompt_too_long, Estimate, Ran, Step},
    replicate,
    specialists::{self, Content},
    translate,
    uploads::Upload,
};

#[derive(Clone)]
pub struct Credentials {
    keys: BTreeMap<String, HeaderValue>,
    aws: Option<Arc<AwsAccount>>,
    google: Option<Arc<GoogleTokens>>,
    ibm: Option<Arc<IbmTokens>>,
}

impl Credentials {
    pub fn load(config: &Config, client: &reqwest::Client) -> Result<Self> {
        let mut all = Self {
            keys: BTreeMap::new(),
            aws: None,
            google: None,
            ibm: None,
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
            if route.platform() == Some(Platform::Watsonx) && self.ibm.is_none() {
                self.ibm = Some(Arc::new(IbmTokens::new(client.clone())));
            }
        } else if route.uses_aws() && self.aws.is_none() {
            self.aws = Some(Arc::new(AwsAccount::from_env(client.clone())?));
        } else if route.provider == Provider::Vertex && self.google.is_none() {
            self.google = Some(Arc::new(GoogleTokens::from_env(client.clone())?));
        }
        // A missing variable shows now, and not with the first request.
        extras::add_headers(&route.headers, &mut HeaderMap::new())
    }

    /// The same credentials after keys were saved or removed in the dashboard.
    pub fn after_change<'a>(
        &self,
        gone: impl Iterator<Item = &'a String>,
        client: &reqwest::Client,
    ) -> Self {
        let mut all = self.renewed(client).unwrap_or_else(|| self.clone());
        for name in gone {
            all.keys.remove(name);
            if name.starts_with("AWS_") && all.aws.is_some() {
                // The machine can have a role of its own.
                all.aws = AwsAccount::from_env(client.clone()).ok().map(Arc::new);
            }
        }
        all
    }

    /// The same credentials with what their variables hold now, if that is something else.
    pub fn renewed(&self, client: &reqwest::Client) -> Option<Self> {
        let mut all = self.clone();
        let mut changed = false;
        for (name, key) in &mut all.keys {
            let now = config::secret(name).ok();
            let now = now.and_then(|now| HeaderValue::from_str(&now).ok());
            if let Some(mut now) = now.filter(|now| now != key) {
                now.set_sensitive(true);
                *key = now;
                changed = true;
            }
        }
        if let Some(aws) = &mut all.aws {
            let now = AwsAccount::from_env(client.clone()).ok();
            if let Some(now) = now.filter(|now| !now.is_same(aws)) {
                *aws = Arc::new(now);
                changed = true;
            }
        }
        changed.then_some(all)
    }

    #[cfg(test)]
    pub fn for_test(keys: BTreeMap<String, HeaderValue>) -> Self {
        let client = reqwest::Client::new();
        let aws = AwsAccount::fixed(client, "id".to_owned(), "secret".to_owned());
        Self {
            keys,
            aws: Some(Arc::new(aws)),
            google: None,
            ibm: None,
        }
    }

    pub(super) async fn authorize(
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
        if let (Some(format), Some(key)) = (route.format(), key) {
            let (name, value) = format.key_header(key)?;
            headers.insert(name, value);
            return extras::add_headers(&route.headers, headers);
        }
        let is_own_format = route.provider.name() == "gemini"
            && ["/v1beta/interactions", "/v1beta/files", ":generateContent"]
                .iter()
                .any(|part| url.path().contains(part));
        if let Some(key) = key.filter(|_| is_own_format) {
            // The part of Google's API that isn't in OpenAI's format.
            headers.insert("x-goog-api-key", key.clone());
            return extras::add_headers(&route.headers, headers);
        }
        if let (Some(Platform::Watsonx), Some(key), Some(ibm)) = (route.platform(), key, &self.ibm)
        {
            // IBM's software on a server of one's own takes its key or token as it is.
            let host = url.host_str().unwrap_or_default();
            if route.named().is_some_and(|named| named.has_host(host)) {
                headers.insert(header::AUTHORIZATION, ibm.authorization(key).await?);
                return extras::add_headers(&route.headers, headers);
            }
        }
        if let Some(key) = key.filter(|_| route.platform() == Some(Platform::Flux)) {
            headers.insert("x-key", key.clone());
            return extras::add_headers(&route.headers, headers);
        }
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
            (_, None) if route.uses_aws() => {
                let aws = self.aws.as_ref();
                let aws = aws.context("the gateway has no AWS credentials")?;
                {
                    let region = route.region.as_deref().unwrap_or_default();
                    let is_bedrock = route.provider == Provider::Bedrock;
                    let (_, component) = platforms::sagemaker_model(&route.model);
                    let component = component
                        .filter(|_| !is_bedrock)
                        .map(|name| (platforms::COMPONENT_HEADER, name.to_owned()));
                    let request = ToSign {
                        method: "POST",
                        url,
                        region,
                        service: if is_bedrock { "bedrock" } else { "sagemaker" },
                        body,
                        more: component.as_slice(),
                    };
                    let keys = aws.keys().await?;
                    headers.extend(keys.sign(&request, crate::store::now_ms())?);
                }
            }
            (Provider::Vertex, _) => {
                if let Some(google) = &self.google {
                    headers.insert(header::AUTHORIZATION, google.authorization().await?);
                    // Reranking refuses a person's login without it.
                    if google.is_user() && url.path().ends_with(":rank") {
                        let project = route.project.as_deref().unwrap_or_default();
                        headers.insert("x-goog-user-project", project.parse()?);
                    }
                }
            }
            (_, None) => {}
        }
        extras::add_headers(&route.headers, headers)
    }
}

/// Where a finished response is remembered.
#[derive(Clone)]
pub struct CacheSlot {
    pub key: cache::Key,
    /// Whose answers these are, and for which version of the API.
    pub scope: String,
    pub ttl: Duration,
    pub route: String,
    pub left_out: Option<String>,
    /// The question, if others that mean the same may get this answer.
    pub near: Option<cache::Near>,
    /// Whether to keep the answer at all.
    pub keep: bool,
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
    /// Set when `route` has the prices of a service tier. OpenAI can answer with the default one.
    standard: Option<Prices>,
    paid: Arc<OnceLock<i64>>,
    /// Where the model ran code.
    machine: Option<String>,
    /// The route's name, and its place among those that are busy.
    alias: String,
    _running: Option<Arc<Running>>,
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
            standard: None,
            paid: Arc::default(),
            machine: None,
            alias: String::new(),
            _running: None,
        }
    }

    /// Counts the attempt as one that keeps this route busy until its answer is complete.
    pub fn on(mut self, alias: &str, traffic: &Traffic) -> Self {
        alias.clone_into(&mut self.alias);
        self._running = Some(traffic.start(alias));
        self
    }

    /// Remembers the prices that count if the provider doesn't use the tier it was asked for.
    pub fn or_standard(mut self, prices: Option<Prices>) -> Self {
        self.standard = prices;
        self
    }

    /// Holds what the attempt cost, once it's settled.
    pub fn paid(&self) -> Arc<OnceLock<i64>> {
        self.paid.clone()
    }

    fn served_at(&mut self, tier: &Value) {
        if tier == "default" {
            if let Some(prices) = self.standard.take() {
                self.route.prices = prices;
            }
        }
    }

    /// Remembers whose machine and files these are, so that nobody else gets to them.
    async fn ran(&mut self, ran: Ran) {
        let ids: Vec<String> = ran.machine.iter().cloned().chain(ran.files).collect();
        if ran.machine.is_some() {
            self.machine = ran.machine;
        }
        let route = (self.alias.clone(), self.route.settings().clone());
        files::keep(&self.ledger, self.grant.app.clone(), route, ids).await;
    }

    /// Records the reported usage, or a high estimate when the provider reported none.
    pub(super) fn settle(
        &self,
        outcome: &'static str,
        usage: Option<Usage>,
        estimate: Estimate,
    ) -> Result<()> {
        let exact = usage.and_then(|mut usage| {
            // Providers count the runs of code, but don't say what the machine cost.
            let is_new = || {
                let lasts = provider::machine_lasts(self.route.wire());
                let machine = self.machine.as_ref();
                machine.is_none_or(|id| self.ledger.pay_machine(id, lasts))
            };
            if usage.media.code_runs > 0 && self.demand.media.machine_micros > 0 && is_new() {
                usage.media.machine_micros = self.demand.media.machine_micros;
            }
            let exact = self.route.prices.exact_cost(usage).ok()?;
            Some((
                usage,
                self.ledger.whole_micros(&self.grant.app, exact).ok()?,
            ))
        });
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
        let _ = self.paid.set(cost);
        Ok(())
    }

    fn estimate(&self, seen: Estimate) -> (Option<Usage>, i64) {
        let output_tokens = seen.output_tokens.min(self.demand.output_tokens.into());
        // Searching rereads the prompt, so input reported before a search isn't the total.
        if let Some(mut usage) = seen
            .input
            .filter(|_| seen.web_searches == 0 && seen.tool_rounds == 0)
        {
            usage.output = usage.output.max(output_tokens);
            if let Ok(cost) = self.route.prices.cost(usage) {
                return (Some(usage), cost.min(self.reserve));
            }
        }
        let mut media = self.demand.media;
        media.audio_output_tokens = media.audio_output_tokens.min(seen.audio_tokens);
        media.tool_rounds = media.tool_rounds.min(seen.tool_rounds);
        if seen.tool_rounds == 0 {
            media.machine_micros = 0;
        }
        let cost = self.route.prices.reserve(Demand {
            input_tokens: Estimate::likely_input(self.demand.input_tokens),
            output_tokens: u32::try_from(output_tokens).unwrap_or(u32::MAX),
            web_searches: seen.web_searches.min(self.demand.web_searches),
            media,
            ..self.demand
        });
        (None, cost.unwrap_or(self.reserve).min(self.reserve))
    }

    pub(super) fn not_charged(&self, outcome: &'static str) -> Result<()> {
        self.finish(outcome, None, 0, 0)
    }

    /// Writes down what guardrails did to the request and its answer.
    pub(super) fn guarded(&self, guard: &Guard) {
        self.notes()(guard);
    }

    /// The same, for after the charge is gone.
    pub(super) fn notes(&self) -> impl Fn(&Guard) + Send + 'static {
        let (ledger, id) = (self.ledger.clone(), self.grant.id.clone());
        let observed = self.observed.clone();
        move |guard| {
            if let Some(notes) = guard.notes() {
                ledger.note_guardrails(&id, &notes);
                observed.guarded(Some(&notes));
            }
        }
    }

    fn annotate(&self, status: StatusCode, headers: &HeaderMap) -> Result<()> {
        self.observed.status(status.as_u16());
        let field = match self.route.provider {
            Provider::Anthropic => "request-id",
            _ if self.route.uses_aws() => "x-amzn-requestid",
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
        .filter(|_| route.other_url().is_none())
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
#[allow(clippy::too_many_arguments)]
async fn send(
    state: &Gateway,
    route: &RouteSettings,
    api: Api,
    mut url: String,
    mut body: Value,
    mut files: Cow<'_, [Upload]>,
    client: &HeaderMap,
    waits_for_whole_reply: bool,
) -> Result<reqwest::Response, SendError> {
    const NOT_BUILT: SendError =
        SendError::NotSent("RelayOrb could not build the provider request.");
    const NO_CREDENTIALS: SendError =
        SendError::NotSent("RelayOrb could not get credentials for the model provider.");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if route.wire() == Wire::Anthropic && route.format_for(api).is_none() {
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
    extras::forward_headers(&route.forward_headers, client, &mut headers);
    let mut query = Vec::new();
    let mut whole = None;
    if let Some(format) = route.format_for(api) {
        let Ok(sent) = specialists::request(format, api, route, &body, &files) else {
            return Err(NOT_BUILT);
        };
        if format == specialists::Format::Assemblyai {
            let Ok(model) = route.model.parse() else {
                return Err(NOT_BUILT);
            };
            headers.insert("x-aai-model", model);
        }
        url = match format {
            specialists::Format::Google => route.google_model(),
            specialists::Format::BedrockRanking
            | specialists::Format::DeepinfraRanking
            | specialists::Format::GoogleRanking => route.ranking_endpoint(),
            _ => route.openai_root() + &sent.path,
        };
        query = sent.query;
        files = Cow::Borrowed(&[]);
        match sent.body {
            Content::Json(value) => body = value,
            Content::Form(value, attached) => {
                body = value;
                files = Cow::Owned(attached);
            }
            Content::File(file) => whole = Some(file),
        }
    }
    let http = if waits_for_whole_reply {
        &state.patient_client
    } else {
        &state.client
    };
    let platform = route.platform();
    let asked = platform.map(|_| body.clone());
    match platform {
        Some(platform @ (Platform::Flux | Platform::Replicate)) => {
            let address = reqwest::Url::parse(&url).map_err(|_| NOT_BUILT)?;
            headers.remove(header::CONTENT_TYPE);
            state
                .live()
                .credentials
                .authorize(route, &address, &[], &mut headers)
                .await
                .map_err(|_| NO_CREDENTIALS)?;
            if platform == Platform::Flux {
                return flux::run(http, &url, route, &body, headers).await;
            }
            return replicate::run(http, &state.replicate, route, api, &body, headers).await;
        }
        Some(platform) => {
            body = platforms::request(platform, api, route, body).map_err(|_| NOT_BUILT)?;
        }
        None => {}
    }
    let (Ok(mut url), Ok(bytes)) = (reqwest::Url::parse(&url), serde_json::to_vec(&body)) else {
        return Err(NOT_BUILT);
    };
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    if let Err(err) = state
        .live()
        .credentials
        .authorize(route, &url, &bytes, &mut headers)
        .await
    {
        eprintln!("relayorb gateway: {err}");
        return Err(NO_CREDENTIALS);
    }
    let request = if let Some(file) = whole {
        let kind = file.content_type.and_then(|kind| kind.parse().ok());
        let kind = kind.unwrap_or(HeaderValue::from_static("application/octet-stream"));
        headers.insert(header::CONTENT_TYPE, kind);
        http.post(url).headers(headers).body(file.data)
    } else if files.is_empty() {
        http.post(url).headers(headers).body(bytes)
    } else {
        headers.remove(header::CONTENT_TYPE);
        http.post(url)
            .headers(headers)
            .multipart(form(body, &files))
    };
    let response = request.send().await?;
    match platform.zip(asked) {
        Some((platform, asked)) => platforms::answer(platform, api, &asked, response).await,
        None => Ok(response),
    }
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
            let part = Part::stream_with_length(file.data.clone(), length);
            // Settings that go as JSON next to a file have no name.
            match name.is_empty() && file.content_type.as_deref() == Some("application/json") {
                true => part,
                false => part.file_name(name.to_owned()),
            }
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
    api: Api,
    mut body: Value,
    client: &HeaderMap,
) -> Option<(StatusCode, Bytes)> {
    let name = if api == Api::Responses {
        body["model"] = json!(route.model);
        "input_tokens"
    } else {
        provider::target_messages(&mut body, route).ok()?;
        // Other providers' reasoning, which Anthropic would refuse.
        translate::remove_sealed(&mut body);
        "count_tokens"
    };
    let url = format!("{}/{name}", endpoint(state, route, api, false));
    let counted = async {
        let response = send(
            state,
            route,
            api,
            url,
            body,
            Cow::Borrowed(&[]),
            client,
            false,
        )
        .await
        .ok()?;
        Some((response.status(), response.bytes().await.ok()?))
    };
    tokio::time::timeout(Duration::from_secs(60), counted)
        .await
        .ok()?
}

fn took_too_long(api: Api) -> Response {
    error(
        api,
        StatusCode::GATEWAY_TIMEOUT,
        "upstream_timeout",
        "The model provider took too long to answer.",
    )
}

/// Waits for an answer that nobody needs any more, to learn what it costs. Until then its
/// reservation stays held, so a slow answer can't escape a budget, and a provider that hangs
/// doesn't use it up. The HTTP client's own limits end the wait.
async fn late(
    sending: impl Future<Output = Result<reqwest::Response, SendError>>,
    charge: Charge,
    sent: Api,
    streams: bool,
) {
    let hidden = |since| Estimate::hidden(&charge.route, since, charge.demand);
    let response = match sending.await {
        Ok(response) => response,
        Err(failure) => {
            // These were asked again and again, and said that they were at work.
            let is_polled = charge.route.platform().is_some();
            let _ = match failure {
                SendError::Lost { .. } if is_polled => {
                    charge.settle("interrupted", None, hidden(charge.started))
                }
                _ => {
                    charge.observed.dismiss();
                    charge.not_charged("unanswered")
                }
            };
            return;
        }
    };
    let status = response.status();
    let _ = charge.annotate(status, response.headers());
    if status.is_success() && streams {
        // It only begins now, and hanging up stops it.
        let _ = charge.settle("interrupted", None, hidden(Instant::now()));
        return;
    }
    // A picture says nothing about its cost, but a refusal says that there is none.
    let reply = match sent.is_media() && status.is_success() {
        true => None,
        false => response.bytes().await.ok(),
    };
    let reply = reply.and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let usage = reply
        .as_ref()
        .and_then(|reply| provider::reported_usage(charge.route.wire(), sent, reply));
    let refused = status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT;
    let failed = reply.is_some() && !status.is_success() && status != StatusCode::GATEWAY_TIMEOUT;
    let _ = match usage {
        None if refused || failed => {
            charge.observed.dismiss();
            charge.not_charged("provider_error")
        }
        usage => charge.settle("interrupted", usage, hidden(charge.started)),
    };
}

#[allow(clippy::too_many_arguments)]
pub async fn attempt(
    state: &std::sync::Arc<Gateway>,
    client: &HeaderMap,
    api: Api,
    prepared: &provider::Request,
    files: &[Upload],
    mut charge: Charge,
    slot: Option<CacheSlot>,
    guard: Option<&Arc<Guard>>,
) -> Attempt {
    let speaks = api == Api::Chat && prepared.demand.media.audio_output_tokens > 0;
    if speaks && guard.is_some_and(|guard| guard.checks_answers()) {
        if charge.not_charged("rejected").is_err() {
            return internal(api).into();
        }
        return error(
            api,
            StatusCode::BAD_REQUEST,
            "unsupported_request",
            "The guardrails of this key check answers, which they can't do with speech. Ask for \
             text, and send it to /v1/audio/speech.",
        )
        .into();
    }
    let guard = guard.filter(|guard| guard.follows_answers());
    let started = charge.started;
    let wire = charge.route.wire();
    // What the provider speaks, when that isn't the client's format.
    let translation = prepared.translation.as_ref();
    let upstream_api = translation.map_or(api, |translation| translation.sent);
    let is_hurried = charge.route.is_hurried;
    let retry = |same_route| {
        Some(Retry {
            after: None,
            same_route,
            cool_down: same_route || !is_hurried,
        })
    };
    let mut url = endpoint(state, &charge.route, upstream_api, prepared.stream);
    if prepared.compacts {
        url += "/compact";
    }
    let mut sending = {
        let (state, route) = (state.clone(), charge.route.clone());
        let (body, waits) = (prepared.body.clone(), !prepared.stream);
        let (files, client) = (files.to_vec(), client.clone());
        Box::pin(async move {
            let files = Cow::Owned(files);
            send(
                &state,
                &route,
                upstream_api,
                url,
                body,
                files,
                &client,
                waits,
            )
            .await
        })
    };
    let sent = match charge.route.timeout_seconds {
        Some(limit) => {
            match tokio::time::timeout(Duration::from_secs(limit.into()), &mut sending).await {
                Ok(sent) => sent,
                Err(_) => {
                    charge.observed = charge.observed.apart();
                    tokio::spawn(late(sending, charge, upstream_api, prepared.stream));
                    return Attempt {
                        response: took_too_long(api),
                        // It would only run out of time again.
                        retry: retry(false),
                        needs_bridge: false,
                        unwanted: None,
                    };
                }
            }
        }
        None => sending.await,
    };
    let response = match sent {
        Ok(response) => response,
        Err(failure) => {
            // A request that already ran out of time would only run out again.
            let same_route = !matches!(failure, SendError::Lost { timed_out: true });
            let (settled, message) = match failure {
                SendError::NotSent(message) => (charge.not_charged("upstream_error"), message),
                // Not a word came, so there is nothing to pay for that anyone knows of.
                SendError::Lost { .. } if charge.route.platform().is_none() => (
                    charge.not_charged("unanswered"),
                    "RelayOrb lost the connection to the model provider.",
                ),
                SendError::Lost { .. } => (
                    charge.settle(
                        "interrupted",
                        None,
                        // It can't have written more than it had time for.
                        Estimate::hidden(&charge.route, started, prepared.demand),
                    ),
                    "RelayOrb lost the connection to the model provider.",
                ),
            };
            if settled.is_err() {
                return internal(api).into();
            }
            return Attempt {
                response: match same_route {
                    true => error(api, StatusCode::BAD_GATEWAY, "upstream_connection", message),
                    false => took_too_long(api),
                },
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
        return media_requests::respond(response, charge, prepared, api, guard)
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
        let (begins, began) = oneshot::channel();
        let response = stream(
            state.clone(),
            response,
            charge,
            prepared,
            api,
            slot,
            guard.cloned(),
            begins,
        );
        // Nothing of the answer has reached the client yet, so another attempt can take over.
        let failed = tokio::time::timeout(MOST_HELD_BACK, began).await;
        return Attempt {
            response,
            retry: retry(true).filter(|_| matches!(failed, Ok(Ok(Began::Failed)))),
            needs_bridge: false,
            unwanted: None,
        };
    }
    let mut bytes = match response.bytes().await {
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
                // The client still wants an answer, and the next attempt reserves its own funds.
                retry: retry(true),
                needs_bridge: false,
                unwanted: None,
            };
        }
    };
    let mut json = serde_json::from_slice::<Value>(&bytes).ok();
    if let Some((format, reply)) = charge.route.format_for(api).zip(json.as_mut()) {
        if status.is_success() {
            *reply = specialists::answer(format, api, reply.take());
            bytes = reply.to_string().into();
        }
    }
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
        // A key that was revoked, or a model that isn't there, says nothing about the other routes.
        if matches!(status.as_u16(), 401 | 403 | 404) {
            return Some(Retry {
                after: None,
                same_route: false,
                cool_down: status == StatusCode::UNAUTHORIZED,
            });
        }
        // Another model can have more room, or other rules about what it answers.
        let elsewhere = |reply| prompt_too_long(reply) || against_policy(reply);
        let refused = status.is_client_error() && json.as_ref().is_some_and(elsewhere);
        refused.then_some(Retry {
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
        (Some(_), Api::Moderations) if charge.route.first_party() => {
            status.is_success().then(Usage::default)
        }
        (Some(json), _) => provider::reported_usage(wire, upstream_api, json),
        (None, _) => None,
    };
    if let Some(json) = json.as_ref().filter(|_| status.is_success()) {
        // With guardrails, logs get the answer after those have seen it.
        if guard.is_none() {
            charge.observed.answered(|answer| answer.read(json));
        }
        charge.served_at(&json["service_tier"]);
        if charge.demand.media.tool_rounds > 0 {
            if let Some(ran) = provider::ran(json) {
                charge.ran(ran).await;
            }
        }
        if let Some(id) = json["id"]
            .as_str()
            .filter(|_| upstream_api == Api::Responses)
        {
            state.stored.remember(id, &charge.alias);
        }
    }
    let unwanted = json
        .as_ref()
        .filter(|_| status == StatusCode::BAD_REQUEST && api == Api::Chat && translation.is_none())
        .and_then(|reply| translate::unwanted_setting(reply, &charge.route));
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
    let renames = |mut value: Value| {
        if let Some(name) = &prepared.shown_as {
            provider::name_model(&mut value, name);
        }
        value
    };
    if status.is_success() {
        let body = if wire == Wire::Anthropic && upstream_api == Api::Chat || translation.is_some()
        {
            let completion = json
                .and_then(|value| match wire {
                    Wire::Anthropic => {
                        let only = provider::wants_only_json(&prepared.body);
                        provider::claude_completion(&value, usage, only).ok()
                    }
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
            Bytes::from(renames(completion).to_string())
        } else {
            match json.filter(|_| prepared.shown_as.is_some()) {
                Some(value) => Bytes::from(renames(value).to_string()),
                None => bytes,
            }
        };
        let body = match guard {
            Some(guard) => {
                let Ok(mut value) = serde_json::from_slice(&body) else {
                    return error(
                        api,
                        StatusCode::BAD_GATEWAY,
                        "upstream_body",
                        "The model provider returned an answer that guardrails can't read.",
                    )
                    .into();
                };
                let checked = guard.answer(&mut value).await;
                charge.guarded(guard);
                if let Err(stop) = checked {
                    return error(api, stop.status(), stop.code, &stop.message).into();
                }
                let body = value.to_string();
                charge.observed.answered(|answer| {
                    let hidden = guard.hide_again(&body);
                    answer.read(&serde_json::from_str(&hidden).unwrap_or(Value::Null));
                });
                Bytes::from(body)
            }
            None => body,
        };
        let content_type = HeaderValue::from_static("application/json");
        if let Some(slot) = slot.filter(|_| answered) {
            state.cache.insert(slot, content_type.clone(), body.clone());
        }
        let mut output = (status, Body::from(body)).into_response();
        output
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
        return output.into();
    }
    let needs_bridge = status == StatusCode::BAD_REQUEST
        && translation.map_or(api == Api::Chat, |known| known.sent == Api::Chat)
        && translate::may_be_openai(&charge.route)
        && message.is_some_and(translate::tools_conflict);
    // Keep a provider's error as it is when it has the shape clients expect.
    let mut output = match json {
        Some(value) if matches!(api, Api::Messages | Api::Gemini) && translation.is_some() => {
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

/// The start of an event that says what went wrong, as clients of each API expect it.
fn error_event(api: Api, name: String) -> Event {
    let event = Event::default();
    match api {
        Api::Messages | Api::Responses => event.event(name),
        // Google's SDKs read only events without a name.
        Api::Gemini => event,
        _ => event.event("error"),
    }
}

/// Adds what the answer cost, in dollars, to the usage of a chat completion.
fn with_cost(event: String, micros: Option<i64>) -> String {
    let known = micros.filter(|_| event.contains("\"usage\":"));
    let Some((cost, Ok(mut chunk))) =
        known.map(|cost| (cost, serde_json::from_str::<Value>(&event)))
    else {
        return event;
    };
    if chunk["choices"].is_array() && chunk["usage"].is_object() {
        chunk["usage"]["cost"] = json!(cost as f64 / 1_000_000.0);
        return chunk.to_string();
    }
    event
}

/// How long the first events of a stream wait for the answer itself. After that the client gets
/// them, so that it knows the model is at work.
const MOST_HELD_BACK: Duration = Duration::from_secs(5);

/// How a stream started.
enum Began {
    Well,
    /// It ended before there was anything to read.
    Failed,
}

#[allow(clippy::too_many_arguments)]
fn stream(
    state: std::sync::Arc<Gateway>,
    response: reqwest::Response,
    mut charge: Charge,
    prepared: &provider::Request,
    api: Api,
    slot: Option<CacheSlot>,
    guard: Option<Arc<Guard>>,
    begins: oneshot::Sender<Began>,
) -> Response {
    // These clients dispatch on the event name.
    let named = matches!(api, Api::Messages | Api::Responses);
    let include_usage = prepared.include_usage;
    let translation = prepared.translation.clone();
    let only_json = provider::wants_only_json(&prepared.body);
    let shown_as = prepared.shown_as.clone();
    let thinks = provider::thinks(&charge.route, &prepared.body);
    let sent = translation
        .as_ref()
        .map_or(api, |translation| translation.sent);
    let (send, receive) = mpsc::channel::<Result<Event, io::Error>>(16);
    let mut begins = Some(begins);
    let mut tell = move |began| {
        if let Some(begins) = begins.take() {
            let _ = begins.send(began);
        }
    };
    tokio::spawn(async move {
        let mut codec = provider::Stream::new(
            charge.route.wire(),
            sent,
            include_usage,
            charge.started,
            thinks,
        )
        .only_json(only_json);
        let mut reply = translation
            .as_ref()
            .map(|translation| translate::Reply::new(translation, include_usage));
        let mut events = events(response, charge.route.provider);
        let mut transcript = slot.as_ref().map(|_| String::new());
        let mut listener = Listener::new(charge.observed.clone());
        let mut checker = guard
            .as_ref()
            .map(|guard| guard::Stream::new(guard.clone(), api));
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
            charge.served_at(codec.tier());
            if let Some(ran) = codec.take_ran() {
                charge.ran(ran).await;
            }
            if codec.has_output() || matches!(step, Ok(Step::Done(_))) || send.capacity() < 2 {
                tell(Began::Well);
            }
            if let Some(id) = codec.take_response_id() {
                state.stored.remember(&id, &charge.alias);
            }
            if let Some(reply) = &mut reply {
                step = step.map(|step| reply.step(step, codec.usage()));
            }
            if let (Some(name), Ok(Step::Data(events) | Step::Done(events))) =
                (&shown_as, &mut step)
            {
                for event in events
                    .iter_mut()
                    .filter(|event| event.contains("\"model\""))
                {
                    if let Ok(mut value) = serde_json::from_str(event) {
                        provider::name_model(&mut value, name);
                        *event = value.to_string();
                    }
                }
            }
            let mut stopped = None;
            if let (Some(checker), Ok(Step::Data(events) | Step::Done(events))) =
                (&mut checker, &mut step)
            {
                (*events, stopped) = checker.step(std::mem::take(events)).await;
            }
            let own_names = reply.is_some() || checker.is_some();
            let name = |data: &str| match own_names {
                true => translate::event_name(data),
                false => name.clone(),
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
                match guard.as_ref().filter(|_| listener.reads()) {
                    Some(guard) => {
                        let hidden: Vec<String> =
                            events.iter().map(|event| guard.hide_again(event)).collect();
                        listener.hear(&hidden, codec.has_output());
                    }
                    None => listener.hear(events, codec.has_output()),
                }
            }
            if let (Some(stop), Some(checker), Some(guard)) = (stopped, &mut checker, &guard) {
                // Hanging up stops the model, so the rest of the answer isn't paid for.
                let (events, outcome) = match step {
                    Ok(Step::Data(events)) => (events, "guardrail_blocked"),
                    Ok(Step::Done(events)) => (events, "completed"),
                    _ => (Vec::new(), "interrupted"),
                };
                let settled = charge.settle(outcome, codec.usage(), codec.estimate(&charge.route));
                charge.guarded(guard);
                if settled.is_err() {
                    return;
                }
                let refusal = checker.refusal(&stop);
                let kind = match named {
                    true => translate::event_name(&refusal),
                    false => "error".to_owned(),
                };
                let last = Event::default().event(kind).data(refusal);
                for event in events.into_iter().map(emit).chain([last]) {
                    if send.send(Ok(event)).await.is_err() {
                        break;
                    }
                }
                return;
            }
            let price = |event: String| match codec.usage().filter(|_| include_usage) {
                Some(usage) => with_cost(event, charge.route.prices.cost(usage).ok()),
                None => event,
            };
            match step {
                Ok(Step::Data(events)) => {
                    for event in events.into_iter().map(price) {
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
                    if let Some(guard) = &guard {
                        charge.guarded(guard);
                    }
                    if let Some((slot, transcript)) = slot.zip(transcript) {
                        let kind = HeaderValue::from_static("text/event-stream");
                        state.cache.insert(slot, kind, transcript.into());
                    }
                    // Clients skip comments, and curl shows them. Google's SDK can't read them.
                    if let Some(cost) = charge.paid.get().filter(|_| api != Api::Gemini) {
                        let note =
                            Event::default().comment(format!("x-relayorb-cost-micros: {cost}"));
                        let _ = send.send(Ok(note)).await;
                    }
                    for event in events.into_iter().map(price) {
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
                    tell(Began::Failed);
                    let _ = send
                        .send(Ok(error_event(api, name(&event)).data(event)))
                        .await;
                    return;
                }
                Err(_) => break,
            }
        }
        let _ = charge.settle("interrupted", codec.usage(), codec.estimate(&charge.route));
        tell(Began::Failed);
        if let (Some(checker), Some(guard)) = (&mut checker, &guard) {
            for event in checker.rest().await.0 {
                let kind = translate::event_name(&event);
                let event = Event::default().data(event);
                let event = if named { event.event(kind) } else { event };
                let _ = send.send(Ok(event)).await;
            }
            charge.guarded(guard);
        }
        if let Some(reply) = &mut reply {
            // A stream that was built here can still end in a way that clients understand.
            let event = reply.fail("The model provider's answer was cut off. Try again.", false);
            let name = translate::event_name(&event);
            let _ = send.send(Ok(error_event(api, name).data(event))).await;
            return;
        }
        // SDKs raise this with its words. A stream that only broke off would tell nothing.
        let event = provider::cut_off(api).to_string();
        let name = translate::event_name(&event);
        let _ = send.send(Ok(error_event(api, name).data(event))).await;
    });
    Sse::new(ReceiverStream::new(receive)).into_response()
}

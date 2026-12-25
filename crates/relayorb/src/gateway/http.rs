use std::{collections::BTreeMap, io, sync::Arc, time::Duration};

use anyhow::{ensure, Result};
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{sse::Event, IntoResponse, Response, Sse},
    routing::{get, post},
    Json, Router,
};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

use super::{
    config::{self, Api, App, Config, Provider, Route, Usage},
    ledger::{Admission, Ledger},
    provider::{self, Step},
};

pub struct Gateway {
    config: Config,
    keys: BTreeMap<String, [u8; 32]>,
    provider_keys: BTreeMap<String, HeaderValue>,
    ledger: Ledger,
    client: reqwest::Client,
    #[cfg(test)]
    pub endpoints: Option<BTreeMap<&'static str, String>>,
}

impl Gateway {
    pub fn new(config: Config, ledger: Ledger) -> Result<Self> {
        let mut keys = BTreeMap::new();
        for (name, app) in &config.apps {
            let digest = config::digest(&config::secret(&app.key_env)?);
            ensure!(
                !keys.values().any(|key| config::matches_key(key, &digest)),
                "each app must have a distinct key"
            );
            keys.insert(name.clone(), digest);
        }
        let mut provider_keys = BTreeMap::new();
        for route in config.routes.values() {
            if let Some(name) = &route.key_env {
                let mut key = HeaderValue::from_str(&config::secret(name)?)?;
                key.set_sensitive(true);
                provider_keys.insert(name.clone(), key);
            }
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(120))
            .timeout(Duration::from_secs(600))
            .build()?;
        Ok(Self {
            config,
            keys,
            provider_keys,
            ledger,
            client,
            #[cfg(test)]
            endpoints: None,
        })
    }

    #[cfg(test)]
    pub fn for_test(
        config: Config,
        ledger: Ledger,
        app_keys: BTreeMap<String, [u8; 32]>,
        provider_keys: BTreeMap<String, HeaderValue>,
    ) -> Self {
        Self {
            config,
            keys: app_keys,
            provider_keys,
            ledger,
            client: reqwest::Client::new(),
            endpoints: None,
        }
    }

    fn endpoint(&self, route: &Route, api: Api) -> String {
        #[cfg(test)]
        if let Some(url) = self
            .endpoints
            .as_ref()
            .filter(|_| route.base_url.is_none())
            .and_then(|endpoints| endpoints.get(route.provider.name()))
        {
            return url.clone();
        }
        route.endpoint(api)
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(complete))
            .route("/v1/responses", post(responses))
            .route("/v1/embeddings", post(embeddings))
            .route("/v1/messages", post(messages))
            .route("/v1/messages/count_tokens", post(count_tokens))
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
            .with_state(Arc::new(self))
    }

    /// Builds a provider request with the route's credential and the client's Anthropic headers.
    fn request(&self, route: &Route, url: String, client: &HeaderMap) -> reqwest::RequestBuilder {
        // Anthropic SDKs mark beta requests in the query as well as the header.
        let beta = route.provider == Provider::Anthropic && client.contains_key("anthropic-beta");
        let mut request = self.client.post(if beta {
            format!("{url}?beta=true")
        } else {
            url
        });
        let key = route.key_env.as_ref().map(|name| &self.provider_keys[name]);
        match route.provider {
            Provider::Openai => {
                if let Some(key) = key {
                    let mut value = HeaderValue::from_bytes(&[b"Bearer ", key.as_bytes()].concat())
                        .expect("validated provider key");
                    value.set_sensitive(true);
                    request = request.header(header::AUTHORIZATION, value);
                }
            }
            Provider::Anthropic => {
                if let Some(key) = key {
                    request = request.header("x-api-key", key);
                }
                let mut forwarded = HeaderMap::new();
                for (name, value) in client {
                    if name.as_str().starts_with("anthropic-") {
                        forwarded.append(name, value.clone());
                    }
                }
                forwarded
                    .entry("anthropic-version")
                    .or_insert(HeaderValue::from_static("2023-06-01"));
                request = request.headers(forwarded);
            }
        }
        request
    }

    fn app(&self, headers: &HeaderMap) -> Option<(&str, &App)> {
        // Anthropic clients may send the app key in x-api-key instead.
        let token = if let Some(header) = headers.get(header::AUTHORIZATION) {
            let (scheme, token) = header.to_str().ok()?.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(token)?
        } else {
            headers.get("x-api-key")?.to_str().ok()?
        };
        if token.is_empty() {
            return None;
        }
        let actual = config::digest(token);
        self.keys
            .iter()
            .find(|(_, key)| config::matches_key(key, &actual))
            .map(|(name, _)| (name.as_str(), &self.config.apps[name]))
    }
}

const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);

async fn models(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let Some((_, app)) = state.app(&headers) else {
        return unauthorized(Api::Chat);
    };
    let mut models = BTreeMap::new();
    for alias in &app.allowed_routes {
        let route = &state.config.routes[alias];
        for id in [alias, &route.model] {
            models.insert(
                id,
                json!({"id":id,"object":"model","created":0,"owned_by":route.provider.name()}),
            );
        }
    }
    Json(json!({"object":"list","data":models.into_values().collect::<Vec<_>>()})).into_response()
}

async fn complete(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Chat).await
}

async fn responses(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Responses).await
}

async fn embeddings(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    serve(state, headers, body, Api::Embeddings).await
}

async fn messages(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Messages).await
}

async fn serve(state: Arc<Gateway>, headers: HeaderMap, body: Bytes, api: Api) -> Response {
    // Once admission starts, let it settle even if the client disconnects. Dropping `_connected`
    // tells the task to stop starting further attempts.
    let (client, _connected) = oneshot::channel();
    tokio::spawn(run_request(state, headers, body, api, client))
        .await
        .unwrap_or_else(|_| internal(api))
}

/// Forwards a free token count. It spends nothing, so the ledger doesn't record it.
async fn count_tokens(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let api = Api::Messages;
    let Some((_, app)) = state.app(&headers) else {
        return unauthorized(api);
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return error(
            api,
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "Expected a JSON request body.",
        );
    };
    let Some((_, route)) = value["model"]
        .as_str()
        .and_then(|model| state.config.route(app, model))
    else {
        return error(
            api,
            StatusCode::FORBIDDEN,
            "route_denied",
            "This app cannot use that model or route.",
        );
    };
    if route.provider != Provider::Anthropic
        || provider::target_messages(&mut value, route).is_err()
    {
        return error(
            api,
            StatusCode::BAD_REQUEST,
            "unsupported_request",
            "Token counting requires a route with the anthropic provider.",
        );
    }
    let url = format!("{}/count_tokens", state.endpoint(route, api));
    let sent = state
        .request(route, url, &headers)
        .json(&value)
        .send()
        .await;
    let (status, bytes) = match sent {
        Ok(response) => (response.status(), response.bytes().await),
        Err(err) => (StatusCode::BAD_GATEWAY, Err(err)),
    };
    match bytes {
        Ok(bytes) => (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(bytes),
        )
            .into_response(),
        Err(_) => error(
            api,
            StatusCode::BAD_GATEWAY,
            "upstream_connection",
            "RelayOrb could not complete the connection to the model provider.",
        ),
    }
}

async fn run_request(
    state: Arc<Gateway>,
    headers: HeaderMap,
    body: Bytes,
    api: Api,
    mut client: oneshot::Sender<()>,
) -> Response {
    let Some((app_name, app)) = state.app(&headers) else {
        return unauthorized(api);
    };
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return reject(
            &state.ledger,
            api,
            app_name,
            None,
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "Expected a JSON request body.",
        )
        .await;
    };
    let Some(model) = value["model"].as_str().filter(|name| !name.is_empty()) else {
        return reject(
            &state.ledger,
            api,
            app_name,
            None,
            StatusCode::BAD_REQUEST,
            "missing_model",
            "Choose a model or route in the model field.",
        )
        .await;
    };
    let Some((alias, route)) = state.config.route(app, model) else {
        return reject(
            &state.ledger,
            api,
            app_name,
            None,
            StatusCode::FORBIDDEN,
            "route_denied",
            "This app cannot use that model or route.",
        )
        .await;
    };

    let fallbacks = route
        .fallbacks
        .iter()
        .map(|name| (name.as_str(), &state.config.routes[name]));
    let mut first_id: Option<String> = None;
    let mut failure: Option<Response> = None;
    for (alias, route) in std::iter::once((alias, route)).chain(fallbacks) {
        let prepared = match provider::prepare_for(api, value.clone(), route) {
            Ok(prepared) => prepared,
            // A fallback that can't express this request is skipped.
            Err(_) if failure.is_some() => continue,
            Err(err) => {
                return reject(
                    &state.ledger,
                    api,
                    app_name,
                    Some((alias, route)),
                    StatusCode::BAD_REQUEST,
                    "unsupported_request",
                    &err.to_string(),
                )
                .await
            }
        };
        let Ok(reserve) =
            route
                .prices
                .reserve(prepared.input_ceiling, prepared.max_output, prepared.cache)
        else {
            if failure.is_some() {
                continue;
            }
            return reject(
                &state.ledger,
                api,
                app_name,
                Some((alias, route)),
                StatusCode::BAD_REQUEST,
                "unpriced_request",
                "Cannot reserve a reliable upper cost for this request.",
            )
            .await;
        };
        for attempt in 0..=route.retries {
            if let Some(failed) = failure.take_if(|_| client.is_closed()) {
                return failed;
            }
            // Every attempt reserves its own funds, so a retry can't exceed the budget.
            let admission = {
                let (retry_of, app_name, app, alias, route, ledger) = (
                    first_id.clone(),
                    app_name.to_owned(),
                    app.clone(),
                    alias.to_owned(),
                    route.clone(),
                    state.ledger.clone(),
                );
                database(move || {
                    ledger.admit(
                        retry_of.as_deref(),
                        &app_name,
                        &app,
                        &alias,
                        &route,
                        reserve,
                    )
                })
                .await
            };
            let id = match admission {
                Ok(Admission::Accepted(id)) => id,
                Ok(Admission::RateLimited(id)) => {
                    let mut response = error(
                        api,
                        StatusCode::TOO_MANY_REQUESTS,
                        "rate_limited",
                        "This app has reached its requests-per-minute limit.",
                    );
                    response
                        .headers_mut()
                        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
                    return with_request_id(response, &id);
                }
                Ok(Admission::OverBudget(id)) => {
                    // A cheaper fallback may still fit, so keep the provider's error and move on.
                    if failure.is_some() {
                        break;
                    }
                    return with_request_id(
                        error(api, StatusCode::PAYMENT_REQUIRED, "over_budget",
                            "This app's remaining budget cannot cover the request and its outstanding reservations."),
                        &id,
                    );
                }
                Err(_) => return failure.unwrap_or_else(|| internal(api)),
            };
            first_id.get_or_insert_with(|| id.clone());
            let charge = Charge {
                ledger: state.ledger.clone(),
                id: id.clone(),
                route: route.clone(),
                reserve,
            };
            let attempted = upstream(&state, &headers, api, &prepared, charge).await;
            let mut response = with_request_id(attempted.response, &id);
            if let Ok(name) = HeaderValue::from_str(alias) {
                response.headers_mut().insert("x-relayorb-route", name);
            }
            let Some(retry) = attempted.retry else {
                return response;
            };
            failure = Some(response);
            let wait = retry
                .after
                .unwrap_or(Duration::from_millis(500 * (1 << attempt)));
            if attempt == route.retries || !retry.same_route || wait > MAX_RETRY_WAIT {
                break;
            }
            tokio::select! {
                _ = client.closed() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }
    failure.unwrap_or_else(|| internal(api))
}

fn with_request_id(mut response: Response, id: &str) -> Response {
    if let Ok(id) = HeaderValue::from_str(id) {
        response.headers_mut().insert("x-relayorb-request-id", id);
    }
    response
}

#[derive(Clone)]
struct Charge {
    ledger: Ledger,
    id: String,
    route: Route,
    reserve: i64,
}

impl Charge {
    async fn settle(self, outcome: &'static str, usage: Option<Usage>) -> Result<()> {
        let cost = usage.and_then(|usage| self.route.prices.cost(usage).ok());
        let outcome = match cost {
            Some(amount) if amount > self.reserve => "over_reservation",
            Some(_) => outcome,
            None => "unresolved",
        };
        database(move || self.ledger.finish(&self.id, outcome, usage, cost)).await
    }

    async fn not_charged(self, outcome: &'static str) -> Result<()> {
        database(move || self.ledger.finish(&self.id, outcome, None, Some(0))).await
    }

    /// Settles a stream that ended early from its final usage, or from an estimate.
    async fn interrupted(self, outcome: &'static str, codec: &provider::Stream) -> Result<()> {
        match (codec.usage(), codec.estimate()) {
            (None, Some(estimate)) => self.settle("interrupted_estimate", Some(estimate)).await,
            (usage, _) => self.settle(outcome, usage).await,
        }
    }

    async fn annotate(&self, status: StatusCode, headers: &HeaderMap) -> Result<()> {
        let field = match self.route.provider {
            Provider::Openai => "x-request-id",
            Provider::Anthropic => "request-id",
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
        let charge = self.clone();
        database(move || {
            charge
                .ledger
                .note_provider(&charge.id, status.as_u16(), upstream_id.as_deref())
        })
        .await
    }
}

async fn database<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let result = tokio::task::spawn_blocking(operation).await?;
    if result.is_err() {
        eprintln!("relayorb gateway: ledger operation failed");
    }
    result
}

struct Attempt {
    response: Response,
    /// Set when the failure is temporary and another attempt could succeed.
    retry: Option<Retry>,
}

struct Retry {
    after: Option<Duration>,
    same_route: bool,
}

impl From<Response> for Attempt {
    fn from(response: Response) -> Self {
        Self {
            response,
            retry: None,
        }
    }
}

fn retryable(status: StatusCode, headers: &HeaderMap) -> Option<Retry> {
    if !matches!(
        status.as_u16(),
        408 | 409 | 429 | 500 | 502 | 503 | 504 | 529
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
    })
}

async fn upstream(
    state: &Gateway,
    client: &HeaderMap,
    api: Api,
    prepared: &provider::Request,
    charge: Charge,
) -> Attempt {
    let provider = charge.route.provider;
    let sent = state
        .request(&charge.route, state.endpoint(&charge.route, api), client)
        .json(&prepared.body)
        .send()
        .await;
    let retry = || {
        Some(Retry {
            after: None,
            same_route: true,
        })
    };
    let response = match sent {
        Ok(response) => response,
        Err(err) => {
            // Without a connection the provider never saw the request, so nothing was charged.
            let settled = if err.is_connect() {
                charge.not_charged("upstream_error").await
            } else {
                charge.settle("upstream_error", None).await
            };
            if settled.is_err() {
                return internal(api).into();
            }
            return Attempt {
                response: error(
                    api,
                    StatusCode::BAD_GATEWAY,
                    "upstream_connection",
                    "RelayOrb could not complete the connection to the model provider.",
                ),
                retry: retry(),
            };
        }
    };
    let status = response.status();
    if charge.annotate(status, response.headers()).await.is_err() {
        return internal(api).into();
    }
    let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
    let failed = retryable(status, response.headers());
    let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
    if status.is_success()
        && prepared.stream
        && content_type
            .as_ref()
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(';').next() == Some("text/event-stream"))
    {
        return stream(response, charge, prepared.include_usage, api).into();
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => {
            let _ = charge.settle("upstream_error", None).await;
            return Attempt {
                response: error(
                    api,
                    StatusCode::BAD_GATEWAY,
                    "upstream_body",
                    "The model provider response was interrupted.",
                ),
                // A successful status means the provider did the work and may have charged for it.
                retry: retry().filter(|_| !status.is_success()),
            };
        }
    };
    let json = serde_json::from_slice::<Value>(&bytes).ok();
    let usage = json
        .as_ref()
        .and_then(|json| provider::reported_usage(provider, api, &json["usage"]));
    // The provider refused these before running the model.
    let definitive_rejection = matches!(status.as_u16(), 429 | 529)
        || matches!(
            status.as_u16(),
            400 | 401 | 402 | 403 | 404 | 413 | 422 | 503
        ) && json.as_ref().is_some_and(|value| !value["error"].is_null());
    let outcome = if status.is_success() {
        "completed"
    } else {
        "provider_error"
    };
    let settlement = if usage.is_none() && definitive_rejection {
        charge.not_charged("provider_rejected").await
    } else {
        charge.settle(outcome, usage).await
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
    if status.is_success() && provider == Provider::Anthropic && api == Api::Chat {
        let completion = json
            .as_ref()
            .and_then(|value| provider::claude_completion(value, usage).ok());
        return completion
            .map_or_else(
                || {
                    error(
                        api,
                        StatusCode::BAD_GATEWAY,
                        "upstream_body",
                        "The model provider returned an invalid completion.",
                    )
                },
                |value| (status, Json(value)).into_response(),
            )
            .into();
    }
    let mut output = (status, Body::from(bytes)).into_response();
    for (name, value) in [
        (header::CONTENT_TYPE, content_type),
        (header::RETRY_AFTER, retry_after),
    ] {
        if let Some(value) = value {
            output.headers_mut().insert(name, value);
        }
    }
    Attempt {
        response: output,
        retry: failed,
    }
}

fn stream(response: reqwest::Response, charge: Charge, include_usage: bool, api: Api) -> Response {
    // These clients dispatch on the event name.
    let named = matches!(api, Api::Messages | Api::Responses);
    let (send, receive) = mpsc::channel::<Result<Event, io::Error>>(4);
    tokio::spawn(async move {
        let mut codec = provider::Stream::new(charge.route.provider, include_usage, api);
        let mut events = response.bytes_stream().eventsource();
        loop {
            let next = tokio::select! {
                _ = send.closed() => break,
                next = events.next() => next,
            };
            let (name, step) = match next {
                Some(Ok(event)) => (event.event, codec.read(event.data)),
                _ => break,
            };
            let emit = |data: String| {
                let event = Event::default().data(data);
                if named {
                    event.event(&name)
                } else {
                    event
                }
            };
            match step {
                Ok(Step::Data(events)) => {
                    for event in events {
                        if send.send(Ok(emit(event))).await.is_err() {
                            let _ = charge.interrupted("interrupted", &codec).await;
                            return;
                        }
                    }
                }
                Ok(Step::Done(events)) => {
                    if charge.settle("completed", codec.usage()).await.is_err() {
                        let _ = send
                            .send(Err(io::Error::other("ledger settlement failed")))
                            .await;
                        return;
                    }
                    for event in events {
                        if send.send(Ok(emit(event))).await.is_err() {
                            break;
                        }
                    }
                    return;
                }
                Ok(Step::UpstreamError(event)) => {
                    let _ = charge.interrupted("provider_error", &codec).await;
                    let _ = send
                        .send(Ok(Event::default()
                            .event(if named { name.as_str() } else { "error" })
                            .data(event)))
                        .await;
                    return;
                }
                Err(_) => break,
            }
        }
        let _ = charge.interrupted("interrupted", &codec).await;
        let _ = send
            .send(Err(io::Error::other("upstream stream interrupted")))
            .await;
    });
    Sse::new(ReceiverStream::new(receive)).into_response()
}

fn unauthorized(api: Api) -> Response {
    let mut response = error(
        api,
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "Supply a valid RelayOrb app key in the Authorization or x-api-key header.",
    );
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

fn internal(api: Api) -> Response {
    error(
        api,
        StatusCode::INTERNAL_SERVER_ERROR,
        "ledger_error",
        "RelayOrb could not complete a local accounting operation.",
    )
}

async fn reject(
    ledger: &Ledger,
    api: Api,
    app: &str,
    selection: Option<(&str, &Route)>,
    status: StatusCode,
    code: &'static str,
    message: &str,
) -> Response {
    let ledger = ledger.clone();
    let app = app.to_owned();
    let selection = selection.map(|(name, route)| (name.to_owned(), route.clone()));
    if database(move || {
        ledger.reject(
            &app,
            code,
            selection
                .as_ref()
                .map(|(name, route)| (name.as_str(), route)),
        )
    })
    .await
    .is_err()
    {
        return internal(api);
    }
    error(api, status, code, message)
}

fn error(api: Api, status: StatusCode, code: &str, message: &str) -> Response {
    let body = match api {
        Api::Chat | Api::Responses | Api::Embeddings => {
            json!({"error":{"code":code,"type":code,"message":message}})
        }
        Api::Messages => {
            let kind = match status.as_u16() {
                400 => "invalid_request_error",
                401 => "authentication_error",
                402 => "billing_error",
                403 => "permission_error",
                429 => "rate_limit_error",
                _ => "api_error",
            };
            json!({"type":"error","error":{"type":kind,"code":code,"message":message}})
        }
    };
    (status, Json(body)).into_response()
}

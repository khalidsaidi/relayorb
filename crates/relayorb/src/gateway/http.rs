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
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{
    config::{self, App, Config, Provider, Route, Usage},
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
            let secret = config::secret(&route.key_env)?;
            let mut key = HeaderValue::from_str(&secret)?;
            key.set_sensitive(true);
            provider_keys.insert(route.key_env.clone(), key);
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

    fn endpoint(&self, provider: Provider) -> &str {
        #[cfg(test)]
        if let Some(url) = self
            .endpoints
            .as_ref()
            .and_then(|endpoints| endpoints.get(provider.name()))
        {
            return url;
        }
        provider.endpoint()
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(complete))
            .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
            .with_state(Arc::new(self))
    }

    fn app(&self, headers: &HeaderMap) -> Option<(&str, &App)> {
        let header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, token) = header.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
            return None;
        }
        let actual = config::digest(token);
        self.keys
            .iter()
            .find(|(_, key)| config::matches_key(key, &actual))
            .map(|(name, _)| (name.as_str(), &self.config.apps[name]))
    }
}

async fn models(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let Some((_, app)) = state.app(&headers) else {
        return unauthorized();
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
    // Once admission starts, let it settle even if the client disconnects.
    tokio::spawn(run_request(state, headers, body))
        .await
        .unwrap_or_else(|_| internal())
}

async fn run_request(state: Arc<Gateway>, headers: HeaderMap, body: Bytes) -> Response {
    let Some((app_name, app)) = state.app(&headers) else {
        return unauthorized();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return reject(
            &state.ledger,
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
            app_name,
            None,
            StatusCode::FORBIDDEN,
            "route_denied",
            "This app cannot use that model or route.",
        )
        .await;
    };

    let selection = Some((alias, route));
    let prepared = match provider::prepare(value, route) {
        Ok(value) => value,
        Err(err) => {
            return reject(
                &state.ledger,
                app_name,
                selection,
                StatusCode::BAD_REQUEST,
                "unsupported_request",
                &err.to_string(),
            )
            .await
        }
    };
    let Ok(reserve) = route
        .prices
        .reserve(route.context_tokens, prepared.max_output)
    else {
        return reject(
            &state.ledger,
            app_name,
            selection,
            StatusCode::BAD_REQUEST,
            "unpriced_request",
            "Cannot reserve a reliable upper cost for this request.",
        )
        .await;
    };
    let reservation = {
        let (app_name, app, alias, route, ledger) = (
            app_name.to_owned(),
            app.clone(),
            alias.to_owned(),
            route.clone(),
            state.ledger.clone(),
        );
        database(move || ledger.admit(&app_name, &app, &alias, &route, reserve)).await
    };
    let id = match reservation {
        Ok(Admission::Accepted(id)) => id,
        Ok(Admission::RateLimited(id)) => {
            let mut response = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "This app has reached its requests-per-minute limit.");
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            return with_request_id(response, &id);
        }
        Ok(Admission::OverBudget(id)) => return with_request_id(
            error(StatusCode::PAYMENT_REQUIRED, "over_budget",
                "This app's remaining budget cannot cover the request and its outstanding reservations."),
            &id,
        ),
        Err(_) => return internal(),
    };
    let charge = Charge {
        ledger: state.ledger.clone(),
        id,
        route: route.clone(),
        reserve,
    };
    with_request_id(upstream(&state, prepared, charge.clone()).await, &charge.id)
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

    async fn rejected(self) -> Result<()> {
        database(move || {
            self.ledger
                .finish(&self.id, "provider_rejected", None, Some(0))
        })
        .await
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

async fn upstream(state: &Gateway, prepared: provider::Request, charge: Charge) -> Response {
    let provider = charge.route.provider;
    let key = &state.provider_keys[&charge.route.key_env];
    let request = state
        .client
        .post(state.endpoint(provider))
        .json(&prepared.body);
    let request = match provider {
        Provider::Openai => {
            let mut authorization = HeaderValue::from_str(&format!(
                "Bearer {}",
                key.to_str().expect("validated provider key")
            ))
            .expect("validated provider key");
            authorization.set_sensitive(true);
            request.header(header::AUTHORIZATION, authorization)
        }
        Provider::Anthropic => request
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
    };
    let response = match request.send().await {
        Ok(response) => response,
        Err(_) => {
            let _ = charge.settle("upstream_error", None).await;
            return error(
                StatusCode::BAD_GATEWAY,
                "upstream_connection",
                "RelayOrb could not complete the connection to the model provider.",
            );
        }
    };
    let status = response.status();
    if charge.annotate(status, response.headers()).await.is_err() {
        return internal();
    }
    let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
    if status.is_success()
        && prepared.stream
        && content_type
            .as_ref()
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(';').next() == Some("text/event-stream"))
    {
        return stream(response, charge, prepared.include_usage);
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => {
            let _ = charge.settle("upstream_error", None).await;
            return error(
                StatusCode::BAD_GATEWAY,
                "upstream_body",
                "The model provider response was interrupted.",
            );
        }
    };
    let json = serde_json::from_slice::<Value>(&bytes).ok();
    let usage = json
        .as_ref()
        .and_then(|json| provider::reported_usage(provider, &json["usage"]));
    let definitive_rejection = matches!(status.as_u16(), 400 | 401 | 403 | 404 | 413 | 422 | 429)
        && json
            .as_ref()
            .is_some_and(|value| value["error"].is_object());
    let outcome = if status.is_success() {
        "completed"
    } else {
        "provider_error"
    };
    let settlement = if usage.is_none() && definitive_rejection {
        charge.rejected().await
    } else {
        charge.settle(outcome, usage).await
    };
    if settlement.is_err() {
        return internal();
    }
    if status.is_success() && prepared.stream {
        return error(
            StatusCode::BAD_GATEWAY,
            "upstream_stream",
            "The model provider returned an unexpected stream format.",
        );
    }
    if status.is_success() && provider == Provider::Anthropic {
        let completion = json
            .as_ref()
            .and_then(|value| provider::claude_completion(value, usage).ok());
        return completion.map_or_else(
            || {
                error(
                    StatusCode::BAD_GATEWAY,
                    "upstream_body",
                    "The model provider returned an invalid completion.",
                )
            },
            |value| (status, Json(value)).into_response(),
        );
    }
    let mut output = (status, Body::from(bytes)).into_response();
    if let Some(content_type) = content_type {
        output
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    output
}

fn stream(response: reqwest::Response, charge: Charge, include_usage: bool) -> Response {
    let (send, receive) = mpsc::channel::<Result<Event, io::Error>>(4);
    tokio::spawn(async move {
        let mut codec = provider::Stream::new(charge.route.provider, include_usage);
        let mut events = response.bytes_stream().eventsource();
        loop {
            let next = tokio::select! {
                _ = send.closed() => break,
                next = events.next() => next,
            };
            let step = match next {
                Some(Ok(event)) => codec.read(event.data),
                _ => break,
            };
            match step {
                Ok(Step::Data(events)) => {
                    for event in events {
                        if send.send(Ok(Event::default().data(event))).await.is_err() {
                            let _ = charge.settle("interrupted", codec.usage()).await;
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
                        if send.send(Ok(Event::default().data(event))).await.is_err() {
                            break;
                        }
                    }
                    return;
                }
                Ok(Step::UpstreamError(event)) => {
                    let _ = charge.settle("provider_error", codec.usage()).await;
                    let _ = send
                        .send(Ok(Event::default().event("error").data(event)))
                        .await;
                    return;
                }
                Err(_) => break,
            }
        }
        let _ = charge.settle("interrupted", codec.usage()).await;
        let _ = send
            .send(Err(io::Error::other("upstream stream interrupted")))
            .await;
    });
    Sse::new(ReceiverStream::new(receive)).into_response()
}

fn unauthorized() -> Response {
    let mut response = error(
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "Supply a valid RelayOrb app key in the Authorization header.",
    );
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

fn internal() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "ledger_error",
        "RelayOrb could not complete a local accounting operation.",
    )
}

async fn reject(
    ledger: &Ledger,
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
        return internal();
    }
    error(status, code, message)
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"error":{"code":code,"type":code,"message":message}})),
    )
        .into_response()
}

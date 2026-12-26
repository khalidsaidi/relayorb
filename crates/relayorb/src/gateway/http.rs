//! The client-facing API: authentication, admission, and choosing which route to try next.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, PoisonError, RwLock},
    time::Duration,
};

use anyhow::{ensure, Result};
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, MethodRouter},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::{
    admin,
    balance::Cooldowns,
    batches,
    cache::{self, Cache},
    config::{self, Api, App, Config, Provider, RouteSettings},
    files,
    ledger::{Admission, Caller, Claim, Finish, Ledger},
    live::Live,
    media_requests,
    observe::{self, Observer, Watch},
    prices::{self, Priced},
    providers, translate,
    uploads::{self, Held, Refusal, Room, Upload, MIB},
    upstream::{self, CacheSlot, Charge},
};

pub struct Gateway {
    /// The config file. Routes from the dashboard are only in `live`.
    pub(super) file: Config,
    /// Replaced as a whole when routes or prices change.
    live: RwLock<Arc<Live>>,
    reloading: Mutex<()>,
    keys: BTreeMap<String, [u8; 32]>,
    pub(super) admin_key: Option<[u8; 32]>,
    pub(super) ledger: Ledger,
    pub(super) client: reqwest::Client,
    /// For replies that aren't streamed, which send nothing until they are complete.
    pub(super) patient_client: reqwest::Client,
    pub(super) cooldowns: Cooldowns,
    pub(super) cache: Cache,
    pub(super) observer: Option<Arc<Observer>>,
    pub(super) uploads: Room,
    /// The models and efforts whose chat completions with tools go through the Responses API.
    bridged: Mutex<BTreeSet<String>>,
    /// The models and efforts that refuse a sampling setting, which is left out for them.
    unsampled: Mutex<BTreeSet<String>>,
    #[cfg(test)]
    pub endpoints: Option<BTreeMap<&'static str, String>>,
}

impl Gateway {
    /// `admin_key` overrides the one named in the config.
    pub fn new(config: Config, ledger: Ledger, admin_key: Option<String>) -> Result<Self> {
        let mut keys = BTreeMap::new();
        for (name, app) in &config.apps {
            let variable = app.key_env.as_deref().unwrap_or_default();
            let digest = config::digest(&config::secret(variable)?);
            ensure!(
                !keys.values().any(|key| config::matches_key(key, &digest)),
                "each app must have a distinct key"
            );
            keys.insert(name.clone(), digest);
        }
        for key in ledger.keys()? {
            ensure!(
                !config.apps.contains_key(&key.name),
                "{} is both an app in the config and a created key; rename the app",
                key.name
            );
        }
        let admin_key = match (admin_key, &config.admin_key_env) {
            (Some(key), _) => Some(key),
            (None, Some(variable)) => Some(config::secret(variable)?),
            (None, None) => None,
        };
        let admin_key = admin_key
            .map(|key| {
                ensure!(
                    key.len() >= 32,
                    "the admin key needs at least 32 characters"
                );
                let digest = config::digest(&key);
                ensure!(
                    !keys.values().any(|key| config::matches_key(key, &digest)),
                    "the admin key must differ from every app key"
                );
                Ok(digest)
            })
            .transpose()?;
        let observer = Observer::start(&config, admin_key.is_some(), &config::variable)?;
        let client = |silence| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_proxy()
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(silence))
                .timeout(Duration::from_secs(3_600))
                .build()
        };
        let (client, patient_client) = (client(300)?, client(600)?);
        let live = Live::load(&config, &ledger, &client, None, None)?;
        if let Some(observer) = &observer {
            observer.know(&live.config);
        }
        Ok(Self {
            live: RwLock::new(Arc::new(live)),
            keys,
            admin_key,
            ledger,
            client,
            patient_client,
            cooldowns: Cooldowns::default(),
            cache: Cache::default(),
            observer,
            uploads: Room::default(),
            bridged: Mutex::default(),
            unsampled: Mutex::default(),
            reloading: Mutex::default(),
            file: config,
            #[cfg(test)]
            endpoints: None,
        })
    }

    #[cfg(test)]
    pub fn with_admin_key(mut self, key: &str) -> Self {
        self.admin_key = Some(config::digest(key));
        self
    }

    #[cfg(test)]
    pub fn for_test(
        config: Config,
        ledger: Ledger,
        app_keys: BTreeMap<String, [u8; 32]>,
        provider_keys: BTreeMap<String, HeaderValue>,
    ) -> Self {
        // Each variable that isn't standard holds its own name.
        let env = |name: &str| (!name.starts_with("OTEL_")).then(|| name.to_owned());
        let known = upstream::Credentials::for_test(provider_keys);
        let client = reqwest::Client::new();
        let live = Live::load(&config, &ledger, &client, None, Some(&known)).unwrap();
        let observer = Observer::start(&config, true, &env).unwrap();
        if let Some(observer) = &observer {
            observer.know(&live.config);
        }
        Self {
            live: RwLock::new(Arc::new(live)),
            observer,
            file: config,
            keys: app_keys,
            admin_key: None,
            ledger,
            client: reqwest::Client::new(),
            patient_client: reqwest::Client::new(),
            cooldowns: Cooldowns::default(),
            cache: Cache::default(),
            uploads: Room::default(),
            bridged: Mutex::default(),
            unsampled: Mutex::default(),
            reloading: Mutex::default(),
            endpoints: None,
        }
    }

    /// The routes, prices and keys that apply now. Hold the result for a whole request.
    pub(super) fn live(&self) -> Arc<Live> {
        self.live
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn config(&self) -> Arc<Config> {
        self.live().config.clone()
    }

    pub(super) fn priced(&self) -> Arc<Priced> {
        self.live().priced.clone()
    }

    /// Adopts what changed in the ledger: a new price list, routes that were added in the
    /// dashboard here or on another gateway, and prices that take effect on a new day.
    pub(super) fn reload(&self) -> Result<()> {
        // Two at once could otherwise put back what the later one replaced.
        let _turn = self
            .reloading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let last = self.live();
        if last.is_current(&self.ledger)? {
            return Ok(());
        }
        let live = Live::load(&self.file, &self.ledger, &self.client, Some(&last), None)?;
        for warning in &live.warnings {
            if !last.warnings.contains(warning) {
                eprintln!("{warning}");
            }
        }
        if let Some(observer) = &self.observer {
            observer.know(&live.config);
        }
        *self.live.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(live);
        Ok(())
    }

    /// Keeps prices current for as long as the gateway runs.
    pub async fn keep_prices_current(self: Arc<Self>) {
        loop {
            let state = self.clone();
            let due = database(move || prices::due(&state.config(), &state.ledger)).await;
            if due.unwrap_or(false) {
                match prices::refresh_unattended(&self.config(), &self.ledger).await {
                    Ok(refreshed) => {
                        eprintln!("Checked prices against the list of {}", refreshed.published);
                    }
                    Err(err) => eprintln!("Kept the last good prices: {err:#}"),
                }
            }
            let state = self.clone();
            // A busy ledger only delays this until the next pass.
            let _ = database(move || state.reload()).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    #[cfg(test)]
    pub fn router(self) -> Router {
        Self::shared_router(Arc::new(self))
    }

    pub fn shared_router(state: Arc<Self>) -> Router {
        let admin = state.admin_key.is_some() || state.file.sso.is_some();
        let api = Router::new()
            .route("/models", get(models))
            .route("/chat/completions", post(complete))
            .route("/responses", post(responses))
            .route("/embeddings", post(embeddings))
            .route("/alpha/search", post(search))
            .route("/messages", post(messages))
            .route("/messages/count_tokens", post(count_tokens))
            .route("/images/generations", post(images))
            .route("/images/edits", unlimited(post(image_edits)))
            .route("/audio/speech", post(speech))
            .route("/audio/transcriptions", unlimited(post(transcriptions)))
            .route("/audio/translations", unlimited(post(translations)))
            .route("/rerank", post(rerank))
            .merge(files::router())
            .merge(batches::router());
        // Clients of LiteLLM often leave /v1 out of their base URL.
        let router = Router::new()
            .route(
                "/health",
                get(|| async { ([("x-relayorb", "gateway")], "ok") }),
            )
            .merge(api.clone())
            .nest("/v1", api)
            .route("/v2/rerank", post(rerank_v2));
        let router = if state
            .observer
            .as_ref()
            .is_some_and(|it| it.serves_metrics())
        {
            router.route("/metrics", get(observe::metrics_page))
        } else {
            router
        };
        let router = if admin {
            router.merge(admin::router(state.clone()))
        } else {
            router
        };
        router
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
            .with_state(state)
    }

    /// Finds the app that a request's key belongs to.
    pub(super) async fn app(&self, headers: &HeaderMap) -> Result<Option<Caller>> {
        let Some(actual) = sent_key(headers) else {
            return Ok(None);
        };
        if let Some((name, _)) = self
            .keys
            .iter()
            .find(|(_, key)| config::matches_key(key, &actual))
        {
            return Ok(Some(Caller {
                name: name.clone(),
                app: self.file.apps[name].clone(),
                stored: false,
            }));
        }
        if let Some(caller) = self.ledger.known_key(&actual) {
            return Ok(Some(caller));
        }
        let ledger = self.ledger.clone();
        database(move || ledger.authenticate(&actual)).await
    }
}

/// The digest of the key a client sent. Anthropic clients may use x-api-key.
pub(super) fn sent_key(headers: &HeaderMap) -> Option<[u8; 32]> {
    let token = if let Some(header) = headers.get(header::AUTHORIZATION) {
        let (scheme, token) = header.to_str().ok()?.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then_some(token)?
    } else {
        headers.get("x-api-key")?.to_str().ok()?
    };
    (!token.is_empty()).then(|| config::digest(token))
}

const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
const MAX_COOLDOWN: Duration = Duration::from_secs(600);

async fn models(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let app = match state.app(&headers).await {
        Ok(Some(caller)) => caller.app,
        Ok(None) => return unauthorized(Api::Chat),
        Err(_) => return internal(Api::Chat),
    };
    let config = state.config();
    let mut models = BTreeMap::new();
    for alias in config.granted(&app.allowed_routes) {
        let routes: BTreeSet<&String> = match config.pools.get(alias) {
            Some(pool) => pool.routes.keys().collect(),
            None => [alias].into(),
        };
        for route in routes
            .into_iter()
            .filter_map(|name| config.routes.get(name))
        {
            for id in [alias, &route.model] {
                models.entry(id).or_insert_with(|| {
                    json!({"id":id,"object":"model","created":0,"owned_by":route.provider.name()})
                });
            }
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

async fn search(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Search).await
}

async fn messages(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Messages).await
}

async fn images(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Images).await
}

async fn speech(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Speech).await
}

async fn rerank(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Rerank).await
}

async fn rerank_v2(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::RerankV2).await
}

async fn image_edits(State(state): State<Arc<Gateway>>, request: Request) -> Response {
    serve_upload(state, request, Api::ImageEdits, 50 * MIB).await
}

async fn transcriptions(State(state): State<Arc<Gateway>>, request: Request) -> Response {
    serve_upload(state, request, Api::Transcriptions, 25 * MIB).await
}

async fn translations(State(state): State<Arc<Gateway>>, request: Request) -> Response {
    serve_upload(state, request, Api::Translations, 25 * MIB).await
}

/// For handlers that check the key first and then limit what they read themselves.
pub(super) fn unlimited(handlers: MethodRouter<Arc<Gateway>>) -> MethodRouter<Arc<Gateway>> {
    handlers.layer(DefaultBodyLimit::disable())
}

/// A request's JSON body, or the fields and files of its form.
enum Input {
    Json(Bytes),
    Form(Value, Vec<Upload>, Held),
}

impl From<Bytes> for Input {
    fn from(body: Bytes) -> Self {
        Self::Json(body)
    }
}

/// Serves a request whose files can each have `limit` bytes.
async fn serve_upload(state: Arc<Gateway>, request: Request, api: Api, limit: usize) -> Response {
    let headers = request.headers().clone();
    let caller = match state.app(&headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return unauthorized(api),
        Err(_) => return internal(api),
    };
    let mut held = state.uploads.hold(&caller.name);
    let read = async {
        if !is_form(&headers) {
            let body = uploads::read_body(request.into_body(), limit, &mut held).await?;
            let value = serde_json::from_slice(&body)
                .map_err(|_| Refusal::invalid("Expected a form or a JSON request body."))?;
            return Ok((value, Vec::new()));
        }
        let form = Multipart::from_request(request, &())
            .await
            .map_err(|err| Refusal::invalid(err.body_text()))?;
        let form = uploads::read_form(form, limit, &mut held).await?;
        Ok(form.joined())
    };
    match read.await {
        Ok((fields, files)) => serve(state, headers, Input::Form(fields, files, held), api).await,
        Err(refusal) => refuse(&state, api, &caller, refusal),
    }
}

pub(super) fn is_form(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("multipart/form-data"))
}

/// Answers and records a body that wasn't accepted.
pub(super) fn refuse(state: &Gateway, api: Api, caller: &Caller, refusal: Refusal) -> Response {
    let Refusal {
        status,
        code,
        message,
    } = refusal;
    let watch = Watch::open(state.observer.as_ref(), api, &HeaderMap::new());
    watch.caller(caller);
    let mut response = reject(
        &state.ledger,
        &watch,
        api,
        caller,
        None,
        status,
        (code, &message),
    );
    watch.answered(status);
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    }
    response
}

async fn serve(
    state: Arc<Gateway>,
    headers: HeaderMap,
    body: impl Into<Input>,
    api: Api,
) -> Response {
    // Once admission starts, let it settle even if the client disconnects. Dropping `_connected`
    // tells the task to stop starting further attempts.
    let (client, _connected) = oneshot::channel();
    let body = body.into();
    let watch = Watch::open(state.observer.as_ref(), api, &headers);
    let request = async move {
        let response = run_request(state, headers, body, api, client, &watch).await;
        watch.answered(response.status());
        response
    };
    tokio::spawn(request)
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
    let app = match state.app(&headers).await {
        Ok(Some(caller)) => caller.app,
        Ok(None) => return unauthorized(api),
        Err(_) => return internal(api),
    };
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return error(
            api,
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "Expected a JSON request body.",
        );
    };
    let config = state.config();
    let Some(target) = value["model"]
        .as_str()
        .and_then(|model| config.target(&app, model))
    else {
        return error(
            api,
            StatusCode::FORBIDDEN,
            "route_denied",
            "This key cannot use that model or route.",
        );
    };
    let route = target
        .primary
        .iter()
        .filter_map(|(name, _)| config.routes.get(*name))
        .find(|route| route.provider == Provider::Anthropic);
    let Some(route) = route else {
        // Other providers have no such endpoint. Claude Code only needs to know roughly.
        let tokens = translate::count_tokens(&value);
        return Json(json!({"input_tokens":tokens})).into_response();
    };
    match upstream::count_tokens(&state, route, value, &headers).await {
        Some((status, bytes)) => (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(bytes),
        )
            .into_response(),
        None => error(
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
    body: Input,
    api: Api,
    mut client: oneshot::Sender<()>,
    watch: &Watch,
) -> Response {
    let caller = match state.app(&headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => {
            watch.refused("invalid_api_key", "", None);
            return unauthorized(api);
        }
        Err(_) => return internal(api),
    };
    watch.caller(&caller);
    let (value, files, _held) = match body {
        Input::Json(body) => (serde_json::from_slice(&body), Vec::new(), None),
        Input::Form(fields, files, held) => (Ok(fields), files, Some(held)),
    };
    let Ok(value) = value else {
        return reject(
            &state.ledger,
            watch,
            api,
            &caller,
            None,
            StatusCode::BAD_REQUEST,
            ("invalid_json", "Expected a JSON request body."),
        );
    };
    let value: Value = value;
    watch.request(&value);
    let Some(model) = value["model"].as_str().filter(|name| !name.is_empty()) else {
        return reject(
            &state.ledger,
            watch,
            api,
            &caller,
            None,
            StatusCode::BAD_REQUEST,
            (
                "missing_model",
                "Choose a model or route in the model field.",
            ),
        );
    };
    // Every attempt uses the routes and prices from when the request arrived.
    let live = state.live();
    let (config, priced) = (&live.config, &live.priced);
    let Some(target) = config.target(&caller.app, model) else {
        // Clients choose this text, so the ledger keeps only so much of it.
        let asked: String = model.chars().take(200).collect();
        return reject(
            &state.ledger,
            watch,
            api,
            &caller,
            Some((&asked, None)),
            StatusCode::FORBIDDEN,
            ("route_denied", &cannot_use(config, &caller.app, model)),
        );
    };

    let cache_slot = cache_slot(&caller, api, &headers, &value);
    if let Some(slot) = &cache_slot {
        // An answer from a route that was removed since then isn't used.
        let kept = state.cache.get(&slot.key);
        if let Some(entry) = kept.filter(|entry| config.routes.contains_key(&entry.route)) {
            return serve_cached(&state, config, watch, api, &caller, entry).await;
        }
    }

    let mut first_id: Option<String> = None;
    let mut failure: Option<Response> = None;
    let mut refusal: Option<(&str, &RouteSettings, &'static str, String)> = None;
    // A short budget moves a request to a cheaper route in its pool. Fallbacks are for provider
    // failures, so they wait until one happens. A denial is recorded only once no route fits.
    let mut last_chance = false;
    let mut too_dear: Option<(&str, &RouteSettings)> = None;
    let mut waiting = Vec::new();
    let mut queue = state
        .cooldowns
        .order(&target)
        .into_iter()
        .filter_map(|name| Some((name, config.routes.get(name)?)))
        .collect::<VecDeque<_>>();
    loop {
        let Some((alias, settings)) = queue.pop_front() else {
            if failure.is_some() && !waiting.is_empty() {
                queue.extend(waiting.drain(..));
                continue;
            }
            let Some(first) = too_dear.take().filter(|_| failure.is_none()) else {
                break;
            };
            last_chance = true;
            queue.push_back(first);
            continue;
        };
        if too_dear.is_some() && failure.is_none() && !target.is_primary(alias) {
            waiting.push((alias, settings));
            continue;
        }
        let route = match priced.routes.get(alias) {
            Some(Ok(route)) => route,
            Some(Err(message)) => {
                refusal.get_or_insert((alias, settings, "unpriced_request", message.clone()));
                continue;
            }
            None => continue,
        };
        let bridge = (api == Api::Chat)
            .then(|| translate::bridge_key(&value, route))
            .flatten();
        let bridged = || state.bridged.lock().unwrap_or_else(PoisonError::into_inner);
        let is_bridged = bridge.as_ref().is_some_and(|key| bridged().contains(key));
        let unsampled = || {
            let known = state.unsampled.lock();
            known.unwrap_or_else(PoisonError::into_inner)
        };
        let mut body = value.clone();
        if let Some(fields) = body.as_object_mut().filter(|_| api == Api::Chat) {
            let known = unsampled();
            for field in translate::SAMPLING {
                if known.contains(&translate::sampling_key(&value, route, field)) {
                    fields.remove(field);
                }
            }
        }
        let prepared = if is_bridged {
            translate::prepare_bridged(body, route)
        } else {
            media_requests::prepare(api, body, &files, route)
        };
        let prepared = prepared
            .map_err(|err| ("unsupported_request", err.to_string()))
            .and_then(|prepared| match route.prices.reserve(prepared.demand) {
                Ok(reserve) => Ok((prepared, reserve)),
                Err(_) => Err((
                    "unpriced_request",
                    "Cannot reserve a reliable upper cost for this request.".to_owned(),
                )),
            });
        let (prepared, reserve) = match prepared {
            Ok(prepared) => prepared,
            // Another route may be able to express this request.
            Err((code, message)) => {
                refusal.get_or_insert((alias, settings, code, message));
                continue;
            }
        };
        let left_out = (!api.is_media())
            .then(|| translate::left_out(&value, &prepared.body))
            .flatten();
        for attempt in 0..=route.retries {
            if let Some(failed) = failure.take_if(|_| client.is_closed()) {
                return failed;
            }
            // Every attempt reserves its own funds, so a retry can't exceed the budget.
            let claim = Claim {
                retry_of: first_id.clone(),
                alias: alias.to_owned(),
                route: RouteSettings::clone(route),
                reserve,
                record_shortfall: last_chance && failure.is_none(),
            };
            let grant = match admit(&state.ledger, &caller, claim).await {
                Ok(Admission::Accepted(grant)) => grant,
                // A cheaper fallback may still fit, so keep the provider's error and move on.
                Ok(Admission::OverBudget(..)) if failure.is_some() => break,
                Ok(Admission::OverBudget(..)) if !last_chance => {
                    if too_dear.is_none_or(|(name, _)| !target.is_primary(name)) {
                        too_dear = Some((alias, settings));
                    }
                    break;
                }
                Ok(limited) => return denial(watch, api, alias, limited),
                Err(_) => return failure.unwrap_or_else(|| internal(api)),
            };
            let id = grant.id.clone();
            first_id.get_or_insert_with(|| id.clone());
            let charge = Charge::new(
                state.ledger.clone(),
                grant,
                route.clone(),
                reserve,
                prepared.demand,
                watch.attempt(&id, alias, route, reserve),
            );
            let slot = cache_slot
                .clone()
                .map(|slot| slot.for_route(alias, left_out.clone()));
            let attempted =
                upstream::attempt(&state, &headers, api, &prepared, &files, charge, slot).await;
            if let Some(key) = bridge.clone().filter(|_| attempted.needs_bridge) {
                // The provider refused it before running anything, so the same route starts over.
                bridged().insert(key);
                queue.push_front((alias, settings));
                break;
            }
            if let Some(field) = attempted.unwanted {
                // Refused before it ran, too. Only a field that was still there starts it over.
                if unsampled().insert(translate::sampling_key(&value, route, field)) {
                    queue.push_front((alias, settings));
                    break;
                }
            }
            let response = with_route(with_request_id(attempted.response, &id), alias);
            let response = with_left_out(response, left_out.as_deref());
            let Some(retry) = attempted.retry else {
                if response.status().is_success() {
                    state.cooldowns.clear(alias);
                }
                return response;
            };
            failure = Some(response);
            let wait = retry
                .after
                .unwrap_or(Duration::from_millis(500 * (1 << attempt)));
            if attempt == route.retries || !retry.same_route || wait > MAX_RETRY_WAIT {
                if retry.cool_down {
                    let cooldown = Duration::from_secs(route.cooldown_seconds.into());
                    let wanted = retry.after.unwrap_or_default().min(MAX_COOLDOWN);
                    state.cooldowns.start(alias, cooldown.max(wanted));
                }
                break;
            }
            tokio::select! {
                _ = client.closed() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }
    match (failure, refusal) {
        (Some(failed), _) => failed,
        (None, Some((alias, route, code, message))) => reject(
            &state.ledger,
            watch,
            api,
            &caller,
            Some((alias, Some(route))),
            StatusCode::BAD_REQUEST,
            (code, &message),
        ),
        (None, None) => internal(api),
    }
}

pub(super) async fn admit(ledger: &Ledger, caller: &Caller, claim: Claim) -> Result<Admission> {
    ledger.admit(caller, claim).await.inspect_err(|err| {
        eprintln!("relayorb gateway: {err:#}");
    })
}

pub(super) fn denial(watch: &Watch, api: Api, alias: &str, admission: Admission) -> Response {
    match &admission {
        Admission::Revoked | Admission::Accepted(_) => {
            // The ledger has no row for this, so nothing gave it an ID.
            let id = uuid::Uuid::now_v7().to_string();
            watch.refused("invalid_api_key", &id, Some(alias));
        }
        Admission::OverBudget(id, _, budget) => {
            watch.refused("over_budget", id, Some(alias));
            watch.over_budget(budget.clone());
        }
        Admission::RateLimited(id, _) => watch.refused("rate_limited", id, Some(alias)),
    }
    match admission {
        Admission::Revoked | Admission::Accepted(_) => unauthorized(api),
        Admission::OverBudget(id, message, _) => with_request_id(
            error(api, StatusCode::PAYMENT_REQUIRED, "over_budget", &message),
            &id,
        ),
        Admission::RateLimited(id, message) => {
            let mut response = error(api, StatusCode::TOO_MANY_REQUESTS, "rate_limited", &message);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            with_request_id(response, &id)
        }
    }
}

/// Decides whether a request may be answered from memory and remembered there.
fn cache_slot(
    Caller { name, app, .. }: &Caller,
    api: Api,
    headers: &HeaderMap,
    value: &Value,
) -> Option<CacheSlot> {
    let bypass = headers
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("no-cache") || value.contains("no-store"));
    // A conversation changes on the provider's side with every request.
    if app.cache_ttl_seconds == 0 || api.is_media() || bypass || !value["conversation"].is_null() {
        return None;
    }
    let beta = headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    Some(CacheSlot {
        key: cache::key(name, api, &beta, value),
        ttl: Duration::from_secs(app.cache_ttl_seconds.into()),
        route: String::new(),
        left_out: None,
    })
}

/// Says which models an app can use instead of the one it asked for.
fn cannot_use(config: &Config, app: &App, model: &str) -> String {
    const MOST: usize = 10;
    let names: BTreeSet<&str> = config
        .granted(&app.allowed_routes)
        .map(String::as_str)
        .collect();
    let mut text = format!("This key cannot use the model or route {model}.");
    let near = providers::nearest(model, names.iter().copied());
    if names.is_empty() {
        text += " No model is set up for it.";
    } else if names.len() <= MOST {
        let names: Vec<&str> = names.into_iter().collect();
        text += &format!(" It can use: {}.", names.join(", "));
    } else {
        if !near.is_empty() {
            text += &format!(" Did you mean {}?", near.join(" or "));
        }
        text += " GET /v1/models lists the ones it can use.";
    }
    text
}

/// Answers from memory. The request still counts toward the rate limit, and costs nothing.
async fn serve_cached(
    state: &Gateway,
    config: &Config,
    watch: &Watch,
    api: Api,
    caller: &Caller,
    entry: cache::Entry,
) -> Response {
    let Some(route) = config.routes.get(&entry.route) else {
        return internal(api);
    };
    let claim = Claim {
        retry_of: None,
        alias: entry.route.clone(),
        route: route.clone(),
        reserve: 0,
        record_shortfall: true,
    };
    let id = match admit(&state.ledger, caller, claim).await {
        Ok(Admission::Accepted(grant)) => grant.id,
        Ok(denied) => return denial(watch, api, &entry.route, denied),
        Err(_) => return internal(api),
    };
    let finish = Finish {
        id: id.clone(),
        outcome: "cached",
        usage: None,
        tokens: 0,
        cost: 0,
        counts_for: Vec::new(),
    };
    if state.ledger.finish(finish).is_err() {
        return internal(api);
    }
    let observed = watch.attempt(&id, &entry.route, route, 0);
    observed.answered(|answer| answer.read_cached(&entry.body));
    observed.settled("cached", None, 0);
    let mut response = Response::new(Body::from(entry.body));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, entry.content_type);
    headers.insert("x-relayorb-cache", HeaderValue::from_static("hit"));
    let response = with_route(with_request_id(response, &id), &entry.route);
    with_left_out(response, entry.left_out.as_deref())
}

pub(super) fn with_request_id(response: Response, id: &str) -> Response {
    with_header(response, "x-relayorb-request-id", id)
}

fn with_route(response: Response, alias: &str) -> Response {
    with_header(response, "x-relayorb-route", alias)
}

/// Names the settings that the model doesn't take.
fn with_left_out(response: Response, fields: Option<&str>) -> Response {
    match fields {
        Some(fields) => with_header(response, "x-relayorb-left-out", fields),
        None => response,
    }
}

fn with_header(mut response: Response, name: &'static str, value: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, value);
    }
    response
}

pub(super) async fn database<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let result = tokio::task::spawn_blocking(operation).await?;
    if let Err(err) = &result {
        eprintln!("relayorb gateway: ledger operation failed: {err:#}");
    }
    result
}

pub(super) fn unauthorized(api: Api) -> Response {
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

pub(super) fn internal(api: Api) -> Response {
    error(
        api,
        StatusCode::INTERNAL_SERVER_ERROR,
        "ledger_error",
        "RelayOrb could not complete a local accounting operation.",
    )
}

pub(super) fn reject(
    ledger: &Ledger,
    watch: &Watch,
    api: Api,
    caller: &Caller,
    selection: Option<(&str, Option<&RouteSettings>)>,
    status: StatusCode,
    (code, message): (&'static str, &str),
) -> Response {
    let Ok(id) = ledger.reject(caller, code, selection) else {
        return internal(api);
    };
    watch.refused(code, &id, selection.map(|(alias, _)| alias));
    with_request_id(error(api, status, code, message), &id)
}

pub(super) fn error(api: Api, status: StatusCode, code: &str, message: &str) -> Response {
    let body = match api {
        Api::Messages => {
            let kind = match status.as_u16() {
                400 => "invalid_request_error",
                401 => "authentication_error",
                402 => "billing_error",
                403 => "permission_error",
                404 => "not_found_error",
                429 => "rate_limit_error",
                _ => "api_error",
            };
            json!({"type":"error","error":{"type":kind,"code":code,"message":message}})
        }
        _ => json!({"error":{"code":code,"type":code,"message":message}}),
    };
    (status, Json(body)).into_response()
}

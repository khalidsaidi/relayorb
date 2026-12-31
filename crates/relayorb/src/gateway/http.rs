//! The client-facing API: authentication, admission, and choosing which route to try next.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, PoisonError, RwLock},
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, MethodRouter},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::{
    a2a::{self, chain::PASS_PREFIX},
    admin, api_docs,
    balance::{Asked, Cooldowns, Stored, Traffic},
    batches,
    cache::{self, Cache},
    config::{self, Api, App, Config, Demand, Provider, Route, RouteSettings, Target, Wire},
    conversations, extras, files, gemini,
    guard::{Guard, Stop, Who},
    health,
    labels::{self, Wish},
    ledger::{Admission, Caller, Claim, Finish, Headroom, Ledger, Served},
    live::Live,
    mcp::{self, settings::Access},
    media_requests,
    observe::{self, Observer, Watch},
    outside::Outside,
    own_key, pass_through,
    prices::{self, Priced},
    prompts, providers, realtime, routing, scim, secrets, similar, translate,
    uploads::{self, Held, Refusal, Room, Upload, MIB},
    upstream::{self, CacheSlot, Charge},
    vector_stores,
};

pub struct Gateway {
    /// Set when it was asked to stop, so that load balancers send nothing more here.
    pub(super) is_stopping: std::sync::atomic::AtomicBool,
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
    pub(super) checks: health::Checks,
    pub(super) traffic: Traffic,
    pub(super) stored: Stored,
    pub(super) cache: Cache,
    /// Keys that other services know.
    outside: Outside,
    pub(super) observer: Option<Arc<Observer>>,
    pub(super) uploads: Room,
    pub(super) mcp: Arc<mcp::Hub>,
    pub(super) a2a: a2a::Hub,
    pub(super) freshness: secrets::Freshness,
    /// The models and efforts whose chat completions with tools go through the Responses API.
    bridged: Mutex<BTreeSet<String>>,
    /// The models and efforts that refuse a sampling setting, which is left out for them.
    unsampled: Mutex<BTreeSet<String>>,
    /// What the models on Replicate take.
    pub(super) replicate: super::replicate::Models,
    #[cfg(test)]
    pub endpoints: Option<BTreeMap<&'static str, String>>,
}

/// The client for requests to providers, which may be silent for so many seconds.
pub(super) fn to_providers(silence: u64) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(super::USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(silence))
        .timeout(Duration::from_secs(3_600))
        .build()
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
        let mcp = Arc::new(mcp::Hub::new(admin_key.as_deref())?);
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
        let others: Vec<[u8; 32]> = keys.values().chain(&admin_key).copied().collect();
        scim::check(&config, &others)?;
        let observer = Observer::start(&config, admin_key.is_some(), config::variable)?;
        let (client, patient_client) = (to_providers(300)?, to_providers(600)?);
        let live = Live::load(&config, &ledger, &client, None, None)?;
        observer.know(&live.config);
        observer.adopt(&live.managed.logs);
        let cache = Cache::new(config.cache.as_ref(), &ledger)?;
        Ok(Self {
            is_stopping: std::sync::atomic::AtomicBool::new(false),
            live: RwLock::new(Arc::new(live)),
            keys,
            admin_key,
            ledger,
            client,
            patient_client,
            cooldowns: Cooldowns::default(),
            checks: health::Checks::default(),
            traffic: Traffic::default(),
            stored: Stored::default(),
            cache,
            outside: Outside::default(),
            observer: Some(observer),
            uploads: Room::default(),
            mcp,
            a2a: a2a::Hub::default(),
            freshness: secrets::Freshness::default(),
            bridged: Mutex::default(),
            unsampled: Mutex::default(),
            replicate: Default::default(),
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
        let env: fn(&str) -> Option<String> =
            |name| (!name.starts_with("OTEL_")).then(|| name.to_owned());
        let known = upstream::Credentials::for_test(provider_keys);
        let client = to_providers(300).unwrap();
        let live = Live::load(&config, &ledger, &client, None, Some(&known)).unwrap();
        let observer = Observer::start(&config, true, env).unwrap();
        observer.know(&live.config);
        observer.adopt(&live.managed.logs);
        let cache = Cache::new(config.cache.as_ref(), &ledger).unwrap();
        Self {
            is_stopping: std::sync::atomic::AtomicBool::new(false),
            live: RwLock::new(Arc::new(live)),
            observer: Some(observer),
            file: config,
            keys: app_keys,
            admin_key: None,
            ledger,
            client: to_providers(300).unwrap(),
            patient_client: to_providers(300).unwrap(),
            cooldowns: Cooldowns::default(),
            checks: health::Checks::default(),
            traffic: Traffic::default(),
            stored: Stored::default(),
            cache,
            outside: Outside::default(),
            uploads: Room::default(),
            mcp: Arc::new(mcp::Hub::new(Some("a secret for tests")).unwrap()),
            a2a: a2a::Hub::default(),
            freshness: secrets::Freshness::default(),
            bridged: Mutex::default(),
            unsampled: Mutex::default(),
            replicate: Default::default(),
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

    /// Like `live`, with a route for this model if it isn't on the price list and a pattern takes
    /// such models.
    pub(super) fn live_for(&self, app: &App, model: Option<&str>) -> Arc<Live> {
        let live = self.live();
        let Some(model) = model.filter(|model| live.config.target(app, model).is_none()) else {
            return live;
        };
        let mut current = self.live.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(learned) = current.learn(app, model, prices::today()) {
            *current = Arc::new(learned);
        }
        current.clone()
    }

    /// Drops a model that `live_for` took in, once its provider says that it doesn't exist.
    fn forget(&self, alias: &str) {
        let mut current = self.live.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(less) = current.forget(alias) {
            *current = Arc::new(less);
        }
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
            observer.adopt(&live.managed.logs);
        }
        self.mcp.servers_changed(&last.config, &live.config);
        *self.live.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(live);
        Ok(())
    }

    /// Takes over providers' keys whose variables have another value now. What can't be read any
    /// more stays as it was.
    pub(super) fn renew_keys(&self) {
        let _turn = self
            .reloading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let last = self.live();
        let renewed = last.credentials.renewed(&self.client);
        if renewed.is_some() || last.guards.has_new_keys() {
            eprintln!("Took over changed keys");
            let credentials = renewed.unwrap_or_else(|| (*last.credentials).clone());
            let live = Arc::new(last.with_credentials(credentials));
            *self.live.write().unwrap_or_else(PoisonError::into_inner) = live;
        }
        if let Some(observer) = &self.observer {
            // One that waited for its key may work now.
            observer.adopt(&last.managed.logs);
        }
    }

    /// Takes over what other gateways and the command line change.
    pub async fn keep_settings_current(self: Arc<Self>) {
        loop {
            let state = self.clone();
            // A busy ledger only delays this until the next pass.
            let _ = database(move || state.reload()).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Keeps prices current for as long as the gateway runs.
    pub async fn keep_prices_current(self: Arc<Self>) {
        let mut tidied = None;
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
            self.mcp.tidy().await;
            if tidied.is_none_or(|tidied: Instant| tidied.elapsed() > Duration::from_secs(3_600)) {
                tidied = Some(Instant::now());
                let _ = self.ledger.store(a2a::store::tidy).await;
                let _ = self.ledger.store(conversations::tidy).await;
            }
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
            .route("/models/{*id}", get(one_model))
            .route("/chat/completions", post(complete))
            .route("/completions", post(completions))
            .route("/moderations", post(moderations))
            .route("/responses", post(responses))
            .route("/responses/compact", post(compact))
            .route("/responses/input_tokens", post(count_response))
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
            .route("/ocr", post(ocr))
            .route("/realtime", get(realtime::connect))
            .merge(own_key::router())
            .merge(conversations::router())
            .merge(files::router())
            .merge(vector_stores::router())
            .merge(batches::router())
            .merge(super::videos::router());
        // Clients of LiteLLM often leave /v1 out of their base URL.
        let router = Router::new()
            .merge(health::router())
            .merge(api_docs::router())
            .merge(api.clone())
            .merge(mcp::router())
            .merge(a2a::router())
            .merge(own_key::router_for_litellm())
            .nest("/v1", api)
            .merge(gemini::router())
            .route("/v2/rerank", post(rerank_v2))
            .fallback(pass_through::send);
        let router = if state
            .observer
            .as_ref()
            .is_some_and(|it| it.serves_metrics())
        {
            router.route("/metrics", get(observe::metrics_page))
        } else {
            router
        };
        let router = if state.file.scim.is_some() {
            router.merge(scim::router())
        } else {
            router
        };
        let router = if admin {
            router.merge(admin::router(state.clone()))
        } else {
            router
        };
        router
            .layer(axum::middleware::from_fn(limit_passes))
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
            .with_state(state)
    }

    /// Finds the app that a request's key belongs to, and what the headers say about the request.
    pub(super) async fn app(&self, headers: &HeaderMap) -> Result<Option<Caller>> {
        let Some(mut caller) = self.owner(headers).await? else {
            return Ok(None);
        };
        let live = self.live();
        let agents = caller.link.as_ref().map(|link| link.agents.clone());
        if let Some(agents) = agents.filter(|agents| !agents.is_empty()) {
            // It has a pass, and what that is good for can change while it works.
            if !caller.act_as(&agents, &live.config) {
                return Ok(None);
            }
        } else if caller.app.needs_pass {
            return Ok(None);
        }
        caller.narrow(&live.config);
        caller.names = live.names.clone();
        let customer = caller.customer.clone();
        labels::read_headers(headers, &mut caller);
        // An agent can't say that it works for somebody else.
        if caller.link.is_some() {
            caller.customer = customer;
        }
        if caller.link.is_none() {
            caller.link = labels::chain(headers, &caller.name).map(Arc::new);
        }
        Ok(Some(caller))
    }

    /// Whether an app in the config file or the admin has this key.
    pub(super) fn has_fixed_key(&self, key: &[u8; 32]) -> bool {
        let fixed = self.keys.values().chain(&self.admin_key);
        fixed
            .into_iter()
            .any(|known| config::matches_key(known, key))
    }

    async fn owner(&self, headers: &HeaderMap) -> Result<Option<Caller>> {
        let Some(key) = sent_token(headers) else {
            return Ok(None);
        };
        let actual = config::digest(key);
        if key.starts_with(PASS_PREFIX) {
            if let Some(caller) = self.ledger.known_key(&actual) {
                return Ok(Some(caller));
            }
            let file = self.file.clone();
            let find = move |db: &mut _| a2a::store::holder(db, &actual, &file);
            let found = self.ledger.peek(find).await?;
            if let Some(caller) = &found {
                self.ledger.remember(&actual, caller);
            }
            return Ok(found);
        }
        if let Some((name, _)) = self
            .keys
            .iter()
            .find(|(_, key)| config::matches_key(key, &actual))
        {
            if self.file.apps[name].blocked {
                return Ok(None);
            }
            return Ok(Some(Caller {
                name: name.clone(),
                app: self.file.apps[name].clone(),
                guardrails: self.file.apps[name].guardrails.iter().cloned().collect(),
                tools: Access(
                    self.file.apps[name]
                        .allowed_mcp
                        .clone()
                        .into_iter()
                        .collect(),
                ),
                agents: Access(
                    self.file.apps[name]
                        .allowed_agents
                        .clone()
                        .into_iter()
                        .collect(),
                ),
                ..Caller::default()
            }));
        }
        if let Some(caller) = self.ledger.known_key(&actual) {
            return Ok(Some(caller));
        }
        let ledger = self.ledger.clone();
        let found = database(move || ledger.authenticate(&actual)).await?;
        if found.is_some() {
            return Ok(found);
        }
        let outside = self
            .outside
            .identify(&self.file, &self.ledger, &self.client, key);
        let Some(caller) = outside.await? else {
            return Ok(None);
        };
        let ledger = self.ledger.clone();
        database(move || ledger.welcome(&actual, caller)).await
    }
}

/// The digest of the key a client sent.
pub(super) fn sent_key(headers: &HeaderMap) -> Option<[u8; 32]> {
    sent_token(headers).map(config::digest)
}

/// The key a client sent. Anthropic clients may use x-api-key.
pub(super) fn sent_token(headers: &HeaderMap) -> Option<&str> {
    // An agent can have a key too, but it works on the budget of whoever gave it the pass.
    if let Some(pass) = headers.get(a2a::PASS_HEADER) {
        let pass = pass.to_str().unwrap_or_default().trim();
        // One that is broken must not be mistaken for none.
        return Some(if pass.starts_with(PASS_PREFIX) {
            pass
        } else {
            PASS_PREFIX
        });
    }
    // Clients of LiteLLM use this when `Authorization` holds something else.
    let own = headers.get("x-litellm-api-key");
    if let Some(key) = own.and_then(|key| key.to_str().ok()) {
        let key = key.strip_prefix("Bearer ").unwrap_or(key).trim();
        return Some(key).filter(|key| !key.is_empty());
    }
    let token = if let Some(header) = headers.get(header::AUTHORIZATION) {
        let (scheme, token) = header.to_str().ok()?.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then_some(token)?
    } else {
        // Google's clients have a header of their own.
        let key = headers
            .get("x-api-key")
            .or_else(|| headers.get("x-goog-api-key"))
            // Azure's clients, too.
            .or_else(|| headers.get("api-key"));
        key?.to_str().ok()?
    };
    Some(token).filter(|token| !token.is_empty())
}

/// The pass of an agent is for calls of models, tools and other agents, and for nothing else.
async fn limit_passes(request: Request, next: axum::middleware::Next) -> Response {
    let has_pass = sent_token(request.headers()).is_some_and(|key| key.starts_with(PASS_PREFIX))
        || (request.headers())
            .get("x-relayorb-key")
            .is_some_and(|key| key.as_bytes().starts_with(PASS_PREFIX.as_bytes()));
    if has_pass && !takes_passes(request.uri().path()) {
        return error(
            Api::Chat,
            StatusCode::FORBIDDEN,
            "not_for_agents",
            "The pass of an agent works for models, MCP tools and other agents only.",
        );
    }
    next.run(request).await
}

fn takes_passes(path: &str) -> bool {
    const MODELS: [&str; 20] = [
        "/models",
        "/chat/completions",
        "/completions",
        "/moderations",
        "/responses",
        "/responses/compact",
        "/responses/input_tokens",
        "/embeddings",
        "/alpha/search",
        "/messages",
        "/messages/count_tokens",
        "/images/generations",
        "/images/edits",
        "/audio/speech",
        "/audio/transcriptions",
        "/audio/translations",
        "/rerank",
        "/ocr",
        "/realtime",
        "/agents",
    ];
    let bare = path.strip_prefix("/v1").unwrap_or(path);
    let under = |start: &str| {
        let rest = path.strip_prefix(start);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    MODELS.contains(&bare)
        || path == "/v2/rerank"
        || under("/v1beta/models")
        || under("/a2a")
        || under("/mcp")
        || under("/mcp-rest")
        || under("/v1/search")
        // `/<server>/mcp` is another address for an MCP server.
        || (path.ends_with("/mcp") && path.matches('/').count() == 2)
}

/// Writes down what is wrong, but not again and again while it lasts.
pub(super) fn complain(problem: &str) {
    static SAID: Mutex<BTreeMap<String, (Instant, u32)>> = Mutex::new(BTreeMap::new());
    let mut said = SAID
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    said.retain(|_, (when, _)| when.elapsed() < Duration::from_secs(60));
    let (when, times) = said
        .entry(problem.to_owned())
        .or_insert((Instant::now(), 0));
    if *times == 0 {
        eprintln!("relayorb gateway: {problem}");
    } else if when.elapsed() >= Duration::from_secs(10) {
        eprintln!("relayorb gateway: {problem} ({times} more times)");
        (*when, *times) = (Instant::now(), 0);
    }
    *times += 1;
}

/// The most a request can cost. OpenAI can use the default tier instead of the one that was asked
/// for, whichever of the two costs more.
fn most(route: &Route, tiered: Option<&Route>, demand: Demand) -> Option<i64> {
    let usual = route.prices.reserve(demand).ok()?;
    match tiered {
        Some(tiered) => Some(usual.max(tiered.prices.reserve(demand).ok()?)),
        None => Some(usual),
    }
}

/// How long a request waits for budget that others hold and may not use.
const MAX_BUDGET_WAIT: Duration = Duration::from_millis(if cfg!(test) { 3_000 } else { 20_000 });
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
const MAX_COOLDOWN: Duration = Duration::from_secs(600);

/// The API that a model speaks by itself, for agents that work best with their maker's models.
fn native_api(route: &RouteSettings) -> &'static str {
    match route.wire() {
        Wire::Anthropic => "messages",
        Wire::Openai if translate::is_openai(route) => "responses",
        Wire::Openai => "chat",
    }
}

async fn models(state: State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    list_models(state, None, headers).await
}

async fn one_model(
    state: State<Arc<Gateway>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    list_models(state, Some(id), headers).await
}

fn claude_model(id: &str) -> Value {
    json!({"type":"model","id":id,"display_name":id,"created_at":"1970-01-01T00:00:00Z"})
}

/// The models that a key can use, or what is known about one of them.
async fn list_models(
    State(state): State<Arc<Gateway>>,
    only: Option<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match state.app(&headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return unauthorized(Api::Chat),
        Err(_) => return internal(Api::Chat),
    };
    let searches = mcp::rounds::native::engine(&state, &caller).is_some();
    let app = caller.app;
    let mut live = state.live();
    // Asking about a model doesn't take it in.
    let named = only.as_ref();
    if let Some(found) = named.and_then(|id| live.learn(&app, id, prices::today())) {
        live = Arc::new(found);
    }
    let mut models: BTreeMap<&String, Value> = BTreeMap::new();
    let own_names = live.config.own_model_names;
    for (alias, routes) in granted_routes(&live, &app) {
        if own_names
            && live
                .config
                .pools
                .values()
                .any(|pool| pool.routes.contains_key(alias))
        {
            continue;
        }
        for (route, priced) in &routes {
            let ids = [Some(alias), (!own_names).then_some(&route.model)];
            for id in ids.into_iter().flatten() {
                let entry = models.entry(id).or_insert_with(|| {
                    json!({"id":id,"object":"model","created":0,"owned_by":route.provider.name(),
                        "native_api":native_api(route)})
                });
                let Some(priced) = priced else { continue };
                // What every route behind the name can do.
                for (field, own) in [
                    ("context_tokens", priced.context_tokens),
                    ("max_output_tokens", priced.max_output_tokens),
                ] {
                    if own > 0 {
                        let least = entry.get(field).and_then(Value::as_u64);
                        let least = least.unwrap_or(u64::MAX).min(u64::from(own));
                        entry[field] = json!(least);
                    }
                }
                let prices = json!(priced.prices);
                match entry.get("prices") {
                    None => entry["prices"] = prices,
                    // They depend on the route that a request gets.
                    Some(other) if *other != prices => entry["prices"] = Value::Null,
                    Some(_) => {}
                }
            }
        }
    }
    let is_claude = headers.contains_key("anthropic-version");
    if let Some(id) = only {
        let Some((id, model)) = models.remove_entry(&id) else {
            let api = if is_claude { Api::Messages } else { Api::Chat };
            let message = cannot_use(&live, &app, &id.chars().take(200).collect::<String>());
            return error(api, StatusCode::NOT_FOUND, "model_not_found", &message);
        };
        if is_claude {
            return Json(claude_model(id)).into_response();
        }
        return Json(model).into_response();
    }
    if is_claude {
        // Claude's clients list models too, in a form of their own.
        let ids: Vec<&String> = models.keys().copied().collect();
        let all = ids.iter().map(|id| claude_model(id));
        return Json(json!({"data":all.collect::<Vec<_>>(),"has_more":false,
            "first_id":ids.first(),"last_id":ids.last()}))
        .into_response();
    }
    // The names that somebody chose come before the hundreds that a pattern stands for.
    let many: BTreeSet<&String> = live.patterns.values().flatten().collect();
    let (many, chosen): (Vec<_>, Vec<_>) =
        (models.into_iter()).partition(|(name, _)| many.contains(name));
    let all: Vec<Value> = (chosen.into_iter().chain(many))
        .map(|(_, model)| model)
        .collect();
    let mut list = json!({"object":"list","data":all});
    if searches {
        list["web_search"] = json!(true);
    }
    if own_names {
        // Requests can also name what isn't in the list.
        list["has_other_names"] = json!(true);
    }
    Json(list).into_response()
}

type Granted<'a> = (&'a String, Vec<(&'a RouteSettings, Option<&'a Route>)>);

/// The names that a key can use, each with the routes behind it.
pub(super) fn granted_routes<'a>(live: &'a Live, app: &'a App) -> Vec<Granted<'a>> {
    let config = &live.config;
    let names = config.granted(&app.allowed_routes);
    let each = names.map(|alias| {
        let routes: BTreeSet<&String> = match config.pools.get(alias) {
            Some(pool) => pool.routes.keys().collect(),
            None => [alias].into(),
        };
        let routes = routes.into_iter().filter_map(|name| {
            let priced = live.priced.routes.get(name);
            Some((
                config.routes.get(name)?,
                priced.and_then(|priced| priced.as_ref().ok()),
            ))
        });
        (alias, routes.collect())
    });
    each.collect()
}

/// Answers the addresses that clients of Azure and Anthropic often have in front of a gateway, and
/// says of all others that there is nothing.
pub(super) async fn elsewhere(
    state: Arc<Gateway>,
    method: Method,
    path: &str,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::POST {
        match path {
            "/anthropic/v1/messages" => return serve(state, headers, body, Api::Messages).await,
            "/anthropic/v1/messages/count_tokens" => {
                return count_tokens(State(state), headers, body).await;
            }
            _ => {}
        }
        // The model's name can have slashes.
        let deployment = path.strip_prefix("/openai/deployments/").and_then(|rest| {
            [
                ("/chat/completions", Api::Chat),
                ("/completions", Api::Completions),
                ("/embeddings", Api::Embeddings),
                ("/images/generations", Api::Images),
                ("/audio/speech", Api::Speech),
            ]
            .into_iter()
            .find_map(|(end, api)| Some((rest.strip_suffix(end)?, api)))
        });
        if let Some((model, api)) = deployment {
            // What isn't JSON gets the usual answer to that.
            let body = match serde_json::from_slice::<Value>(&body) {
                Ok(Value::Object(mut fields)) => {
                    let model = model.replace("%2F", "/").replace("%3A", ":");
                    fields.insert("model".into(), json!(model));
                    Bytes::from(Value::Object(fields).to_string())
                }
                _ => body,
            };
            return serve(state, headers, body, api).await;
        }
    }
    error(
        Api::Chat,
        StatusCode::NOT_FOUND,
        "not_found",
        "There is nothing at this address. GET /v1/models lists the models that a key may use.",
    )
}

async fn complete(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some((agent, value)) = a2a::bridge::named(&body) {
        return a2a::bridge::complete(state, headers, agent, value).await;
    }
    serve(state, headers, body, Api::Chat).await
}

async fn completions(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    serve(state, headers, body, Api::Completions).await
}

async fn moderations(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    serve(state, headers, body, Api::Moderations).await
}

async fn responses(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    conversations::create(state, headers, body).await
}

/// Shortens a conversation, as OpenAI does it.
async fn compact(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    let Ok(mut body) = serde_json::from_slice::<Value>(&body) else {
        return serve(state, headers, body, Api::Responses).await;
    };
    if let Some(fields) = body.as_object_mut() {
        fields.insert(super::provider::COMPACT.to_owned(), json!(true));
        fields.shift_remove("stream");
    }
    let body = Bytes::from(body.to_string());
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

async fn ocr(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, body, Api::Ocr).await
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
pub(super) enum Input {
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
    match read_input(request, limit, &mut held).await {
        Ok((fields, files)) => serve(state, headers, Input::Form(fields, files, held), api).await,
        Err(refusal) => refuse(&state, api, &caller, refusal),
    }
}

/// Reads a form or JSON.
pub(super) async fn read_input(
    request: Request,
    limit: usize,
    held: &mut Held,
) -> Result<(Value, Vec<Upload>), Refusal> {
    if !is_form(request.headers()) {
        let body = uploads::read_body(request.into_body(), limit, held).await?;
        let value = serde_json::from_slice(&body)
            .map_err(|_| Refusal::invalid("Expected a form or a JSON request body."))?;
        return Ok((value, Vec::new()));
    }
    let form = Multipart::from_request(request, &())
        .await
        .map_err(|err| Refusal::invalid(err.body_text()))?;
    Ok(uploads::read_form(form, limit, held).await?.joined())
}

pub(super) fn is_form(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("multipart/form-data"))
}

/// Answers and records a body that wasn't accepted.
pub(super) fn refuse(state: &Gateway, api: Api, caller: &Caller, refusal: Refusal) -> Response {
    refuse_noted(state, api, caller, refusal, None)
}

/// The same, with what guardrails found in it.
pub(super) fn refuse_noted(
    state: &Gateway,
    api: Api,
    caller: &Caller,
    refusal: Refusal,
    notes: Option<&Value>,
) -> Response {
    let Refusal {
        status,
        code,
        message,
    } = refusal;
    let watch = Watch::open(state.observer.as_ref(), api, &HeaderMap::new());
    watch.caller(caller);
    watch.guarded(notes);
    let (mut response, id) = reject_with_id(
        &state.ledger,
        &watch,
        api,
        caller,
        None,
        status,
        (code, &message),
    );
    if let (Some(id), Some(notes)) = (id, notes) {
        state.ledger.note_guardrails(&id, notes);
    }
    watch.answered(status);
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    }
    response
}

pub(super) async fn serve(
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
        let (body, used) = match with_prompt(&state, &headers, body, api, &watch).await {
            Ok(ready) => ready,
            Err(refused) => {
                watch.answered(refused.status());
                return refused;
            }
        };
        let with_tools = match &body {
            Input::Json(json) => mcp::rounds::wanted(&state, api, json),
            Input::Form(..) => None,
        };
        let response = match with_tools {
            Some(request) => {
                mcp::rounds::answer(state, headers, request, api, client, &watch).await
            }
            None => run_request(state, headers, body, api, client, &watch).await,
        };
        watch.answered(response.status());
        match used {
            Some(used) => with_header(response, "x-relayorb-prompt", &used),
            None => response,
        }
    };
    tokio::spawn(request)
        .await
        .unwrap_or_else(|_| internal(api))
}

/// One request to a model on behalf of a client that sent another. Without a `watch` of its own,
/// the logs get a new entry for it.
pub(super) async fn one_request(
    state: &Arc<Gateway>,
    headers: &HeaderMap,
    body: Bytes,
    api: Api,
    watch: Option<&Watch>,
) -> Response {
    let (client, _connected) = oneshot::channel();
    let (state, headers, body) = (state.clone(), headers.clone(), Input::Json(body));
    let Some(watch) = watch else {
        let watch = Watch::open(state.observer.as_ref(), api, &headers);
        let response = run_request(state, headers, body, api, client, &watch).await;
        watch.answered(response.status());
        return response;
    };
    run_request(state, headers, body, api, client, watch).await
}

/// Fills in the prompt that a request names, and says which version that was.
async fn with_prompt(
    state: &Gateway,
    headers: &HeaderMap,
    body: Input,
    api: Api,
    watch: &Watch,
) -> Result<(Input, Option<String>), Response> {
    let Input::Json(json) = &body else {
        return Ok((body, None));
    };
    let problem = match prompts::expand(&state.live().prompts, api, json) {
        Ok(None) => return Ok((body, None)),
        Ok(Some(ready)) => return Ok((Input::Json(ready.body), Some(ready.used))),
        Err(err) => format!("{err:#}"),
    };
    // Which prompts there are is only for those who have a key.
    let caller = match state.app(headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => {
            watch.refused("invalid_api_key", "", None);
            return Err(unauthorized(api));
        }
        Err(_) => return Err(internal(api)),
    };
    watch.caller(&caller);
    let status = StatusCode::BAD_REQUEST;
    let problem = ("invalid_prompt", problem.as_str());
    Err(reject(
        &state.ledger,
        watch,
        api,
        &caller,
        None,
        status,
        problem,
    ))
}

/// Forwards a free token count. It spends nothing, so the ledger doesn't record it.
async fn count_tokens(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    count(state, headers, body, Api::Messages).await
}

async fn count_response(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    count(state, headers, body, Api::Responses).await
}

async fn count(state: Arc<Gateway>, headers: HeaderMap, body: Bytes, api: Api) -> Response {
    let caller = match state.app(&headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return unauthorized(api),
        Err(_) => return internal(api),
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return error(
            api,
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "Expected a JSON request body.",
        );
    };
    if ["previous_response_id", "conversation"]
        .iter()
        .any(|field| !value[*field].is_null())
    {
        return error(
            api,
            StatusCode::BAD_REQUEST,
            "unsupported_request",
            "Send the whole conversation as input to count its tokens.",
        );
    }
    // The provider reads the text to count it.
    let live = state.live_for(&caller.app, value["model"].as_str());
    let model = value["model"].as_str().unwrap_or_default().to_owned();
    let checked = match guard_for(&state, &live, &caller, &headers, model, &mut value) {
        Ok(Some(guard)) => guard.request(&mut value).await,
        Ok(None) => Ok(()),
        Err(stop) => Err(stop),
    };
    if let Err(stop) = checked {
        return error(api, stop.status(), stop.code, &stop.message);
    }
    let app = caller.app;
    let config = live.config.clone();
    let tags = caller.tags.into_iter().collect();
    let target = value["model"].as_str().and_then(|model| {
        let mut target = config.target(&app, model)?;
        routing::choose_by_tags(&mut target, &config, &app.tags, &tags).ok()?;
        Some(target)
    });
    let Some(target) = target else {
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
        .find(|route| match api {
            Api::Responses => route.provider == Provider::Openai && route.first_party(),
            _ => route.provider == Provider::Anthropic,
        });
    let Some(route) = route else {
        // Other providers have no such endpoint. Claude Code only needs to know roughly.
        let tokens = translate::count_tokens(&value);
        let mut counted = json!({"input_tokens":tokens});
        if api == Api::Responses {
            counted["object"] = json!("response.input_tokens");
        }
        return Json(counted).into_response();
    };
    match upstream::count_tokens(&state, route, api, value, &headers).await {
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

pub(super) async fn run_request(
    state: Arc<Gateway>,
    headers: HeaderMap,
    body: Input,
    api: Api,
    mut client: oneshot::Sender<()>,
    watch: &Watch,
) -> Response {
    let mut caller = match state.app(&headers).await {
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
    let mut value: Value = value;
    // What guardrails may have to hide isn't for the logs yet.
    let live = state.live_for(&caller.app, value["model"].as_str());
    let has_guards = !live.guards.is_empty();
    if !has_guards {
        watch.request(&value);
    }
    let instead = take_fallbacks(api, &mut value);
    labels::read_body(api, &mut value, &mut caller);
    watch.labels(&caller);
    let wish = labels::read_cache(&headers, &mut value);
    let patience = labels::read_patience(&mut value);
    let tags: BTreeSet<String> = caller.tags.iter().cloned().collect();
    // Every attempt uses the routes and prices from when the request arrived.
    let (config, priced) = (&live.config, &live.priced);
    let model = moderator(api, config, &caller.app, &value)
        .map(String::as_str)
        .or_else(|| value["model"].as_str())
        .filter(|name| !name.is_empty());
    let Some(model) = model else {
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
    let Some(mut target) = config.target(&caller.app, model) else {
        // Clients choose this text, so the ledger keeps only so much of it.
        let asked: String = model.chars().take(200).collect();
        return reject(
            &state.ledger,
            watch,
            api,
            &caller,
            Some((&asked, None)),
            StatusCode::FORBIDDEN,
            ("route_denied", &cannot_use(&live, &caller.app, model)),
        );
    };

    if let Err(asked) = replace_fallbacks(&mut target, config, &caller.app, &instead) {
        return reject(
            &state.ledger,
            watch,
            api,
            &caller,
            Some((&asked, None)),
            StatusCode::FORBIDDEN,
            ("route_denied", &cannot_use(&live, &caller.app, &asked)),
        );
    }

    if let Err(err) = routing::choose_by_tags(&mut target, config, &caller.app.tags, &tags) {
        return reject(
            &state.ledger,
            watch,
            api,
            &caller,
            Some((&model.chars().take(200).collect::<String>(), None)),
            StatusCode::FORBIDDEN,
            ("route_denied", &err.to_string()),
        );
    }

    if let Err(message) = vector_stores::choose(&mut target, &state, config, &caller, &value).await
    {
        return reject(
            &state.ledger,
            watch,
            api,
            &caller,
            None,
            StatusCode::NOT_FOUND,
            ("unsupported_request", &message),
        );
    }

    let asked_for = match api {
        // The route is one that nobody asked for by name.
        Api::Moderations => value["model"].as_str().unwrap_or("omni-moderation-latest"),
        _ => model,
    };
    let asked_for = asked_for.to_owned();
    let (alias, model) = (model.to_owned(), model.chars().take(200).collect());
    let stopped = |stop: Stop, guard: Option<&Guard>| {
        let notes = guard.and_then(Guard::notes);
        watch.guarded(notes.as_ref());
        let status = stop.status();
        let reason = (stop.code, stop.message.as_str());
        let route = Some((alias.as_str(), None));
        let (response, id) =
            reject_with_id(&state.ledger, watch, api, &caller, route, status, reason);
        if let (Some(id), Some(notes)) = (id, notes) {
            state.ledger.note_guardrails(&id, &notes);
        }
        response
    };
    let guard = match guard_for(&state, &live, &caller, &headers, model, &mut value) {
        Ok(guard) => guard,
        Err(stop) => return stopped(stop, None),
    };
    let mut cache_slot = cache_slot(&caller, api, &headers, &value, &wish);
    if let (Some(slot), Some(guard)) = (&mut cache_slot, &guard) {
        // An answer that passed other guardrails isn't good enough.
        slot.key = cache::with(&slot.key, &guard.mark());
    }
    // An answer from a route that this request couldn't use now isn't used.
    let can_use = |route: &str| target.is_primary(route) || target.fallbacks.contains(&route);
    let usable = |entry: &cache::Entry| can_use(&entry.route);
    if let Some(slot) = cache_slot.as_ref().filter(|_| wish.read) {
        let kept = state.cache.get(&slot.key, wish.max_age).await;
        // The logs get it as they would without the cache, and the guardrails find what to hide.
        let mut is_known = true;
        if let Some(guard) = guard
            .as_ref()
            .filter(|_| kept.is_some() && watch.reads_content())
        {
            let mut seen = value.clone();
            is_known = guard.request(&mut seen).await.is_ok();
            if is_known {
                watch.request(&seen);
                watch.guarded(guard.notes().as_ref());
            }
        }
        if let Some(entry) = kept.filter(usable).filter(|_| is_known) {
            let hides = guard.as_deref();
            return serve_cached(&state, config, watch, api, &caller, entry, (None, hides)).await;
        }
    }
    if let Some(guard) = &guard {
        if let Err(stop) = guard.request(&mut value).await {
            return stopped(stop, Some(guard));
        }
        if let Some(failed) = client.is_closed().then(|| internal(api)) {
            return failed;
        }
    }
    if has_guards {
        watch.request(&value);
        watch.guarded(guard.as_ref().and_then(|guard| guard.notes()).as_ref());
    }

    let mut first_id: Option<String> = None;
    // Answers to questions with someone's data in them are about that person only.
    let is_private = guard.as_ref().is_some_and(|guard| guard.has_hidden());
    if let Some(slot) = cache_slot.as_mut().filter(|_| !is_private) {
        let guards = guard.as_ref().map(|guard| guard.mark());
        let mark = format!("{}\n{}", slot.scope, guards.unwrap_or_default());
        let found = similar::question(&state, &live, &caller, api, &value, watch, &mark).await;
        match found {
            similar::Question::None => {}
            similar::Question::Failed(id) => first_id = Some(id),
            similar::Question::Denied(response) => return *response,
            similar::Question::Near(near, least, id) => {
                if wish.read {
                    let kept = state.cache.similar(&near, least, wish.max_age).await;
                    if let Some(entry) = kept.filter(usable) {
                        let id = Some(id);
                        let hides = guard.as_deref();
                        return serve_cached(
                            &state,
                            config,
                            watch,
                            api,
                            &caller,
                            entry,
                            (id, hides),
                        )
                        .await;
                    }
                }
                // The request has counted toward the limits, with what this cost.
                first_id = Some(id);
                slot.near = Some(near);
            }
        }
    }
    let mut spent = 0;
    let mut failure: Option<Response> = None;
    let mut refusal: Option<(&str, &RouteSettings, &'static str, String)> = None;
    // A short budget moves a request to a cheaper route in its pool. Fallbacks are for provider
    // failures, so they wait until one happens. A denial is recorded only once no route fits.
    let mut last_chance = false;
    let mut too_dear: Option<(&str, &RouteSettings)> = None;
    let mut waiting = Vec::new();
    let pool = target.pool;
    let difficulty = pool
        .filter(|pool| !pool.hard_routes.is_empty())
        .map(|_| routing::difficulty(&value));
    let asked = Asked {
        session: pool
            .filter(|pool| pool.session_affinity)
            .and_then(|_| routing::session(&headers, &value))
            .map(|session| format!("{} {session}", caller.name)),
        streams: value["stream"] == true,
        is_hard: difficulty.as_ref().is_some_and(|found| found.is_hard),
        continues: value["previous_response_id"]
            .as_str()
            .and_then(|id| state.stored.route(id)),
        traffic: &state.traffic,
        price: &|name| rough_price(priced, name, &value),
    };
    // Holds the place on the first route until its attempt counts by itself.
    let (names, mut place) = state
        .traffic
        .choose(&target, || state.cooldowns.order(&target, &asked));
    let mut queue = names
        .into_iter()
        .filter_map(|name| Some((name, config.routes.get(name)?)))
        .collect::<VecDeque<_>>();
    // Routes that failed while others of the pool were left: the attempts they had, and when the
    // next one may start.
    let mut tried: BTreeMap<&str, (u32, Instant)> = BTreeMap::new();
    let mut unaffordable: Option<String> = None;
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
                let code = match live.keyless.contains(alias) {
                    true => "missing_provider_key",
                    false => "unpriced_request",
                };
                refusal.get_or_insert((alias, settings, code, message.clone()));
                continue;
            }
            None => continue,
        };
        let bridge = translate::bridge_key(api, &value, route);
        let bridged = || state.bridged.lock().unwrap_or_else(PoisonError::into_inner);
        let is_bridged = bridge.as_ref().is_some_and(|key| bridged().contains(key))
            || api == Api::Chat && translate::searches(&value, route);
        let unsampled = || {
            let known = state.unsampled.lock();
            known.unwrap_or_else(PoisonError::into_inner)
        };
        let mut body = value.clone();
        extras::apply_defaults(api, &mut body, route);
        if let Some(fields) = body.as_object_mut().filter(|_| api == Api::Chat) {
            let known = unsampled();
            for field in translate::HARMLESS {
                if known.contains(&translate::setting_key(&value, route, field)) {
                    fields.remove(field);
                }
            }
        }
        let prepared = if is_bridged {
            translate::prepare_bridged(api, body, route)
        } else {
            media_requests::prepare(api, body, &files, route)
        };
        let prepared = prepared
            .map_err(|err| ("unsupported_request", err.to_string()))
            .and_then(|prepared| {
                let tiered = route.at_tier(&prepared.body["service_tier"]);
                match most(route, tiered.as_ref(), prepared.demand) {
                    Some(cost) => Ok((prepared, tiered, cost)),
                    None => Err((
                        "unpriced_request",
                        "Cannot reserve a reliable upper cost for this request.".to_owned(),
                    )),
                }
            });
        let (prepared, tiered, reserve) = match prepared {
            Ok(prepared) => prepared,
            // Another route may be able to express this request.
            Err((code, message)) => {
                refusal.get_or_insert((alias, settings, code, message));
                continue;
            }
        };
        let mut prepared = prepared;
        // The answer of a fallback has the name of the model that wrote it.
        let shown = match target.is_primary(alias) {
            true => &asked_for,
            false => config.public_name(alias),
        };
        prepared.shown_as = config.own_model_names.then(|| shown.to_owned());
        let left_out = (!api.is_media())
            .then(|| translate::left_out(&value, &prepared.body))
            .flatten();
        let retries = patience.retries.unwrap_or(route.retries);
        let (first_attempt, ready) = tried.get(alias).copied().unzip();
        let first_attempt = first_attempt.unwrap_or(0);
        if let Some(ready) = ready {
            tokio::select! {
                _ = client.closed() => {}
                _ = tokio::time::sleep_until(ready.into()) => {}
            }
        }
        for attempt in first_attempt..=retries {
            if let Some(failed) = failure.take_if(|_| client.is_closed()) {
                return failed;
            }
            // Every attempt reserves its own funds, so a retry can't exceed the budget.
            let is_last = last_chance && failure.is_none();
            // Another route can take over from the one that failed, if the budget covers it.
            let takes_over = failure.is_some() && attempt == 0;
            // Nobody asked for an answer as long as the route allows, so what the budget still
            // covers will do.
            let ends_here = takes_over && queue.is_empty() && waiting.is_empty();
            let least = prepared.shortest().filter(|_| is_last || ends_here);
            let least = least.and_then(|demand| most(route, tiered.as_ref(), demand));
            let mut left_out = left_out.clone();
            let began = Instant::now();
            let mut pause = Duration::from_millis(25);
            let mut waits = is_last || ends_here;
            let admission = loop {
                waits &= began.elapsed() < MAX_BUDGET_WAIT && !client.is_closed();
                let claim = Claim {
                    retry_of: first_id.clone(),
                    alias: alias.to_owned(),
                    served: Served::by(route.settings(), api),
                    reserve,
                    record_shortfall: is_last && !waits,
                    least,
                };
                match admit(&state.ledger, &caller, claim).await {
                    // What others hold comes back when they are done, mostly.
                    Ok(Admission::Held(..)) if waits => {
                        tokio::select! {
                            _ = client.closed() => {}
                            _ = tokio::time::sleep(pause) => {}
                        }
                        pause = (pause * 2).min(Duration::from_millis(400));
                    }
                    // The next time it's written down.
                    Ok(Admission::OverBudget(..)) if waits => waits = false,
                    other => break other,
                }
            };
            let grant = match admission {
                Ok(Admission::Accepted(grant)) => grant,
                // A cheaper fallback may still fit, so keep the provider's error and move on.
                Ok(Admission::OverBudget(_, message, Some(_)) | Admission::Held(_, message))
                    if failure.is_some() =>
                {
                    if takes_over {
                        unaffordable = Some(message);
                    }
                    break;
                }
                // It has only used up its requests of this minute.
                Ok(Admission::OverBudget(..)) if failure.is_some() => break,
                Ok(Admission::OverBudget(..) | Admission::Held(..)) if !last_chance => {
                    if too_dear.is_none_or(|(name, _)| !target.is_primary(name)) {
                        too_dear = Some((alias, settings));
                    }
                    break;
                }
                // Others took the place of this request while it waited to try again.
                Ok(Admission::RateLimited(..)) if failure.is_some() => break,
                Ok(limited) => return denial(watch, api, alias, limited),
                Err(_) => return failure.unwrap_or_else(|| internal(api)),
            };
            unaffordable = None;
            let id = grant.id.clone();
            let mut reserve = reserve;
            let mut shorter = None;
            if grant.reserve < reserve {
                reserve = grant.reserve;
                shorter = prepared.within(|demand| {
                    most(route, tiered.as_ref(), demand).is_some_and(|cost| cost <= reserve)
                });
            }
            if shorter.as_ref().is_some_and(|it| it.is_without_search) {
                let others = left_out.map(|others| format!("{others}, "));
                left_out = Some(others.unwrap_or_default() + "web_search");
            }
            let prepared = shorter.as_ref().unwrap_or(&prepared);
            if let Some(notes) = guard.as_ref().and_then(|guard| guard.notes()) {
                state.ledger.note_guardrails(&id, &notes);
            }
            let room = grant.room;
            first_id.get_or_insert_with(|| id.clone());
            let mut served = tiered.as_ref().unwrap_or(route).clone();
            served.give_up_after(patience.seconds);
            let charge = Charge::new(
                state.ledger.clone(),
                grant,
                served,
                reserve,
                prepared.demand,
                watch.attempt(&id, alias, route, reserve),
            )
            .or_standard(tiered.as_ref().map(|_| route.prices.clone()))
            .on(alias, &state.traffic);
            drop(place.take());
            let (paid, began) = (charge.paid(), charge.started);
            // An answer without the search isn't the one that others ask for.
            let slot = cache_slot
                .clone()
                .filter(|_| !prepared.is_without_search)
                .map(|slot| slot.for_route(alias, left_out.clone()));
            let attempted = upstream::attempt(
                &state,
                &headers,
                api,
                prepared,
                &files,
                charge,
                slot,
                guard.as_ref(),
            )
            .await;
            if let Some(key) = bridge
                .clone()
                .filter(|_| attempted.needs_bridge && !is_bridged)
            {
                // The provider refused it before running anything, so the same route starts over.
                bridged().insert(key);
                queue.push_front((alias, settings));
                break;
            }
            if let Some(field) = attempted.unwanted {
                // Refused before it ran, too. Only a field that was still there starts it over.
                if unsampled().insert(translate::setting_key(&value, route, field)) {
                    queue.push_front((alias, settings));
                    break;
                }
            }
            let response = with_route(with_request_id(attempted.response, &id), alias);
            let mut response = with_room(with_left_out(response, left_out.as_deref()), room);
            if let Some(cost) = paid.get() {
                spent += cost;
                response = with_cost(response, spent);
            }
            if let Some(difficulty) = &difficulty {
                response = with_header(response, "x-relayorb-difficulty", &difficulty.describe());
            }
            // A route that let a client wait for nothing isn't a fast one.
            let ran_out = patience
                .seconds
                .is_some_and(|most| began.elapsed() >= Duration::from_secs(most.into()));
            if ran_out && attempted.retry.as_ref().is_some_and(|it| !it.cool_down) {
                state
                    .traffic
                    .answered(alias, prepared.stream, began.elapsed());
            }
            if response.status() == StatusCode::NOT_FOUND {
                state.forget(alias);
            }
            let Some(retry) = attempted.retry else {
                if response.status().is_success() {
                    state.cooldowns.clear(alias);
                    state
                        .traffic
                        .answered(alias, prepared.stream, began.elapsed());
                    if let Some(mirror) = target.mirror.filter(|mirror| mirror.route != alias) {
                        let copy = Copy {
                            headers,
                            value,
                            api,
                            caller: caller.clone(),
                            first_id: first_id.clone().unwrap_or(id),
                            guard: guard.clone(),
                        };
                        copy.send(&state, &live, mirror);
                    }
                }
                return response;
            };
            // When some other route only wanted a pause, that is what the client should know.
            let says_more = failure.as_ref().is_some_and(|before| {
                before.status() == StatusCode::TOO_MANY_REQUESTS
                    && response.status().is_server_error()
            });
            if !says_more {
                failure = Some(response);
            }
            let wait = retry
                .after
                .unwrap_or(Duration::from_millis(500 * (1 << attempt)));
            // Another route of the pool is a better bet than the same one after a pause.
            let has_others = queue
                .front()
                .is_some_and(|(name, _)| target.is_primary(name));
            if attempt < retries && retry.same_route && wait <= MAX_RETRY_WAIT && has_others {
                tried.insert(alias, (attempt + 1, Instant::now() + wait));
                let others = queue.iter().filter(|(name, _)| target.is_primary(name));
                queue.insert(others.count(), (alias, settings));
                let too_many = || match route.allowed_failures {
                    0 => state.cooldowns.failed_again(alias, retries),
                    allowed => state.cooldowns.too_many(alias, allowed),
                };
                if retry.cool_down && too_many() {
                    let cooldown = Duration::from_secs(route.cooldown_seconds.into());
                    state.cooldowns.start(alias, cooldown);
                }
                break;
            }
            if attempt == retries || !retry.same_route || wait > MAX_RETRY_WAIT {
                // A provider that names a pause gets it.
                let ends = retry.cool_down
                    && (retry.after.is_some()
                        || state.cooldowns.too_many(alias, route.allowed_failures));
                if ends {
                    let cooldown = Duration::from_secs(route.cooldown_seconds.into());
                    let wanted = retry.after.unwrap_or_default().min(MAX_COOLDOWN);
                    state.cooldowns.start(alias, cooldown.max(wanted));
                }
                break;
            }
            // Each attempt counts, not only the last one of a request.
            if retry.cool_down
                && route.allowed_failures > 0
                && state.cooldowns.too_many(alias, route.allowed_failures)
            {
                let cooldown = Duration::from_secs(route.cooldown_seconds.into());
                state.cooldowns.start(alias, cooldown);
                // Without another route, trying again is all that is left.
                if !queue.is_empty() || !waiting.is_empty() {
                    break;
                }
            }
            tokio::select! {
                _ = client.closed() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }
    match (failure, refusal) {
        (Some(failed), _) if failed.status().is_server_error() => match unaffordable {
            // Trying again won't help until the budget has room for the other model.
            Some(message) => {
                let message = format!(
                    "The model provider failed, and the budget doesn't cover another model. {message}"
                );
                let refused = error(api, StatusCode::PAYMENT_REQUIRED, "over_budget", &message);
                match first_id {
                    Some(id) => with_request_id(refused, &id),
                    None => refused,
                }
            }
            None => failed,
        },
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

/// Takes out the names of the guardrails that a request asks for.
pub(super) fn take_guardrails(value: &mut Value) -> Vec<String> {
    let asked = value
        .as_object_mut()
        .and_then(|fields| fields.shift_remove("guardrails"));
    let inside = value
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .and_then(|fields| fields.shift_remove("guardrails"));
    let lists = [asked, inside];
    let names = lists.iter().flatten().filter_map(Value::as_array).flatten();
    names
        .filter_map(|name| Some(name.as_str()?.to_owned()))
        .collect()
}

/// The guardrails for a request: those for everyone, and those that its key, its team, its user or
/// the request itself names.
pub(super) fn guard_for(
    state: &Gateway,
    live: &Live,
    caller: &Caller,
    headers: &HeaderMap,
    model: String,
    value: &mut Value,
) -> Result<Option<Arc<Guard>>, Stop> {
    let mut named = caller.guardrails.clone();
    named.extend(take_guardrails(value));
    let who = Who {
        key: caller.name.clone(),
        team: caller.app.team.clone(),
        user: caller.app.user.clone(),
        model,
        id: uuid::Uuid::now_v7().to_string(),
    };
    let secret = sent_key(headers).unwrap_or_default();
    live.guards.choose(&named, &state.client, secret, who)
}

/// Refuses what guardrails can't read, for callers whose requests they should check.
pub(super) fn check_unread(
    state: &Gateway,
    live: &Live,
    caller: &Caller,
    what: &str,
) -> Result<(), Stop> {
    let headers = HeaderMap::new();
    match guard_for(
        state,
        live,
        caller,
        &headers,
        String::new(),
        &mut Value::Null,
    )? {
        Some(guard) => guard.unread(what),
        None => Ok(()),
    }
}

/// What a request would cost with a short answer, for comparing routes. One without a price goes
/// last.
fn rough_price(priced: &Priced, route: &str, value: &Value) -> i64 {
    let Some(Ok(route)) = priced.routes.get(route) else {
        return i64::MAX;
    };
    let limit = ["max_completion_tokens", "max_tokens", "max_output_tokens"]
        .iter()
        .find_map(|field| value[*field].as_u64());
    let usage = config::Usage {
        input: value.to_string().len() as u64 / 4,
        output: limit.unwrap_or(500).min(500),
        ..config::Usage::default()
    };
    route.prices.cost(usage).unwrap_or(i64::MAX)
}

/// A request that another route gets too, so that its answers can be compared in the logs.
struct Copy {
    headers: HeaderMap,
    value: Value,
    api: Api,
    caller: Caller,
    first_id: String,
    guard: Option<Arc<Guard>>,
}

impl Copy {
    /// Sends it if this one is among the share to mirror. Nobody waits for it, and what goes
    /// wrong there shows only in the ledger and the logs.
    fn send(self, state: &Arc<Gateway>, live: &Arc<Live>, mirror: &config::Mirror) {
        // The top bits of a version 4 UUID are uniformly random.
        let point = (uuid::Uuid::new_v4().as_u128() >> 80) % 100;
        if self.api.is_media() || point >= mirror.percent.into() {
            return;
        }
        let (state, live, alias) = (state.clone(), live.clone(), mirror.route.clone());
        tokio::spawn(async move { self.run(&state, &live, &alias).await });
    }

    async fn run(mut self, state: &Arc<Gateway>, live: &Live, alias: &str) -> Option<()> {
        let route = live.priced.routes.get(alias)?.as_ref().ok()?;
        self.value["stream"] = json!(false);
        self.value.as_object_mut()?.shift_remove("stream_options");
        // Only the first route has the conversation that this one continues, or its files.
        if !vector_stores::named(&self.value).is_empty()
            || !self.value["previous_response_id"].is_null()
            || !self.value["conversation"].is_null()
        {
            return None;
        }
        extras::apply_defaults(self.api, &mut self.value, route);
        // Nobody waits, so the usual tier will do.
        self.value.as_object_mut()?.shift_remove("service_tier");
        let body = self.value.clone();
        let prepared = media_requests::prepare(self.api, body, &[], route).ok()?;
        let reserve = route.prices.reserve(prepared.demand).ok()?;
        // It counts as part of the first request, except toward the budget.
        let claim = Claim {
            retry_of: Some(self.first_id),
            alias: alias.to_owned(),
            served: route.settings().into(),
            reserve,
            record_shortfall: false,
            least: None,
        };
        let Ok(Admission::Accepted(grant)) = admit(&state.ledger, &self.caller, claim).await else {
            return None;
        };
        let watch = Watch::open(state.observer.as_ref(), self.api, &self.headers);
        watch.caller(&self.caller);
        watch.request(&self.value);
        let observed = watch.attempt(&grant.id, alias, route, reserve);
        let charge = Charge::new(
            state.ledger.clone(),
            grant,
            route.clone(),
            reserve,
            prepared.demand,
            observed,
        )
        .on(alias, &state.traffic);
        let (headers, api) = (&self.headers, self.api);
        let attempted = upstream::attempt(
            state,
            headers,
            api,
            &prepared,
            &[],
            charge,
            None,
            self.guard.as_ref(),
        )
        .await;
        watch.answered(attempted.response.status());
        Some(())
    }
}

/// The route for a check of a text that names none. Clients name OpenAI's model for it, or no
/// model, and any route to OpenAI will do.
fn moderator<'a>(api: Api, config: &'a Config, app: &'a App, value: &Value) -> Option<&'a String> {
    let named = value["model"].as_str().unwrap_or_default();
    if api != Api::Moderations
        || config.target(app, named).is_some()
        || !(named.is_empty() || named.contains("moderation"))
    {
        return None;
    }
    config.granted(&app.allowed_routes).find(|name| {
        config
            .routes
            .get(*name)
            .is_some_and(|route| route.provider == Provider::Openai && route.first_party())
    })
}

/// Takes the names of other models from a request, which RelayOrb tries itself. Anthropic has a
/// field of that name too, with objects in it.
fn take_fallbacks(api: Api, value: &mut Value) -> Vec<String> {
    let name = |item: &Value| match item {
        Value::String(name) => Some(name.clone()),
        Value::Object(fields) if api != Api::Messages && fields.len() == 1 => {
            item["model"].as_str().map(str::to_owned)
        }
        _ => None,
    };
    let listed = value["fallbacks"].as_array();
    let Some(names) = listed.and_then(|list| list.iter().map(name).collect()) else {
        return Vec::new();
    };
    if let Some(fields) = value.as_object_mut() {
        fields.shift_remove("fallbacks");
    }
    names
}

/// Uses the client's fallbacks in place of the configured ones. Fails with the first that its key
/// can't use.
fn replace_fallbacks<'a>(
    target: &mut Target<'a>,
    config: &'a Config,
    app: &'a App,
    names: &[String],
) -> Result<(), String> {
    let mut fallbacks: Vec<&str> = Vec::new();
    for name in names {
        let found = config
            .target(app, name)
            .ok_or_else(|| name.chars().take(200).collect::<String>())?;
        for (route, _) in found.primary {
            if !target.is_primary(route) && !fallbacks.contains(&route) {
                fallbacks.push(route);
            }
        }
    }
    if !names.is_empty() {
        target.fallbacks = fallbacks;
    }
    Ok(())
}

pub(super) async fn admit(ledger: &Ledger, caller: &Caller, claim: Claim) -> Result<Admission> {
    ledger.admit(caller, claim).await.inspect_err(|err| {
        complain(&format!("{err:#}"));
    })
}

pub(super) fn denial(watch: &Watch, api: Api, alias: &str, admission: Admission) -> Response {
    match &admission {
        Admission::Revoked | Admission::Accepted(_) => {
            // The ledger has no row for this, so nothing gave it an ID.
            let id = uuid::Uuid::now_v7().to_string();
            watch.refused("invalid_api_key", &id, Some(alias));
        }
        Admission::Held(id, _) => watch.refused("over_budget", id, Some(alias)),
        Admission::OverBudget(id, _, budget) => {
            watch.refused("over_budget", id, Some(alias));
            watch.over_budget(budget.clone());
        }
        Admission::RateLimited(id, _) => watch.refused("rate_limited", id, Some(alias)),
        Admission::Blocked(id, _) => watch.refused("blocked", id, Some(alias)),
        Admission::Stopped(id, _) => watch.refused("chain_limit", id, Some(alias)),
    }
    match admission {
        Admission::Revoked | Admission::Accepted(_) => unauthorized(api),
        Admission::Blocked(id, message) => with_request_id(
            error(api, StatusCode::FORBIDDEN, "customer_blocked", &message),
            &id,
        ),
        // Clients try a 429 again, and here that would never help.
        Admission::Stopped(id, message) => with_request_id(
            error(api, StatusCode::FORBIDDEN, "chain_limit", &message),
            &id,
        ),
        Admission::OverBudget(id, message, _) | Admission::Held(id, message) => with_request_id(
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
    wish: &Wish,
) -> Option<CacheSlot> {
    // A request can ask for the cache itself, because it only ever gets answers of its own key.
    let own = match app.cache_ttl_seconds {
        0 if wish.asked => labels::USUAL_TTL,
        own => own,
    };
    let ttl = wish.ttl.unwrap_or(own);
    let ttl = ttl.min(labels::LONGEST_TTL);
    let bypass = !wish.read && !wish.keep;
    // A conversation changes on the provider's side with every request.
    if ttl == 0 || api.is_media() || bypass || !value["conversation"].is_null() {
        return None;
    }
    let beta = headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    let owner = match &wish.namespace {
        // No name can have a line break, so this is nobody else's.
        Some(namespace) => format!("{name}\n{namespace}"),
        None => name.clone(),
    };
    Some(CacheSlot {
        key: cache::key(&owner, api, &beta, value),
        scope: format!("{owner}\n{beta}"),
        ttl: Duration::from_secs(ttl.into()),
        route: String::new(),
        left_out: None,
        near: None,
        keep: wish.keep,
    })
}

/// Says which models an app can use instead of the one it asked for.
fn cannot_use(live: &Live, app: &App, model: &str) -> String {
    let config = &live.config;
    const MOST: usize = 10;
    let names: BTreeSet<&str> = config
        .granted(&app.allowed_routes)
        .map(String::as_str)
        .collect();
    let near = providers::nearest(model, names.iter().copied());
    let mut patterns = live.patterns.keys();
    let pattern = patterns.find(|pattern| config::matched(pattern, model).is_some());
    // Without leave to use it, the price isn't what stands in the way.
    let pattern = pattern.filter(|_| config::includes(&app.allowed_routes, model));
    let mut text = match pattern {
        Some(_) => format!("RelayOrb knows no price for a model named {model}."),
        None => format!("This key cannot use the model or route {model}."),
    };
    if names.is_empty() {
        text += " No model is set up for it.";
    } else if names.len() <= MOST {
        let names: Vec<&str> = names.into_iter().collect();
        text += &format!(" It can use: {}.", names.join(", "));
    } else {
        if !near.is_empty() && pattern.is_none() {
            text += &format!(" Did you mean {}?", near.join(" or "));
        }
        text += " GET /v1/models lists the ones it can use.";
    }
    if let Some(pattern) = pattern {
        text += &format!(
            " {pattern} covers the models whose price is known. An admin can add a route for this \
             one, with its price, or set `unlisted` on {pattern} to take them all."
        );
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
    // The request that found an answer to a similar question, which has counted already, and what
    // is hidden from logs.
    (asked, guard): (Option<String>, Option<&Guard>),
) -> Response {
    let Some(route) = config.routes.get(&entry.route) else {
        return internal(api);
    };
    let is_similar = asked.is_some();
    let claim = Claim {
        retry_of: asked,
        alias: entry.route.clone(),
        served: route.into(),
        reserve: 0,
        record_shortfall: true,
        least: None,
    };
    let (id, room) = match admit(&state.ledger, caller, claim).await {
        Ok(Admission::Accepted(grant)) => (grant.id, grant.room),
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
    observed.answered(|answer| match guard {
        Some(guard) => {
            let body = String::from_utf8_lossy(&entry.body);
            answer.read_cached(guard.hide_again(&body).as_bytes());
        }
        None => answer.read_cached(&entry.body),
    });
    observed.settled("cached", None, 0);
    let body = match api {
        Api::Responses => conversations::with_new_id(entry.body),
        _ => entry.body,
    };
    let mut response = Response::new(Body::from(body));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, entry.content_type);
    let found = if is_similar { "similar" } else { "hit" };
    headers.insert("x-relayorb-cache", HeaderValue::from_static(found));
    let response = with_route(with_request_id(response, &id), &entry.route);
    let response = with_cost(response, 0);
    with_room(with_left_out(response, entry.left_out.as_deref()), room)
}

/// Says how much of the limits per minute is left, under the names that OpenAI uses.
fn with_room(mut response: Response, room: Headroom) -> Response {
    for (limit, names) in [
        (
            room.requests,
            [
                "x-ratelimit-limit-requests",
                "x-ratelimit-remaining-requests",
                "x-ratelimit-reset-requests",
            ],
        ),
        (
            room.tokens,
            [
                "x-ratelimit-limit-tokens",
                "x-ratelimit-remaining-tokens",
                "x-ratelimit-reset-tokens",
            ],
        ),
    ] {
        if let Some((limit, left)) = limit {
            response = with_header(response, names[0], &limit.to_string());
            response = with_header(response, names[1], &left.to_string());
            // The window slides, so all of it is free again a minute after the last request.
            response = with_header(response, names[2], "60s");
        }
    }
    response
}

pub(super) fn with_request_id(response: Response, id: &str) -> Response {
    with_header(response, "x-relayorb-request-id", id)
}

pub(super) fn with_route(response: Response, alias: &str) -> Response {
    with_header(response, "x-relayorb-route", alias)
}

/// Says what a request cost, over all attempts. A stream begins before that is known.
pub(super) fn with_cost(response: Response, micros: i64) -> Response {
    with_header(response, "x-relayorb-cost-micros", &micros.to_string())
}

/// Names the settings that the model doesn't take.
fn with_left_out(response: Response, fields: Option<&str>) -> Response {
    match fields {
        Some(fields) => with_header(response, "x-relayorb-left-out", fields),
        None => response,
    }
}

pub(super) fn with_header(mut response: Response, name: &'static str, value: &str) -> Response {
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
        complain(&format!("ledger operation failed: {err:#}"));
    }
    result
}

pub(super) fn unauthorized(api: Api) -> Response {
    let mut response = error(
        api,
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "Supply a valid RelayOrb app key in the Authorization or x-api-key header. This one is \
         missing, unknown or blocked. The pass of an agent works only while its call runs.",
    );
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

pub(super) fn internal(api: Api) -> Response {
    error(
        api,
        StatusCode::SERVICE_UNAVAILABLE,
        "ledger_error",
        "RelayOrb can't reach its ledger now, so nothing can be sent. Try again soon.",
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
    reject_with_id(
        ledger,
        watch,
        api,
        caller,
        selection,
        status,
        (code, message),
    )
    .0
}

fn reject_with_id(
    ledger: &Ledger,
    watch: &Watch,
    api: Api,
    caller: &Caller,
    selection: Option<(&str, Option<&RouteSettings>)>,
    status: StatusCode,
    (code, message): (&'static str, &str),
) -> (Response, Option<String>) {
    let named = selection.map(|(alias, route)| (alias, route.map(Into::into)));
    let Ok(id) = ledger.reject(caller, code, named) else {
        return (internal(api), None);
    };
    watch.refused(code, &id, selection.map(|(alias, _)| alias));
    let response = with_request_id(error(api, status, code, message), &id);
    (response, Some(id))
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
        Api::Gemini => gemini::error_body(status, code, message),
        _ => json!({"error":{"code":code,"type":code,"message":message}}),
    };
    (status, Json(body)).into_response()
}

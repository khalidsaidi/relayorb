//! Batches for OpenAI, Azure OpenAI and Anthropic. The most that all requests in a batch can cost
//! is held in the ledger before the batch is submitted. The hold lasts until the provider has
//! finished, however long that takes and however often the gateway restarts, and then becomes the
//! cost of the usage in the results.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use crate::gateway::guard::Stop;
use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};

use super::{
    config::{
        micros, Api, CacheWrites, Demand, Provider, Route, RouteSettings, Usage, Wire, MOST_TAGS,
    },
    db::{args, Db},
    extras,
    files::{self, batch_api, each_line, pass_on_lines, StoredFile},
    http::{
        admit, database, denial, error, guard_for, internal, refuse, refuse_noted, unauthorized,
        unlimited, with_request_id, Gateway,
    },
    labels,
    ledger::{self, Admission, Caller, Claim, Finish, Ledger},
    live::Live,
    media::MediaUnits,
    media_requests,
    observe::Watch,
    people::{self, Customer, Whole},
    provider, routing,
    uploads::{self, Refusal, MIB},
    upstream::{self, SendError},
};
use crate::store::now_ms;

const MESSAGES: &str = "/v1/messages";
/// Anthropic takes 256 MB. The checked copy needs as much memory again.
const MAX_BODY: usize = 128 * MIB;
/// One line of results can hold several images.
const MAX_LINE: usize = 128 * MIB;
/// How often the gateway asks a provider about each batch.
const INTERVAL_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/batches", get(list).post(create))
        .route("/batches/{id}", get(retrieve))
        .route("/batches/{id}/cancel", post(cancel))
        .route(
            "/messages/batches",
            unlimited(get(list_messages).post(create_messages)),
        )
        .route(
            "/messages/batches/{id}",
            get(retrieve_messages).delete(remove_messages),
        )
        .route("/messages/batches/{id}/cancel", post(cancel_messages))
        .route("/messages/batches/{id}/results", get(results_messages))
}

/// How many requests of a batch are parsed before they are checked.
pub const AT_A_TIME: usize = 64;

/// Checks and prices the requests of a batch, which all go to one route.
pub struct Checker {
    state: Arc<Gateway>,
    caller: Caller,
    headers: HeaderMap,
    /// The model that the client named, and the route that serves it.
    chosen: Option<(String, String, Route)>,
    /// The tags of the request before, which the route suits.
    tags: Vec<String>,
    said: Said,
    /// The files its requests name, which the key may read.
    files: BTreeSet<String>,
    /// In millionths of a micro.
    reserve: i128,
    /// What the guardrails did to its requests.
    notes: std::sync::Mutex<Vec<Value>>,
    /// The requests that they objected to.
    stops: Vec<(String, Stop)>,
}

/// One request of a batch, and whom it's for.
pub struct Ask {
    body: Value,
    caller: Caller,
}

impl Checker {
    pub fn new(state: Arc<Gateway>, caller: Caller, headers: HeaderMap) -> Self {
        Self {
            state,
            caller,
            headers,
            chosen: None,
            tags: Vec::new(),
            said: Said::default(),
            files: BTreeSet::new(),
            reserve: 0,
            notes: std::sync::Mutex::default(),
            stops: Vec::new(),
        }
    }

    /// What the guardrails did to all requests together.
    pub fn notes(&self) -> Option<Value> {
        let mut all: BTreeMap<(String, String), BTreeMap<String, u64>> = BTreeMap::new();
        let notes = self.notes.lock();
        let notes = notes.unwrap_or_else(std::sync::PoisonError::into_inner);
        for note in notes.iter().flat_map(|notes| notes.as_array()).flatten() {
            let part = |name: &str| note[name].as_str().unwrap_or_default().to_owned();
            let found = all.entry((part("guardrail"), part("action"))).or_default();
            for (kind, times) in note["found"].as_object().into_iter().flatten() {
                *found.entry(kind.clone()).or_default() += times.as_u64().unwrap_or(0);
            }
        }
        (!all.is_empty()).then(|| {
            all.iter()
                .map(|((name, action), found)| {
                    json!({"guardrail":name,"action":action,"found":found})
                })
                .collect()
        })
    }

    /// Runs the guardrails on some requests at once, because the services they ask can be slow.
    /// Needs a thread that may block.
    pub fn guard(&self, asks: Vec<Ask>) -> Vec<Result<Ask>> {
        const AT_ONCE: usize = 16;
        let live = self.state.live();
        if live.guards.is_empty() {
            return asks.into_iter().map(Ok).collect();
        }
        let checks = futures_util::stream::iter(asks)
            .map(|ask| self.guarded(&live, ask))
            .buffered(AT_ONCE)
            .collect();
        tokio::runtime::Handle::current().block_on(checks)
    }

    /// Remembers what a guardrail objected to, and goes on to find the rest.
    pub fn passed(&mut self, ask: Result<Ask>, place: impl Fn() -> String) -> Result<Option<Ask>> {
        let err = match ask {
            Ok(ask) => return Ok(Some(ask)),
            Err(err) => err,
        };
        match err.downcast::<Stop>() {
            Ok(stop) if stop.code == "guardrail_blocked" => {
                self.stops.push((place(), stop));
                Ok(None)
            }
            Ok(stop) => Err(stop.into()),
            Err(err) => Err(err.context(place())),
        }
    }

    /// Refuses the batch if a guardrail objected to any of it.
    pub fn settle(&self) -> Result<()> {
        match self.stops.first() {
            None => Ok(()),
            Some((_, stop)) => {
                const SHOWN: usize = 50;
                let shown = &self.stops[..self.stops.len().min(SHOWN)];
                Err(Stop {
                    code: stop.code,
                    message: Self::objections(shown, self.stops.len() - shown.len()),
                }
                .into())
            }
        }
    }

    /// Answers and records a batch that isn't accepted.
    pub fn refuse(&self, api: Api, caller: &Caller, err: anyhow::Error) -> Response {
        let refusal = match err.downcast::<Stop>() {
            Ok(stop) => Refusal {
                status: stop.status(),
                code: stop.code,
                message: stop.message,
            },
            Err(err) => Refusal::invalid(format!("{err:#}")),
        };
        refuse_noted(&self.state, api, caller, refusal, self.notes().as_ref())
    }

    /// Tells the client everything that guardrails objected to, so that one more try is enough.
    fn objections(stops: &[(String, Stop)], more: usize) -> String {
        let (first, stop) = &stops[0];
        let mut message = format!("{first}: {}", stop.message);
        if stops.len() > 1 {
            let others: Vec<&str> = stops[1..].iter().map(|(place, _)| place.as_str()).collect();
            message += &format!(" Guardrails also stopped {}", others.join(", "));
            message += &match more {
                0 => ".".to_owned(),
                more => format!(" and {more} more."),
            };
        }
        format!("{message} Nothing was sent.")
    }

    async fn guarded(&self, live: &Live, mut ask: Ask) -> Result<Ask> {
        let body = &mut ask.body;
        let model = body["model"].as_str().unwrap_or_default().to_owned();
        let guard = guard_for(&self.state, live, &self.caller, &self.headers, model, body);
        if let Some(guard) = guard? {
            let checked = guard.request(body).await;
            if let Some(notes) = guard.notes() {
                let all = self.notes.lock();
                all.unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(notes);
            }
            checked?;
        }
        Ok(ask)
    }

    /// Reads whom a request is for, before a guardrail can hide it.
    pub fn asks(&self, api: Api, mut body: Value) -> Ask {
        let mut caller = Caller {
            customer: self.caller.customer.clone(),
            tags: self.caller.tags.clone(),
            ..Caller::default()
        };
        labels::read_body(api, &mut body, &mut caller);
        Ask { body, caller }
    }

    /// Adds the highest cost of one request, and returns its body as the provider will get it.
    pub fn check(&mut self, api: Api, ask: Ask) -> Result<Value> {
        let Ask { body, caller: asks } = ask;
        let model = body["model"].as_str().context("choose a model")?;
        match &self.chosen {
            None => {
                let (alias, route) = self.choose(api, model, &asks.tags)?;
                self.chosen = Some((model.to_owned(), alias, route));
            }
            Some((named, alias, _)) if named == model && self.tags != asks.tags => ensure!(
                self.choose(api, model, &asks.tags)?.0 == *alias,
                "the tags of its requests need different routes, so send them in batches of their own"
            ),
            Some(_) => {}
        }
        self.said.customers.extend(asks.customer);
        self.said.tags.extend(asks.tags.iter().cloned());
        self.tags = asks.tags;
        ensure!(
            self.said.tags.len() <= MOST_TAGS,
            "the requests of a batch can have {MOST_TAGS} different tags together"
        );
        let (named, _, route) = self.chosen.as_ref().context("choose a model")?;
        ensure!(
            named == model,
            "all requests in a batch must use the same model"
        );
        ensure!(
            super::vector_stores::named(&body).is_empty(),
            "a batch can't search vector stores"
        );
        for id in super::vector_stores::files_named(&body) {
            if self.files.contains(&id) {
                continue;
            }
            let owner = files::owned(&self.state.ledger, &id)?;
            // One that was uploaded without the gateway is between its owner and the provider.
            if let Some((app, settings)) = owner {
                ensure!(app == self.caller.name, "this key has no file {id:?}");
                ensure!(
                    super::vector_stores::account(&settings)
                        == super::vector_stores::account(route),
                    "the file {id:?} is in another account than this model's"
                );
            }
            self.files.insert(id);
        }
        let mut body = body;
        extras::apply_defaults(api, &mut body, route);
        // A batch has a price of its own instead.
        if let Some(fields) = body.as_object_mut() {
            fields.shift_remove("service_tier");
        }
        let mut prepared = media_requests::prepare(api, body, &[], route)?;
        ensure!(!prepared.stream, "requests in a batch can't stream");
        ensure!(
            prepared.demand.media.tool_rounds == 0,
            "requests in a batch can't fetch pages or run code"
        );
        ensure!(
            prepared.demand.media.image_micros == 0,
            "a batch can't be settled on a route that is priced per image"
        );
        if let Some(fields) = prepared.body.as_object_mut() {
            fields.shift_remove("stream");
        }
        self.reserve += route.prices.in_batch().exact_reserve(prepared.demand)?;
        Ok(prepared.body)
    }

    fn choose(&self, api: Api, model: &str, tags: &[String]) -> Result<(String, Route)> {
        let fits = |route: &Route| offers_batches(route, api);
        choose(&self.state, &self.caller, model, tags, fits)?.with_context(|| {
            format!("{model} has no route to a provider that takes these requests in batches")
        })
    }

    /// The route, its settings with the prices of a batch, the most the batch can cost, and whom
    /// it's for.
    pub fn finish(&mut self) -> Result<(String, RouteSettings, i64, Said)> {
        let (_, alias, route) = self.chosen.take().context("the batch has no requests")?;
        let reserve = micros(self.reserve)?;
        let said = std::mem::take(&mut self.said);
        Ok((alias, batch_settings(&route), reserve, said))
    }
}

/// The customers and tags that the requests of a batch name.
#[derive(Default, Deserialize, PartialEq, Serialize)]
pub struct Said {
    customers: BTreeSet<String>,
    tags: BTreeSet<String>,
}

impl Said {
    /// Lets the whole batch count for them. It has one reservation, so it can't be split among
    /// customers whose limits must hold.
    pub async fn apply(
        &self,
        state: &Gateway,
        api: Api,
        caller: &mut Caller,
    ) -> Result<(), Response> {
        for tag in &self.tags {
            if !caller.tags.contains(tag) {
                caller.tags.push(tag.clone());
            }
        }
        if caller.customer.is_some() {
            return Ok(());
        }
        if self.customers.len() < 2 {
            caller.customer = self.customers.first().cloned();
            return Ok(());
        }
        let (ledger, customers) = (state.ledger.clone(), self.customers.clone());
        let limited = database(move || {
            ledger.read(move |db| {
                let whole = people::groups::<Whole>(db)?;
                let own = people::groups::<Customer>(db)?;
                Ok(whole.iter().any(|(_, whole, _)| whole.per_customer.any())
                    || own.iter().any(|(name, own, _)| {
                        customers.contains(name) && (own.blocked || own.limits.any())
                    }))
            })
        });
        match limited.await {
            Ok(false) => Ok(()),
            Ok(true) => Err(refuse(
                state,
                api,
                caller,
                Refusal::invalid(
                    "The requests of this batch are for several customers, and customers have \
                     limits here. Send a batch for each customer.",
                ),
            )),
            Err(_) => Err(internal(api)),
        }
    }
}

/// The first route for a model that fits.
pub fn choose(
    state: &Gateway,
    caller: &Caller,
    model: &str,
    tags: &[String],
    fits: impl Fn(&Route) -> bool,
) -> Result<Option<(String, Route)>> {
    let (config, priced) = (state.config(), state.priced());
    let mut target = config
        .target(&caller.app, model)
        .with_context(|| format!("this app cannot use the model or route {model}"))?;
    let tags = tags.iter().cloned().collect();
    routing::choose_by_tags(&mut target, &config, &caller.app.tags, &tags)?;
    let mut refusal = None;
    for (alias, _) in &target.primary {
        match priced.routes.get(*alias) {
            Some(Ok(route)) if fits(route) => {
                return Ok(Some(((*alias).to_owned(), route.clone())));
            }
            Some(Err(reason)) => refusal = Some(reason.clone()),
            _ => {}
        }
    }
    match refusal {
        Some(reason) => bail!(reason),
        None => Ok(None),
    }
}

fn offers_batches(route: &Route, api: Api) -> bool {
    route.supports(api)
        && !route.on_openrouter()
        && if api == Api::Messages {
            route.provider == Provider::Anthropic
        } else {
            matches!(route.provider, Provider::Openai | Provider::Azure)
        }
}

fn batch_settings(route: &Route) -> RouteSettings {
    RouteSettings {
        prices: Some(route.prices.in_batch().clone()),
        ..RouteSettings::clone(route)
    }
}

/// A batch at a provider, and the key that pays for it.
struct Batch {
    id: String,
    app: String,
    /// The route as it was when the batch was submitted, with the prices of a batch.
    settings: RouteSettings,
    route: String,
    endpoint: String,
    /// The ledger row that holds the reservation.
    request_id: String,
    reserve: i64,
    created_ms: i64,
    /// The provider's last description.
    object: Value,
    settled: bool,
}

const COLUMNS: &str = "id, app, settings, route, endpoint, request_id, reserved_micros,
    created_ms, object, settled_ms IS NOT NULL";

impl Batch {
    fn from_row(row: &super::db::Row) -> Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            app: row.get(1)?,
            settings: serde_json::from_str(&row.get::<String>(2)?)?,
            route: row.get(3)?,
            endpoint: row.get(4)?,
            request_id: row.get(5)?,
            reserve: row.get(6)?,
            created_ms: row.get(7)?,
            object: serde_json::from_str(&row.get::<String>(8)?)?,
            settled: row.get(9)?,
        })
    }

    fn of_messages(&self) -> bool {
        self.endpoint == MESSAGES
    }

    fn url(&self) -> String {
        format!(
            "{}/{}",
            batches_url(&self.settings, &self.endpoint),
            self.id
        )
    }

    /// Whether the provider has done all it will do.
    fn has_ended(object: &Value) -> bool {
        object["processing_status"] == "ended"
            || ["completed", "failed", "expired", "cancelled"]
                .contains(&object["status"].as_str().unwrap_or_default())
    }

    fn set(&mut self, mut object: Value) {
        if !object["results_url"].is_null() {
            // SDKs download from this address. Relative to theirs, it leads back here.
            object["results_url"] = json!(format!("/v1/messages/batches/{}/results", self.id));
        }
        self.object = object;
    }
}

fn batches_url(settings: &RouteSettings, endpoint: &str) -> String {
    if endpoint == MESSAGES {
        format!("{}/batches", settings.endpoint(Api::Messages, false))
    } else {
        format!("{}/batches", settings.openai_root())
    }
}

pub async fn find_caller(
    state: &Gateway,
    headers: &HeaderMap,
    api: Api,
) -> Result<Caller, Response> {
    match state.app(headers).await {
        Ok(Some(caller)) => Ok(caller),
        Ok(None) => Err(unauthorized(api)),
        Err(_) => Err(internal(api)),
    }
}

pub fn not_found(api: Api, what: &str) -> Response {
    error(
        api,
        StatusCode::NOT_FOUND,
        "not_found",
        &format!("This key has no {what} with that ID."),
    )
}

pub fn unavailable(api: Api) -> Response {
    error(
        api,
        StatusCode::BAD_GATEWAY,
        "upstream_connection",
        "RelayOrb could not get an answer from the model provider.",
    )
}

/// The provider's JSON, or the response that explains its error.
pub async fn answer(
    sent: Result<reqwest::Response, SendError>,
    api: Api,
) -> Result<Value, Response> {
    let response = sent.map_err(|_| unavailable(api))?;
    let status = response.status();
    let body: Option<Value> = response.json().await.ok();
    match body {
        Some(body) if status.is_success() => Ok(body),
        Some(body) if body["error"].is_object() => Err((status, Json(body)).into_response()),
        _ if status.is_success() => Err(unavailable(api)),
        _ => Err(error(
            api,
            status,
            "provider_error",
            "The model provider returned an error.",
        )),
    }
}

/// Which part of a list a client wants.
#[derive(Default, Deserialize)]
pub struct Window {
    after: Option<String>,
    after_id: Option<String>,
    limit: Option<u32>,
}

/// Lists what a key owns, newest first.
pub async fn page(
    state: &Gateway,
    table: &'static str,
    app: &str,
    filter: &'static str,
    window: Window,
    most: u32,
) -> Response {
    let limit = window.limit.unwrap_or(most.min(100)).clamp(1, most);
    let args = args![app, window.after.or(window.after_id), limit + 1];
    let ledger = state.ledger.clone();
    let read = move |db: &mut Db| {
        db.query(
            &format!(
                "SELECT object FROM {table} WHERE app=?1 AND {filter}
                 AND (CAST(?2 AS TEXT) IS NULL OR (created_ms, id) <
                    (SELECT created_ms, id FROM {table} WHERE id=CAST(?2 AS TEXT) AND app=?1))
                 ORDER BY created_ms DESC, id DESC LIMIT ?3"
            ),
            args,
        )?
        .iter()
        .map(|row| Ok(serde_json::from_str(&row.get::<String>(0)?)?))
        .collect::<Result<Vec<Value>>>()
    };
    let Ok(mut found) = database(move || ledger.read(read)).await else {
        return internal(Api::Chat);
    };
    let more = found.len() > limit as usize;
    found.truncate(limit as usize);
    let id = |object: Option<&Value>| object.map(|object| object["id"].clone());
    let (first, last) = (id(found.first()), id(found.last()));
    Json(json!({"object":"list","data":found,"first_id":first,"last_id":last,"has_more":more}))
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewBatch {
    input_file_id: String,
    endpoint: String,
    completion_window: String,
    #[serde(default)]
    metadata: Value,
    #[serde(default)]
    output_expires_after: Value,
}

async fn create(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    let api = Api::Chat;
    let mut caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let refused = |message: &str| refuse(&state, api, &caller, Refusal::invalid(message));
    let batch = match serde_json::from_slice::<NewBatch>(&body) {
        Ok(batch) => batch,
        Err(err) => return refused(&format!("Invalid batch: {err}")),
    };
    if batch.completion_window != "24h" {
        return refused("completion_window must be 24h.");
    }
    let file = match files::find(&state, &caller.name, &batch.input_file_id).await {
        Ok(Some(file)) => file,
        Ok(None) => return not_found(api, "file"),
        Err(_) => return internal(api),
    };
    let StoredFile {
        route,
        settings,
        endpoint: Some(endpoint),
        reserve: Some(reserve),
        said,
        ..
    } = file
    else {
        return refused("input_file_id must be a file that was uploaded with purpose batch.");
    };
    if endpoint != batch.endpoint {
        return refused(&format!("The requests in this file are for {endpoint}."));
    }
    let config = state.config();
    let allowed = config
        .target(&caller.app, &route)
        .is_some_and(|target| target.is_primary(&route))
        || caller.app.allowed_routes.iter().any(|alias| {
            let pool = config.pools.get(alias);
            pool.is_some_and(|pool| pool.routes.contains_key(&route))
        });
    // The file was priced and rewritten for the route as it was then.
    let priced = state.priced();
    let same = priced
        .routes
        .get(&route)
        .and_then(|route| route.as_ref().ok())
        .is_some_and(|now| {
            serde_json::to_value(batch_settings(now)).ok() == serde_json::to_value(&settings).ok()
        });
    if !allowed || !same {
        return refused(
            "The route or its prices changed after this file was uploaded. Upload it again.",
        );
    }
    if let Err(response) = said.apply(&state, api, &mut caller).await {
        return response;
    }
    let mut request = json!({"input_file_id":batch.input_file_id,"endpoint":endpoint,
        "completion_window":"24h"});
    for (name, value) in [
        ("metadata", batch.metadata),
        ("output_expires_after", batch.output_expires_after),
    ] {
        if !value.is_null() {
            request[name] = value;
        }
    }
    let new = Submission {
        route,
        settings,
        endpoint,
        reserve,
        input_file: Some(batch.input_file_id),
        body: request.to_string().into(),
        notes: None,
    };
    submit(state, headers, caller, new, api).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewMessages<'a> {
    #[serde(borrow)]
    requests: Vec<NewMessage<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewMessage<'a> {
    custom_id: String,
    #[serde(borrow)]
    params: &'a RawValue,
}

/// Prices every request in the body of a message batch and writes the body for the provider.
fn check_messages(checker: &mut Checker, body: &[u8]) -> Result<Vec<u8>> {
    let batch: NewMessages = serde_json::from_slice(body)
        .context("expected a list of requests with custom_id and params")?;
    ensure!(!batch.requests.is_empty(), "the batch has no requests");
    ensure!(
        batch.requests.len() <= 100_000,
        "a batch holds at most 100,000 requests"
    );
    let mut checked = b"{\"requests\":[".to_vec();
    for some in batch.requests.chunks(AT_A_TIME) {
        let mut bodies = Vec::new();
        for request in some {
            let params = serde_json::from_str(request.params.get())
                .with_context(|| format!("request {}", request.custom_id))?;
            bodies.push(checker.asks(Api::Messages, params));
        }
        for (request, params) in some.iter().zip(checker.guard(bodies)) {
            let place = || format!("request {}", request.custom_id);
            let Some(params) = checker.passed(params, place)? else {
                continue;
            };
            let params = checker.check(Api::Messages, params).with_context(place)?;
            if checked.last() != Some(&b'[') {
                checked.push(b',');
            }
            let request = json!({"custom_id":request.custom_id,"params":params});
            serde_json::to_writer(&mut checked, &request)?;
        }
    }
    checked.extend_from_slice(b"]}");
    checker.settle()?;
    Ok(checked)
}

async fn create_messages(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let api = Api::Messages;
    let mut caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let mut held = state.uploads.hold(&caller.name);
    let read = async {
        let body = uploads::read_body(body, MAX_BODY, &mut held).await?;
        held.grow(body.len())?;
        Ok(body)
    };
    let body = match read.await {
        Ok(body) => body,
        Err(refusal) => return refuse(&state, api, &caller, refusal),
    };
    let mut checker = Checker::new(state.clone(), caller.clone(), headers.clone());
    let checked = tokio::task::spawn_blocking(move || {
        let body = check_messages(&mut checker, &body);
        let checked = body.and_then(|body| Ok((body, checker.finish()?)));
        (checked, checker)
    });
    let (body, (route, settings, reserve, said), notes) = match checked.await {
        Ok((Ok((body, finished)), checker)) => (body, finished, checker.notes()),
        Ok((Err(err), checker)) => return checker.refuse(api, &caller, err),
        Err(_) => return internal(api),
    };
    if let Err(response) = said.apply(&state, api, &mut caller).await {
        return response;
    }
    let new = Submission {
        route,
        settings,
        endpoint: MESSAGES.to_owned(),
        reserve,
        input_file: None,
        body: body.into(),
        notes,
    };
    submit(state, headers, caller, new, api).await
}

/// A batch that was checked and can be sent.
struct Submission {
    route: String,
    settings: RouteSettings,
    endpoint: String,
    reserve: i64,
    input_file: Option<String>,
    body: Bytes,
    notes: Option<Value>,
}

async fn submit(
    state: Arc<Gateway>,
    headers: HeaderMap,
    caller: Caller,
    new: Submission,
    api: Api,
) -> Response {
    // The batch must be recorded even if the client disconnects.
    tokio::spawn(reserve_and_send(state, headers, caller, new, api))
        .await
        .unwrap_or_else(|_| internal(api))
}

/// Work that goes on at a provider after the answer, and the most that it can cost.
pub struct Sending {
    pub route: String,
    pub settings: RouteSettings,
    pub reserve: i64,
    pub notes: Option<Value>,
    pub api: Api,
}

/// Reserves what work can cost. If the gateway stops before the work is recorded, this is charged
/// in full.
pub async fn hold(
    state: &Gateway,
    headers: &HeaderMap,
    caller: &Caller,
    new: &Sending,
) -> Result<String, Response> {
    let claim = Claim {
        retry_of: None,
        alias: new.route.clone(),
        served: (&new.settings).into(),
        reserve: new.reserve,
        record_shortfall: true,
        least: None,
    };
    let request_id = match admit(&state.ledger, caller, claim).await {
        Ok(Admission::Accepted(grant)) => grant.id,
        Ok(denied) => {
            let watch = Watch::open(state.observer.as_ref(), new.api, headers);
            watch.caller(caller);
            let response = denial(&watch, new.api, &new.route, denied);
            watch.answered(response.status());
            return Err(response);
        }
        Err(_) => return Err(internal(new.api)),
    };
    if let Some(notes) = &new.notes {
        state.ledger.note_guardrails(&request_id, notes);
    }
    Ok(request_id)
}

/// Settles work that the provider didn't take. `failed` has its status, whether nothing was sent,
/// and the answer to the client.
pub fn fail_held(
    state: &Gateway,
    headers: &HeaderMap,
    caller: &Caller,
    new: &Sending,
    request_id: &str,
    failed: (Option<StatusCode>, bool, Option<Response>),
) -> Response {
    let (status, not_sent, refused) = failed;
    let (outcome, cost) = match status {
        Some(status) if status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT => {
            ("provider_rejected", 0)
        }
        None if not_sent => ("upstream_error", 0),
        // The provider may have started.
        _ => ("interrupted_estimate", new.reserve),
    };
    let finish = Finish {
        id: request_id.to_owned(),
        outcome,
        usage: None,
        tokens: 0,
        cost,
        counts_for: Vec::new(),
    };
    if state.ledger.finish(finish).is_err() {
        return internal(new.api);
    }
    let response = refused.unwrap_or_else(|| unavailable(new.api));
    let watch = Watch::open(state.observer.as_ref(), new.api, headers);
    watch.caller(caller);
    let attempt = watch.attempt(request_id, &new.route, &new.settings, new.reserve);
    if let Some(status) = status {
        attempt.status(status.as_u16());
    }
    attempt.settled(outcome, None, cost);
    watch.answered(response.status());
    with_request_id(response, request_id)
}

async fn reserve_and_send(
    state: Arc<Gateway>,
    headers: HeaderMap,
    caller: Caller,
    new: Submission,
    api: Api,
) -> Response {
    let Submission {
        route,
        settings,
        endpoint,
        reserve,
        input_file,
        body,
        notes,
    } = new;
    let new = Sending {
        route,
        settings,
        reserve,
        notes,
        api,
    };
    let request_id = match hold(&state, &headers, &caller, &new).await {
        Ok(id) => id,
        Err(refused) => return refused,
    };
    let url = batches_url(&new.settings, &endpoint);
    let sent = upstream::call(
        &state,
        &new.settings,
        Method::POST,
        &url,
        &headers,
        |request| {
            request
                .header("content-type", "application/json")
                .body(body.clone())
        },
    )
    .await;
    let status = sent.as_ref().ok().map(reqwest::Response::status);
    let not_sent = matches!(sent, Err(SendError::NotSent(_)));
    let object = match answer(sent, api).await {
        Ok(object) if object["id"].is_string() => object,
        answered => {
            let failed = (status, not_sent, answered.err());
            return fail_held(&state, &headers, &caller, &new, &request_id, failed);
        }
    };
    let mut batch = Batch {
        id: object["id"].as_str().unwrap_or_default().to_owned(),
        app: caller.name,
        settings: new.settings,
        route: new.route,
        endpoint,
        request_id: request_id.clone(),
        reserve: new.reserve,
        created_ms: now_ms(),
        object: Value::Null,
        settled: false,
    };
    batch.set(object);
    let object = batch.object.clone();
    let ledger = state.ledger.clone();
    let saved = database(move || ledger.write(move |db| record(db, &batch, input_file)));
    if saved.await.is_err() {
        return internal(api);
    }
    with_request_id(Json(object).into_response(), &request_id)
}

/// Remembers a batch, and turns the request's reservation into one that outlasts the gateway.
fn record(db: &mut Db, batch: &Batch, input_file: Option<String>) -> Result<()> {
    db.execute(
        "INSERT INTO gateway_batches (id, app, settings, route, endpoint, request_id,
            reserved_micros, created_ms, object, input_file, checked_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?8)",
        args![
            &batch.id,
            &batch.app,
            serde_json::to_string(&batch.settings)?,
            &batch.route,
            &batch.endpoint,
            &batch.request_id,
            batch.reserve,
            batch.created_ms,
            batch.object.to_string(),
            input_file,
        ],
    )?;
    ledger::hold_for_batch(db, &batch.request_id, &batch.id)
}

/// What the results say about the cost.
#[derive(Default)]
struct Tally {
    usage: Usage,
    /// In millionths of a micro.
    cost: i128,
    succeeded: u64,
    /// Set when something ran whose usage can't be known.
    unclear: bool,
    /// Files of results, with their sizes.
    files: BTreeMap<String, u64>,
}

impl Tally {
    /// Adds one line of the results.
    fn add(&mut self, batch: &Batch, route: &Route, line: &[u8]) -> Result<()> {
        let line: Value = serde_json::from_slice(line)?;
        let (succeeded, usage) = if batch.of_messages() {
            let result = &line["result"];
            let usage =
                provider::reported_usage(Wire::Anthropic, Api::Messages, &result["message"]);
            (result["type"] == "succeeded", usage)
        } else {
            let (response, api) = (&line["response"], batch_api(&batch.endpoint));
            let api = api.context("unknown endpoint")?;
            let body = &response["body"];
            let usage = if api.is_media() {
                let nothing = Demand {
                    input_tokens: 0,
                    output_tokens: 0,
                    cache: CacheWrites::Unspecified,
                    web_searches: 0,
                    media: MediaUnits::default(),
                };
                media_requests::usage(api, route, &nothing, body)
            } else {
                provider::reported_usage(Wire::Openai, api, body)
            };
            (response["status_code"] == 200, usage)
        };
        self.succeeded += u64::from(succeeded);
        match usage {
            Some(usage) => {
                self.cost += route.prices.exact_cost(usage)?;
                self.usage = self.usage.plus(usage);
            }
            // A request that failed costs nothing.
            None => self.unclear |= succeeded,
        }
        Ok(())
    }
}

/// Reads the results of a finished batch without keeping them. An error means trying again later.
async fn tally(state: &Gateway, batch: &Batch, object: &Value) -> Result<Tally> {
    let mut tally = Tally::default();
    let prices = batch
        .settings
        .prices
        .clone()
        .context("a batch has prices")?;
    let route = Route::new(batch.settings.clone(), 0, 0, prices, None);
    let mut urls = Vec::new();
    if batch.of_messages() {
        urls.push((None, format!("{}/results", batch.url())));
    } else {
        for field in ["output_file_id", "error_file_id"] {
            if let Some(id) = object[field].as_str() {
                let root = batch.settings.openai_root();
                urls.push((Some(id), format!("{root}/files/{id}/content")));
            }
        }
    }
    for (file, url) in urls {
        let none = HeaderMap::new();
        let sent = upstream::call(state, &batch.settings, Method::GET, &url, &none, |get| get);
        let response = sent.await.map_err(|err| anyhow::anyhow!(err.reason()))?;
        if response.status() == StatusCode::NOT_FOUND {
            // Deleted before the gateway could read it.
            tally.unclear = true;
            continue;
        }
        ensure!(
            response.status().is_success(),
            "the provider answered {}",
            response.status()
        );
        let (mut pieces, mut rest, mut size) = (response.bytes_stream(), Vec::new(), 0);
        let mut unclear = false;
        let mut add = |line: &[u8]| {
            unclear |= tally.add(batch, &route, line).is_err();
            Ok(())
        };
        while let Some(piece) = pieces.next().await {
            let piece = piece?;
            size += piece.len() as u64;
            each_line(&mut rest, &piece, &mut add)?;
            ensure!(rest.len() <= MAX_LINE, "a line of the results is too long");
        }
        each_line(&mut rest, b"\n", &mut add)?;
        tally.unclear |= unclear;
        if let Some(file) = file {
            tally.files.insert(file.to_owned(), size);
        }
    }
    // Results can be missing, but not for free.
    let done = [
        &object["request_counts"]["completed"],
        &object["request_counts"]["succeeded"],
    ];
    let done = done.into_iter().find_map(Value::as_u64).unwrap_or(0);
    tally.unclear |= done > tally.succeeded;
    Ok(tally)
}

/// Asks the provider about a batch. Once it has ended, settles its cost.
async fn refresh(state: &Gateway, batch: &mut Batch) -> Result<()> {
    if batch.settled {
        return Ok(());
    }
    let none = HeaderMap::new();
    let url = batch.url();
    let sent = upstream::call(state, &batch.settings, Method::GET, &url, &none, |get| get);
    let response = sent.await.map_err(|err| anyhow::anyhow!(err.reason()))?;
    let gone = response.status() == StatusCode::NOT_FOUND && now_ms() - batch.created_ms > HOUR_MS;
    ensure!(
        gone || response.status().is_success(),
        "the provider answered {}",
        response.status()
    );
    if !gone {
        let object = response.json().await?;
        if !Batch::has_ended(&object) {
            batch.set(object);
            let (ledger, id) = (state.ledger.clone(), batch.id.clone());
            let object = batch.object.to_string();
            return database(move || ledger.write(move |db| store(db, &id, &object, false))).await;
        }
        batch.set(object);
    }
    let tally = if gone {
        Tally {
            unclear: true,
            ..Tally::default()
        }
    } else {
        tally(state, batch, &batch.object).await?
    };
    let mut cost = micros(tally.cost)?;
    if tally.unclear {
        cost = cost.max(batch.reserve);
    }
    let outcome = match batch.object["status"].as_str() {
        _ if tally.unclear => "completed_estimate",
        _ if cost > batch.reserve => "over_reservation",
        Some("failed") => "batch_failed",
        Some("cancelled") => "batch_cancelled",
        Some("expired") => "batch_expired",
        _ => "completed",
    };
    let finish = Finish {
        id: batch.request_id.clone(),
        outcome,
        usage: Some(tally.usage),
        tokens: 0,
        cost,
        counts_for: Vec::new(),
    };
    let unclear = tally.unclear;
    let files = tally.files.into_iter().map(|(id, bytes)| StoredFile {
        route: batch.route.clone(),
        settings: batch.settings.clone(),
        endpoint: None,
        reserve: None,
        object: json!({"id":id,"object":"file","purpose":"batch_output","bytes":bytes,
            "created_at":now_ms() / 1000,"filename":format!("{}_{id}.jsonl", batch.id),
            "status":"processed"}),
        said: Said::default(),
    });
    let files: Vec<StoredFile> = files.collect();
    let (ledger, id, app) = (state.ledger.clone(), batch.id.clone(), batch.app.clone());
    let object = batch.object.to_string();
    let payer = database(move || {
        ledger.write(move |db| {
            // Another gateway or request may have settled it first. Then this changes nothing.
            let payer = ledger::settle_batch(db, &finish, unclear)?;
            for file in &files {
                files::save(db, &app, file)?;
            }
            store(db, &id, &object, true)?;
            Ok(payer)
        })
    })
    .await?;
    if let Some((team, user)) = payer {
        let api = if batch.of_messages() {
            Api::Messages
        } else {
            Api::Chat
        };
        let watch = Watch::open(state.observer.as_ref(), api, &none);
        watch.payer(&batch.app, team, user);
        let attempt = watch.attempt(
            &batch.request_id,
            &batch.route,
            &batch.settings,
            batch.reserve,
        );
        attempt.status(200);
        attempt.settled(outcome, Some(tally.usage), cost);
        watch.answered(StatusCode::OK);
    }
    batch.settled = true;
    Ok(())
}

fn store(db: &mut Db, id: &str, object: &str, settled: bool) -> Result<()> {
    db.execute(
        "UPDATE gateway_batches SET object=?2, settled_ms=?3 WHERE id=?1 AND settled_ms IS NULL",
        args![id, object, settled.then(now_ms)],
    )?;
    Ok(())
}

/// Follows all batches for as long as the gateway runs, whether or not a client asks about them.
pub async fn follow(state: Arc<Gateway>) {
    loop {
        // A busy ledger only delays this until the next pass.
        for mut batch in due(&state, now_ms()).await.unwrap_or_default() {
            if let Err(err) = refresh(&state, &mut batch).await {
                eprintln!("Batch {} keeps its reservation for now: {err:#}", batch.id);
            }
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
}

/// Takes the batches that nobody has asked the provider about lately, so that several gateways
/// don't all ask.
async fn due(state: &Gateway, now: i64) -> Result<Vec<Batch>> {
    let ledger = state.ledger.clone();
    let find = move |db: &mut Db| {
        let sql = format!(
            "SELECT {COLUMNS} FROM gateway_batches
             WHERE settled_ms IS NULL AND checked_ms <= ?1 ORDER BY checked_ms LIMIT 100"
        );
        let found = db.query(&sql, args![now - INTERVAL_MS])?;
        let batches = found
            .iter()
            .map(Batch::from_row)
            .collect::<Result<Vec<_>>>()?;
        for batch in &batches {
            db.execute(
                "UPDATE gateway_batches SET checked_ms=?2 WHERE id=?1",
                args![&batch.id, now],
            )?;
        }
        Ok(batches)
    };
    database(move || {
        // Most of the time there are none, which takes no lock to see.
        let sql = "SELECT EXISTS(SELECT 1 FROM gateway_batches WHERE settled_ms IS NULL)";
        if !ledger.read(move |db| db.query_one(sql, args![])?.get::<bool>(0))? {
            return Ok(Vec::new());
        }
        ledger.write(find)
    })
    .await
}

/// How the batches that still run, and the files that are still there, reach their providers. Their
/// routes may be gone.
pub fn still_needed(ledger: &Ledger) -> Result<Vec<RouteSettings>> {
    ledger.read(|db: &mut Db| {
        // Some providers want their key when a finished video is fetched.
        let sql = "SELECT settings FROM gateway_batches WHERE settled_ms IS NULL
                   UNION SELECT settings FROM gateway_files
                   UNION SELECT settings FROM gateway_videos
                        WHERE settled_ms IS NULL OR created_ms > ?1";
        let rows = db.query(sql, args![now_ms() - 48 * HOUR_MS])?;
        rows.iter()
            .map(|row| Ok(serde_json::from_str(&row.get::<String>(0)?)?))
            .collect()
    })
}

/// Finds a key's batch and brings it up to date.
async fn current(
    state: &Gateway,
    headers: &HeaderMap,
    id: String,
    api: Api,
) -> Result<Batch, Response> {
    let caller = find_caller(state, headers, api).await?;
    let ledger = state.ledger.clone();
    let messages = api == Api::Messages;
    let read = move |db: &mut Db| {
        let sql = format!("SELECT {COLUMNS} FROM gateway_batches WHERE id=?1 AND app=?2");
        let found = db.query(&sql, args![id, caller.name])?;
        found.first().map(Batch::from_row).transpose()
    };
    let mut batch = match database(move || ledger.read(read)).await {
        Ok(Some(batch)) if batch.of_messages() == messages => batch,
        Ok(_) => return Err(not_found(api, "batch")),
        Err(_) => return Err(internal(api)),
    };
    if let Err(err) = refresh(state, &mut batch).await {
        eprintln!("Batch {} keeps its reservation for now: {err:#}", batch.id);
        // The client must not see results as ready before they are settled.
        if Batch::has_ended(&batch.object) {
            return Err(unavailable(api));
        }
    }
    Ok(batch)
}

async fn show(state: &Gateway, headers: &HeaderMap, id: String, api: Api) -> Response {
    match current(state, headers, id, api).await {
        Ok(batch) => Json(batch.object).into_response(),
        Err(response) => response,
    }
}

async fn stop(state: &Gateway, headers: &HeaderMap, id: String, api: Api) -> Response {
    let mut batch = match current(state, headers, id, api).await {
        Ok(batch) => batch,
        Err(response) => return response,
    };
    let url = format!("{}/cancel", batch.url());
    let sent = upstream::call(
        state,
        &batch.settings,
        Method::POST,
        &url,
        headers,
        |cancel| cancel.header("content-length", "0"),
    );
    match answer(sent.await, api).await {
        Ok(object) => batch.set(object),
        Err(response) => return response,
    }
    // The next look at the batch settles it, if this ended it.
    Json(batch.object).into_response()
}

async fn list(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(window): Query<Window>,
) -> Response {
    let caller = match find_caller(&state, &headers, Api::Chat).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let filter = "endpoint <> '/v1/messages'";
    page(&state, "gateway_batches", &caller.name, filter, window, 100).await
}

async fn list_messages(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(window): Query<Window>,
) -> Response {
    let caller = match find_caller(&state, &headers, Api::Messages).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let filter = "endpoint = '/v1/messages'";
    page(
        &state,
        "gateway_batches",
        &caller.name,
        filter,
        window,
        1_000,
    )
    .await
}

async fn retrieve(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    show(&state, &headers, id, Api::Chat).await
}

async fn retrieve_messages(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    show(&state, &headers, id, Api::Messages).await
}

async fn cancel(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    stop(&state, &headers, id, Api::Chat).await
}

async fn cancel_messages(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    stop(&state, &headers, id, Api::Messages).await
}

async fn results_messages(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let api = Api::Messages;
    let caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let batch = match current(&state, &headers, id, api).await {
        Ok(batch) => batch,
        Err(response) => return response,
    };
    if !batch.settled {
        return not_found(api, "finished batch");
    }
    let url = format!("{}/results", batch.url());
    let sent = upstream::call(
        &state,
        &batch.settings,
        Method::GET,
        &url,
        &headers,
        |get| get,
    );
    pass_on_lines(&state, &headers, &caller, sent.await, api).await
}

async fn remove_messages(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let api = Api::Messages;
    let batch = match current(&state, &headers, id, api).await {
        Ok(batch) => batch,
        Err(response) => return response,
    };
    if !batch.settled {
        return error(
            api,
            StatusCode::CONFLICT,
            "batch_running",
            "This batch hasn't finished. Cancel it first.",
        );
    }
    let url = batch.url();
    let sent = upstream::call(
        &state,
        &batch.settings,
        Method::DELETE,
        &url,
        &headers,
        |delete| delete,
    );
    let object = match answer(sent.await, api).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let ledger = state.ledger.clone();
    let forgotten = database(move || {
        ledger.write(move |db| {
            db.execute("DELETE FROM gateway_batches WHERE id=?1", args![&batch.id])?;
            Ok(())
        })
    });
    match forgotten.await {
        Ok(()) => Json(object).into_response(),
        Err(_) => internal(api),
    }
}

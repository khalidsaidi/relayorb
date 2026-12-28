//! Whether the gateway works, and whether each model behind it does.
//!
//! A model is checked with the smallest request that it can answer. Checks have a key of their
//! own with a daily budget, so they show up in the ledger and can't cost more than that.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Result};
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Extension, Json, Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    admin::{failure, forbidden},
    config::{self, Api, App, Config, Route},
    http::{self, database, Gateway},
    ledger::{Admission, Caller, Claim},
    media::MediaPrices,
    media_requests,
    observe::Watch,
    people::Actor,
    uploads::Upload,
    upstream::{self, Charge},
};
use crate::store::now_ms;

/// The key that checks spend from. No other key can have this name, because of the space.
pub const KEY: &str = "health checks";
/// How long the ledger has to answer before the gateway counts as not ready.
const PATIENCE: Duration = Duration::from_secs(5);
/// How long a model has to answer a check.
const LONGEST: Duration = Duration::from_secs(60);
const AT_ONCE: usize = 5;

/// The `health_checks` part of the config.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Checks every model this often. Without it, models are checked only when someone asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_seconds: Option<u32>,
    /// The routes to check, where a name may end in `*`.
    #[serde(default = "all_routes")]
    pub routes: Vec<String>,
    /// The most that all checks together may cost each day.
    #[serde(default = "daily_budget")]
    pub daily_budget_micros: i64,
}

fn all_routes() -> Vec<String> {
    vec!["*".to_owned()]
}

fn daily_budget() -> i64 {
    1_000_000
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            every_seconds: None,
            routes: all_routes(),
            daily_budget_micros: daily_budget(),
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.every_seconds.is_none_or(|seconds| seconds >= 30),
            "health_checks.every_seconds must be at least 30"
        );
        ensure!(
            self.daily_budget_micros > 0,
            "health_checks.daily_budget_micros must be more than 0"
        );
        Ok(())
    }

    fn covers(&self, name: &str) -> bool {
        config::includes(&self.routes, name)
    }
}

/// What came of the last check of a route.
#[derive(Clone, Debug, Serialize)]
pub struct Check {
    /// None if it can't be checked, which `message` explains.
    pub working: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milliseconds: Option<u64>,
    pub checked_ms: i64,
}

impl Check {
    fn skipped(why: impl Into<String>) -> Self {
        Self {
            working: None,
            message: Some(why.into()),
            milliseconds: None,
            checked_ms: now_ms(),
        }
    }
}

/// What this gateway knows about its routes since it started.
#[derive(Default)]
pub struct Checks(
    Mutex<BTreeMap<String, Check>>,
    /// Whether the ledger answered, and when that was.
    tokio::sync::Mutex<Option<(Instant, bool)>>,
);

impl Checks {
    fn put(&self, route: &str, check: Check) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.insert(route.to_owned(), check);
    }

    pub fn last(&self, route: &str) -> Option<Check> {
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.get(route).cloned()
    }

    fn keep(&self, config: &Config) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|route, _| config.routes.contains_key(route));
    }
}

pub fn router() -> Router<Arc<Gateway>> {
    let live = || get(|| async { ([("x-relayorb", "gateway")], "ok") });
    Router::new()
        .route("/health", live())
        .route("/health/live", live())
        // LiteLLM's names, which probes may still have.
        .route("/health/liveliness", live())
        .route("/health/liveness", live())
        .route("/health/ready", get(ready))
        .route("/health/readiness", get(ready))
        .route("/health/models", get(models))
}

/// Whether requests can be served, which takes a ledger that answers.
async fn ready(State(state): State<Arc<Gateway>>) -> Response {
    if state.is_stopping.load(std::sync::atomic::Ordering::Relaxed) {
        let body = json!({"status":"stopping"});
        return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    }
    // Anyone may ask, so many who do at once share one answer.
    let mut last = state.checks.1.lock().await;
    let works = match *last {
        Some((when, works)) if when.elapsed() < Duration::from_secs(1) => works,
        _ => {
            let reading = state.clone();
            let asked = database(move || reading.ledger.ping());
            let works = matches!(tokio::time::timeout(PATIENCE, asked).await, Ok(Ok(())));
            *last = Some((Instant::now(), works));
            works
        }
    };
    drop(last);
    let kind = if state.ledger.is_postgres() {
        "postgresql"
    } else {
        "sqlite"
    };
    let (status, word, ledger) = if works {
        (StatusCode::OK, "ready", "connected")
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "not ready",
            "doesn't answer",
        )
    };
    let body = json!({"status":word,"db":ledger,"database":kind,
        "version":env!("CARGO_PKG_VERSION")});
    (status, Json(body)).into_response()
}

/// The models that a key can use, with how each is doing. This asks no provider anything.
async fn models(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let caller = match state.app(&headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return http::unauthorized(Api::Chat),
        Err(_) => return http::internal(Api::Chat),
    };
    let config = state.config();
    let granted: BTreeSet<&String> = config
        .granted(&caller.app.allowed_routes)
        .filter(|name| config.routes.contains_key(*name))
        .collect();
    let all: Vec<Value> = granted
        .into_iter()
        .map(|name| shown(&state, name, false))
        .collect();
    Json(json!({"models":all})).into_response()
}

/// `reasons` can quote what a provider said about the account, which is for admins.
fn shown(state: &Gateway, name: &str, reasons: bool) -> Value {
    let check = state.checks.last(name);
    let mut row = json!({
        "name": name,
        "working": check.as_ref().and_then(|check| check.working),
        "cooling": state.cooldowns.active(name),
        "checked_ms": check.as_ref().map(|check| check.checked_ms),
    });
    if reasons {
        row["message"] = json!(check.as_ref().and_then(|check| check.message.as_ref()));
        row["milliseconds"] = json!(check.as_ref().and_then(|check| check.milliseconds));
    }
    row
}

/// The routes that a check without names covers. A pattern can stand for hundreds of models, which
/// are checked only by name.
pub fn usual(state: &Gateway) -> Vec<String> {
    let live = state.live();
    let from_pattern: BTreeSet<&String> = live.patterns.values().flatten().collect();
    let settings = state.file.health_checks.clone().unwrap_or_default();
    live.config
        .routes
        .keys()
        .filter(|name| !from_pattern.contains(name) && settings.covers(name))
        .cloned()
        .collect()
}

pub async fn last_checks(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if !actor.sees_everything() {
        return forbidden();
    }
    Json(report(&state, &usual(&state))).into_response()
}

fn report(state: &Gateway, names: &[String]) -> Value {
    let settings = state.file.health_checks.clone().unwrap_or_default();
    let routes: Vec<Value> = names.iter().map(|name| shown(state, name, true)).collect();
    json!({"routes":routes,"every_seconds":settings.every_seconds,
        "daily_budget_micros":settings.daily_budget_micros})
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Wanted {
    routes: Option<Vec<String>>,
}

/// Checks routes now, and answers once all are done.
pub async fn check_now(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let wanted = match body.as_ref() {
        b"" => Wanted::default(),
        body => match serde_json::from_slice(body) {
            Ok(wanted) => wanted,
            Err(err) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
        },
    };
    let named = wanted.routes.is_some();
    let names = wanted.routes.unwrap_or_else(|| usual(&state));
    // A client that hangs up doesn't leave half the routes unchecked.
    let work = tokio::spawn(async move {
        check_all(&state, &names, named).await?;
        anyhow::Ok(report(&state, &names))
    });
    match work.await {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(err)) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "The check failed."),
    }
}

/// Checks these routes, a few at a time. `named` says that someone asked for them by name.
pub async fn check_all(state: &Arc<Gateway>, names: &[String], named: bool) -> Result<()> {
    let config = state.config();
    for name in names {
        ensure!(
            config.routes.contains_key(name),
            "there is no route named {name}"
        );
    }
    futures_util::stream::iter(names)
        .for_each_concurrent(AT_ONCE, |name| async move {
            let check = check(state, name, named).await;
            state.checks.put(name, check);
        })
        .await;
    Ok(())
}

/// Checks models for as long as the gateway runs, if the config says so.
pub async fn run(state: Arc<Gateway>) {
    let Some(every) = state
        .file
        .health_checks
        .as_ref()
        .and_then(|settings| settings.every_seconds)
    else {
        return;
    };
    let every = Duration::from_secs(every.into());
    loop {
        let mut names = usual(&state);
        // A model that just answered someone needs no check.
        for name in names.iter().filter(|name| answered(&state, name, every)) {
            state.checks.put(
                name,
                Check {
                    working: Some(true),
                    message: None,
                    milliseconds: None,
                    checked_ms: now_ms(),
                },
            );
        }
        names.retain(|name| !answered(&state, name, every));
        let _ = check_all(&state, &names, false).await;
        state.checks.keep(&state.config());
        tokio::time::sleep(every).await;
    }
}

fn answered(state: &Gateway, name: &str, within: Duration) -> bool {
    state
        .cooldowns
        .last_answer(name)
        .is_some_and(|answer| answer.elapsed() < within)
}

/// The smallest request of the kind that a route takes, with a file if it needs one.
fn smallest(name: &str, route: &Route, named: bool) -> Result<(Api, Value, Vec<Upload>)> {
    let nothing = MediaPrices::default();
    let media = route.prices.media.as_deref().unwrap_or(&nothing);
    let model = route.model.to_lowercase();
    let is = |words: &[&str]| words.iter().any(|word| model.contains(word));
    let writes = route.max_output_tokens > 0 && route.prices.has_output();
    ensure!(
        !is(&["realtime"]),
        "A realtime model answers only over a connection that stays open, so this isn't checked."
    );
    let hears = media.audio_input_micros_per_million.is_some() && is(&["transcribe", "whisper"]);
    if media.audio_micros_per_hour.is_some() || hears {
        let file = Upload {
            field: "file".to_owned(),
            filename: "check.wav".to_owned(),
            content_type: Some("audio/wav".to_owned()),
            data: one_second().into(),
        };
        return Ok((Api::Transcriptions, json!({"model":name}), vec![file]));
    }
    let speaks = media.audio_output_micros_per_million.is_some() && !writes;
    if media.characters_micros_per_million.is_some() || speaks {
        let voice = match is(&["orpheus"]) {
            true => "hannah",
            false => "alloy",
        };
        let body = json!({"model":name,"input":"Hi","voice":voice,"response_format":"wav"});
        return Ok((Api::Speech, body, Vec::new()));
    }
    ensure!(
        !media.makes_videos(),
        "Even the shortest video costs real money and takes minutes, so this isn't checked."
    );
    if media.micros_per_page.is_some() {
        ensure!(
            named,
            "Even one page costs real money, so this is checked only when you name it."
        );
        // A white dot.
        let dot = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg==";
        let body = json!({"model":name,"document":{"type":"image_url","image_url":dot}});
        return Ok((Api::Ocr, body, Vec::new()));
    }
    if media.rerank_micros_per_search.is_some() || is(&["rerank"]) {
        let body = json!({"model":name,"query":"Hi","documents":["Hi"],"top_n":1});
        return Ok((Api::Rerank, body, Vec::new()));
    }
    // The price list gives models for embeddings an output of one token.
    let embeds = !writes || route.max_output_tokens == 1 || is(&["embed"]);
    if route.prices.media.is_none() && embeds && route.supports(Api::Embeddings) {
        let body = json!({"model":name,"input":"Hi"});
        return Ok((Api::Embeddings, body, Vec::new()));
    }
    if writes {
        let messages = json!([{"role":"user","content":"Hi"}]);
        // Some models there have a least length for answers.
        let most = match route.platform() {
            Some(super::platforms::Platform::Replicate) => route.max_output_tokens.min(1_024),
            _ => 1,
        };
        let body = json!({"model":name,"messages":messages,"max_tokens":most});
        return Ok((Api::Chat, body, Vec::new()));
    }
    let by_token = media.image_output_micros_per_million.is_some();
    if by_token || !media.micros_per_image.is_empty() {
        ensure!(
            named,
            "Even the smallest image costs real money, so this is checked only when asked for by name."
        );
        let mut body = json!({"model":name,"prompt":"A dot","n":1});
        if by_token {
            body["quality"] = json!("low");
            body["size"] = json!("1024x1024");
        }
        return Ok((Api::Images, body, Vec::new()));
    }
    bail!("No small request fits this kind of model, so this isn't checked.")
}

/// A second of silence, which every service for transcription takes.
pub fn one_second() -> Vec<u8> {
    const RATE: u32 = 16_000;
    let bytes = RATE * 2;
    let mut file = b"RIFF".to_vec();
    file.extend((36 + bytes).to_le_bytes());
    file.extend(b"WAVEfmt ");
    file.extend(16_u32.to_le_bytes());
    // PCM with one channel.
    file.extend([1, 0, 1, 0]);
    file.extend(RATE.to_le_bytes());
    file.extend(bytes.to_le_bytes());
    file.extend([2, 0, 16, 0]);
    file.extend(b"data");
    file.extend(bytes.to_le_bytes());
    file.resize(file.len() + bytes as usize, 0);
    file
}

/// Some OpenAI models take only the Responses API, whose limit can't be lower than this.
fn as_response(name: &str) -> Value {
    json!({"model":name,"input":"Hi","max_output_tokens":16,"store":false})
}

async fn check(state: &Arc<Gateway>, name: &str, named: bool) -> Check {
    let live = state.live();
    let route = match live.priced.routes.get(name) {
        Some(Ok(route)) => route,
        Some(Err(reason)) => return Check::skipped(reason.clone()),
        None => return Check::skipped("There is no such route."),
    };
    let (api, body, files) = match smallest(name, route, named) {
        Ok(request) => request,
        Err(why) => return Check::skipped(why.to_string()),
    };
    let mut first = ask(state, name, route, api, body, &files).await;
    if api == Api::Speech
        && first.status == Some(StatusCode::BAD_REQUEST)
        && first.said().contains("voice")
    {
        // It answers, but has voices of its own.
        first = Answer::skipped("This model has none of the voices that a check knows.");
    }
    let elsewhere = first.status == Some(StatusCode::NOT_FOUND)
        || first.status == Some(StatusCode::BAD_REQUEST) && first.said().contains("esponses");
    let answer = if api == Api::Chat && elsewhere && route.supports(Api::Responses) {
        match ask(state, name, route, Api::Responses, as_response(name), &[]).await {
            second if second.check.working == Some(true) => second,
            // The first answer is about the API that most clients use.
            _ => first,
        }
    } else {
        first
    };
    if answer.check.working == Some(true) {
        state.cooldowns.clear(name);
    } else if answer.cool_down && route.cooldown_seconds > 0 {
        // Until the next check, unless a request finds that it works again.
        let checks = state.file.health_checks.as_ref();
        let every = checks.and_then(|it| it.every_seconds).unwrap_or(0);
        let seconds = route.cooldown_seconds.max(every.saturating_add(every / 2));
        let pause = Duration::from_secs(seconds.into());
        state.cooldowns.start(name, pause);
    }
    answer.check
}

struct Answer {
    check: Check,
    status: Option<StatusCode>,
    /// Whether requests should try other routes first.
    cool_down: bool,
}

impl Answer {
    fn skipped(why: impl Into<String>) -> Self {
        Self {
            check: Check::skipped(why),
            status: None,
            cool_down: false,
        }
    }

    fn said(&self) -> &str {
        self.check.message.as_deref().unwrap_or_default()
    }
}

async fn ask(
    state: &Arc<Gateway>,
    name: &str,
    route: &Route,
    api: Api,
    body: Value,
    files: &[Upload],
) -> Answer {
    let settings = state.file.health_checks.clone().unwrap_or_default();
    let caller = Caller {
        name: KEY.to_owned(),
        app: App {
            allowed_routes: all_routes(),
            daily_budget_micros: Some(settings.daily_budget_micros),
            ..App::default()
        },
        // Limits on single models count for checks, too.
        names: state.live().names.clone(),
        ..Caller::default()
    };
    let watch = Watch::open(state.observer.as_ref(), api, &HeaderMap::new());
    watch.caller(&caller);
    let prepared = media_requests::prepare(api, body, files, route)
        .and_then(|request| Ok((route.prices.reserve(request.demand)?, request)));
    let (reserve, prepared) = match prepared {
        Ok(prepared) => prepared,
        Err(err) => return Answer::skipped(format!("{err:#}")),
    };
    let claim = Claim {
        retry_of: None,
        alias: name.to_owned(),
        served: route.settings().into(),
        reserve,
        record_shortfall: false,
        least: None,
    };
    let grant = match http::admit(&state.ledger, &caller, claim).await {
        Ok(Admission::Accepted(grant)) => grant,
        Ok(Admission::OverBudget(..) | Admission::Held(..)) => {
            return Answer::skipped(
                "The budget for checks, or that of the whole gateway, doesn't cover this one.",
            )
        }
        Ok(_) => return Answer::skipped("A limit of the whole gateway is reached."),
        Err(_) => return Answer::skipped("The ledger doesn't answer."),
    };
    let id = grant.id.clone();
    let observed = watch.attempt(&id, name, route, reserve);
    let ledger = state.ledger.clone();
    let charge = Charge::new(
        ledger,
        grant,
        route.clone(),
        reserve,
        prepared.demand,
        observed,
    );
    let began = Instant::now();
    let headers = HeaderMap::new();
    let sending = upstream::attempt(
        state,
        &headers,
        api,
        &prepared,
        files,
        charge.clone(),
        None,
        None,
    );
    let Ok(attempt) = tokio::time::timeout(LONGEST, sending).await else {
        // Whether the model ran isn't known, so this counts as if it did.
        let _ = charge.settle(
            "interrupted",
            None,
            super::provider::Estimate::all(prepared.demand),
        );
        let seconds = LONGEST.as_secs();
        return Answer {
            check: Check {
                working: Some(false),
                message: Some(format!("It didn't answer within {seconds} seconds.")),
                milliseconds: None,
                checked_ms: now_ms(),
            },
            status: None,
            cool_down: true,
        };
    };
    let took = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
    let status = attempt.response.status();
    watch.answered(status);
    let body = axum::body::to_bytes(attempt.response.into_body(), 1024 * 1024).await;
    let reply: Value = body
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok())
        .unwrap_or_default();
    let said = reply["error"]["message"].as_str().unwrap_or_default();
    // A model that thinks before it writes has no room to in one token, and says so.
    let no_room = status == StatusCode::BAD_REQUEST && said.contains("output limit was reached");
    let working = status.is_success() || no_room;
    Answer {
        check: Check {
            working: Some(working),
            message: (!working).then(|| {
                let said: String = said.chars().take(300).collect();
                format!("{}: {said}", status.as_u16())
            }),
            milliseconds: Some(took),
            checked_ms: now_ms(),
        },
        status: Some(status),
        // A wrong key or model name keeps failing just as a provider that is down does.
        cool_down: !working
            && (attempt.retry.is_some_and(|retry| retry.cool_down)
                || matches!(status.as_u16(), 401..=404)),
    }
}

/// Checks routes from the command line, and says how each did.
pub async fn check_from_terminal(
    config: Config,
    ledger: super::ledger::Ledger,
    names: Vec<String>,
    json: bool,
) -> Result<()> {
    let mut config = config;
    // The gateway that serves tells the other tools. This is a look at the models only.
    config.logging = None;
    let state = Arc::new(Gateway::new(config, ledger.clone(), None)?);
    let named = !names.is_empty();
    let names = if names.is_empty() {
        usual(&state)
    } else {
        names
    };
    ensure!(!names.is_empty(), "there are no routes to check");
    check_all(&state, &names, named).await?;
    ledger.flush(Duration::from_secs(20))?;
    let mut failed = 0;
    for name in &names {
        let Some(check) = state.checks.last(name) else {
            continue;
        };
        failed += usize::from(check.working == Some(false));
        if json {
            continue;
        }
        let word = match check.working {
            Some(true) => "works",
            Some(false) => "FAILS",
            None => "not checked",
        };
        let time = check.milliseconds.map(|time| format!("  {time} ms"));
        println!("{name}  {word}{}", time.unwrap_or_default());
        if let Some(message) = check.message {
            println!("  {message}");
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report(&state, &names))?);
    }
    ensure!(failed == 0, "{failed} of {} routes don't work", names.len());
    Ok(())
}

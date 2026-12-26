//! Tells other tools what the gateway did: one event for each finished request, metrics and alerts.
//!
//! Nothing here can delay or fail a request. A request only fills in its own record. When the last
//! part of the gateway that works on the request lets go of the record, it becomes an event, which
//! goes to a bounded queue for each destination.

pub mod alerts;
pub mod content;
mod datadog;
mod deliver;
mod metrics;
mod otlp;
pub mod settings;
#[cfg(test)]
mod tests;
mod trial;
mod webhook;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};

use super::{
    config::{self, Api, Config, RouteSettings, Usage},
    http::Gateway,
    ledger::{Caller, Scope},
};
use content::{Content, Transcript};
use deliver::Queue;
use settings::Logging;
pub use trial::{run as test_destinations, try_all as try_destinations};

/// Clients turn content logging off for one request with `x-relayorb-log-content: false`.
const CONTENT_HEADER: &str = "x-relayorb-log-content";
/// How long a stopping gateway waits for its destinations.
const LAST_CALL: Duration = Duration::from_secs(5);

/// Looks up an environment variable.
type Env<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);

fn secret(env: Env, name: &str) -> Result<String> {
    let value = env(name).with_context(|| format!("set the {name} environment variable"))?;
    ensure!(
        !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic()),
        "{name} must contain a nonempty ASCII secret without spaces"
    );
    Ok(value)
}

/// What stays the same about a route for every request.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct RouteInfo {
    pub alias: String,
    pub provider: &'static str,
    pub model: String,
    /// The provider's host and port.
    pub server: Option<(String, u16)>,
}

impl RouteInfo {
    fn new(alias: &str, route: &RouteSettings) -> Self {
        let server = reqwest::Url::parse(&route.endpoint(Api::Chat, false))
            .ok()
            .and_then(|url| {
                Some((
                    url.host_str()?.to_owned(),
                    url.port_or_known_default().unwrap_or(443),
                ))
            });
        Self {
            alias: alias.to_owned(),
            provider: route.provider.name(),
            model: route.model.clone(),
            server,
        }
    }
}

/// The caller's place in another system's trace, from the `traceparent` header.
#[derive(Clone, Debug, PartialEq)]
pub struct TraceParent {
    pub trace: String,
    pub span: String,
    pub sampled: bool,
}

impl TraceParent {
    fn read(headers: &HeaderMap) -> Option<Self> {
        let text = headers.get("traceparent")?.to_str().ok()?;
        let mut parts = text.split('-');
        let (version, trace, span, flags) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let hex = |text: &str, length| {
            text.len() == length
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        let set = |text: &str| text.bytes().any(|byte| byte != b'0');
        let valid = hex(version, 2)
            && version != "ff"
            && (version != "00" || parts.next().is_none())
            && hex(trace, 32)
            && set(trace)
            && hex(span, 16)
            && set(span)
            && hex(flags, 2);
        valid.then(|| Self {
            trace: trace.to_owned(),
            span: span.to_owned(),
            sampled: u8::from_str_radix(flags, 16).is_ok_and(|flags| flags & 1 == 1),
        })
    }
}

/// One try at a provider, as part of a request.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub id: String,
    pub route: Arc<RouteInfo>,
    pub outcome: &'static str,
    /// What the provider answered, if it did.
    pub status: Option<u16>,
    pub usage: Option<Usage>,
    pub reserved: i64,
    pub cost: i64,
    /// Whether the client hung up before the end.
    pub client_left: bool,
}

impl Attempt {
    /// Why this attempt failed, as a word or a status code. A client that hung up isn't a failure.
    fn error(&self) -> Option<String> {
        match self.status {
            _ if self.client_left => None,
            Some(status) if status >= 400 => Some(status.to_string()),
            _ if self.outcome.starts_with("completed")
                || matches!(self.outcome, "cached" | "over_reservation") =>
            {
                None
            }
            Some(_) => Some(self.outcome.to_owned()),
            None => Some("connection_error".to_owned()),
        }
    }

    /// Whether the provider, or the way it's set up, is to blame rather than the request or the
    /// client that cancelled it.
    fn provider_failed(&self) -> bool {
        self.error().is_some()
            && self.outcome != "batch_cancelled"
            && !matches!(self.status, Some(400 | 409 | 413 | 415 | 422))
    }
}

/// Everything there is to say about one request once it is over.
#[derive(Clone, Debug)]
pub struct Event {
    /// The ID in the ledger and in the response's x-relayorb-request-id header.
    pub id: String,
    pub key: String,
    pub team: Option<String>,
    pub user: Option<String>,
    /// The route that answered, or the one a refused request asked for.
    pub route: Option<Arc<RouteInfo>>,
    pub api: Api,
    /// As in the ledger.
    pub outcome: &'static str,
    /// Whether RelayOrb refused the request itself.
    pub refused: bool,
    /// The budget that didn't cover it, with its period.
    budget: Option<(Scope, &'static str)>,
    /// What the client got.
    pub status: u16,
    pub streamed: bool,
    /// Nanoseconds since 1970.
    pub started: u64,
    pub first_token: Option<Duration>,
    pub duration: Duration,
    pub attempts: Vec<Attempt>,
    pub parent: Option<TraceParent>,
    pub content: Option<Content>,
}

impl Event {
    pub fn usage(&self) -> Option<Usage> {
        self.attempts.last()?.usage
    }

    /// The cost of all attempts, in microdollars.
    pub fn cost(&self) -> i64 {
        self.attempts.iter().map(|attempt| attempt.cost).sum()
    }

    /// What was set aside for the attempt that decided the request.
    pub fn reserved(&self) -> Option<i64> {
        Some(self.attempts.last()?.reserved)
    }

    pub fn cached(&self) -> bool {
        self.outcome == "cached"
    }

    pub fn error(&self) -> Option<String> {
        if self.refused {
            return Some(self.outcome.to_owned());
        }
        let own = || (self.status >= 400).then(|| self.status.to_string());
        self.attempts.last()?.error().or_else(own)
    }

    /// Further attempts on the same route, and moves to another one.
    pub fn retries_and_fallbacks(&self) -> (usize, usize) {
        let retries = self
            .attempts
            .windows(2)
            .filter(|pair| pair[0].route == pair[1].route)
            .count();
        (
            retries,
            self.attempts
                .len()
                .saturating_sub(1)
                .saturating_sub(retries),
        )
    }

    /// The event as webhooks deliver it.
    pub fn json(&self) -> Value {
        let (retries, fallbacks) = self.retries_and_fallbacks();
        let route = self.route.as_deref();
        let usage = |usage: Option<Usage>| {
            usage.map(|usage| {
                json!({
                    "input_tokens": usage.input,
                    "cache_read_tokens": usage.cache_read,
                    "cache_write_tokens": usage.cache_write.saturating_add(usage.cache_write_1h),
                    "output_tokens": usage.output,
                    "web_searches": usage.web_searches,
                })
            })
        };
        let attempts: Vec<Value> = self
            .attempts
            .iter()
            .map(|attempt| {
                json!({
                    "id": attempt.id,
                    "route": attempt.route.alias,
                    "outcome": attempt.outcome,
                    "provider_status": attempt.status,
                    "reserved_micros": attempt.reserved,
                    "cost_micros": attempt.cost,
                })
            })
            .collect();
        let mut event = json!({
            "id": self.id,
            "key": self.key,
            "team": self.team,
            "user": self.user,
            "route": route.map(|route| &route.alias),
            "provider": route.map(|route| route.provider),
            "model": route.map(|route| &route.model),
            "api": self.api.name(),
            "outcome": self.outcome,
            "error": self.error(),
            "status": self.status,
            "streamed": self.streamed,
            "started_at": timestamp(self.started),
            "first_token_ms": self.first_token.map(milliseconds),
            "duration_ms": milliseconds(self.duration),
            "usage": usage(self.usage()),
            "reserved_micros": self.reserved(),
            "cost_micros": self.cost(),
            "retries": retries,
            "fallbacks": fallbacks,
            "attempts": attempts,
        });
        if let Some(content) = &self.content {
            event["content"] = json!({
                "input": content::plain(&content.input),
                "output": content::plain(&content.output),
                "truncated": content.truncated,
            });
        }
        event
    }

    /// A made-up request, for `logging test`.
    fn sample(content: bool) -> Self {
        let route = Arc::new(RouteInfo {
            alias: "relayorb-test".to_owned(),
            provider: "openai",
            model: "relayorb-test".to_owned(),
            server: None,
        });
        let id = uuid::Uuid::now_v7().to_string();
        let text = |role, text: &str| vec![content::Message::text(role, text)];
        Self {
            id: id.clone(),
            key: "relayorb-test".to_owned(),
            team: None,
            user: None,
            route: Some(route.clone()),
            api: Api::Chat,
            outcome: "completed",
            refused: false,
            budget: None,
            status: 200,
            streamed: true,
            started: now_nanos() - 1_500_000_000,
            first_token: Some(Duration::from_millis(400)),
            duration: Duration::from_millis(1_500),
            attempts: vec![Attempt {
                id,
                route,
                outcome: "completed",
                status: Some(200),
                usage: Some(Usage {
                    input: 12,
                    output: 8,
                    ..Usage::default()
                }),
                reserved: 100,
                cost: 20,
                client_left: false,
            }],
            parent: None,
            content: content.then(|| Content {
                input: text("user", "Is RelayOrb connected?"),
                output: text("assistant", "Yes, this is a test event."),
                truncated: false,
            }),
        }
    }
}

impl deliver::Item for Event {
    fn bytes(&self) -> usize {
        1_024 + self.content.as_ref().map_or(0, Content::bytes)
    }
}

fn milliseconds(time: Duration) -> f64 {
    (time.as_secs_f64() * 1e6).round() / 1e3
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| u64::try_from(time.as_nanos()).unwrap_or(0))
}

/// Nanoseconds since 1970 as `2026-12-25T18:00:00.123Z`.
fn timestamp(nanos: u64) -> String {
    let millis = i64::try_from(nanos / 1_000_000).unwrap_or(0);
    let seconds = crate::show::format_utc(millis).replace(' ', "T");
    format!("{seconds}.{:03}Z", millis % 1_000)
}

/// Whoever spends, for finding the budgets that a request counts toward.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Spender {
    key: String,
    team: Option<String>,
    user: Option<String>,
}

/// Watches all requests for the destinations in the config.
pub struct Observer {
    settings: Logging,
    routes: RwLock<HashMap<String, Arc<RouteInfo>>>,
    metrics: Mutex<metrics::Registry>,
    open: AtomicI64,
    queues: Vec<Queue<Event>>,
    alerts: Vec<alerts::Channel>,
    exporters: Vec<deliver::Exporter>,
    /// Who spent or was refused since the last look at budgets, with the budgets that didn't cover
    /// a request.
    spenders: Mutex<HashMap<Spender, HashSet<(Scope, &'static str)>>>,
    metrics_token: Option<[u8; 32]>,
    client: reqwest::Client,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Observer {
    /// Reads the destinations and starts their queues, if the config has any.
    pub fn start(config: &Config, has_admin_key: bool, env: Env) -> Result<Option<Arc<Self>>> {
        let Some(settings) = config.logging.clone() else {
            return Ok(None);
        };
        let destinations = Destinations::read(&settings, env)?;
        let token = settings
            .prometheus
            .as_ref()
            .and_then(|prometheus| prometheus.token_env.as_deref());
        let metrics_token = token
            .map(|name| {
                let token = secret(env, name)?;
                ensure!(token.len() >= 32, "{name} needs at least 32 characters");
                anyhow::Ok(config::digest(&token))
            })
            .transpose()?;
        ensure!(
            settings.prometheus.is_none() || metrics_token.is_some() || has_admin_key,
            "logging.prometheus needs token_env or an admin key, because /metrics shows who spends what"
        );
        let client = deliver::client()?;
        Ok(Some(Arc::new(Self {
            routes: RwLock::default(),
            metrics: Mutex::default(),
            open: AtomicI64::new(0),
            queues: destinations
                .events
                .into_iter()
                .map(|sink| Queue::start(sink, client.clone()))
                .collect(),
            alerts: destinations.alerts,
            exporters: destinations.metrics,
            spenders: Mutex::default(),
            metrics_token,
            client,
            settings,
        })))
    }

    /// Takes note of the routes, which can change while the gateway runs.
    pub fn know(&self, config: &Config) {
        let mut routes = self.routes.write().unwrap_or_else(PoisonError::into_inner);
        *routes = config
            .routes
            .iter()
            .map(|(alias, route)| (alias.clone(), Arc::new(RouteInfo::new(alias, route))))
            .collect();
        // What a route did with other settings says nothing about it now.
        lock(&self.metrics)
            .health
            .retain(|route, _| routes.get(&route.alias) == Some(route));
    }

    fn route(&self, name: &str) -> Option<Arc<RouteInfo>> {
        let routes = self.routes.read().unwrap_or_else(PoisonError::into_inner);
        routes.get(name).cloned()
    }

    fn record(&self, event: Event) {
        lock(&self.metrics).record(&event);
        if !self.alerts.is_empty() && !self.settings.alerts.budget_percent.is_empty() {
            let spender = Spender {
                key: event.key.clone(),
                team: event.team.clone(),
                user: event.user.clone(),
            };
            lock(&self.spenders)
                .entry(spender)
                .or_default()
                .extend(event.budget.clone());
        }
        let event = Arc::new(event);
        for queue in &self.queues {
            queue.push(event.clone());
        }
    }

    /// Whether a key may read /metrics.
    pub fn may_read_metrics(&self, sent: &[u8; 32]) -> bool {
        self.metrics_token
            .is_some_and(|token| config::matches_key(&token, sent))
    }

    pub fn serves_metrics(&self) -> bool {
        self.settings.prometheus.is_some()
    }

    pub fn alert_channels(&self) -> impl Iterator<Item = &str> {
        self.alerts.iter().map(|channel| channel.name.as_str())
    }

    /// How many events each destination got, lost and still has waiting.
    pub fn deliveries(&self) -> Vec<(&str, deliver::Counts)> {
        self.queues
            .iter()
            .map(|queue| (queue.name(), queue.counts()))
            .collect()
    }
}

/// Everything the config names, ready to be sent to.
struct Destinations {
    events: Vec<deliver::Sink<Event>>,
    alerts: Vec<alerts::Channel>,
    metrics: Vec<deliver::Exporter>,
}

impl Destinations {
    fn read(settings: &Logging, env: Env) -> Result<Self> {
        let (mut events, mut alerts, mut metrics) = (Vec::new(), Vec::new(), Vec::new());
        if let Some(settings) = &settings.opentelemetry {
            let (spans, exporter) = otlp::opentelemetry(settings, env)?;
            events.extend(spans);
            metrics.extend(exporter);
        }
        if let Some(settings) = &settings.langfuse {
            events.push(otlp::langfuse(settings, env)?);
        }
        if let Some(settings) = &settings.datadog {
            let (spans, exporter) = datadog::datadog(settings, env)?;
            events.push(spans);
            metrics.push(exporter);
        }
        let mut names = HashSet::new();
        for settings in &settings.webhooks {
            let (requests, channel) = webhook::webhook(settings, &mut names, env)?;
            events.extend(requests);
            alerts.extend(channel);
        }
        if let Some(settings) = &settings.slack {
            alerts.push(webhook::slack(settings, env)?);
        }
        Ok(Self {
            events,
            alerts,
            metrics,
        })
    }
}

/// Sends alerts and metrics for as long as the gateway runs.
pub async fn run(gateway: Arc<Gateway>) {
    let Some(observer) = gateway.observer.clone() else {
        return;
    };
    let mut loops = tokio::task::JoinSet::new();
    if !observer.alerts.is_empty() {
        loops.spawn(alerts::watch(gateway.clone(), observer.clone()));
    }
    for index in 0..observer.exporters.len() {
        let (gateway, observer) = (gateway.clone(), observer.clone());
        loops.spawn(async move {
            let exporter = &observer.exporters[index];
            loop {
                tokio::time::sleep(exporter.interval).await;
                exporter
                    .export(
                        &observer.client,
                        metrics::snapshot(&gateway, &observer).await,
                    )
                    .await;
            }
        });
    }
    loops.join_all().await;
}

/// Delivers what is still waiting, within a few seconds.
pub async fn finish(gateway: &Arc<Gateway>) {
    let Some(observer) = &gateway.observer else {
        return;
    };
    // The last streams may still be settling.
    let settling = Instant::now();
    while observer.open.load(Ordering::Relaxed) > 0 && settling.elapsed() < Duration::from_secs(1) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let last = async {
        for exporter in &observer.exporters {
            let snapshot = metrics::snapshot(gateway, observer).await;
            exporter.export(&observer.client, snapshot).await;
        }
    };
    let _ = tokio::join!(
        tokio::time::timeout(LAST_CALL, last),
        futures_util::future::join_all(observer.queues.iter().map(|queue| queue.finish(LAST_CALL)))
    );
}

pub use metrics::page as metrics_page;

/// A request that is under way. Without logging this holds nothing and does nothing.
#[derive(Clone, Default)]
pub struct Watch(Option<Arc<Open>>);

struct Open {
    observer: Arc<Observer>,
    api: Api,
    began: Instant,
    started: u64,
    parent: Option<TraceParent>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    who: Option<Spender>,
    refusal: Option<Refusal>,
    status: u16,
    streamed: bool,
    first_token: Option<Duration>,
    ended: Option<Duration>,
    attempts: Vec<Attempt>,
    content: Option<Content>,
}

struct Refusal {
    code: &'static str,
    id: String,
    route: Option<Arc<RouteInfo>>,
    budget: Option<(Scope, &'static str)>,
}

impl Watch {
    pub fn open(observer: Option<&Arc<Observer>>, api: Api, headers: &HeaderMap) -> Self {
        Self(observer.map(|observer| {
            observer.open.fetch_add(1, Ordering::Relaxed);
            // Anything but a clear yes keeps the content out.
            let wanted = headers
                .get(CONTENT_HEADER)
                .is_none_or(|value| value.as_bytes().eq_ignore_ascii_case(b"true"));
            Arc::new(Open {
                observer: observer.clone(),
                api,
                began: Instant::now(),
                started: now_nanos(),
                parent: TraceParent::read(headers),
                state: Mutex::new(State {
                    content: (observer.settings.content && wanted).then(Content::default),
                    ..State::default()
                }),
            })
        }))
    }

    fn change(&self, change: impl FnOnce(&Open, &mut State)) {
        if let Some(open) = &self.0 {
            change(open, &mut lock(&open.state));
        }
    }

    pub fn caller(&self, caller: &Caller) {
        self.payer(
            &caller.name,
            caller.app.team.clone(),
            caller.app.user.clone(),
        );
    }

    pub fn payer(&self, key: &str, team: Option<String>, user: Option<String>) {
        self.change(|_, state| {
            state.who = Some(Spender {
                key: key.to_owned(),
                team,
                user,
            });
        });
    }

    pub fn request(&self, body: &Value) {
        self.change(|open, state| {
            state.streamed = body["stream"] == true;
            if let Some(content) = &mut state.content {
                content.set_input(body, open.observer.settings.content_bytes);
            }
        });
    }

    /// Notes that RelayOrb itself refused the request.
    pub fn refused(&self, code: &'static str, id: &str, route: Option<&str>) {
        self.change(|open, state| {
            state.refusal = Some(Refusal {
                code,
                id: id.to_owned(),
                route: route.and_then(|route| open.observer.route(route)),
                budget: None,
            });
        });
    }

    /// Notes which budget didn't cover the request that was just refused.
    pub fn over_budget(&self, budget: Option<(Scope, &'static str)>) {
        self.change(|_, state| {
            if let Some(refusal) = &mut state.refusal {
                refusal.budget = budget;
            }
        });
    }

    /// Notes what the client got.
    pub fn answered(&self, status: StatusCode) {
        self.change(|_, state| state.status = status.as_u16());
    }

    /// Follows one attempt at a provider. The route may be gone from the config by now.
    pub fn attempt(&self, id: &str, alias: &str, route: &RouteSettings, reserved: i64) -> Try {
        let mut index = 0;
        self.change(|_, state| {
            index = state.attempts.len();
            state.attempts.push(Attempt {
                id: id.to_owned(),
                route: Arc::new(RouteInfo::new(alias, route)),
                outcome: "unresolved",
                status: None,
                usage: None,
                reserved,
                cost: 0,
                client_left: false,
            });
        });
        Try {
            watch: self.clone(),
            index,
        }
    }
}

/// An attempt that is under way, as part of a request.
#[derive(Clone)]
pub struct Try {
    watch: Watch,
    index: usize,
}

impl Try {
    fn change(&self, change: impl FnOnce(&mut Attempt)) {
        self.watch.change(|_, state| {
            if let Some(attempt) = state.attempts.get_mut(self.index) {
                change(attempt);
            }
        });
    }

    pub fn status(&self, status: u16) {
        self.change(|attempt| attempt.status = Some(status));
    }

    pub fn client_left(&self) {
        self.change(|attempt| attempt.client_left = true);
    }

    pub fn first_token(&self) {
        self.watch
            .change(|open, state| state.first_token = Some(open.began.elapsed()));
    }

    pub fn settled(&self, outcome: &'static str, usage: Option<Usage>, cost: i64) {
        self.change(|attempt| {
            attempt.outcome = outcome;
            attempt.usage = usage;
            attempt.cost = cost;
        });
        self.watch
            .change(|open, state| state.ended = Some(open.began.elapsed()));
    }

    /// Starts to collect the answer, if the content of this request is wanted.
    fn transcript(&self) -> Option<Transcript> {
        let open = self.watch.0.as_ref()?;
        lock(&open.state).content.as_ref()?;
        Some(Transcript::new(open.observer.settings.content_bytes))
    }

    /// Keeps a complete answer, if it's wanted.
    pub fn answered(&self, read: impl FnOnce(&mut Transcript)) {
        if let Some(mut transcript) = self.transcript() {
            read(&mut transcript);
            self.answer(transcript);
        }
    }

    fn answer(&self, transcript: Transcript) {
        self.watch.change(|_, state| {
            if let Some(content) = &mut state.content {
                content.set_output(transcript);
            }
        });
    }
}

/// Follows the answer of a stream.
pub struct Listener {
    attempt: Try,
    transcript: Option<Transcript>,
    heard: bool,
}

impl Listener {
    pub fn new(attempt: Try) -> Self {
        Self {
            transcript: attempt.transcript(),
            attempt,
            heard: false,
        }
    }

    /// Takes in what the client gets. `has_output` says whether the model has written anything.
    pub fn hear(&mut self, events: &[String], has_output: bool) {
        if has_output && !self.heard {
            self.heard = true;
            self.attempt.first_token();
        }
        if let Some(transcript) = &mut self.transcript {
            for event in events {
                transcript.read_event(event);
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(transcript) = self.transcript.take() {
            self.attempt.answer(transcript);
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.observer.open.fetch_sub(1, Ordering::Relaxed);
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let state = std::mem::take(state);
        let duration = state.ended.unwrap_or_else(|| self.began.elapsed());
        let Some(who) = state.who else {
            // Strangers can't fill up anyone's log. They only count.
            if let Some(refusal) = state.refusal {
                lock(&self.observer.metrics).refuse(refusal.code);
            }
            return;
        };
        let last = state.attempts.last();
        // A failed attempt decides the request, also when a budget then stopped the next one.
        let (id, route, outcome, refused, budget) = match (last, state.refusal) {
            (Some(last), _) => (
                last.id.clone(),
                Some(last.route.clone()),
                last.outcome,
                false,
                None,
            ),
            (None, Some(refusal)) => (
                refusal.id,
                refusal.route,
                refusal.code,
                true,
                refusal.budget,
            ),
            // The ledger couldn't answer.
            (None, None) => {
                let id = uuid::Uuid::now_v7().to_string();
                (id, None, "ledger_error", true, None)
            }
        };
        self.observer.record(Event {
            id,
            key: who.key,
            team: who.team,
            user: who.user,
            route,
            api: self.api,
            outcome,
            refused,
            budget,
            status: state.status,
            streamed: state.streamed,
            started: self.started,
            first_token: state.first_token,
            duration,
            attempts: state.attempts,
            parent: self.parent.take(),
            content: state.content,
        });
    }
}

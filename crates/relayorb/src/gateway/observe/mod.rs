//! Tells other tools what the gateway did: one event for each finished request, metrics and alerts.
//!
//! Nothing here can delay or fail a request. A request only fills in its own record. When the last
//! part of the gateway that works on the request lets go of the record, it becomes an event, which
//! goes to a bounded queue for each destination.

pub mod added;
pub mod alerts;
pub mod content;
mod datadog;
mod deliver;
pub mod kept;
mod mail;
mod metrics;
mod otlp;
mod s3;
pub mod settings;
#[cfg(test)]
mod tests;
mod tracing;
mod trial;
mod webhook;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};

use super::{
    a2a::chain,
    config::{self, Api, Config, RouteSettings, Usage},
    http::{database, Gateway},
    ledger::{Caller, Scope, AGENTS, AGENT_PREFIX, PASS_THROUGH, TOOLS},
};
use added::{Added, Destination};
use content::{Content, Transcript};
use deliver::Queue;
use settings::{Audience, Logging};
pub use trial::run as test_destinations;
use trial::try_all as try_destinations;

/// Clients turn content logging off for one request with `x-relayorb-log-content: false`.
const CONTENT_HEADER: &str = "x-relayorb-log-content";
/// How long a stopping gateway waits for its destinations.
const LAST_CALL: Duration = Duration::from_secs(5);
/// How long a destination that was removed or changed has for what it didn't get yet.
const GOODBYE: Duration = Duration::from_secs(60);

/// Looks up an environment variable.
type Env<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);
/// The same for the life of a gateway.
type Read = fn(&str) -> Option<String>;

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
    /// What clients call it, if that is the name of a pool.
    pub pool: Option<String>,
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
            pool: None,
        }
    }

    /// A path that goes to another server as it is.
    fn passed(path: &str) -> Self {
        Self {
            alias: path.to_owned(),
            provider: PASS_THROUGH,
            model: path.to_owned(),
            server: None,
            pool: None,
        }
    }

    /// An agent.
    fn agent(name: &str) -> Self {
        Self {
            alias: format!("{AGENT_PREFIX}{name}"),
            provider: AGENTS,
            model: name.to_owned(),
            server: None,
            pool: None,
        }
    }

    /// A tool of an MCP server.
    fn tool(server: &str, tool: &str) -> Self {
        Self {
            alias: server.to_owned(),
            provider: TOOLS,
            model: tool.to_owned(),
            server: None,
            pool: None,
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
    pub fn read(headers: &HeaderMap) -> Option<Self> {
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
                || matches!(
                    self.outcome,
                    "cached"
                        | "over_reservation"
                        | "input_required"
                        | "auth_required"
                        | "task_open"
                ) =>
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
            // A tool that says no, or that nobody has signed in to, does its job.
            && !matches!(
                self.outcome,
                "batch_cancelled"
                    | "tool_error"
                    | "tool_refused"
                    | "sign_in_required"
                    | "agent_refused"
                    | "task_canceled"
                    | "task_rejected"
            )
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
    pub customer: Option<String>,
    pub tags: Vec<String>,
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
    /// Time until the first attempt was sent, which RelayOrb itself took.
    pub before: Option<Duration>,
    pub duration: Duration,
    pub attempts: Vec<Attempt>,
    pub parent: Option<TraceParent>,
    /// The chain of calls that it belongs to.
    pub chain: Option<String>,
    pub content: Option<Content>,
    /// What guardrails found and did.
    pub guardrails: Option<Value>,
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
            "pool": route.and_then(|route| route.pool.as_ref()),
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
        if let Some(customer) = &self.customer {
            event["customer"] = json!(customer);
        }
        if let Some(chain) = &self.chain {
            event["chain"] = json!(chain);
        }
        if !self.tags.is_empty() {
            event["tags"] = json!(self.tags);
        }
        if let Some(guardrails) = &self.guardrails {
            event["guardrails"] = guardrails.clone();
        }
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
            pool: None,
        });
        let id = uuid::Uuid::now_v7().to_string();
        let text = |role, text: &str| vec![content::Message::text(role, text)];
        Self {
            id: id.clone(),
            key: "relayorb-test".to_owned(),
            team: None,
            user: None,
            customer: None,
            tags: Vec::new(),
            route: Some(route.clone()),
            api: Api::Chat,
            outcome: "completed",
            refused: false,
            budget: None,
            status: 200,
            streamed: true,
            started: now_nanos() - 1_500_000_000,
            first_token: Some(Duration::from_millis(400)),
            before: Some(Duration::from_millis(2)),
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
            chain: None,
            content: content.then(|| Content {
                input: text("user", "Is RelayOrb connected?"),
                output: text("assistant", "Yes, this is a test event."),
                truncated: false,
            }),
            guardrails: None,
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
pub fn timestamp(nanos: u64) -> String {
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

/// Where events and alerts go. Admins can change this while the gateway runs.
#[derive(Default)]
struct Outlets {
    queues: Vec<Arc<Queue<Event>>>,
    alerts: Vec<alerts::Channel>,
    /// How many of each come from the config file. Those stay first.
    from_file: (usize, usize),
    added: BTreeMap<String, Outlet>,
}

/// Where requests and alerts of one destination go.
type Ways = (Option<Arc<Queue<Event>>>, Option<alerts::Channel>);

/// A destination from the dashboard.
#[derive(Clone)]
struct Outlet {
    settings: Destination,
    /// The variables that it was made with, and digests of what they held.
    held: Vec<(String, Option<[u8; 32]>)>,
    /// Or why it can't work.
    works: Result<Ways, String>,
}

/// Watches all requests for the destinations in the config and in the dashboard.
pub struct Observer {
    /// What the config file says.
    settings: Logging,
    /// Whether the file has a `logging` field at all.
    in_file: bool,
    env: Read,
    routes: RwLock<HashMap<String, Arc<RouteInfo>>>,
    metrics: Mutex<metrics::Registry>,
    open: AtomicI64,
    outlets: RwLock<Arc<Outlets>>,
    kept: kept::Keeper,
    exporters: Vec<deliver::Exporter>,
    /// Who spent or was refused since the last look at budgets, with the budgets that didn't cover
    /// a request.
    spenders: Mutex<HashMap<Spender, HashSet<(Scope, &'static str)>>>,
    /// The customers and tags of recent requests, which can have budgets too.
    labels: Mutex<BTreeSet<Scope>>,
    metrics_token: Option<[u8; 32]>,
    client: reqwest::Client,
    /// Whether anyone wants to know about requests.
    active: AtomicBool,
    /// Whether anything needs prompts and answers.
    keeps_content: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Observer {
    /// Reads the destinations in the config and starts their queues.
    pub fn start(config: &Config, has_admin_key: bool, env: Read) -> Result<Arc<Self>> {
        let settings = config.logging.clone().unwrap_or_default();
        let destinations = Destinations::read(&settings, &env)?;
        let token = settings
            .prometheus
            .as_ref()
            .and_then(|prometheus| prometheus.token_env.as_deref());
        let metrics_token = token
            .map(|name| {
                let token = secret(&env, name)?;
                ensure!(token.len() >= 32, "{name} needs at least 32 characters");
                anyhow::Ok(config::digest(&token))
            })
            .transpose()?;
        ensure!(
            settings.prometheus.is_none() || metrics_token.is_some() || has_admin_key,
            "logging.prometheus needs token_env or an admin key, because /metrics shows who spends what"
        );
        let client = deliver::client()?;
        let queues: Vec<_> = destinations
            .events
            .into_iter()
            .map(|sink| Arc::new(Queue::start(sink, client.clone())))
            .collect();
        Ok(Arc::new(Self {
            routes: RwLock::default(),
            metrics: Mutex::default(),
            open: AtomicI64::new(0),
            outlets: RwLock::new(Arc::new(Outlets {
                from_file: (queues.len(), destinations.alerts.len()),
                queues,
                alerts: destinations.alerts,
                added: BTreeMap::new(),
            })),
            kept: kept::Keeper::new(settings.keep_content_days),
            exporters: destinations.metrics,
            spenders: Mutex::default(),
            labels: Mutex::default(),
            metrics_token,
            client,
            active: AtomicBool::new(config.logging.is_some()),
            keeps_content: AtomicBool::new(settings.wants_content()),
            in_file: config.logging.is_some(),
            settings,
            env,
        }))
    }

    fn outlets(&self) -> Arc<Outlets> {
        let outlets = self.outlets.read().unwrap_or_else(PoisonError::into_inner);
        outlets.clone()
    }

    /// Takes over the destinations from the dashboard. One that didn't change goes on, and one
    /// that couldn't work is tried again.
    pub fn adopt(&self, wanted: &Added) {
        let mut current = self.outlets.write().unwrap_or_else(PoisonError::into_inner);
        let goes_on = |name: &String, settings: &Destination| {
            let before = current.added.get(name)?;
            let same = |(name, held): &(String, _)| self.digest(name) == *held;
            // A key can have changed in the place that it comes from.
            let goes_on = before.settings == *settings && before.held.iter().all(same);
            (goes_on && before.works.is_ok()).then(|| before.clone())
        };
        let mut is_same = wanted.len() == current.added.len();
        let file = current.from_file;
        let mut next = Outlets {
            queues: current.queues[..file.0].to_vec(),
            alerts: current.alerts[..file.1].to_vec(),
            from_file: file,
            added: BTreeMap::new(),
        };
        let mut names: HashSet<String> = next.queues.iter().map(|it| it.name().into()).collect();
        names.extend(next.alerts.iter().map(|it| it.name.clone()));
        for (name, settings) in wanted {
            let title = unused(name, &mut names);
            let outlet = goes_on(name, settings).unwrap_or_else(|| {
                let made = self.outlet(&title, settings);
                let before = current.added.get(name);
                // One that fails as before leaves everything as it was.
                is_same &= before.is_some_and(|before| {
                    before.settings == *settings
                        && made.works.is_err()
                        && before.works.as_ref().err() == made.works.as_ref().err()
                });
                made
            });
            if let Ok((queue, channel)) = &outlet.works {
                next.queues.extend(queue.clone());
                next.alerts.extend(channel.clone());
            }
            next.added.insert(name.clone(), outlet);
        }
        if is_same {
            return;
        }
        let wants = |it: &Outlet| it.settings.alone(Some(&self.settings)).wants_content();
        self.keeps_content.store(
            self.settings.wants_content() || next.added.values().any(wants),
            Ordering::Relaxed,
        );
        self.active
            .store(self.in_file || !next.added.is_empty(), Ordering::Relaxed);
        let next = Arc::new(next);
        let last = std::mem::replace(&mut *current, next.clone());
        drop(current);
        for queue in &last.queues {
            if !next.queues.iter().any(|other| Arc::ptr_eq(queue, other)) {
                let queue = queue.clone();
                // What waits still belongs there.
                tokio::spawn(async move { queue.finish(GOODBYE).await });
            }
        }
    }

    /// Starts one destination from the dashboard.
    fn outlet(&self, name: &str, settings: &Destination) -> Outlet {
        let read: Mutex<Vec<String>> = Mutex::default();
        let env = |variable: &str| {
            lock(&read).push(variable.to_owned());
            (self.env)(variable)
        };
        let ready = Destinations::added(name, settings, &self.settings, &env);
        let queue = |sink| Arc::new(Queue::start(sink, self.client.clone()));
        let works = ready.map(|mut ready| (ready.events.pop().map(queue), ready.alerts.pop()));
        let names = std::mem::take(&mut *lock(&read));
        let held = names.into_iter().map(|name| {
            let digest = self.digest(&name);
            (name, digest)
        });
        Outlet {
            settings: settings.clone(),
            held: held.collect(),
            works: works.map_err(|err| format!("{err:#}")),
        }
    }

    fn digest(&self, variable: &str) -> Option<[u8; 32]> {
        (self.env)(variable).map(|value| config::digest(&value))
    }

    /// Sends a sample to every destination.
    pub async fn try_all(&self, config: &Config, added: &Added) -> Result<Vec<trial::Trial>> {
        try_destinations(config, added, &self.env).await
    }

    /// Whether prompts and answers go anywhere outside the gateway.
    pub fn sends_content(&self) -> bool {
        let sends = |it: &Outlet| it.settings.alone(Some(&self.settings)).sends_content();
        self.settings.sends_content() || self.outlets().added.values().any(sends)
    }

    /// Destinations from the dashboard, and why one can't work.
    pub fn added(&self) -> Vec<(String, Destination, Option<String>)> {
        let outlets = self.outlets();
        let all = outlets.added.iter();
        all.map(|(name, it)| (name.clone(), it.settings.clone(), it.works.clone().err()))
            .collect()
    }

    /// Takes note of the routes, which can change while the gateway runs.
    pub fn know(&self, config: &Config) {
        let mut routes = self.routes.write().unwrap_or_else(PoisonError::into_inner);
        *routes = config
            .routes
            .iter()
            .map(|(alias, route)| {
                let pool = config.public_name(alias);
                let info = RouteInfo {
                    pool: (pool != alias).then(|| pool.to_owned()),
                    ..RouteInfo::new(alias, route)
                };
                (alias.clone(), Arc::new(info))
            })
            .collect();
        // What a route did with other settings says nothing about it now.
        lock(&self.metrics)
            .health
            .retain(|route, _| match route.provider {
                TOOLS => config.mcp_servers.contains_key(&route.alias),
                AGENTS => config.agents.contains_key(&route.model),
                PASS_THROUGH => config.pass_through.contains_key(&route.alias),
                _ => routes.get(&route.alias) == Some(route),
            });
    }

    fn route(&self, name: &str) -> Option<Arc<RouteInfo>> {
        let routes = self.routes.read().unwrap_or_else(PoisonError::into_inner);
        routes.get(name).cloned()
    }

    fn record(&self, event: Event) {
        lock(&self.metrics).record(&event);
        let outlets = self.outlets();
        if !outlets.alerts.is_empty() && !self.settings.alerts.budget_percent.is_empty() {
            let spender = Spender {
                key: event.key.clone(),
                team: event.team.clone(),
                user: event.user.clone(),
            };
            let customer = event.customer.iter().cloned().map(Scope::Customer);
            let tags = event.tags.iter().cloned().map(Scope::Tag);
            lock(&self.labels).extend(customer.chain(tags));
            lock(&self.spenders)
                .entry(spender)
                .or_default()
                .extend(event.budget.clone());
        }
        let event = Arc::new(event);
        self.kept.push(&event);
        for queue in &outlets.queues {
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

    pub fn alert_channels(&self) -> Vec<String> {
        let outlets = self.outlets();
        let channels = outlets.alerts.iter();
        channels.map(|channel| channel.name.clone()).collect()
    }

    /// How many events each destination got, lost and still has waiting.
    pub fn deliveries(&self) -> Vec<(String, deliver::Counts)> {
        self.outlets()
            .queues
            .iter()
            .map(|queue| (queue.name().to_owned(), queue.counts()))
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
    /// One from the dashboard, under its name there.
    fn added(name: &str, settings: &Destination, file: &Logging, env: Env) -> Result<Self> {
        let alone = settings.alone(Some(file));
        alone.validate()?;
        let mut ready = Self::read_with(&alone, env, false)?;
        // Those are about the whole gateway, whose operator has the config file.
        ready.metrics.clear();
        ensure!(
            !ready.events.is_empty() || !ready.alerts.is_empty(),
            "the OTEL_* variables of the gateway turn OpenTelemetry off"
        );
        for sink in &mut ready.events {
            sink.name = name.to_owned();
        }
        for channel in &mut ready.alerts {
            channel.name = name.to_owned();
        }
        Ok(ready)
    }

    /// Those in the config file.
    fn read(settings: &Logging, env: Env) -> Result<Self> {
        Self::read_with(settings, env, true)
    }

    fn read_with(settings: &Logging, env: Env, in_file: bool) -> Result<Self> {
        let (mut events, mut alerts, mut metrics) = (Vec::new(), Vec::new(), Vec::new());
        let whole = settings;
        // Metrics are about the whole gateway, so a destination for some doesn't get them.
        for settings in &whole.opentelemetry {
            let audience = settings.audience();
            // Headers in the standard variables usually have the key of one server. Another one
            // must not get it.
            let is_only = in_file && whole.opentelemetry.len() == 1;
            let shares = is_only || otlp::is_usual_server(settings, env);
            let (spans, exporter) = otlp::opentelemetry(settings, env, shares)?;
            metrics.extend(exporter.filter(|_| audience.is_everyone()));
            events.extend(spans.map(|sink| for_audience(sink, audience, whole)));
        }
        for settings in &whole.langfuse {
            let sink = otlp::langfuse(settings, env)?;
            events.push(for_audience(sink, settings.audience(), whole));
        }
        for settings in &whole.tracing {
            let sink = tracing::tracing(settings, env)?;
            events.push(for_audience(sink, settings.audience(), whole));
        }
        for settings in &whole.datadog {
            let audience = settings.audience();
            let (spans, exporter) = datadog::datadog(settings, env)?;
            metrics.extend(audience.is_everyone().then_some(exporter));
            events.push(for_audience(spans, audience, whole));
        }
        for settings in &whole.s3 {
            let sink = s3::s3(settings, env)?;
            events.push(for_audience(sink, settings.audience(), whole));
        }
        for settings in &whole.webhooks {
            let audience = settings.audience();
            let (requests, channel) = webhook::webhook(settings, env)?;
            events.extend(requests.map(|sink| for_audience(sink, audience.clone(), whole)));
            alerts.extend(channel.map(|channel| alerts::Channel {
                name: audience.name(&channel.name),
                ..channel
            }));
        }
        for settings in &whole.slack {
            alerts.push(webhook::slack(settings, env)?);
        }
        for settings in &whole.microsoft_teams {
            alerts.push(webhook::microsoft_teams(settings, env)?);
        }
        for settings in &whole.pagerduty {
            alerts.push(webhook::pagerduty(settings, env)?);
        }
        for settings in &whole.email {
            alerts.push(mail::email(settings, env)?);
        }
        // The ledger remembers by name which destination heard which alert.
        let mut names = HashSet::new();
        for sink in &mut events {
            sink.name = unused(&sink.name, &mut names);
        }
        let mut names = HashSet::new();
        for channel in &mut alerts {
            channel.name = unused(&channel.name, &mut names);
        }
        Ok(Self {
            events,
            alerts,
            metrics,
        })
    }
}

/// The name, with a number if another destination has it.
fn unused(name: &str, taken: &mut HashSet<String>) -> String {
    (1..)
        .map(|count| match count {
            1 => name.to_owned(),
            count => format!("{name} {count}"),
        })
        .find(|name| taken.insert(name.clone()))
        .unwrap_or_default()
}

/// Gives a destination only the events, and the parts of them, that are for it.
fn for_audience(
    sink: deliver::Sink<Event>,
    audience: Audience,
    settings: &Logging,
) -> deliver::Sink<Event> {
    let deliver::Sink {
        name,
        render,
        wants,
        pace,
        advice,
    } = sink;
    let name = audience.name(&name);
    // Others may get the text that this one doesn't.
    let hides = !audience.content.unwrap_or(settings.content);
    deliver::Sink {
        name,
        render: Arc::new(move |events| {
            if !hides {
                return render(events);
            }
            let without: Vec<Arc<Event>> = events
                .iter()
                .map(|event| match &event.content {
                    Some(_) => Arc::new(Event {
                        content: None,
                        ..Event::clone(event)
                    }),
                    None => event.clone(),
                })
                .collect();
            render(&without)
        }),
        wants: Arc::new(move |event: &Event| {
            wants(event) && audience.has(event.team.as_deref(), Some(&event.key))
        }),
        pace,
        advice,
    }
}

/// Only keeps prompts and answers.
#[cfg(test)]
pub async fn keep(observer: Arc<Observer>, ledger: super::Ledger) {
    observer.kept.run(&ledger).await;
}

/// Sends alerts and metrics for as long as the gateway runs.
pub async fn run(gateway: Arc<Gateway>) {
    let Some(observer) = gateway.observer.clone() else {
        return;
    };
    let mut loops = tokio::task::JoinSet::new();
    loops.spawn(alerts::watch(gateway.clone(), observer.clone()));
    let (ledger, keeping) = (gateway.ledger.clone(), observer.clone());
    loops.spawn(async move { keeping.kept.run(&ledger).await });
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
    let outlets = observer.outlets();
    let _ = tokio::join!(
        tokio::time::timeout(LAST_CALL, last),
        tokio::time::timeout(LAST_CALL, observer.kept.save(&gateway.ledger)),
        futures_util::future::join_all(outlets.queues.iter().map(|queue| queue.finish(LAST_CALL)))
    );
    let ledger = gateway.ledger.clone();
    let _ = database(move || ledger.flush(LAST_CALL)).await;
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
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    parent: Option<TraceParent>,
    chain: Option<String>,
    who: Option<Spender>,
    customer: Option<String>,
    tags: Vec<String>,
    refusal: Option<Refusal>,
    status: u16,
    streamed: bool,
    first_token: Option<Duration>,
    before: Option<Duration>,
    ended: Option<Duration>,
    attempts: Vec<Attempt>,
    content: Option<Content>,
    guardrails: Option<Value>,
}

struct Refusal {
    code: &'static str,
    id: String,
    route: Option<Arc<RouteInfo>>,
    budget: Option<(Scope, &'static str)>,
}

impl Watch {
    pub fn open(observer: Option<&Arc<Observer>>, api: Api, headers: &HeaderMap) -> Self {
        let observer = observer.filter(|it| it.active.load(Ordering::Relaxed));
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
                state: Mutex::new(State {
                    parent: TraceParent::read(headers),
                    content: (observer.keeps_content.load(Ordering::Relaxed) && wanted)
                        .then(Content::default),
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
        self.labels(caller);
    }

    /// Whom a request is for can also be in its body, which is read later.
    pub fn labels(&self, caller: &Caller) {
        self.change(|_, state| {
            state.customer.clone_from(&caller.customer);
            state.tags = caller.all_tags();
            if let Some(link) = &caller.link {
                state.chain = Some(link.chain.clone());
                // An agent that takes part in tracing says itself where in the trace it is.
                let is_told = (state.parent.as_ref()).is_some_and(|it| it.trace == link.trace);
                // The first call has the chain's trace anyway, as both come from its ID.
                let is_first = link.trace == chain::trace_of(&link.chain)
                    && link.path.strip_suffix('/') == Some(&link.chain);
                if !(is_told || is_first) {
                    state.parent = Some(TraceParent {
                        trace: link.trace.clone(),
                        span: link
                            .parent
                            .as_deref()
                            .map(chain::span_of)
                            .unwrap_or_default(),
                        sampled: true,
                    });
                }
            }
        });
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

    /// Whether the text of this request goes anywhere.
    pub fn reads_content(&self) -> bool {
        let mut reads = false;
        self.change(|_, state| reads = state.content.is_some());
        reads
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
                route: route.and_then(|route| match open.api {
                    Api::Tool => route
                        .split_once('/')
                        .map(|(server, _)| Arc::new(RouteInfo::tool(server, route))),
                    Api::Agent => Some(Arc::new(RouteInfo::agent(route))),
                    Api::PassThrough => Some(Arc::new(RouteInfo::passed(route))),
                    _ => open.observer.route(route),
                }),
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

    /// Notes what guardrails did so far.
    pub fn guarded(&self, notes: Option<&Value>) {
        if let Some(notes) = notes {
            self.change(|_, state| state.guardrails = Some(notes.clone()));
        }
    }

    /// Notes what the client got.
    pub fn answered(&self, status: StatusCode) {
        self.change(|_, state| state.status = status.as_u16());
    }

    /// Says that there is nothing to log here, because each answer is logged by itself.
    pub fn dismiss(&self) {
        self.change(|_, state| state.who = None);
    }

    /// Follows one attempt at a provider. The route may be gone from the config by now.
    pub fn attempt(&self, id: &str, alias: &str, route: &RouteSettings, reserved: i64) -> Try {
        self.follow(id, reserved, || {
            let open = self.0.as_ref();
            let known = open.and_then(|open| open.observer.route(alias));
            RouteInfo {
                pool: known.and_then(|known| known.pool.clone()),
                ..RouteInfo::new(alias, route)
            }
        })
    }

    /// Follows a call of a tool, which is named `server/tool`.
    pub fn tool(&self, id: &str, server: &str, tool: &str, reserved: i64) -> Try {
        self.follow(id, reserved, || RouteInfo::tool(server, tool))
    }

    /// Follows a message to an agent.
    pub fn agent(&self, id: &str, name: &str, reserved: i64) -> Try {
        self.follow(id, reserved, || RouteInfo::agent(name))
    }

    /// Follows a request to a path that is passed on.
    pub fn passed(&self, id: &str, path: &str, reserved: i64) -> Try {
        self.follow(id, reserved, || RouteInfo::passed(path))
    }

    fn follow(&self, id: &str, reserved: i64, route: impl FnOnce() -> RouteInfo) -> Try {
        let mut index = 0;
        self.change(|open, state| {
            index = state.attempts.len();
            state.before.get_or_insert_with(|| open.began.elapsed());
            state.attempts.push(Attempt {
                id: id.to_owned(),
                route: Arc::new(route()),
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

    /// Lets the request go on without this attempt, whose cost is known only later. What the
    /// provider still does for it gets an entry of its own.
    pub fn apart(&self) -> Self {
        let mut apart = Watch::default();
        self.watch.change(|open, state| {
            let Some(attempt) = state.attempts.get(self.index) else {
                return;
            };
            open.observer.open.fetch_add(1, Ordering::Relaxed);
            apart = Watch(Some(Arc::new(Open {
                observer: open.observer.clone(),
                api: open.api,
                began: open.began,
                started: open.started,
                state: Mutex::new(State {
                    chain: state.chain.clone(),
                    who: state.who.clone(),
                    customer: state.customer.clone(),
                    tags: state.tags.clone(),
                    status: StatusCode::GATEWAY_TIMEOUT.as_u16(),
                    attempts: vec![attempt.clone()],
                    ..State::default()
                }),
            })));
        });
        self.settled("unanswered", None, 0);
        Self {
            watch: apart,
            index: 0,
        }
    }

    /// Leaves an attempt that was set apart out of the logs, because it came to nothing.
    pub fn dismiss(&self) {
        self.watch.dismiss();
    }

    pub fn status(&self, status: u16) {
        self.change(|attempt| attempt.status = Some(status));
    }

    pub fn guarded(&self, notes: Option<&Value>) {
        self.watch.guarded(notes);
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

    /// Whether someone wants to read the answer.
    pub fn reads(&self) -> bool {
        self.transcript.is_some()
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
                lock(&self.observer.metrics).refuse(refusal.code, String::new());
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
            customer: state.customer,
            tags: state.tags,
            route,
            api: self.api,
            outcome,
            refused,
            budget,
            status: state.status,
            streamed: state.streamed,
            started: self.started,
            first_token: state.first_token,
            before: state.before,
            duration,
            attempts: state.attempts,
            parent: state.parent,
            chain: state.chain,
            content: state.content,
            guardrails: state.guardrails,
        });
    }
}

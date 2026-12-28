//! Alerts about budgets, providers, prices and lost events.
//!
//! An alert is a fact with an ID. The ledger remembers which destination was told which fact, so
//! gateways that share a ledger, and one that restarts, say each fact once.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use serde_json::{json, Value};

use super::{
    deliver::{self, Advice, Call, Reply},
    lock,
    mail::Progress,
    metrics::Health,
    settings::Audience,
    Observer, RouteInfo, Spender,
};
use crate::{
    gateway::{
        config::{digest, Config, Limits},
        db::args,
        http::{database, Gateway},
        ledger::{
            month_start, scopes, totals_with, week_start, Ledger, Scope, AGENTS, AGENT_PREFIX,
        },
        live::Live,
        people::{self, Customer, Organization, Tag, Team, User, Whole},
        prices::today,
    },
    store::now_ms,
};

const TICK: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 10_000 });
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 1_440 * MINUTE_MS;
/// How long a gateway has to deliver an alert before another one may try.
const LEASE_MS: i64 = 5 * MINUTE_MS;
/// With the longest wait for a mail server, this has to end before the lease does.
const TRY_FOR: Duration = Duration::from_secs(180);
const ASK_AGAIN_MS: i64 = MINUTE_MS;
/// How long after a problem ends it counts as a new one.
const QUIET_MS: i64 = 60 * MINUTE_MS;
/// How many failures in a row, over how much time, mean that a provider keeps failing. People want
/// to know before the minute is over if every request fails, but a blip of a second isn't news.
const FAILING: [(u32, i64); 2] = [(5, 10_000), (3, MINUTE_MS)];
/// Too many requests is often over in seconds.
const LIMITED: [(u32, i64); 1] = [(5, MINUTE_MS)];
/// The most budgets that metrics show.
const MOST_BUDGETS: usize = 10_000;

/// Something worth telling people once.
#[derive(Clone, Debug)]
pub struct Alert {
    pub id: String,
    pub kind: &'static str,
    pub title: String,
    pub text: String,
    details: Value,
    /// When it was first sent, which tells it from an earlier one with the same ID.
    pub told_ms: i64,
    /// When the same ID may be told again.
    expires_ms: i64,
    /// Facts that say more than this one. Once one was told, this isn't news.
    beyond: Vec<String>,
    /// Whose budget this is about.
    scope: Option<Scope>,
    /// The team of the key that this is about.
    team: Option<String>,
    /// The users behind the budget, or whoever leads them.
    owners: Vec<String>,
    /// The dashboard.
    pub link: Option<String>,
}

impl Alert {
    fn new(id: String, kind: &'static str, title: String, text: String) -> Self {
        Self {
            id,
            kind,
            title,
            text,
            details: json!({}),
            told_ms: now_ms(),
            expires_ms: now_ms() + QUIET_MS,
            beyond: Vec::new(),
            scope: None,
            team: None,
            owners: Vec::new(),
            link: None,
        }
    }

    pub fn sample() -> Self {
        Self::new(
            format!("test:{}", uuid::Uuid::now_v7()),
            "test",
            "RelayOrb test alert".to_owned(),
            "Alerts from RelayOrb arrive here. Nothing is wrong.".to_owned(),
        )
    }

    /// The addresses of the people whom the budget concerns, as far as their names are such.
    pub fn owners(&self) -> impl Iterator<Item = &String> {
        let owners = self.owners.iter();
        owners.filter(|name| super::mail::is_address(name))
    }

    /// Whether something doesn't work at the moment.
    pub fn is_urgent(&self) -> bool {
        self.kind == "provider_failing" || self.details["percent"] == 100
    }

    pub fn json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "title": self.title,
            "text": self.text,
            "details": self.details,
        })
    }
}

/// An alert on its way.
pub enum Delivery {
    Web(Call),
    Mail(super::mail::Letter),
}

impl Delivery {
    pub async fn send(self, client: &reqwest::Client, progress: &mut Progress) -> Reply {
        match self {
            Self::Web(call) => deliver::send(client, call).await,
            Self::Mail(letter) => letter.send(progress).await,
        }
    }
}

type Render = dyn Fn(&Alert) -> Result<Delivery> + Send + Sync;

/// Where alerts go.
#[derive(Clone)]
pub struct Channel {
    pub name: String,
    pub render: Arc<Render>,
    pub advice: Advice,
    /// Whose budgets it hears about. Only a channel for everyone hears the rest.
    pub audience: Audience,
}

impl Channel {
    fn wants(&self, alert: &Alert) -> bool {
        let Some(scope) = &alert.scope else {
            return self.audience.only.is_none();
        };
        match scope.whose() {
            Scope::Key(key) => self.audience.has(alert.team.as_deref(), Some(key)),
            Scope::Team(team) | Scope::Member(team, _) => self.audience.has(Some(team), None),
            _ => self.audience.only.is_none(),
        }
    }
}

/// One budget and how much of it is used.
pub struct Budget {
    pub scope: Scope,
    /// The team of a key.
    team: Option<String>,
    /// The user who has it or whose key has it, the leads of the team, or the organization's
    /// admins.
    owners: Vec<String>,
    /// Everyone else who can't go on once it's used up.
    others: Vec<String>,
    pub period: &'static str,
    /// The UTC day the period began. Zero for a lifetime budget.
    start: i64,
    pub limit: i64,
    pub spent: i64,
    held: i64,
}

impl Budget {
    pub fn remaining(&self) -> i64 {
        self.limit
            .saturating_sub(self.spent)
            .saturating_sub(self.held)
    }

    pub fn kind_and_name(&self) -> (&'static str, String) {
        self.scope.kind_and_name()
    }

    /// The first moment that doesn't belong to this period any more.
    fn end_ms(&self) -> i64 {
        let next = match self.period {
            "daily" => self.start + 1,
            "weekly" => self.start + 7,
            // No month has more than 31 days.
            "monthly" => month_start(self.start + 31),
            _ => return i64::MAX,
        };
        next * DAY_MS
    }

    fn reached(&self, percent: u32) -> bool {
        i128::from(self.spent) * 100 >= i128::from(self.limit) * i128::from(percent)
    }

    /// The alert for the highest share that was reached. A budget is used up when it can't cover
    /// the next request, which is usually a little before the last cent.
    pub(super) fn alert(&self, percents: &[u32], refused: bool) -> Option<Alert> {
        let used_up = self.reached(100) || refused && self.reached(90);
        let percent = *percents
            .iter()
            .filter(|percent| self.reached(**percent) || **percent == 100 && used_up)
            .max()?;
        let (kind, name) = self.kind_and_name();
        let id = |percent: u32| {
            let (period, start, limit) = (self.period, self.start, self.limit);
            format!("budget:{kind}:{name}:{period}:{start}:{limit}:{percent}")
        };
        let whose = self.scope.describe();
        let period = self.period;
        let title = if percent == 100 {
            format!("{whose} has used up its {period} budget")
        } else {
            format!("{whose} has used {percent}% of its {period} budget")
        };
        let mut text = format!("{} of {} spent.", usd(self.spent), usd(self.limit));
        if percent == 100 {
            text += " Requests that don't fit are refused";
            text += match period {
                "lifetime" => " until the budget is raised.",
                "daily" => " until midnight UTC, or until the budget is raised.",
                "weekly" => " until Monday at midnight UTC, or until the budget is raised.",
                _ => " until next month in UTC, or until the budget is raised.",
            };
        }
        let mut alert = Alert::new(id(percent), "budget", title, text);
        alert.scope = Some(self.scope.clone());
        alert.team = self.team.clone();
        alert.owners = self.owners.clone();
        if percent == 100 {
            alert.owners.extend(self.others.iter().cloned());
        }
        alert.expires_ms = self.end_ms();
        alert.beyond = percents
            .iter()
            .filter(|other| **other > percent)
            .map(|other| id(*other))
            .collect();
        alert.details = json!({
            "scope": kind,
            "name": name,
            "period": period,
            "percent": percent,
            "budget_micros": self.limit,
            "spent_micros": self.spent,
        });
        Some(alert)
    }
}

fn usd(micros: i64) -> String {
    let dollars = micros as f64 / 1_000_000.0;
    if micros % 10_000 == 0 || micros >= 1_000_000 {
        format!("${dollars:.2}")
    } else {
        format!("${dollars:.4}")
    }
}

/// Every budget, or only those that these scopes have.
pub fn budgets(
    config: &Config,
    ledger: &Ledger,
    only: Option<&BTreeSet<Scope>>,
) -> Result<Vec<Budget>> {
    let now = now_ms();
    let mut limited: Vec<(Scope, Limits)> = config
        .apps
        .iter()
        .map(|(name, app)| (Scope::Key(name.clone()), app.limits()))
        .collect();
    let active = ledger.keys()?.into_iter().filter(|key| {
        key.revoked_ms.is_none() && key.expires_ms.is_none_or(|expires| expires > now)
    });
    let teams: HashMap<String, String> = config
        .apps
        .iter()
        .filter_map(|(name, app)| Some((name.clone(), app.team.clone()?)))
        .chain(
            ledger
                .keys()?
                .into_iter()
                .filter_map(|key| Some((key.name, key.settings.team?))),
        )
        .collect();
    let active: Vec<_> = active.collect();
    let owners: HashMap<String, String> = config
        .apps
        .iter()
        .filter_map(|(name, app)| Some((name.clone(), app.user.clone()?)))
        .chain(
            active
                .iter()
                .filter_map(|key| Some((key.name.clone(), key.settings.user.clone()?))),
        )
        .collect();
    let models = |of: Scope, limits: BTreeMap<String, Limits>| {
        let models = limits.into_iter();
        models.map(move |(name, limits)| (Scope::Model(Box::new(of.clone()), name), limits))
    };
    for (name, app) in &config.apps {
        limited.extend(models(Scope::Key(name.clone()), app.per_model.clone()));
    }
    for (name, agent) in &config.agents {
        let agents = Scope::Model(Box::new(Scope::Everything), format!("{AGENT_PREFIX}{name}"));
        limited.push((agents, agent.limits.clone()));
    }
    for key in active {
        let limits = key.settings.limits();
        limited.push((Scope::Key(key.name.clone()), limits));
        limited.extend(models(Scope::Key(key.name), key.settings.per_model));
    }
    let wanted = |(scope, limits): &(Scope, Limits)| {
        limits.budgets().iter().any(Option::is_some)
            && only.is_none_or(|only| only.contains(scope.owner_of_limits()))
    };
    limited.retain(wanted);
    let mut only_groups = only.cloned();
    let names = config.names();
    ledger.read(move |db| {
        let mut all: Vec<(Scope, Limits)> = Vec::new();
        let users = people::groups::<User>(db)?;
        // Leads and members of teams, and the admins of organizations.
        let (mut leads, mut members) = (HashMap::new(), HashMap::new());
        let mut admins: HashMap<String, Vec<String>> = HashMap::new();
        for (name, user, _) in users.iter().filter(|(_, user, _)| !user.disabled) {
            for (team, role) in &user.teams {
                let list = match role {
                    people::TeamRole::Lead => &mut leads,
                    people::TeamRole::Member => &mut members,
                };
                let list: &mut Vec<String> = list.entry(team.clone()).or_default();
                list.push(name.clone());
            }
            for above in &user.organizations {
                admins.entry(above.clone()).or_default().push(name.clone());
            }
        }
        for (name, team, _) in people::groups::<Team>(db)? {
            if let (Some(only), Some(above)) = (&mut only_groups, &team.organization) {
                if only.contains(&Scope::Team(name.clone())) {
                    only.insert(Scope::Organization(above.clone()));
                }
            }
            let members = users
                .iter()
                .filter(|(_, user, _)| user.teams.contains_key(&name));
            for (user, ..) in members {
                let limits = team.members.get(user).unwrap_or(&team.per_member);
                let scope = Scope::Member(name.clone(), user.clone());
                all.push((scope, limits.clone()));
            }
            all.extend(models(Scope::Team(name.clone()), team.per_model));
            all.push((Scope::Team(name), team.limits));
        }
        for (name, user, _) in users {
            all.extend(models(Scope::User(name.clone()), user.per_model));
            all.push((Scope::User(name), user.limits));
        }
        for (_, whole, _) in people::groups::<Whole>(db)? {
            all.push((Scope::Everything, whole.limits));
            all.extend(models(Scope::Everything, whole.per_model));
            for (provider, limits) in whole.per_provider {
                all.push((Scope::Provider(provider), limits));
            }
        }
        for (name, above, _) in people::groups::<Organization>(db)? {
            all.extend(models(Scope::Organization(name.clone()), above.per_model));
            all.push((Scope::Organization(name), above.limits));
        }
        for (name, tag, _) in people::groups::<Tag>(db)? {
            all.push((Scope::Tag(name), tag.limits));
        }
        for (name, customer, _) in people::groups::<Customer>(db)? {
            all.push((Scope::Customer(name), customer.limits));
        }
        all.retain(|(scope, limits)| {
            limits.budgets().iter().any(Option::is_some)
                && only_groups
                    .as_ref()
                    .is_none_or(|only| only.contains(scope.owner_of_limits()))
        });
        all.append(&mut limited);
        all.truncate(MOST_BUDGETS);
        let day = today();
        let scopes: Vec<Scope> = all.iter().map(|(scope, _)| scope.clone()).collect();
        let totals = totals_with(db, &scopes, &names, now_ms())?;
        ensure!(day == today(), "a new day began while reading the budgets");
        let mut budgets = Vec::new();
        for ((scope, limits), totals) in all.into_iter().zip(totals) {
            for (period, limit, spent) in totals.budgets(&limits) {
                budgets.push(Budget {
                    scope: scope.clone(),
                    team: match scope.whose() {
                        Scope::Key(key) => teams.get(key).cloned(),
                        _ => None,
                    },
                    owners: match scope.whose() {
                        Scope::Key(key) => owners.get(key).cloned().into_iter().collect(),
                        Scope::User(user) | Scope::Member(_, user) => vec![user.clone()],
                        Scope::Team(team) => leads.get(team).cloned().unwrap_or_default(),
                        Scope::Organization(name) => admins.get(name).cloned().unwrap_or_default(),
                        _ => Vec::new(),
                    },
                    others: match scope {
                        Scope::Team(ref team) => members.get(team).cloned().unwrap_or_default(),
                        _ => Vec::new(),
                    },
                    period,
                    start: match period {
                        "daily" => day,
                        "weekly" => week_start(day),
                        "monthly" => month_start(day),
                        _ => 0,
                    },
                    limit,
                    spent,
                    held: totals.held_micros,
                });
            }
        }
        Ok(budgets)
    })
}

/// The scopes that recent requests belong to.
fn touched<'a>(spenders: impl Iterator<Item = &'a Spender>) -> BTreeSet<Scope> {
    let mut all = BTreeSet::new();
    for spender in spenders {
        let app = crate::gateway::config::App {
            team: spender.team.clone(),
            user: spender.user.clone(),
            ..Default::default()
        };
        all.extend(scopes(&spender.key, &app));
    }
    all
}

fn keeps_failing(health: &Health) -> bool {
    let limits = match health.error.as_str() {
        "429" => &LIMITED[..],
        _ => &FAILING[..],
    };
    limits.iter().any(|(failures, time)| {
        health.failures >= *failures && health.last_ms - health.since_ms >= *time
    })
}

fn provider_id(route: &RouteInfo) -> String {
    format!("provider:{}", route.alias)
}

fn provider_alerts(health: &HashMap<Arc<RouteInfo>, Health>, now: i64) -> Vec<Alert> {
    health
        .iter()
        .filter(|(_, health)| keeps_failing(health) && now - health.last_ms < 10 * MINUTE_MS)
        .map(|(route, health)| {
            let what = match health.error.as_str() {
                "401" | "403" => "Its key may be wrong or revoked.",
                "402" => "The account may be out of credit.",
                "404" => "The model or the address may be wrong.",
                "429" => "Its rate limit or quota is reached.",
                _ => "The provider may have an outage.",
            };
            let (title, text) = if route.provider == AGENTS {
                (
                    format!("Agent {} keeps failing", route.model),
                    format!(
                        "{} messages in a row failed, most recently with {}. It may be down, or \
                         its address or token may be wrong.",
                        health.failures, health.error
                    ),
                )
            } else {
                (
                    format!("Route {} keeps failing", route.alias),
                    format!(
                        "{} attempts in a row at {} ({}) failed, most recently with {}. {what}",
                        health.failures, route.provider, route.model, health.error
                    ),
                )
            };
            let mut alert = Alert::new(provider_id(route), "provider_failing", title, text);
            alert.details = json!({
                "route": route.alias,
                "provider": route.provider,
                "model": route.model,
                "error": health.error,
                "failures": health.failures,
            });
            alert
        })
        .collect()
}

fn price_alerts(live: &Live) -> Vec<Alert> {
    let priced = &live.priced;
    let routes = || {
        priced
            .routes
            .iter()
            .filter_map(|(name, route)| Some((name, route.as_ref().ok()?)))
    };
    let mut alerts = Vec::new();
    let old: Vec<String> = routes()
        .filter_map(|(name, route)| {
            let listing = route.listing.as_ref().filter(|listing| listing.stale)?;
            Some(format!("{name} (checked {} days ago)", listing.age_days))
        })
        .collect();
    if !old.is_empty() {
        alerts.push(Alert::new(
            "prices:old".to_owned(),
            "prices_old",
            "Some prices are old".to_owned(),
            format!(
                "Costs may be wrong for {}. Run `relayorb gateway prices update`, or check that \
                 this gateway can fetch the price list.",
                old.join(", ")
            ),
        ));
    }
    let waiting: Vec<String> = live
        .price_warnings()
        .into_iter()
        .map(|(name, warning)| format!("{name}: {warning}"))
        .collect();
    if !waiting.is_empty() {
        let text = waiting.join("\n");
        alerts.push(Alert::new(
            format!("prices:waiting:{}", hex::encode(&digest(&text)[..8])),
            "price_change_waiting",
            "Prices need your attention".to_owned(),
            text,
        ));
    }
    for alert in &mut alerts {
        alert.expires_ms = now_ms() + 7 * DAY_MS;
    }
    alerts
}

fn dropped_alert(destination: &str, dropped: u64) -> Alert {
    let mut alert = Alert::new(
        format!("dropped:{destination}"),
        "events_dropped",
        format!("RelayOrb is losing log events for {destination}"),
        format!(
            "{dropped} events were dropped because {destination} is down, too slow or refuses \
             them. Requests and budgets aren't affected. Run `relayorb gateway logging test` to \
             see what is wrong."
        ),
    );
    alert.details = json!({"destination":destination,"dropped":dropped});
    alert
}

/// Whether an alert that still waits to be told is about something that has passed.
pub(super) async fn is_over(
    gateway: &Arc<Gateway>,
    observer: &Observer,
    alert: &Alert,
) -> Result<bool> {
    if let Some(scope) = alert.scope.clone() {
        let state = gateway.clone();
        let only = BTreeSet::from([scope.owner_of_limits().clone()]);
        let found = database(move || budgets(&state.config(), &state.ledger, Some(&only))).await?;
        let percents = &observer.settings.alerts.budget_percent;
        // Whether a request was refused isn't known any more, so either will do.
        return Ok(!found.iter().any(|budget| {
            [true, false]
                .into_iter()
                .filter_map(|refused| budget.alert(percents, refused))
                .any(|now| now.id == alert.id)
        }));
    }
    Ok(match alert.kind {
        // A route that nobody uses for a while hasn't recovered.
        "provider_failing" => !lock(&observer.metrics)
            .health
            .iter()
            .any(|(route, health)| keeps_failing(health) && provider_id(route) == alert.id),
        "prices_old" | "price_change_waiting" => !price_alerts(&gateway.live())
            .iter()
            .any(|now| now.id == alert.id),
        // Lost events stay lost.
        _ => false,
    })
}

/// Alerts that some channel may still have to hear, by ID, and what each channel has been told,
/// until when.
struct Told {
    current: Arc<std::sync::Mutex<BTreeMap<String, Alert>>>,
    by_channel: Vec<Arc<std::sync::Mutex<HashMap<String, i64>>>>,
}

impl Told {
    fn new(channels: &[Channel]) -> Self {
        Self {
            current: Arc::default(),
            by_channel: channels.iter().map(|_| Arc::default()).collect(),
        }
    }
}

/// Looks for something to say every few seconds.
pub(super) async fn watch(gateway: Arc<Gateway>, observer: Arc<Observer>) {
    let settings = &observer.settings.alerts;
    let mut outlets = observer.outlets();
    let mut told = Told::new(&outlets.alerts);
    let mut busy: Vec<Option<tokio::task::JoinHandle<()>>> = Vec::new();
    busy.resize_with(outlets.alerts.len(), || None);
    let mut dropped: HashMap<String, u64> = HashMap::new();
    let mut everyone = true;
    loop {
        let latest = observer.outlets();
        if !Arc::ptr_eq(&latest, &outlets) {
            // A new destination may have missed something. The ledger knows what the others heard.
            outlets = latest;
            told = Told {
                current: told.current.clone(),
                ..Told::new(&outlets.alerts)
            };
            busy.clear();
            busy.resize_with(outlets.alerts.len(), || None);
            everyone = true;
        }
        if outlets.alerts.is_empty() {
            tokio::time::sleep(TICK).await;
            continue;
        }
        let now = now_ms();
        let mut alerts = Vec::new();
        if !settings.budget_percent.is_empty() {
            let spenders = std::mem::take(&mut *lock(&observer.spenders));
            let labels = std::mem::take(&mut *lock(&observer.labels));
            if everyone || !spenders.is_empty() {
                let mut scopes = touched(spenders.keys());
                scopes.extend(labels);
                let refused: HashSet<_> = spenders.into_values().flatten().collect();
                let state = gateway.clone();
                let only = (!everyone).then_some(scopes);
                let found =
                    database(move || budgets(&state.config(), &state.ledger, only.as_ref())).await;
                match found {
                    Ok(found) => {
                        everyone = false;
                        alerts.extend(found.iter().filter_map(|budget| {
                            let refused = refused.contains(&(budget.scope.clone(), budget.period));
                            budget.alert(&settings.budget_percent, refused)
                        }));
                    }
                    // Look at all of them once the ledger answers again.
                    Err(_) => everyone = true,
                }
            }
        }
        if settings.providers {
            alerts.extend(provider_alerts(&lock(&observer.metrics).health, now));
        }
        if settings.prices {
            alerts.extend(price_alerts(&gateway.live()));
        }
        if settings.dropped_events {
            for (name, counts) in observer.deliveries() {
                let before = dropped.insert(name.clone(), counts.dropped).unwrap_or(0);
                if counts.dropped > before {
                    alerts.push(dropped_alert(&name, counts.dropped));
                }
            }
        }
        let link = gateway.config().address().map(|url| url + "/admin");
        for alert in &mut alerts {
            alert.link.clone_from(&link);
        }
        {
            let mut current = lock(&told.current);
            current.retain(|_, alert| alert.expires_ms > now);
            current.extend(alerts.into_iter().map(|alert| (alert.id.clone(), alert)));
        }
        for ((channel, told_here), busy) in
            outlets.alerts.iter().zip(&told.by_channel).zip(&mut busy)
        {
            // One that is slow or down doesn't hold up the others.
            if busy.as_ref().is_some_and(|task| !task.is_finished()) {
                continue;
            }
            let news: Vec<Alert> = {
                let mut told_here = lock(told_here);
                told_here.retain(|_, until| *until > now);
                lock(&told.current)
                    .values()
                    .filter(|alert| channel.wants(alert))
                    .filter(|alert| {
                        told_here
                            .get(&alert.id)
                            // A problem that goes on isn't new, so its fact lasts longer.
                            .is_none_or(|until| {
                                alert.kind != "budget" && alert.expires_ms - until > QUIET_MS / 2
                            })
                    })
                    .cloned()
                    .collect()
            };
            if !news.is_empty() {
                let (gateway, observer) = (gateway.clone(), observer.clone());
                let (channel, told_here) = (channel.clone(), told_here.clone());
                let current = told.current.clone();
                *busy = Some(tokio::spawn(async move {
                    for alert in news {
                        match is_over(&gateway, &observer, &alert).await {
                            Ok(false) => {}
                            Ok(true) => {
                                lock(&current).remove(&alert.id);
                                continue;
                            }
                            // The ledger doesn't answer. Try again later.
                            Err(_) => continue,
                        }
                        let sent = tell(&gateway.ledger, &observer.client, &channel, &alert).await;
                        if sent.unwrap_or(false) {
                            // The ledger forgets that a budget was announced when an admin sets
                            // its spending back, so it's asked again after a while.
                            let until = match alert.kind {
                                "budget" => alert.expires_ms.min(now_ms() + ASK_AGAIN_MS),
                                _ => alert.expires_ms,
                            };
                            lock(&told_here).insert(alert.id, until);
                        }
                    }
                }));
            }
        }
        // What was handed over is remembered only while some channel still has to hear it.
        lock(&told.current).retain(|id, alert| {
            let mut channels = outlets.alerts.iter().zip(&told.by_channel);
            channels.any(|(channel, told_here)| {
                channel.wants(alert) && !lock(told_here).contains_key(id)
            })
        });
        tokio::time::sleep(TICK).await;
    }
}

enum Turn {
    Mine,
    /// This fact was told before.
    Told,
    /// Another gateway is telling it, or the last try failed a moment ago.
    Wait,
}

fn take_turn(ledger: &Ledger, channel: &str, alert: &Alert) -> Result<Turn> {
    let place = |id: &str| format!("{id}>{channel}");
    let ids: Vec<String> = std::iter::once(&alert.id)
        .chain(&alert.beyond)
        .map(|id| place(id))
        .collect();
    let (id, expires) = (place(&alert.id), alert.expires_ms);
    let now = now_ms();
    let known = ledger.read(move |db| {
        let found = db.query_many(
            "SELECT claimed_ms, sent_ms, expires_ms FROM gateway_alerts
             WHERE id=?1 AND expires_ms > ?2",
            ids.iter().map(|id| args![id, now]).collect(),
        )?;
        let mut known: Vec<Option<(i64, Option<i64>, i64)>> = Vec::new();
        for rows in found {
            known.push(match rows.first() {
                Some(row) => Some((row.get(0)?, row.get(1)?, row.get(2)?)),
                None => None,
            });
        }
        Ok(known)
    })?;
    if let Some((_, Some(_), until)) = known[0] {
        if expires - until > QUIET_MS / 2 {
            ledger.write(move |db| {
                db.execute(
                    "UPDATE gateway_alerts SET expires_ms=?2 WHERE id=?1 AND expires_ms < ?2",
                    args![id, expires],
                )
            })?;
        }
        return Ok(Turn::Told);
    }
    if known.iter().skip(1).any(Option::is_some) {
        return Ok(Turn::Told);
    }
    if known[0].is_some_and(|(claimed, ..)| now - claimed < LEASE_MS) {
        return Ok(Turn::Wait);
    }
    let claimed = ledger.write(move |db| {
        db.execute(
            "DELETE FROM gateway_alerts WHERE expires_ms <= ?1",
            args![now],
        )?;
        db.execute(
            "INSERT INTO gateway_alerts (id, claimed_ms, expires_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE
             SET claimed_ms=excluded.claimed_ms, expires_ms=excluded.expires_ms
             WHERE gateway_alerts.sent_ms IS NULL AND gateway_alerts.claimed_ms <= ?4",
            args![id, now, expires, now - LEASE_MS],
        )
    })?;
    Ok(if claimed == 1 { Turn::Mine } else { Turn::Wait })
}

/// Sends an alert if nobody has. Returns whether the channel has been told, by anyone.
async fn tell(
    ledger: &Ledger,
    client: &reqwest::Client,
    channel: &Channel,
    alert: &Alert,
) -> Result<bool> {
    let (state, name, fact) = (ledger.clone(), channel.name.clone(), alert.clone());
    match database(move || take_turn(&state, &name, &fact)).await? {
        Turn::Mine => {}
        Turn::Told => return Ok(true),
        Turn::Wait => return Ok(false),
    }
    let began = Instant::now();
    let alert = &Alert {
        told_ms: now_ms(),
        ..alert.clone()
    };
    let mut progress = Progress::default();
    let mut attempt = 0;
    loop {
        let delivery = (channel.render)(alert)?;
        let (why, wait) = match delivery.send(client, &mut progress).await {
            Reply::Accepted(_) => break,
            Reply::Refused { why, status, .. } => {
                let advice = (channel.advice)(status);
                eprintln!(
                    "Could not send an alert to {}: {why}. {advice}",
                    channel.name
                );
                if progress.reached {
                    break;
                }
                return Ok(false);
            }
            Reply::Later { why, after, .. } => (why, deliver::wait(after, attempt)),
        };
        attempt += 1;
        if began.elapsed() + wait > TRY_FOR {
            eprintln!("Could not send an alert to {}: {why}", channel.name);
            // Another round would tell the others again.
            if progress.reached {
                break;
            }
            return Ok(false);
        }
        tokio::time::sleep(wait).await;
    }
    if progress.unsure {
        eprintln!(
            "The server of {} took an alert, but didn't confirm it",
            channel.name
        );
    }
    if !progress.refused.is_empty() {
        let refused = progress.refused.join(", ");
        eprintln!(
            "An alert reached {}, but its server refused {refused}",
            channel.name
        );
    }
    let (state, id) = (ledger.clone(), format!("{}>{}", alert.id, channel.name));
    database(move || {
        state.write(move |db| {
            db.execute(
                "UPDATE gateway_alerts SET sent_ms=?2 WHERE id=?1",
                args![id, now_ms()],
            )
        })
    })
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(period: &'static str, start: i64, spent: i64) -> Budget {
        Budget {
            scope: Scope::Team("ml".to_owned()),
            team: None,
            owners: Vec::new(),
            others: Vec::new(),
            period,
            start,
            limit: 1_000_000,
            spent,
            held: 0,
        }
    }

    #[test]
    fn a_budget_alert_names_the_highest_share_reached() {
        let said = |spent, refused| {
            budget("daily", 20_000, spent)
                .alert(&[80, 100], refused)
                .map(|alert| alert.title)
        };
        assert_eq!(said(799_999, false), None);
        assert_eq!(
            said(850_000, true).unwrap(),
            "Team ml has used 80% of its daily budget"
        );
        let used_up = "Team ml has used up its daily budget";
        // The next request didn't fit what was left.
        assert_eq!(said(950_000, true).unwrap(), used_up);
        assert_eq!(said(1_000_000, false).unwrap(), used_up);
    }

    #[test]
    fn a_budget_alert_lasts_until_its_period_ends() {
        let ends = |period, start| budget(period, start, 0).end_ms() / DAY_MS;
        assert_eq!(ends("daily", 20_000), 20_001);
        assert_eq!(ends("weekly", 20_808), 20_815);
        // February 2024 had 29 days, and December 2026 ends with the year.
        assert_eq!(ends("monthly", 19_754), 19_783);
        assert_eq!(ends("monthly", 20_788), 20_819);
        assert_eq!(budget("lifetime", 0, 0).end_ms(), i64::MAX);
    }

    #[test]
    fn a_later_attempt_remembers_the_alert_for_as_long_as_it_lasts() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::gateway::ledger::test_path(dir.path());
        let ledger = Ledger::open(&path).unwrap();
        let mut alert = Alert::sample();
        assert!(matches!(
            take_turn(&ledger, "slack", &alert).unwrap(),
            Turn::Mine
        ));
        let age = "UPDATE gateway_alerts SET claimed_ms=claimed_ms-300001";
        ledger.write(move |db| db.batch(age)).unwrap();
        alert.expires_ms += 50 * MINUTE_MS;
        assert!(matches!(
            take_turn(&ledger, "slack", &alert).unwrap(),
            Turn::Mine
        ));
        let expires: i64 = ledger
            .read(|db| {
                let rows = db.query("SELECT expires_ms FROM gateway_alerts", Vec::new())?;
                rows[0].get(0)
            })
            .unwrap();
        assert_eq!(expires, alert.expires_ms);
    }

    #[test]
    fn a_provider_has_to_fail_for_a_while() {
        let route = Arc::new(RouteInfo {
            alias: "main".to_owned(),
            provider: "openai",
            model: "m".to_owned(),
            server: None,
            pool: None,
        });
        let count = |failures, since_ms, last_ms| {
            let health = Health {
                failures,
                since_ms,
                last_ms,
                error: "503".to_owned(),
            };
            provider_alerts(&HashMap::from([(route.clone(), health)]), 1_000_000).len()
        };
        assert_eq!(count(5, 900_000, 990_000), 1);
        assert_eq!(count(2, 900_000, 990_000), 0);
        assert_eq!(count(50, 981_000, 990_000), 0);
        assert_eq!(count(5, 100_000, 300_000), 0);
    }

    #[test]
    fn failing_for_seconds_is_news_and_a_blip_is_not() {
        let failing = |failures, seconds: i64, error: &str| {
            keeps_failing(&Health {
                failures,
                since_ms: 0,
                last_ms: seconds * 1_000,
                error: error.to_owned(),
            })
        };
        assert!(failing(12, 40, "500"));
        assert!(failing(5, 10, "connection_error"));
        // A model that is only checked every minute.
        assert!(failing(3, 120, "401"));
        assert!(!failing(50, 2, "500"));
        assert!(!failing(2, 300, "500"));
        assert!(!failing(12, 40, "429"));
        assert!(failing(12, 60, "429"));
    }
}

//! Counts and timings, for Prometheus, OpenTelemetry and Datadog.
//!
//! Labels come only from the config and from the names of keys and teams. Nothing a client can make
//! up, such as a model that doesn't exist, becomes a label.

use std::{
    collections::HashMap,
    fmt::Write,
    sync::{atomic::Ordering, Arc},
};

use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};

use super::{alerts, lock, Event, Observer, RouteInfo};
use crate::{
    gateway::{
        config::matches_key,
        http::{database, sent_key, Gateway},
    },
    store::now_ms,
};

/// Seconds. Those from 0.01 to 10 are close to OpenTelemetry's conventions. RelayOrb's own time needs
/// the ones before, and long answers the rest.
pub const BUCKETS: [f64; 19] = [
    0.000_5, 0.001, 0.002_5, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
    60.0, 120.0, 300.0, 600.0,
];
/// Keys can come and go for years. Later ones than this share one label until a restart.
const MOST_SPENDERS: usize = 10_000;

#[derive(Clone, Default)]
pub struct Histogram {
    /// How many values fell in each bucket, the last being for those above them all.
    pub counts: [u64; BUCKETS.len() + 1],
    pub sum: f64,
}

impl Histogram {
    fn add(&mut self, value: f64) {
        self.counts[BUCKETS.partition_point(|bucket| *bucket < value)] += 1;
        self.sum += value;
    }

    pub fn count(&self) -> u64 {
        self.counts.iter().sum()
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Kind {
    pub route: Arc<RouteInfo>,
    pub api: &'static str,
    pub outcome: &'static str,
    pub error: Option<String>,
}

#[derive(Clone, Default)]
pub struct Requests {
    pub count: u64,
    pub duration: Histogram,
    pub first_token: Histogram,
    /// Seconds for each token after the first, in streams.
    pace: Histogram,
    before: Histogram,
    /// Input, cache read, cache write and output.
    pub tokens: [u64; 4],
    /// Audio input and output, image input and output.
    media_tokens: [u64; 4],
    web_searches: u64,
}

const MEDIA: [&str; 4] = ["audio_input", "audio_output", "image_input", "image_output"];

#[derive(Clone, PartialEq, Eq, Hash)]
struct Purse {
    key: String,
    team: Option<String>,
    /// Whose key it is.
    user: Option<String>,
    route: Arc<RouteInfo>,
}

#[derive(Clone, Default)]
struct Use {
    micros: i64,
    requests: i64,
    input: i64,
    output: i64,
}

/// How a route has done lately.
#[derive(Clone)]
pub struct Health {
    /// Failures since the last success.
    pub failures: u32,
    pub since_ms: i64,
    pub last_ms: i64,
    pub error: String,
}

#[derive(Clone, Default)]
pub struct Registry {
    pub requests: HashMap<Kind, Requests>,
    spend: HashMap<Purse, Use>,
    /// By reason and key.
    refusals: HashMap<(&'static str, String), u64>,
    retries: HashMap<Arc<RouteInfo>, i64>,
    /// From one route to another.
    fallbacks: HashMap<(String, String), i64>,
    provider_errors: HashMap<(Arc<RouteInfo>, String), i64>,
    /// Requests in which each guardrail did something, by its name and what it did.
    guardrails: HashMap<(String, String), u64>,
    pub health: HashMap<Arc<RouteInfo>, Health>,
}

impl Registry {
    pub fn refuse(&mut self, reason: &'static str, mut key: String) {
        let is_new = !self.refusals.contains_key(&(reason, key.clone()));
        if is_new && self.refusals.len() >= MOST_SPENDERS {
            key = "other".to_owned();
        }
        *self.refusals.entry((reason, key)).or_default() += 1;
    }

    /// What a key has used on a route.
    fn purse(&mut self, event: &Event, route: &Arc<RouteInfo>) -> &mut Use {
        let mut purse = Purse {
            key: event.key.clone(),
            team: event.team.clone(),
            user: event.user.clone(),
            route: route.clone(),
        };
        if self.spend.len() >= MOST_SPENDERS && !self.spend.contains_key(&purse) {
            purse.key = "other".to_owned();
            purse.team = None;
            purse.user = None;
        }
        self.spend.entry(purse).or_default()
    }

    pub fn record(&mut self, event: &Event) {
        for attempt in &event.attempts {
            self.attempt(event, attempt);
        }
        for pair in event.attempts.windows(2) {
            let (from, to) = (&pair[0].route, &pair[1].route);
            if from == to {
                *self.retries.entry(to.clone()).or_default() += 1;
            } else {
                let moved = (from.alias.clone(), to.alias.clone());
                *self.fallbacks.entry(moved).or_default() += 1;
            }
        }
        for note in event
            .guardrails
            .iter()
            .flat_map(|notes| notes.as_array())
            .flatten()
        {
            if let (Some(name), Some(action)) =
                (note["guardrail"].as_str(), note["action"].as_str())
            {
                *self
                    .guardrails
                    .entry((name.to_owned(), action.to_owned()))
                    .or_default() += 1;
            }
        }
        if event.refused {
            self.refuse(event.outcome, event.key.clone());
            return;
        }
        let Some(route) = &event.route else {
            return;
        };
        let used = event.usage().unwrap_or_default();
        let own = self.purse(event, route);
        own.requests += 1;
        let count = |tokens: u64| i64::try_from(tokens).unwrap_or(i64::MAX);
        own.input = own.input.saturating_add(count(used.total_input()));
        own.output = own.output.saturating_add(count(used.output));
        let kind = Kind {
            route: route.clone(),
            api: event.api.name(),
            outcome: event.outcome,
            error: event.error(),
        };
        let requests = self.requests.entry(kind).or_default();
        requests.count += 1;
        requests.duration.add(event.duration.as_secs_f64());
        if let Some(time) = event.first_token {
            requests.first_token.add(time.as_secs_f64());
            let rest = event.duration.saturating_sub(time).as_secs_f64();
            if used.output > 1 {
                requests.pace.add(rest / (used.output - 1) as f64);
            }
        }
        if let Some(time) = event.before {
            requests.before.add(time.as_secs_f64());
        }
        requests.web_searches += used.web_searches;
        let media = used.media;
        for (total, more) in requests.media_tokens.iter_mut().zip([
            media.audio_input_tokens,
            media.audio_output_tokens,
            media.image_input_tokens,
            media.image_output_tokens,
        ]) {
            *total = total.saturating_add(more);
        }
        if let Some(usage) = event.usage() {
            for (total, more) in requests.tokens.iter_mut().zip([
                usage.input,
                usage.cache_read,
                usage.cache_write.saturating_add(usage.cache_write_1h),
                usage.output,
            ]) {
                *total = total.saturating_add(more);
            }
        }
    }

    fn attempt(&mut self, event: &Event, attempt: &super::Attempt) {
        if attempt.cost != 0 {
            self.purse(event, &attempt.route).micros += attempt.cost;
        }
        if !attempt.provider_failed() {
            // A client that hung up, or a request that was wrong, says nothing about the provider.
            if attempt.error().is_none() && !attempt.client_left && attempt.outcome != "cached" {
                self.health.remove(&attempt.route);
            }
            return;
        }
        let error = attempt.error().unwrap_or_default();
        let now = now_ms();
        let health = self
            .health
            .entry(attempt.route.clone())
            .or_insert_with(|| Health {
                failures: 0,
                since_ms: now,
                last_ms: now,
                error: String::new(),
            });
        health.failures = health.failures.saturating_add(1);
        health.last_ms = now;
        health.error.clone_from(&error);
        *self
            .provider_errors
            .entry((attempt.route.clone(), error))
            .or_default() += 1;
    }
}

/// One metric with all its labels.
pub struct Family {
    /// With dots, as OpenTelemetry and Datadog name things.
    pub name: &'static str,
    pub help: &'static str,
    pub unit: Unit,
    pub points: Points,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Unit {
    None,
    Seconds,
    Dollars,
}

pub type Labels = Vec<(&'static str, String)>;

pub enum Points {
    Counter(Vec<(Labels, f64)>),
    Gauge(Vec<(Labels, f64)>),
    Histogram(Vec<(Labels, Histogram)>),
}

fn dollars(micros: i64) -> f64 {
    micros as f64 / 1_000_000.0
}

fn route_labels(route: &RouteInfo) -> Labels {
    vec![
        ("route", route.alias.clone()),
        ("provider", route.provider.to_owned()),
        ("model", route.model.clone()),
    ]
}

/// Labels leave out some of what is counted apart, such as a route's address, and no two points may
/// have the same ones. Whole numbers add up the same in any order, so a total never shrinks.
fn add_up(points: impl Iterator<Item = (Labels, i64)>) -> impl Iterator<Item = (Labels, i64)> {
    let mut totals: HashMap<Labels, i64> = HashMap::new();
    for (labels, more) in points {
        *totals.entry(labels).or_default() += more;
    }
    totals.into_iter()
}

fn whole(points: impl Iterator<Item = (Labels, i64)>) -> Vec<(Labels, f64)> {
    add_up(points)
        .map(|(labels, count)| (labels, count as f64))
        .collect()
}

impl Purse {
    fn labels(&self) -> Labels {
        vec![
            ("key", self.key.clone()),
            ("team", self.team.clone().unwrap_or_default()),
            ("user", self.user.clone().unwrap_or_default()),
            ("route", self.route.alias.clone()),
        ]
    }
}

/// Every metric as it is now, and what the ones about requests were made from.
pub struct Snapshot {
    pub families: Vec<Family>,
    pub registry: Registry,
}

pub async fn snapshot(gateway: &Arc<Gateway>, observer: &Observer) -> Snapshot {
    let registry = lock(&observer.metrics).clone();
    let state = gateway.clone();
    // Without the ledger, the other metrics still count.
    let budgets = database(move || alerts::budgets(&state.config(), &state.ledger, None)).await;
    let answers = budgets.is_ok();
    let budgets = budgets.unwrap_or_default();
    let config = gateway.config();
    let of_routes = |value: &dyn Fn(&str) -> f64| {
        let points = config
            .routes
            .keys()
            .map(|name| (vec![("route", name.clone())], value(name)));
        Points::Gauge(points.collect())
    };
    let mut families = registry.families();
    let mut add = |name, help, unit, points| {
        families.push(Family {
            name,
            help,
            unit,
            points,
        });
    };
    add(
        "relayorb.open_requests",
        "Requests that this gateway is working on.",
        Unit::None,
        Points::Gauge(vec![(
            Vec::new(),
            observer.open.load(Ordering::Relaxed) as f64,
        )]),
    );
    add(
        "relayorb.route.open_requests",
        "Attempts that each route is working on.",
        Unit::None,
        of_routes(&|name| f64::from(gateway.traffic.running(name))),
    );
    add(
        "relayorb.route.cooling_down",
        "1 while a route that failed is tried last.",
        Unit::None,
        of_routes(&|name| f64::from(u8::from(gateway.cooldowns.active(name)))),
    );
    add(
        "relayorb.ledger.up",
        "1 if the database with budgets and spending answers.",
        Unit::None,
        Points::Gauge(vec![(Vec::new(), f64::from(u8::from(answers)))]),
    );
    let budget = |value: fn(&alerts::Budget) -> i64| {
        let points = budgets.iter().map(|budget| {
            let (scope, name) = budget.kind_and_name();
            let labels = vec![
                ("scope", scope.to_owned()),
                ("name", name),
                ("period", budget.period.to_owned()),
            ];
            (labels, dollars(value(budget)))
        });
        Points::Gauge(points.collect())
    };
    add(
        "relayorb.budget.limit",
        "Each budget of a key, a user, a team or the whole gateway.",
        Unit::Dollars,
        budget(|budget| budget.limit),
    );
    add(
        "relayorb.budget.remaining",
        "What each budget has left, without what running requests have reserved. Gateways that share a ledger all report the same.",
        Unit::Dollars,
        budget(alerts::Budget::remaining),
    );
    if let Some(published) = gateway.priced().published_ms() {
        add(
            "relayorb.price_list.age",
            "Time since the price list in use was published.",
            Unit::Seconds,
            Points::Gauge(vec![(
                Vec::new(),
                (now_ms() - published).max(0) as f64 / 1_000.0,
            )]),
        );
    }
    let deliveries = observer.deliveries();
    let counts = |value: fn(&super::deliver::Counts) -> u64| {
        deliveries
            .iter()
            .map(|(name, counts)| {
                (
                    vec![("destination", (*name).to_owned())],
                    value(counts) as f64,
                )
            })
            .collect::<Vec<_>>()
    };
    add(
        "relayorb.log_events.sent",
        "Events that a destination accepted.",
        Unit::None,
        Points::Counter(counts(|counts| counts.sent)),
    );
    add(
        "relayorb.log_events.dropped",
        "Events lost because a destination was down for too long or refused them.",
        Unit::None,
        Points::Counter(counts(|counts| counts.dropped)),
    );
    add(
        "relayorb.log_events.waiting",
        "Events that a destination hasn't accepted yet.",
        Unit::None,
        Points::Gauge(counts(|counts| counts.waiting)),
    );
    add(
        "relayorb.build_info",
        "The version of this gateway.",
        Unit::None,
        Points::Gauge(vec![(
            vec![("version", env!("CARGO_PKG_VERSION").to_owned())],
            1.0,
        )]),
    );
    Snapshot { families, registry }
}

impl Registry {
    pub fn families(&self) -> Vec<Family> {
        let labels = |kind: &Kind| {
            let mut labels = route_labels(&kind.route);
            labels.extend([
                ("api", kind.api.to_owned()),
                ("outcome", kind.outcome.to_owned()),
            ]);
            labels
        };
        // Metrics leave out the error, so its values add up here.
        let mut requests: HashMap<Labels, Requests> = HashMap::new();
        for (kind, more) in &self.requests {
            requests.entry(labels(kind)).or_default().merge(more);
        }
        let histogram = |pick: fn(&Requests) -> &Histogram| {
            let points = requests.iter().filter(|(_, found)| pick(found).count() > 0);
            Points::Histogram(
                points
                    .map(|(labels, found)| (labels.clone(), pick(found).clone()))
                    .collect(),
            )
        };
        let mut tokens: HashMap<Labels, f64> = HashMap::new();
        for (kind, found) in &self.requests {
            let text = ["input", "cache_read", "cache_write", "output"];
            for (name, count) in (text.into_iter().zip(found.tokens))
                .chain(MEDIA.into_iter().zip(found.media_tokens))
                .filter(|(_, count)| *count > 0)
            {
                let mut labels = route_labels(&kind.route);
                labels.push(("type", name.to_owned()));
                *tokens.entry(labels).or_default() += count as f64;
            }
        }
        vec![
            Family {
                name: "relayorb.requests",
                help: "Finished requests by outcome. Refused ones count as refusals instead.",
                unit: Unit::None,
                points: Points::Counter(
                    requests
                        .iter()
                        .map(|(labels, found)| (labels.clone(), found.count as f64))
                        .collect(),
                ),
            },
            Family {
                name: "relayorb.request.duration",
                help: "Time from a request's arrival to the end of its answer.",
                unit: Unit::Seconds,
                points: histogram(|found| &found.duration),
            },
            Family {
                name: "relayorb.time_to_first_token",
                help: "Time from a streamed request's arrival to the first text of its answer.",
                unit: Unit::Seconds,
                points: histogram(|found| &found.first_token),
            },
            Family {
                name: "relayorb.tokens",
                help: "Tokens that providers reported. Input leaves out cached tokens.",
                unit: Unit::None,
                points: Points::Counter(tokens.into_iter().collect()),
            },
            Family {
                name: "relayorb.time_per_token",
                help: "Time for each token of a streamed answer after the first.",
                unit: Unit::Seconds,
                points: histogram(|found| &found.pace),
            },
            Family {
                name: "relayorb.time_before_provider",
                help: "Time from a request's arrival until RelayOrb sent it on.",
                unit: Unit::Seconds,
                points: histogram(|found| &found.before),
            },
            Family {
                name: "relayorb.web_searches",
                help: "Web searches that models ran.",
                unit: Unit::None,
                points: Points::Counter(whole(
                    self.requests
                        .iter()
                        .filter(|(_, found)| found.web_searches > 0)
                        .map(|(kind, found)| {
                            (route_labels(&kind.route), found.web_searches as i64)
                        }),
                )),
            },
            Family {
                name: "relayorb.key.requests",
                help: "Finished requests of each key.",
                unit: Unit::None,
                points: Points::Counter(whole(
                    self.spend
                        .iter()
                        .map(|(purse, found)| (purse.labels(), found.requests)),
                )),
            },
            Family {
                name: "relayorb.key.tokens",
                help: "Tokens of each key. Input includes cached tokens.",
                unit: Unit::None,
                points: Points::Counter(whole(self.spend.iter().flat_map(|(purse, found)| {
                    [("input", found.input), ("output", found.output)].map(|(kind, count)| {
                        let mut labels = purse.labels();
                        labels.push(("type", kind.to_owned()));
                        (labels, count)
                    })
                }))),
            },
            Family {
                name: "relayorb.retries",
                help: "Further attempts on the same route.",
                unit: Unit::None,
                points: Points::Counter(whole(
                    self.retries
                        .iter()
                        .map(|(route, count)| (route_labels(route), *count)),
                )),
            },
            Family {
                name: "relayorb.fallbacks",
                help: "Moves from a route that failed to another one.",
                unit: Unit::None,
                points: Points::Counter(whole(self.fallbacks.iter().map(|((from, to), count)| {
                    (vec![("from", from.clone()), ("to", to.clone())], *count)
                }))),
            },
            Family {
                name: "relayorb.spend",
                help: "Cost of settled requests, as the ledger counts it.",
                unit: Unit::Dollars,
                points: Points::Counter(
                    add_up(
                        self.spend
                            .iter()
                            .filter(|(_, found)| found.micros != 0)
                            .map(|(purse, found)| (purse.labels(), found.micros)),
                    )
                    .map(|(labels, micros)| (labels, dollars(micros)))
                    .collect(),
                ),
            },
            Family {
                name: "relayorb.refusals",
                help: "Requests that RelayOrb refused, by reason and key.",
                unit: Unit::None,
                points: Points::Counter(
                    self.refusals
                        .iter()
                        .map(|((reason, key), count)| {
                            let labels =
                                vec![("reason", (*reason).to_owned()), ("key", key.clone())];
                            (labels, *count as f64)
                        })
                        .collect(),
                ),
            },
            Family {
                name: "relayorb.guardrail_hits",
                help: "Requests in which a guardrail did something, by what it did.",
                unit: Unit::None,
                points: Points::Counter(
                    self.guardrails
                        .iter()
                        .map(|((name, action), count)| {
                            let labels =
                                vec![("guardrail", name.clone()), ("action", action.clone())];
                            (labels, *count as f64)
                        })
                        .collect(),
                ),
            },
            Family {
                name: "relayorb.provider_errors",
                help: "Attempts that failed at a provider, by status code or kind of failure.",
                unit: Unit::None,
                points: Points::Counter(
                    add_up(self.provider_errors.iter().map(|((route, error), count)| {
                        let mut labels = route_labels(route);
                        labels.push(("error", error.clone()));
                        (labels, *count)
                    }))
                    .map(|(labels, count)| (labels, count as f64))
                    .collect(),
                ),
            },
        ]
    }
}

impl Requests {
    fn merge(&mut self, more: &Self) {
        self.count += more.count;
        for (into, from) in [
            (&mut self.duration, &more.duration),
            (&mut self.first_token, &more.first_token),
            (&mut self.pace, &more.pace),
            (&mut self.before, &more.before),
        ] {
            into.sum += from.sum;
            for (total, more) in into.counts.iter_mut().zip(from.counts) {
                *total += more;
            }
        }
        for (total, more) in self.tokens.iter_mut().zip(more.tokens) {
            *total = total.saturating_add(more);
        }
    }
}

/// Metrics of one made-up request.
pub fn sample(event: &Event) -> Snapshot {
    let mut registry = Registry::default();
    registry.record(event);
    Snapshot {
        families: registry.families(),
        registry,
    }
}

/// Answers GET /metrics.
pub async fn page(State(gateway): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let Some(observer) = &gateway.observer else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let allowed = sent_key(&headers).is_some_and(|sent| {
        observer.may_read_metrics(&sent)
            || gateway
                .admin_key
                .is_some_and(|admin| matches_key(&admin, &sent))
    });
    if !allowed {
        let scheme = [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))];
        let message = "Supply the metrics token or the admin key as a bearer token.\n";
        return (StatusCode::UNAUTHORIZED, scheme, message).into_response();
    }
    let kind = HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8");
    (
        [(header::CONTENT_TYPE, kind)],
        prometheus(&snapshot(&gateway, observer).await.families),
    )
        .into_response()
}

/// Writes metrics in Prometheus's text format.
pub fn prometheus(families: &[Family]) -> String {
    let mut out = String::new();
    for family in families {
        let mut name = family.name.replace('.', "_");
        name += match family.unit {
            Unit::None => "",
            Unit::Seconds => "_seconds",
            Unit::Dollars => "_usd",
        };
        let kind = match &family.points {
            Points::Counter(_) => {
                name += "_total";
                "counter"
            }
            Points::Gauge(_) => "gauge",
            Points::Histogram(_) => "histogram",
        };
        // Writing to a string can't fail.
        let _ = writeln!(out, "# HELP {name} {}\n# TYPE {name} {kind}", family.help);
        match &family.points {
            Points::Counter(points) | Points::Gauge(points) => {
                for (labels, value) in sorted(points) {
                    let _ = writeln!(out, "{name}{} {value}", braces(labels, None));
                }
            }
            Points::Histogram(points) => {
                for (labels, histogram) in sorted(points) {
                    let mut below = 0;
                    let bounds = BUCKETS.iter().map(f64::to_string);
                    for (bound, count) in bounds.chain(["+Inf".to_owned()]).zip(histogram.counts) {
                        below += count;
                        let labels = braces(labels, Some(&bound));
                        let _ = writeln!(out, "{name}_bucket{labels} {below}");
                    }
                    let labels = braces(labels, None);
                    let _ = writeln!(
                        out,
                        "{name}_sum{labels} {}\n{name}_count{labels} {below}",
                        histogram.sum
                    );
                }
            }
        }
    }
    out
}

fn sorted<T>(points: &[(Labels, T)]) -> Vec<&(Labels, T)> {
    let mut points: Vec<_> = points.iter().collect();
    points.sort_by(|one, other| one.0.cmp(&other.0));
    points
}

fn braces(labels: &Labels, bound: Option<&str>) -> String {
    let labels: Vec<String> = labels
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .chain(bound.map(|bound| ("le", bound)))
        .map(|(name, value)| {
            let value = value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            format!("{name}=\"{value}\"")
        })
        .collect();
    if labels.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", labels.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_land_in_the_bucket_that_includes_them() {
        let mut histogram = Histogram::default();
        for value in [0.01, 0.0100001, 700.0] {
            histogram.add(value);
        }
        assert_eq!(histogram.counts[4], 1);
        assert_eq!(histogram.counts[5], 1);
        assert_eq!(histogram.counts[BUCKETS.len()], 1);
    }

    #[test]
    fn a_route_that_changes_keeps_one_point_per_set_of_labels() {
        let mut registry = Registry::default();
        for port in [1, 2] {
            let mut event = Event::sample(false);
            let route = Arc::new(RouteInfo {
                alias: "main".to_owned(),
                provider: "openai",
                model: "m".to_owned(),
                server: Some(("localhost".to_owned(), port)),
                pool: None,
            });
            event.attempts[0].route = route.clone();
            let mut failed = event.attempts[0].clone();
            failed.status = Some(503);
            event.attempts.push(failed);
            event.route = Some(route);
            registry.record(&event);
        }
        let page = prometheus(&registry.families());
        for line in [
            r#"relayorb_spend_usd_total{key="relayorb-test",team="",user="",route="main"} 0.00008"#,
            r#"relayorb_key_requests_total{key="relayorb-test",team="",user="",route="main"} 2"#,
            r#"relayorb_retries_total{route="main",provider="openai",model="m"} 2"#,
            r#"relayorb_time_before_provider_seconds_count{route="main",provider="openai",model="m",api="chat",outcome="completed"} 2"#,
            r#"relayorb_provider_errors_total{route="main",provider="openai",model="m",error="503"} 2"#,
        ] {
            assert!(page.contains(line), "{page}");
        }
    }

    #[test]
    fn label_values_are_escaped() {
        let labels = vec![("route", "a\"b\\c\nd".to_owned())];
        assert_eq!(braces(&labels, None), r#"{route="a\"b\\c\nd"}"#);
    }
}

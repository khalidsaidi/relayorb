//! Chooses the order in which routes are tried.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::config::{Strategy, Target};

/// Routes that failed recently, and when each last answered.
#[derive(Default)]
pub struct Cooldowns(
    Mutex<BTreeMap<String, Instant>>,
    Mutex<BTreeMap<String, Instant>>,
    /// The failures of the last minute that were allowed.
    Mutex<BTreeMap<String, VecDeque<Instant>>>,
);

/// The name for the failures of a route since it last answered.
fn in_a_row(route: &str) -> String {
    format!("{route}\n")
}

impl Cooldowns {
    /// Notes a failure after which another route took over. Says whether the route has now failed
    /// as often in a row as it would have been tried without the other.
    pub fn failed_again(&self, route: &str, retries: u32) -> bool {
        self.too_many(&in_a_row(route), retries)
    }

    pub fn start(&self, route: &str, duration: Duration) {
        if !duration.is_zero() {
            let until = Instant::now() + duration;
            self.0
                .lock()
                .expect("cooldown lock")
                .insert(route.to_owned(), until);
        }
    }

    /// Notes a failure. Says whether the route may have no more of them within a minute.
    pub fn too_many(&self, route: &str, allowed: u32) -> bool {
        if allowed == 0 {
            return true;
        }
        let mut all = self.2.lock().expect("cooldown lock");
        let failures = all.entry(route.to_owned()).or_default();
        failures.retain(|at| at.elapsed() < Duration::from_secs(60));
        failures.push_back(Instant::now());
        if failures.len() <= allowed as usize {
            return false;
        }
        failures.clear();
        true
    }

    /// Notes that a route answered.
    pub fn clear(&self, route: &str) {
        self.0.lock().expect("cooldown lock").remove(route);
        let mut failures = self.2.lock().expect("cooldown lock");
        failures.remove(&in_a_row(route));
        drop(failures);
        let mut answers = self.1.lock().expect("cooldown lock");
        match answers.get_mut(route) {
            Some(last) => *last = Instant::now(),
            None => {
                answers.insert(route.to_owned(), Instant::now());
            }
        }
    }

    pub fn last_answer(&self, route: &str) -> Option<Instant> {
        self.1.lock().expect("cooldown lock").get(route).copied()
    }

    pub fn active(&self, route: &str) -> bool {
        self.0
            .lock()
            .expect("cooldown lock")
            .get(route)
            .is_some_and(|until| *until > Instant::now())
    }

    /// Orders a target's routes: the primary ones as their pool wants, then its fallbacks. Routes
    /// that are cooling down go last rather than away, so a request always gets a try.
    pub fn order<'a>(&self, target: &Target<'a>, asked: &Asked) -> Vec<&'a str> {
        let mut names = primary(target, asked);
        names.extend(&target.fallbacks);
        let (cooling, ready): (Vec<_>, Vec<_>) =
            names.into_iter().partition(|name| self.active(name));
        ready.into_iter().chain(cooling).collect()
    }
}

/// What decides between the routes of a pool, besides their weights.
pub struct Asked<'a> {
    /// The conversation that the request belongs to, if the pool keeps those on one route.
    pub session: Option<String>,
    pub streams: bool,
    pub is_hard: bool,
    /// The route that holds the answer which this request continues.
    pub continues: Option<String>,
    pub traffic: &'a Traffic,
    /// What the request would roughly cost on a route.
    pub price: &'a (dyn Fn(&str) -> i64 + Sync),
}

fn primary<'a>(target: &Target<'a>, asked: &Asked) -> Vec<&'a str> {
    let entries = target.primary.clone();
    let weight = |name: &str| {
        let found = entries.iter().find(|(other, _)| *other == name);
        found.map_or(1, |(_, weight)| *weight)
    };
    let mut names = match &asked.session {
        Some(session) => by_session(&entries, session),
        None => draw(entries.clone(), || Uuid::new_v4().as_u128()),
    };
    let Some(pool) = target.pool else {
        return names;
    };
    // The sorts keep the order of what is equal. A session matters more than any of these,
    // because its route has the conversation in its cache.
    if asked.session.is_none() {
        match pool.strategy {
            Strategy::Weighted => {}
            Strategy::Cheapest => names.sort_by_cached_key(|name| (asked.price)(name)),
            Strategy::LeastBusy => {
                let load =
                    |name: &str| f64::from(asked.traffic.running(name)) / f64::from(weight(name));
                names.sort_by(|one, other| load(one).total_cmp(&load(other)));
            }
            Strategy::Fastest => {
                let pace: BTreeMap<&str, f64> = names
                    .iter()
                    .map(|name| (*name, asked.traffic.pace(name, asked.streams)))
                    .collect();
                names.sort_by(|one, other| pace[one].total_cmp(&pace[other]));
            }
        }
    }
    if !pool.hard_routes.is_empty() {
        let is_for_hard = |name: &&str| pool.hard_routes.iter().any(|hard| hard == *name);
        names.sort_by_key(|name| is_for_hard(name) != asked.is_hard);
    }
    if let Some(route) = &asked.continues {
        names.sort_by_key(|name| *name != route);
    }
    names
}

/// The same order for every request of a session, on every gateway, and in proportion to the
/// weights over many sessions. This is weighted rendezvous hashing.
fn by_session<'a>(entries: &[(&'a str, u32)], session: &str) -> Vec<&'a str> {
    let mut scored: Vec<(f64, &str)> = entries
        .iter()
        .map(|(name, weight)| {
            let mut hash = Sha256::new();
            hash.update((session.len() as u64).to_be_bytes());
            hash.update(session);
            hash.update(name);
            let digest = hash.finalize();
            let mut bytes = [0; 4];
            bytes.copy_from_slice(&digest[..4]);
            // Between 0 and 1, without either.
            let point = (f64::from(u32::from_be_bytes(bytes)) + 0.5) / 4_294_967_296.0;
            (-point.ln() / f64::from(*weight), *name)
        })
        .collect();
    scored.sort_by(|one, other| one.0.total_cmp(&other.0));
    scored.into_iter().map(|(_, name)| name).collect()
}

/// Measurements older than this say little about a route now.
const STALE: Duration = Duration::from_secs(300);
/// How much the newest measurement counts.
const NEWEST: f64 = 0.3;

#[derive(Default)]
struct Route {
    running: u32,
    /// Seconds until an answer begins, for whole answers and for streams.
    pace: [Option<(f64, Instant)>; 2],
}

/// What each route is doing on this gateway.
#[derive(Clone, Default)]
pub struct Traffic(Arc<Mutex<BTreeMap<String, Route>>>, Arc<Mutex<()>>);

/// Routes in the order to try them, with a hold on the first.
pub type Chosen<'a> = (Vec<&'a str>, Option<Arc<Running>>);

/// Counts an attempt for as long as it runs.
pub struct Running {
    traffic: Traffic,
    route: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.traffic.on(&self.route, |route| route.running -= 1);
    }
}

impl Traffic {
    fn on<T>(&self, route: &str, act: impl FnOnce(&mut Route) -> T) -> T {
        let mut routes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        act(routes.entry(route.to_owned()).or_default())
    }

    pub fn start(&self, route: &str) -> Arc<Running> {
        self.on(route, |route| route.running += 1);
        Arc::new(Running {
            traffic: self.clone(),
            route: route.to_owned(),
        })
    }

    /// Chooses a route and counts it at once. Requests that arrive together would all see the same
    /// route as free otherwise. Only the strategies that look at the traffic need this, and the
    /// others may have more to work out than a lock should wait for.
    pub fn choose<'a>(&self, target: &Target, order: impl FnOnce() -> Vec<&'a str>) -> Chosen<'a> {
        let looks = target
            .pool
            .is_some_and(|pool| matches!(pool.strategy, Strategy::LeastBusy | Strategy::Fastest));
        if !looks {
            return (order(), None);
        }
        let _turn = self.1.lock().unwrap_or_else(PoisonError::into_inner);
        let names = order();
        let first = names.first().map(|name| self.start(name));
        (names, first)
    }

    pub fn answered(&self, route: &str, streams: bool, after: Duration) {
        let seconds = after.as_secs_f64();
        self.on(route, |route| {
            let pace = &mut route.pace[usize::from(streams)];
            let known = pace.filter(|(_, at)| at.elapsed() < STALE);
            let average = known.map_or(seconds, |(before, _)| before + (seconds - before) * NEWEST);
            *pace = Some((average, Instant::now()));
        });
    }

    pub fn running(&self, route: &str) -> u32 {
        let routes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        routes.get(route).map_or(0, |route| route.running)
    }

    /// Seconds until an answer begins. A route that nobody measured lately goes first, unless a
    /// request is already finding out.
    fn pace(&self, route: &str, streams: bool) -> f64 {
        self.on(route, |route| {
            let known = route.pace[usize::from(streams)].filter(|(_, at)| at.elapsed() < STALE);
            match known {
                Some((seconds, _)) => seconds,
                None if route.running > 0 => f64::INFINITY,
                None => 0.0,
            }
        })
    }
}

/// Which route holds each of the newest stored responses. OpenAI finds them only with the account
/// that made them.
#[derive(Default)]
pub struct Stored(Mutex<(BTreeMap<String, String>, VecDeque<String>)>);

impl Stored {
    const MOST: usize = 50_000;

    pub fn remember(&self, id: &str, route: &str) {
        let mut stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (routes, order) = &mut *stored;
        if routes.insert(id.to_owned(), route.to_owned()).is_none() {
            order.push_back(id.to_owned());
        }
        if order.len() > Self::MOST {
            if let Some(oldest) = order.pop_front() {
                routes.remove(&oldest);
            }
        }
    }

    pub fn route(&self, id: &str) -> Option<String> {
        let stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        stored.0.get(id).cloned()
    }
}

/// Draws every entry without replacement, each time in proportion to the remaining weights.
fn draw(mut entries: Vec<(&str, u32)>, mut random: impl FnMut() -> u128) -> Vec<&str> {
    let mut order = Vec::with_capacity(entries.len());
    while !entries.is_empty() {
        let total: u128 = entries.iter().map(|(_, weight)| u128::from(*weight)).sum();
        // The top bits of a version 4 UUID are uniformly random.
        let mut point = (random() >> 80) % total;
        let index = entries
            .iter()
            .position(|(_, weight)| {
                let hit = point < u128::from(*weight);
                point = point.saturating_sub((*weight).into());
                hit
            })
            .unwrap_or(0);
        order.push(entries.remove(index).0);
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_follow_the_weights() {
        let mut first = 0;
        for _ in 0..4_000 {
            let order = draw(vec![("a", 3), ("b", 1)], || Uuid::new_v4().as_u128());
            assert_eq!(order.len(), 2);
            first += u32::from(order[0] == "a");
        }
        // Expected 3,000 with a standard deviation of 27.
        assert!((2_800..3_200).contains(&first), "{first}");
    }

    #[test]
    fn a_session_stays_and_sessions_follow_the_weights() {
        let entries = [("a", 3), ("b", 1)];
        let first = |session: usize| by_session(&entries, &session.to_string())[0];
        assert!((0..50).all(|session| first(session) == first(session)));
        let on_a = (0..4_000).filter(|session| first(*session) == "a").count();
        assert!((2_800..3_200).contains(&on_a), "{on_a}");
        // A route more takes sessions only for itself.
        let more = [("a", 3), ("b", 1), ("c", 1)];
        assert!((0..500).all(|session: usize| {
            let now = by_session(&more, &session.to_string())[0];
            now == "c" || now == first(session)
        }));
    }

    #[test]
    fn traffic_is_counted_and_measured() {
        let traffic = Traffic::default();
        assert_eq!(traffic.pace("a", true), 0.0);
        let running = traffic.start("a");
        assert_eq!(
            (traffic.running("a"), traffic.pace("a", true)),
            (1, f64::INFINITY)
        );
        traffic.answered("a", true, Duration::from_secs(1));
        traffic.answered("a", true, Duration::from_secs(2));
        assert!((traffic.pace("a", true) - 1.3).abs() < 1e-9);
        drop(running);
        assert_eq!((traffic.running("a"), traffic.pace("a", false)), (0, 0.0));
    }

    #[test]
    fn cooldowns_end_and_can_be_cleared() {
        let cooldowns = Cooldowns::default();
        let many = [(); 4].map(|()| cooldowns.too_many("a", 2));
        assert_eq!(many, [false, false, true, false]);
        assert!(cooldowns.too_many("b", 0));
        cooldowns.start("a", Duration::from_secs(60));
        cooldowns.start("b", Duration::from_millis(1));
        cooldowns.start("c", Duration::ZERO);
        std::thread::sleep(Duration::from_millis(5));
        assert!(cooldowns.active("a") && !cooldowns.active("b") && !cooldowns.active("c"));
        cooldowns.clear("a");
        assert!(!cooldowns.active("a"));
    }
}

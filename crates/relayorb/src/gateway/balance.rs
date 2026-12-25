//! Chooses the order in which routes are tried.

use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::config::{Config, Route, Target};

/// Routes that failed recently.
#[derive(Default)]
pub struct Cooldowns(Mutex<BTreeMap<String, Instant>>);

impl Cooldowns {
    pub fn start(&self, route: &str, duration: Duration) {
        if !duration.is_zero() {
            let until = Instant::now() + duration;
            self.0
                .lock()
                .expect("cooldown lock")
                .insert(route.to_owned(), until);
        }
    }

    pub fn clear(&self, route: &str) {
        self.0.lock().expect("cooldown lock").remove(route);
    }

    pub fn active(&self, route: &str) -> bool {
        self.0
            .lock()
            .expect("cooldown lock")
            .get(route)
            .is_some_and(|until| *until > Instant::now())
    }

    /// Orders a target's routes: a weighted draw over its primary routes, then its fallbacks.
    /// Routes that are cooling down go last rather than away, so a request always gets a try.
    pub fn order<'a>(&self, config: &'a Config, target: &Target<'a>) -> Vec<(&'a str, &'a Route)> {
        let mut names = draw(target.primary.clone(), || Uuid::new_v4().as_u128());
        names.extend(target.fallbacks.iter().map(String::as_str));
        let (cooling, ready): (Vec<_>, Vec<_>) =
            names.into_iter().partition(|name| self.active(name));
        ready
            .into_iter()
            .chain(cooling)
            .filter_map(|name| Some((name, config.routes.get(name)?)))
            .collect()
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
    fn cooldowns_end_and_can_be_cleared() {
        let cooldowns = Cooldowns::default();
        cooldowns.start("a", Duration::from_secs(60));
        cooldowns.start("b", Duration::from_millis(1));
        cooldowns.start("c", Duration::ZERO);
        std::thread::sleep(Duration::from_millis(5));
        assert!(cooldowns.active("a") && !cooldowns.active("b") && !cooldowns.active("c"));
        cooldowns.clear("a");
        assert!(!cooldowns.active("a"));
    }
}

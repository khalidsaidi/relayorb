//! The model price list. One ships in the binary, a daily refresh can replace it, and routes that
//! leave out their prices or limits take them from it.

use std::{collections::BTreeMap, time::Duration};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    config::{CacheWrites, Config, Demand, Prices, Provider, Route, RouteSettings},
    ledger::Ledger,
    media::MediaUnits,
    providers::{at_host, nearest, LOCAL_CONTEXT},
};
use crate::store::now_ms;

const SHIPPED: &str = include_str!("prices.json");
pub const LIST_URL: &str = "https://relayorb.com/prices/v3.json";
/// Format 2 added media and batch prices, which versions before 0.7 refuse to read.
const FORMAT: u32 = 3;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
/// The published list is dated every day, so an older date means refreshes or checks have stopped.
pub const STALE_DAYS: i64 = 14;
/// A price that moves by more than this factor needs a person to accept it.
const BIGGEST_MOVE: i64 = 3;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    format: u32,
    /// UTC, as `2026-12-25T18:00:00Z`. These sort by time as text.
    pub published: String,
    /// When a price last changed. The list is published again every day, changed or not.
    revised: String,
    pub providers: BTreeMap<String, ProviderList>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderList {
    /// The provider's own page with these prices.
    source: String,
    /// The UTC day on which the prices last matched the source.
    checked: String,
    models: BTreeMap<String, Model>,
    /// The provider's current lineup, which quickstart sets up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quickstart: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Model {
    /// Left out, with the output limit, by models that take no text requests.
    #[serde(default, skip_serializing_if = "is_zero")]
    context_tokens: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    max_output_tokens: u32,
    prices: Prices,
    /// Announced prices, in order of the UTC day they start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changes: Vec<Change>,
    /// Set when this entry last matched its source before the others did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checked: Option<String>,
    /// Set by a gateway on a model that has left the published list.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retired: bool,
    /// Set by a gateway on a model whose published values moved too far to use unchecked. The
    /// values above are then the safer of the two for a budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiting: Option<Box<Waiting>>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    from: String,
    prices: Prices,
}

/// A large change that nobody has accepted yet.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Waiting {
    earlier: Values,
    published: Values,
    /// Set once `prices update` has named the change to a person.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    shown: bool,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Values {
    #[serde(default, skip_serializing_if = "is_zero")]
    context_tokens: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    max_output_tokens: u32,
    prices: Prices,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changes: Vec<Change>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Where a route's listed prices came from.
#[derive(Clone, Debug, Serialize)]
pub struct Listing {
    pub entry: String,
    pub source: String,
    pub checked: String,
    pub age_days: i64,
    pub stale: bool,
}

impl Listing {
    fn new(entry: String, list: &ProviderList, model: &Model, day: i64) -> Self {
        let checked = model.checked.as_ref().unwrap_or(&list.checked);
        let age_days = (day - day_number(checked).unwrap_or(0)).max(0);
        Self {
            entry,
            source: list.source.clone(),
            checked: checked.clone(),
            age_days,
            stale: age_days > STALE_DAYS,
        }
    }
}

/// Days since 1970 for a `YYYY-MM-DD` date.
pub fn day_number(date: &str) -> Option<i64> {
    let bytes = date.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    if !shaped {
        return None;
    }
    let part = |range: std::ops::Range<usize>| date[range].parse::<i64>().ok();
    let (year, month, day) = (part(0..4)?, part(5..7)?, part(8..10)?);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days_from_civil, for years after zero.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

pub fn today() -> i64 {
    now_ms().div_euclid(DAY_MS)
}

/// Whether text is a UTC moment such as `2026-12-25T18:00:00Z`.
fn is_moment(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 20
        && text.get(..10).and_then(day_number).is_some()
        && bytes[10] == b'T'
        && bytes[19] == b'Z'
        && bytes[11..19]
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b':')
}

fn printable(text: &str) -> bool {
    !text.is_empty() && text.len() <= 300 && text.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The prices in force on a day.
fn prices_on<'a>(prices: &'a Prices, changes: &'a [Change], day: i64) -> &'a Prices {
    changes
        .iter()
        .rev()
        .find(|change| day_number(&change.from).is_some_and(|from| from <= day))
        .map_or(prices, |change| &change.prices)
}

impl Values {
    fn prices_on(&self, day: i64) -> &Prices {
        prices_on(&self.prices, &self.changes, day)
    }

    /// Says what a large change to `published` moves, with both values.
    fn describe_move(&self, name: &str, published: &Self, day: i64) -> String {
        let was = self.prices_on(day);
        let mut parts = was.differences(published.prices_on(day));
        for change in &published.changes {
            if !self.changes.contains(change) && day_number(&change.from) > Some(day) {
                let later = was.differences(&change.prices).join(", ");
                parts.push(format!("on {}: {later}", change.from));
            }
        }
        for (label, was, now) in [
            ("context", self.context_tokens, published.context_tokens),
            (
                "output",
                self.max_output_tokens,
                published.max_output_tokens,
            ),
        ] {
            if was != now {
                parts.push(format!("{label} limit from {was} to {now}"));
            }
        }
        format!("{name} changed its {}", parts.join(", "))
    }

    /// The values that can't let a budget be overspent, whichever of the two is right.
    fn safer(&self, other: &Self) -> Self {
        let mut days: Vec<&String> = self
            .changes
            .iter()
            .chain(&other.changes)
            .map(|change| &change.from)
            .collect();
        days.sort();
        days.dedup();
        let on = |from: &str| {
            let day = day_number(from).unwrap_or(i64::MAX);
            self.prices_on(day).higher(other.prices_on(day))
        };
        Self {
            // The context bounds what a prompt can cost, and the output limit is enforced.
            context_tokens: self.context_tokens.max(other.context_tokens),
            max_output_tokens: self.max_output_tokens.min(other.max_output_tokens),
            prices: self.prices.higher(&other.prices),
            changes: days
                .into_iter()
                .map(|from| Change {
                    from: from.clone(),
                    prices: on(from),
                })
                .collect(),
        }
    }
}

impl Model {
    fn values(&self) -> Values {
        Values {
            context_tokens: self.context_tokens,
            max_output_tokens: self.max_output_tokens,
            prices: self.prices.clone(),
            changes: self.changes.clone(),
        }
    }

    fn set(&mut self, values: Values) {
        self.context_tokens = values.context_tokens;
        self.max_output_tokens = values.max_output_tokens;
        self.prices = values.prices;
        self.changes = values.changes;
    }

    /// The last values that didn't need approval.
    fn accepted(&self) -> Values {
        self.waiting
            .as_ref()
            .map_or_else(|| self.values(), |waiting| waiting.earlier.clone())
    }

    fn prices_on(&self, day: i64) -> &Prices {
        prices_on(&self.prices, &self.changes, day)
    }

    fn validate(&self, allow_free: bool) -> Result<()> {
        ensure!(
            self.prices
                .allow_limits(self.context_tokens, self.max_output_tokens),
            "invalid token limits, or a missing price for text input or output"
        );
        let mut last = 0;
        for change in &self.changes {
            let from = day_number(&change.from).context("invalid date")?;
            ensure!(from > last, "price changes are out of order");
            last = from;
        }
        for prices in
            std::iter::once(&self.prices).chain(self.changes.iter().map(|change| &change.prices))
        {
            prices.validate(allow_free)?;
            let most = Demand {
                input_tokens: self.context_tokens,
                output_tokens: self.max_output_tokens,
                cache: CacheWrites::OneHour,
                web_searches: 0,
                media: MediaUnits::default(),
            };
            prices.reserve(most.priced_by(prices))?;
        }
        Ok(())
    }
}

/// How a new list differs from the one in use.
struct Moves {
    large: Vec<FarMove>,
    total: usize,
    missing: usize,
    /// Large changes that weren't waiting for approval already.
    moved: usize,
}

impl Moves {
    /// Refuses a list that looks broken as a whole.
    fn check(&self, accept: bool, own_list: bool) -> Result<()> {
        let (total, missing, moved) = (self.total, self.missing, self.moved);
        ensure!(
            // A list of your own can be as short as you like.
            missing * 4 <= total || accept && own_list,
            "the new list drops {missing} of {total} models"
        );
        ensure!(
            // A few large changes wait one by one, also on a short list.
            accept || moved <= 3 || moved * 20 <= total,
            "the new list changes {moved} of {total} prices more than {BIGGEST_MOVE}-fold, so the \
             earlier ones stay in use. Run `relayorb gateway prices update --accept` to see them. \
             The higher price then counts until you accept the new one"
        );
        Ok(())
    }
}

/// A model that a new list moves further than providers usually do, or that would turn off a route.
struct FarMove {
    provider: String,
    id: String,
    price: bool,
    limits: bool,
}

/// What a refresh did.
#[derive(Debug)]
pub struct Refreshed {
    pub published: String,
    /// Large changes that are in use now because a person accepted them.
    pub accepted: Vec<String>,
    /// Large changes that wait for that.
    pub waiting: Vec<String>,
}

impl List {
    pub fn parse(text: &str) -> Result<Self> {
        let list: Self = serde_json::from_str(text).map_err(|err| {
            anyhow!(
                "the price list isn't valid at line {}, column {}",
                err.line(),
                err.column()
            )
        })?;
        ensure!(
            (1..=FORMAT).contains(&list.format),
            "this version of RelayOrb can't read price list format {}",
            list.format
        );
        ensure!(
            // A later revision date would make every following list look old.
            is_moment(&list.published)
                && is_moment(&list.revised)
                && list.revised <= list.published,
            "the price list has an invalid date"
        );
        for (name, provider) in &list.providers {
            ensure!(
                printable(name)
                    && printable(&provider.source)
                    && provider.source.starts_with("https://")
                    && day_number(&provider.checked).is_some()
                    && !provider.models.is_empty(),
                "the price list has an invalid provider entry"
            );
            for (id, model) in &provider.models {
                ensure!(printable(id), "the price list has an invalid model name");
                ensure!(
                    model
                        .checked
                        .as_deref()
                        .is_none_or(|checked| day_number(checked).is_some()),
                    "the price list has an invalid date for {id}"
                );
                // Only OpenRouter gives models away.
                model
                    .validate(name == "openrouter")
                    .with_context(|| format!("the price list's entry for {id}"))?;
            }
        }
        ensure!(!list.providers.is_empty(), "the price list is empty");
        Ok(list)
    }

    pub fn models(&self, provider: &str) -> impl Iterator<Item = &str> {
        self.providers
            .get(provider)
            .into_iter()
            .flat_map(|listed| listed.models.keys().map(String::as_str))
    }

    /// What a route to this model would have, for a server that the list doesn't know.
    pub fn for_route(&self, provider: &str, model: &str, day: i64) -> Option<(u32, u32, Prices)> {
        let listed = self.providers.get(provider)?.models.get(model)?;
        let prices = listed.prices_on(day).clone();
        Some((listed.context_tokens, listed.max_output_tokens, prices))
    }

    /// The model's own output limit, if it writes text.
    pub fn longest_reply(&self, provider: &str, model: &str) -> Option<u32> {
        let listed = self.providers.get(provider)?.models.get(model)?;
        Some(listed.max_output_tokens).filter(|most| *most > 0)
    }

    pub fn shipped() -> Self {
        Self::parse(SHIPPED).expect("the shipped price list is valid")
    }

    /// Adds the models that only `older` has. A model that disappears from the published list
    /// keeps its last known price, whose date then shows its age.
    fn with_models_from(mut self, older: &Self) -> Self {
        for (name, old) in &older.providers {
            let provider = self
                .providers
                .entry(name.clone())
                .or_insert_with(|| ProviderList {
                    models: BTreeMap::new(),
                    ..old.clone()
                });
            for (id, model) in &old.models {
                if !provider.models.contains_key(id) {
                    let checked = model.checked.as_ref().unwrap_or(&old.checked);
                    let model = Model {
                        checked: Some(checked.clone()),
                        retired: true,
                        ..model.clone()
                    };
                    provider.models.insert(id.clone(), model);
                }
            }
        }
        self
    }

    /// Uses the safer of the earlier and the new values where they moved too far, until someone
    /// accepts the new ones.
    fn holding(mut self, older: &Self, moves: &[FarMove]) -> Self {
        for moved in moves {
            let Some(old) = older.providers.get(&moved.provider) else {
                continue;
            };
            let new = self.providers.get_mut(&moved.provider);
            let (Some(new), Some(model)) = (
                new.and_then(|new| new.models.get_mut(&moved.id)),
                old.models.get(&moved.id),
            ) else {
                continue;
            };
            let published = new.values();
            let mut earlier = model.accepted();
            // Only what moved too far has to wait.
            if !moved.price {
                earlier.prices = published.prices.clone();
                earlier.changes = published.changes.clone();
            }
            if !moved.limits {
                earlier.context_tokens = published.context_tokens;
                earlier.max_output_tokens = published.max_output_tokens;
            }
            new.set(earlier.safer(&published));
            let shown = model
                .waiting
                .as_ref()
                .is_some_and(|waiting| waiting.shown && waiting.published == published);
            new.waiting = Some(Box::new(Waiting {
                earlier,
                published,
                shown,
            }));
            new.checked = Some(model.checked.as_ref().unwrap_or(&old.checked).clone());
        }
        self
    }

    /// The routes that work with this list and not with `new`, today or once every announced
    /// change has started.
    fn turned_off<'a>(&self, new: &Self, config: &'a Config) -> Vec<&'a RouteSettings> {
        let works =
            |list: &Self, settings: &RouteSettings, day| list.resolve(settings, day).is_ok();
        let days = [today(), today() + 36_500];
        config
            .routes
            .values()
            .filter(|route| {
                days.iter()
                    .any(|day| works(self, route, *day) && !works(new, route, *day))
            })
            .collect()
    }

    /// A model whose new values would turn off a route waits too. Usually only its limits have to.
    fn hold_routes(&self, new: &Self, config: &Config, moves: &mut Vec<FarMove>) {
        for price in [false, true] {
            let held = new.clone().holding(self, moves);
            for settings in self.turned_off(&held, config) {
                Self::hold(settings, price, moves);
            }
        }
    }

    /// Every large change that waits, by provider and model, with its description.
    fn waiting(&self) -> impl Iterator<Item = ((&str, &str), &Waiting, String)> {
        self.providers.iter().flat_map(|(provider, list)| {
            list.models.iter().filter_map(move |(id, model)| {
                let waiting = model.waiting.as_deref()?;
                let name = format!("{provider} {id}");
                let change = waiting
                    .earlier
                    .describe_move(&name, &waiting.published, today());
                Some(((provider.as_str(), id.as_str()), waiting, change))
            })
        })
    }

    /// The waiting changes that `prices update` has named and that `new` still has.
    fn seen(&self, new: &Self) -> BTreeMap<(String, String), String> {
        self.waiting()
            .filter(|((provider, id), waiting, _)| {
                let same = new
                    .providers
                    .get(*provider)
                    .and_then(|list| list.models.get(*id))
                    .is_some_and(|now| match &now.waiting {
                        Some(now) => now.published == waiting.published,
                        None => now.values() == waiting.published,
                    });
                same && waiting.shown
            })
            .map(|((provider, id), _, change)| ((provider.to_owned(), id.to_owned()), change))
            .collect()
    }

    /// Adds the model of a route to the ones whose limits, and maybe prices, wait for approval.
    fn hold(route: &RouteSettings, price: bool, moves: &mut Vec<FarMove>) {
        let Ok((provider, id)) = route.listed_as() else {
            return;
        };
        let waiting = moves
            .iter_mut()
            .find(|moved| moved.provider == provider && moved.id == id);
        if let Some(moved) = waiting {
            moved.limits = true;
            moved.price |= price;
            return;
        }
        moves.push(FarMove {
            provider: provider.to_owned(),
            id,
            price,
            limits: true,
        });
    }

    /// Takes the new values of these models, also if they have left the list since.
    fn accepting(mut self, accepted: &BTreeMap<(String, String), String>) -> Self {
        for (provider, id) in accepted.keys() {
            let model = self
                .providers
                .get_mut(provider)
                .and_then(|list| list.models.get_mut(id));
            if let Some(model) = model {
                if let Some(waiting) = model.waiting.take() {
                    model.set(waiting.published);
                }
            }
        }
        self
    }

    /// The newest list this gateway has, from its ledger or its binary.
    /// With a config, an upgrade can't turn off a route that worked with the saved list.
    pub fn current(ledger: &Ledger, config: Option<&Config>) -> Result<Self> {
        let saved = ledger.price_state()?.list;
        Ok(Self::newest(saved.as_deref(), config))
    }

    fn newest(saved: Option<&str>, config: Option<&Config>) -> Self {
        let shipped = Self::shipped();
        // A list from a later version may be unreadable here, and the shipped one still works.
        let saved = saved.and_then(|text| Self::parse(text).ok());
        match saved {
            // Old prices can be published later than new ones that were still being reviewed.
            Some(saved)
                if (&saved.revised, &saved.published) >= (&shipped.revised, &shipped.published) =>
            {
                saved.with_models_from(&shipped)
            }
            // A large change that came with an upgrade waits for approval like any other.
            Some(saved) => {
                let mut moves = saved.far_moves(&shipped, today()).large;
                let new = shipped.with_models_from(&saved);
                if let Some(config) = config {
                    saved.hold_routes(&new, config, &mut moves);
                }
                new.holding(&saved, &moves)
            }
            None => shipped,
        }
    }

    fn find(&self, settings: &RouteSettings) -> Result<(String, &ProviderList, &Model)> {
        let (provider, entry) = settings.listed_as()?;
        let found = self.providers.get(provider).and_then(|list| {
            let model = list.models.get(&entry)?;
            Some((list, model))
        });
        let Some((list, model)) = found else {
            let known = self.providers.get(provider).map(|list| list.models.keys());
            let near = nearest(&entry, known.into_iter().flatten().map(String::as_str));
            let hint = if near.is_empty() {
                String::new()
            } else {
                format!(". The list has {}", near.join(", "))
            };
            bail!(
                "no known price for {provider} model {entry}{hint}. Run `relayorb gateway prices \
                 update`, or set context_tokens, max_output_tokens and prices on the route"
            );
        };
        Ok((entry, list, model))
    }

    fn nothing() -> Self {
        Self {
            format: FORMAT,
            published: String::new(),
            revised: String::new(),
            providers: BTreeMap::new(),
        }
    }

    /// A route to a server that no price list covers, with the limits that are left out.
    fn by_guess(&self, settings: &RouteSettings, day: i64) -> Option<Route> {
        /// Holds a sensible amount for an answer, and is enough for most prompts.
        const USUAL: (u32, u32) = (131_072, 16_384);
        settings.other_url()?;
        let set = settings.context_tokens;
        let route = |context: u32, output: u32, prices: Prices| {
            let output = settings.max_output_tokens.unwrap_or(output.min(context));
            Route::new(settings.clone(), context, output, prices, None)
        };
        let is_free = |prices: &Prices| settings.on_own_network() && prices.are_free();
        if let Some(prices) = settings.prices.as_ref().filter(|prices| !is_free(prices)) {
            // What costs something needs a limit, and the server can have less.
            return match (prices.input_rate(), prices.output_rate()) {
                (Some(_), Some(_)) => Some(route(set.unwrap_or(USUAL.0), USUAL.1, prices.clone())),
                _ => None,
            };
        }
        if !settings.on_own_network() || settings.price_as.is_some() {
            return None;
        }
        // Another gateway or a proxy can be there, with models that somebody pays for.
        let there = RouteSettings {
            base_url: None,
            ..settings.clone()
        };
        let listed = self.find(&there).ok().filter(|_| settings.prices.is_none());
        if let Some((_, _, model)) = listed {
            let context = set.unwrap_or(model.context_tokens);
            let prices = model.prices_on(day).clone();
            return Some(route(context, model.max_output_tokens, prices));
        }
        // Claude's format always has a limit.
        let output = match settings.provider {
            Provider::Anthropic => USUAL.1,
            _ => LOCAL_CONTEXT,
        };
        let prices = settings.prices.clone().unwrap_or_else(|| Prices::flat(0));
        Some(route(set.unwrap_or(LOCAL_CONTEXT), output, prices))
    }

    /// Fills in what a route left out. Values set by hand always win.
    pub fn resolve(&self, settings: &RouteSettings, day: i64) -> Result<Route> {
        if settings.is_local() {
            let context = settings.context_tokens.unwrap_or(LOCAL_CONTEXT);
            let route = Route::new(
                settings.clone(),
                context,
                settings.max_output_tokens.unwrap_or(context),
                settings.prices.clone().unwrap_or_else(|| Prices::flat(0)),
                None,
            );
            route.validate()?;
            return Ok(route);
        }
        if settings.provider == Provider::Openai
            && settings.first_party()
            && settings.prices.is_none()
            && settings.model.starts_with("omni-moderation")
        {
            // OpenAI's moderation is free. Without limits, the route takes nothing else.
            return Ok(Route::new(settings.clone(), 0, 0, Prices::flat(0), None));
        }
        let found = match settings.uses_list().then(|| self.find(settings)) {
            None => None,
            Some(Ok(found)) => Some(found),
            Some(Err(reason)) => {
                let route = self.by_guess(settings, day).ok_or(reason)?;
                route.validate()?;
                return Ok(route);
            }
        };
        let model = found.as_ref().map(|(_, _, model)| *model);
        let warning = found.as_ref().and_then(|(entry, list, model)| {
            let waiting = model.waiting.as_ref()?;
            let (earlier, published) = (&waiting.earlier, &waiting.published);
            let price = settings.prices.is_none()
                && (&earlier.prices, &earlier.changes) != (&published.prices, &published.changes);
            let limits = settings.context_tokens.is_none()
                && earlier.context_tokens != published.context_tokens
                || settings.max_output_tokens.is_none()
                    && earlier.max_output_tokens != published.max_output_tokens;
            (price || limits).then(|| {
                format!(
                    "{}. Until you accept this change, {}. Check {} and run `relayorb \
                     gateway prices update`",
                    earlier.describe_move(entry, published, day),
                    if price {
                        "the higher price counts"
                    } else {
                        "the safer limits apply"
                    },
                    list.source
                )
            })
        });
        let gone = found.as_ref().filter(|(_, _, model)| model.retired);
        let warning = warning.or(gone.map(|(entry, list, _)| {
            format!(
                "{RETIRED}: {entry}. Its last known price and limits stay. \
                 Its real price may differ. Check {} and set them by hand",
                list.source
            )
        }));
        let known = "a complete route or a listed model";
        let context_tokens = settings
            .context_tokens
            .or(model.map(|model| model.context_tokens))
            // Then the route takes only the requests that `media` prices.
            .unwrap_or(0);
        let max_output_tokens = settings
            .max_output_tokens
            .or(model.map(|model| model.max_output_tokens.min(context_tokens)))
            .unwrap_or(0);
        let prices = settings
            .prices
            .clone()
            .or(model.map(|model| model.prices_on(day).clone()))
            .context(known)?;
        let listing = found
            .filter(|_| settings.prices.is_none())
            .map(|(entry, list, model)| Listing::new(entry, list, model, day));
        let mut route = Route::new(
            settings.clone(),
            context_tokens,
            max_output_tokens,
            prices,
            listing,
        );
        route.warning = warning;
        route.validate()?;
        Ok(route)
    }

    /// How many models `older` lacks or prices differently.
    pub fn changes_from(&self, older: &Self) -> usize {
        let day = today();
        let key = |model: &Model| {
            let prices = serde_json::to_string(model.prices_on(day)).unwrap_or_default();
            (prices, model.context_tokens, model.max_output_tokens)
        };
        self.providers
            .iter()
            .flat_map(|(name, provider)| {
                let old = older.providers.get(name);
                provider.models.iter().filter(move |(id, model)| {
                    old.and_then(|old| old.models.get(*id)).map(key) != Some(key(model))
                })
            })
            .count()
    }

    /// Every model that `new` moves further than providers usually do. `self` is in use.
    fn far_moves(&self, new: &Self, day: i64) -> Moves {
        let (mut total, mut missing, mut moved) = (0_usize, 0_usize, 0_usize);
        let mut moves = Vec::new();
        for (name, provider) in &self.providers {
            for (id, old) in &provider.models {
                let new = new
                    .providers
                    .get(name)
                    .and_then(|provider| provider.models.get(id));
                // A model that left an earlier list isn't missing from this one.
                if new.is_none() && old.retired {
                    continue;
                }
                total += 1;
                let Some(new) = new else {
                    missing += 1;
                    continue;
                };
                let (accepted, published) = (old.accepted(), new.values());
                let was = accepted.prices_on(day);
                let mut next = vec![published.prices_on(day)];
                // An announcement in the list in use was accepted with it.
                let announced = published
                    .changes
                    .iter()
                    .filter(|change| !accepted.changes.contains(change));
                next.extend(announced.map(|change| &change.prices));
                let price = next.iter().any(|now| was.moved_beyond(now, BIGGEST_MOVE));
                let far = |was: u32, now: u32| {
                    let factor = BIGGEST_MOVE as u64;
                    let (was, now) = (u64::from(was), u64::from(now));
                    was > now * factor || now > was * factor
                };
                let limits = far(accepted.context_tokens, published.context_tokens)
                    || far(accepted.max_output_tokens, published.max_output_tokens);
                if price || limits {
                    // One that waits for approval already isn't news.
                    moved += usize::from(old.waiting.is_none());
                    moves.push(FarMove {
                        provider: name.clone(),
                        id: id.clone(),
                        price,
                        limits,
                    });
                }
            }
        }
        Moves {
            large: moves,
            total,
            missing,
            moved,
        }
    }
}

/// Every route with its current prices, or why it has none. Requests hold on to the set they
/// started with, so a refresh never changes one that is under way.
#[derive(Clone)]
pub struct Priced {
    pub routes: BTreeMap<String, Result<Route, String>>,
    pub published: String,
    /// What decides whether the set is out of date.
    basis: (Option<i64>, i64),
}

pub const RETIRED: &str = "No longer on the price list";

impl Priced {
    pub fn load(config: &Config, ledger: &Ledger) -> Result<Self> {
        let basis = (ledger.price_state()?.fetched_ms, today());
        let list = List::current(ledger, Some(config))?;
        let routes = config
            .routes
            .iter()
            .map(|(name, settings)| {
                let route = list
                    .resolve(settings, basis.1)
                    .map(|mut route| {
                        route.adjust(config.adjustment(settings.provider));
                        route
                    })
                    .map_err(|err| format!("{err:#}"));
                (name.clone(), route)
            })
            .collect();
        Ok(Self {
            routes,
            published: list.published,
            basis,
        })
    }

    /// Adds a route whose config has all its prices and limits.
    pub fn add(&mut self, config: &Config, name: &str, day: i64) {
        let settings = &config.routes[name];
        let route = List::nothing().resolve(settings, day).map(|mut route| {
            route.adjust(config.adjustment(settings.provider));
            route
        });
        let route = route.map_err(|err| format!("{err:#}"));
        self.routes.insert(name.to_owned(), route);
    }

    /// Loads the prices that apply now for a running gateway. The list can come from `prices
    /// update` with another config, so a route that worked before keeps the limits it had if its
    /// own don't fit the new ones. It always gets the new prices.
    pub fn reload(&self, config: &Config, ledger: &Ledger) -> Result<Self> {
        let mut new = Self::load(config, ledger)?;
        let list = List::current(ledger, Some(config))?;
        for (name, route) in &mut new.routes {
            let (Err(reason), Some(Ok(last))) = (&*route, self.routes.get(name)) else {
                continue;
            };
            // Another model or server under the same name has nothing to do with the last one.
            let same = |one: &RouteSettings, other: &RouteSettings| {
                serde_json::to_value(one).ok() == serde_json::to_value(other).ok()
            };
            if !same(last.settings(), &config.routes[name]) {
                continue;
            }
            let mut kept = last.clone();
            kept.warning = Some(format!(
                "The current price list would turn this route off, so its last settings stay, \
                 with the new prices, until the gateway restarts: {reason}"
            ));
            let settings = &config.routes[name];
            if let Ok((entry, provider, model)) = list.find(settings) {
                if settings.prices.is_none() {
                    kept.provider_prices = None;
                    kept.prices = model.prices_on(new.basis.1).clone();
                    kept.listing = Some(Listing::new(entry, provider, model, new.basis.1));
                }
                if settings.context_tokens.is_none() {
                    // Reservations count prompts up to this size.
                    kept.context_tokens = kept.context_tokens.max(model.context_tokens);
                }
            }
            kept.adjust(config.adjustment(settings.provider));
            *route = Ok(kept);
        }
        for (name, route) in &new.routes {
            let warning = |route: &Result<Route, String>| route.as_ref().ok()?.warning.clone();
            if let Some(text) = warning(route) {
                // One pattern can bring many retired ones. `Live::price_warnings` knows which matter.
                let is_new = self.routes.get(name).and_then(warning).as_ref() != Some(&text);
                if is_new && !text.contains(RETIRED) {
                    eprintln!("Route {name}: {text}");
                }
            }
        }
        Ok(new)
    }

    /// When the list was published.
    pub fn published_ms(&self) -> Option<i64> {
        let day = day_number(self.published.get(..10)?)?;
        let mut time = self.published.get(11..19)?.split(':');
        let mut next = || time.next()?.parse::<i64>().ok();
        let seconds = (next()? * 60 + next()?) * 60 + next()?;
        Some(day * DAY_MS + seconds * 1_000)
    }

    pub fn is_current(&self, ledger: &Ledger) -> Result<bool> {
        Ok(self.basis == (ledger.price_state()?.fetched_ms, today()))
    }

    #[cfg(test)]
    pub fn route(&self, name: &str) -> Option<&Route> {
        self.routes.get(name)?.as_ref().ok()
    }

    pub fn unpriced(&self) -> impl Iterator<Item = (&String, &String)> {
        self.routes
            .iter()
            .filter_map(|(name, route)| Some((name, route.as_ref().err()?)))
    }
}

/// What the ledger remembers about refreshes.
#[derive(Clone, Default, Serialize)]
pub struct PriceState {
    #[serde(skip)]
    pub list: Option<String>,
    /// When the list last changed or was confirmed.
    pub fetched_ms: Option<i64>,
    pub tried_ms: Option<i64>,
    /// Why the last refresh failed.
    pub error: Option<String>,
}

impl PriceState {
    fn due(&self, now: i64) -> bool {
        let wait = if self.error.is_some() {
            HOUR_MS
        } else {
            DAY_MS
        };
        self.tried_ms
            .is_none_or(|tried| tried > now || now - tried >= wait)
    }
}

/// Whether this gateway asks for new prices on its own.
pub fn refreshes(config: &Config) -> bool {
    config.price_updates && config.routes.values().any(RouteSettings::uses_list)
}

pub fn due(config: &Config, ledger: &Ledger) -> Result<bool> {
    Ok(refreshes(config) && ledger.price_state()?.due(now_ms()))
}

/// What the dashboard and `prices --json` show.
pub fn overview(config: &Config, priced: &Priced, state: &PriceState) -> serde_json::Value {
    let routes: BTreeMap<&String, serde_json::Value> = priced
        .routes
        .iter()
        .map(|(name, route)| {
            let shown = match route {
                Ok(route) => serde_json::json!({
                    "context_tokens": route.context_tokens,
                    "max_output_tokens": route.max_output_tokens,
                    "prices": route.prices,
                    "from": if route.listing.is_some() { "price list" } else { "config" },
                    "listing": route.listing,
                    "by_hand": route.settings().prices.is_some(),
                    "warning": route.warning,
                }),
                Err(reason) => serde_json::json!({"error": reason}),
            };
            (name, shown)
        })
        .collect();
    serde_json::json!({
        "routes": routes,
        "list": {
            "published": priced.published,
            "refreshes": refreshes(config),
            "fetched_ms": state.fetched_ms,
            "tried_ms": state.tried_ms,
            "error": state.error,
        },
    })
}

async fn download(url: &str) -> Result<String> {
    // The request carries nothing about this gateway: no key, version, route or cookie.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow!("could not reach {url}"))?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "{url} answered {}",
        response.status()
    );
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("the download from {url} broke off"))?
    {
        ensure!(
            body.len() + chunk.len() <= MAX_BYTES,
            "the price list from {url} is too large"
        );
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).context("the price list isn't text")
}

/// Who asked for new prices. A person sees every change that waits, and can accept the ones they
/// have seen.
#[derive(Clone, Copy, PartialEq)]
enum By {
    Gateway,
    Person { accept: bool },
}

/// A refresh by the gateway itself, whose result nobody has to read.
pub async fn refresh_unattended(config: &Config, ledger: &Ledger) -> Result<Refreshed> {
    fetch(config, ledger, By::Gateway).await
}

/// A refresh by a person, who is told about the result.
pub async fn refresh(config: &Config, ledger: &Ledger, accept: bool) -> Result<Refreshed> {
    fetch(config, ledger, By::Person { accept }).await
}

/// Fetches the published list and saves it if it is usable. On any failure the last good list
/// stays in use and the ledger keeps the reason.
async fn fetch(config: &Config, ledger: &Ledger, by: By) -> Result<Refreshed> {
    let url = config.price_list_url.as_deref().unwrap_or(LIST_URL);
    let text = download(url).await;
    // Another process can hold the ledger for seconds, which must not hold up requests.
    let (config, ledger) = (config.clone(), ledger.clone());
    tokio::task::spawn_blocking(move || {
        let result = text.and_then(|text| adopt(&text, &config, &ledger, by));
        if let Err(err) = &result {
            ledger.note_price_failure(&format!("{err:#}"))?;
        }
        result
    })
    .await?
}

#[cfg(test)]
pub fn adopt_for_test(
    text: &str,
    config: &Config,
    ledger: &Ledger,
    accept: bool,
) -> Result<Refreshed> {
    adopt(text, config, ledger, By::Person { accept })
}

fn adopt(text: &str, config: &Config, ledger: &Ledger, by: By) -> Result<Refreshed> {
    // Another process can save a list at the same time, such as one that a person accepted.
    for _ in 0..10 {
        let saved = ledger.price_state()?.list;
        let (new, refreshed) = merge(text, saved.as_deref(), config, by)?;
        let changed = new.changes_from(&List::newest(saved.as_deref(), Some(config)));
        let actor = match by {
            By::Gateway => "automatic update",
            By::Person { .. } => "command line",
        };
        let detail = serde_json::json!({"changed":changed,"accepted":refreshed.accepted});
        let worth_a_record = changed > 0 || !refreshed.accepted.is_empty();
        if ledger.replace_prices(
            &serde_json::to_string(&new)?,
            &new.published,
            saved.as_deref(),
            worth_a_record.then_some((actor, detail)),
        )? {
            return Ok(refreshed);
        }
    }
    bail!("the saved price list keeps changing")
}

/// Checks a new list against the saved one and combines them.
fn merge(text: &str, saved: Option<&str>, config: &Config, by: By) -> Result<(List, Refreshed)> {
    let accept = by == By::Person { accept: true };
    let new = List::parse(text)?;
    let current = List::newest(saved, Some(config));
    ensure!(
        new.published >= current.published,
        "the published list ({}) is older than the one in use ({})",
        new.published,
        current.published
    );
    let published = day_number(&new.published[..10]).unwrap_or(i64::MAX);
    ensure!(
        published <= today() + 1,
        "the published list is dated in the future ({})",
        new.published
    );
    // Prices older than the ones in use don't replace them, so nothing moves.
    let behind = new.revised < current.revised;
    let mut moves = if behind {
        Vec::new()
    } else {
        let mut moves = current.far_moves(&new, today());
        // A list of your own doesn't have to follow what an upgrade added to the shipped one.
        if let Some(saved) = saved.and_then(|text| List::parse(text).ok()) {
            let before = saved.far_moves(&new, today());
            (moves.total, moves.missing) = (before.total, before.missing);
        }
        moves.check(accept, config.price_list_url.is_some())?;
        moves.large
    };
    let new = if behind {
        // The time is that of the check.
        let published = new.published.clone();
        List {
            published,
            ..current.clone()
        }
        .with_models_from(&new)
    } else {
        new.with_models_from(&current)
    };
    current.hold_routes(&new, config, &mut moves);
    let mut accepted = BTreeMap::new();
    if accept {
        // A change that is new in this list waits like any other.
        accepted = current.seen(&new);
        moves.retain(|moved| !accepted.contains_key(&(moved.provider.clone(), moved.id.clone())));
    }
    let mut new = new.accepting(&accepted).holding(&current, &moves);
    let waiting = new.waiting().map(|(_, _, change)| change).collect();
    if by != By::Gateway {
        let models = new
            .providers
            .values_mut()
            .flat_map(|list| list.models.values_mut());
        for waiting in models.filter_map(|model| model.waiting.as_mut()) {
            waiting.shown = true;
        }
    }
    let refreshed = Refreshed {
        published: new.published.clone(),
        accepted: accepted.into_values().collect(),
        waiting,
    };
    Ok((new, refreshed))
}

/// The entry for every endpoint of a model except the global one.
fn regional(model: &str) -> String {
    format!("{}:regional", model.trim_end_matches(":regional"))
}

impl RouteSettings {
    /// Whether the price list has to fill anything in.
    pub fn uses_list(&self) -> bool {
        !self.is_local()
            && self.prices.as_ref().is_none_or(|prices| {
                prices.media.is_none() && self.context_tokens.is_none()
                    || prices.need_output_limit() && self.max_output_tokens.is_none()
            })
    }

    /// The provider and entry in the price list that describe this route.
    fn listed_as(&self) -> Result<(&'static str, String)> {
        let missing = [
            ("context_tokens", self.context_tokens.is_none()),
            ("max_output_tokens", self.max_output_tokens.is_none()),
            ("prices", self.prices.is_none()),
        ];
        let missing: Vec<&str> = (missing.into_iter().filter(|(_, is_missing)| *is_missing))
            .map(|(name, _)| name)
            .collect();
        let by_hand = match missing.split_last() {
            Some((last, rest)) if !rest.is_empty() => {
                format!("set {} and {last} on the route", rest.join(", "))
            }
            Some((last, _)) => format!("set {last} on the route"),
            None => "set its prices by hand".to_owned(),
        };
        let host = self.custom_host();
        let provider = match (self.provider, host.as_deref()) {
            (Provider::Openai | Provider::Anthropic, Some("openrouter.ai")) => "openrouter",
            (Provider::Openai, Some("api.groq.com")) => "groq",
            (Provider::Named(named), Some(host)) if !named.has_host(host) => {
                bail!("the price list doesn't cover {host}; {by_hand}")
            }
            (Provider::Openai | Provider::Anthropic, Some(host)) => {
                if let Some(named) = at_host(host).filter(|_| self.provider == Provider::Openai) {
                    bail!(
                        "that server is the provider {0}, so set \"provider\":\"{0}\" to use its \
                         listed prices, or {by_hand}",
                        named.name
                    );
                }
                bail!("the price list doesn't cover {host}; {by_hand}")
            }
            (Provider::Azure, Some(host))
                if host.contains("azure")
                    && [".us", ".cn"].iter().any(|end| host.ends_with(end)) =>
            {
                bail!("the price list doesn't cover Azure's government or China clouds; {by_hand}")
            }
            (provider, _) => provider.name(),
        };
        let named = self.price_as.as_deref();
        let entry = match self.provider {
            Provider::Azure if named.is_none() => bail!(
                "an Azure route names a deployment, so set price_as to the model it runs, such as \
                 gpt-6-luna, or gpt-6-luna:data-zone-us for a data zone deployment. The list has \
                 no prices for regional deployments, which cost more; {by_hand}"
            ),
            Provider::Bedrock => {
                let region = self.region.as_deref().unwrap_or_default();
                ensure!(
                    !region.starts_with("us-gov"),
                    "the price list doesn't cover AWS GovCloud; {by_hand}"
                );
                // A global inference profile costs less than a region or a group of regions. An
                // application inference profile doesn't say which it is, so the dearer one applies
                // unless price_as ends in :global.
                // An ARN ends with the profile's name.
                let name = |model: &str| model.rsplit('/').next().unwrap_or(model).to_owned();
                let own = name(&self.model);
                let ranks = name(named.unwrap_or(&self.model));
                if ranks.contains(".rerank-") {
                    return Ok(("bedrock", ranks));
                }
                match name(named.unwrap_or(&self.model)).split_once("anthropic.") {
                    Some(("global.", model)) => format!("anthropic.{model}"),
                    Some((_, model)) => match model.strip_suffix(":global") {
                        Some(model) => format!("anthropic.{model}"),
                        None if own.starts_with("global.") => format!("anthropic.{model}"),
                        None => regional(&format!("anthropic.{model}")),
                    },
                    None => bail!(
                        "no known price for bedrock model {}; set price_as to the model it runs, \
                         such as anthropic.claude-opus-5-6, with :global at the end for a global \
                         profile, or {by_hand}",
                        named.unwrap_or(&self.model)
                    ),
                }
            }
            Provider::Vertex => {
                let model = named.unwrap_or(&self.model);
                let model = model.strip_prefix("google/").unwrap_or(model);
                match self.region.as_deref() {
                    None | Some("global") => model.to_owned(),
                    // Ranking has one address and one price.
                    Some(_) if model.starts_with("semantic-ranker") => model.to_owned(),
                    Some(_) => regional(model),
                }
            }
            Provider::Azure | Provider::Openai | Provider::Anthropic | Provider::Named(_) => {
                named.unwrap_or(&self.model).to_owned()
            }
        };
        Ok((provider, entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_convert_to_days() {
        assert_eq!(day_number("1970-01-01"), Some(0));
        assert_eq!(day_number("2000-03-01"), Some(11_017));
        assert_eq!(day_number("2026-12-25"), Some(20_812));
        for bad in [
            "2026-13-01",
            "2026-1-01",
            "20261225",
            "2026-12-25T",
            "+026-12-25",
        ] {
            assert_eq!(day_number(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_shipped_list_covers_every_provider() {
        let list = List::shipped();
        for provider in [
            "openai",
            "anthropic",
            "azure",
            "bedrock",
            "vertex",
            "groq",
            "openrouter",
        ] {
            assert!(list.providers[provider].models.len() > 3, "{provider}");
        }
        for provider in ["openai", "anthropic"] {
            let list = &list.providers[provider];
            assert!(!list.quickstart.is_empty());
            assert!(list
                .quickstart
                .iter()
                .all(|model| list.models.contains_key(model)));
        }
    }
}

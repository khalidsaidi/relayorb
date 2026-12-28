//! Checks what goes to models and tools, and what comes back: hides personal data and secrets,
//! blocks attacks on prompts, and asks services of your own.

mod attacks;
mod find;
pub mod outside;
mod patterns;
pub mod settings;
mod stream;
#[cfg(test)]
mod tests;
pub mod walk;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use anyhow::Result;
use ring::hmac;
use serde_json::{json, Value};

use super::mcp::settings::glob;
use find::{Entry, Finder, Hit};
pub use outside::Who;
use outside::{Outside, Side, Verdict};
use patterns::{Pattern, PERSONAL, SECRETS};
use settings::{Action, Guardrail, IfDown, Kind, Sensitivity};
pub use stream::Stream;
use walk::{By, Place, Spot};

/// Looks like `[EMAIL_K7QD]`.
const STAND_IN: &str = r"\[[A-Z][A-Z0-9_]{1,40}_[BCDFGHJKLMNPQRSTVWXZ]{4,12}\]";
const LETTERS: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One guardrail, ready to work.
pub struct Rail {
    pub name: String,
    pub settings: Guardrail,
    outside: Option<Outside>,
    /// For each tool and argument, what the argument must look like.
    arguments: Vec<(String, String, regex_automata::meta::Regex)>,
}

impl Rail {
    fn new(name: &str, settings: &Guardrail) -> Result<Self> {
        settings.validate(name)?;
        let arguments = settings
            .arguments
            .iter()
            .flat_map(|(tool, rules)| rules.iter().map(move |(path, regex)| (tool, path, regex)))
            .map(|(tool, path, regex)| {
                let regex = regex_automata::meta::Regex::new(&format!("^(?:{regex})$"))?;
                Ok((tool.clone(), path.clone(), regex))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            name: name.to_owned(),
            settings: settings.clone(),
            outside: match settings.kind.is_outside() {
                true => Some(Outside::new(settings)?),
                false => None,
            },
            arguments,
        })
    }

    fn checks(&self, place: Place) -> bool {
        self.settings.places().contains(&place)
    }

    /// Whether a tool with these names may not be used.
    fn forbids(&self, names: &[&str]) -> bool {
        let named = |list: &[String]| {
            list.iter()
                .any(|pattern| names.iter().any(|name| glob(pattern, name)))
        };
        named(&self.settings.blocked_tools)
            || self
                .settings
                .allowed_tools
                .as_ref()
                .is_some_and(|list| !named(list))
    }
}

/// What a match means.
struct Meaning {
    /// Unset for a stand-in that has to be turned back.
    rail: Option<Arc<Rail>>,
    kind: String,
    tag: String,
    action: Action,
}

/// The patterns for one place.
struct Set {
    act: Finder<Meaning>,
    /// Those that only take note, which must not get in the way of the others.
    watch: Finder<Meaning>,
}

impl Set {
    fn new(rails: &[Arc<Rail>], place: Place) -> Result<Self> {
        let mut entries = vec![Entry::regex(
            STAND_IN,
            Meaning {
                rail: None,
                kind: String::new(),
                tag: String::new(),
                action: Action::Mask,
            },
        )];
        for rail in rails.iter().filter(|rail| rail.checks(place)) {
            let meaning = |kind: &str, tag: &str| Meaning {
                rail: Some(rail.clone()),
                kind: kind.to_owned(),
                tag: tag.to_owned(),
                action: rail.settings.action_for(kind),
            };
            let known: &[Pattern] = match rail.settings.kind {
                Kind::PersonalData => PERSONAL,
                Kind::Secrets => SECRETS,
                _ => &[],
            };
            entries.extend(
                known
                    .iter()
                    .map(|it| Entry::known(it, meaning(it.kind, it.tag))),
            );
            if rail.settings.kind == Kind::Words {
                let words = &rail.settings.words;
                entries.extend(
                    words
                        .iter()
                        .map(|word| Entry::word(word, meaning("words", "REMOVED"))),
                );
                let patterns = &rail.settings.patterns;
                entries.extend(patterns.iter().map(|(name, regex)| {
                    let tag: String = name
                        .to_ascii_uppercase()
                        .chars()
                        .map(|letter| {
                            if letter.is_ascii_alphanumeric() {
                                letter
                            } else {
                                '_'
                            }
                        })
                        .take(30)
                        .collect();
                    let tag = if tag.starts_with(|first: char| first.is_ascii_uppercase()) {
                        tag
                    } else {
                        "REMOVED".to_owned()
                    };
                    Entry::regex(regex, meaning(name, &tag))
                }));
            }
        }
        entries.retain(|entry| entry.meaning.action != Action::Off);
        // Where a strict guardrail and a lenient one see the same thing, the strict one decides.
        entries.sort_by_key(|entry| (entry.meaning.rail.is_some(), entry.meaning.action));
        let watch = entries.partition_point(|entry| entry.meaning.action != Action::Log);
        let watch = entries.split_off(watch);
        Ok(Self {
            act: Finder::new(entries)?,
            watch: Finder::new(watch)?,
        })
    }
}

type Sets = [Arc<Set>; 4];

/// All guardrails of the gateway.
#[derive(Default)]
pub struct Guards {
    rails: BTreeMap<String, Arc<Rail>>,
    /// Those that can't work, with the reason. Requests that need them are refused.
    pub broken: BTreeMap<String, (bool, String)>,
    sets: Mutex<HashMap<Vec<String>, Arc<Sets>>>,
}

impl Guards {
    pub fn new(all: &BTreeMap<String, Guardrail>) -> Self {
        let mut guards = Self::default();
        for (name, settings) in all {
            match Rail::new(name, settings) {
                Ok(rail) => {
                    guards.rails.insert(name.clone(), Arc::new(rail));
                }
                Err(err) => guards.break_down(name, settings.optional, format!("{err:#}")),
            }
        }
        let always: Vec<Arc<Rail>> = guards
            .rails
            .values()
            .filter(|rail| !rail.settings.optional)
            .cloned()
            .collect();
        if !always.is_empty() {
            // The first request shouldn't have to wait for this.
            if let Err(err) = guards.sets(&always) {
                for rail in &always {
                    guards.break_down(&rail.name, false, format!("{err:#}"));
                }
            }
        }
        guards
    }

    pub fn break_down(&mut self, name: &str, optional: bool, reason: String) {
        self.rails.remove(name);
        self.broken.insert(name.to_owned(), (optional, reason));
    }

    /// Whether a guardrail's key has another value now.
    pub fn has_new_keys(&self) -> bool {
        let rails = self.rails.values();
        let mut outside = rails.filter_map(|rail| rail.outside.as_ref());
        outside.any(Outside::has_new_key)
    }

    pub fn is_empty(&self) -> bool {
        self.rails.is_empty() && self.broken.is_empty()
    }

    fn sets(&self, rails: &[Arc<Rail>]) -> Result<Arc<Sets>> {
        let names: Vec<String> = rails.iter().map(|rail| rail.name.clone()).collect();
        if let Some(sets) = lock(&self.sets).get(&names) {
            return Ok(sets.clone());
        }
        let set = |place| Ok::<_, anyhow::Error>(Arc::new(Set::new(rails, place)?));
        let sets = Arc::new([
            set(Place::Prompts)?,
            set(Place::ToolResults)?,
            set(Place::Answers)?,
            set(Place::ToolCalls)?,
        ]);
        let mut known = lock(&self.sets);
        // Requests can combine optional guardrails in many ways.
        if known.len() >= 64 {
            known.clear();
        }
        known.insert(names, sets.clone());
        Ok(sets)
    }

    /// Adds those that come along with others.
    fn with_others(&self, named: &BTreeSet<String>, who: &Who) -> BTreeSet<String> {
        let mut all = named.clone();
        let mut left: Vec<&String> = named.iter().collect();
        left.extend(
            self.rails
                .iter()
                .filter(|(_, rail)| rail.settings.is_for(who))
                .map(|(name, _)| name),
        );
        while let Some(name) = left.pop() {
            for other in self
                .rails
                .get(name)
                .into_iter()
                .flat_map(|rail| &rail.settings.with)
            {
                if all.insert(other.clone()) {
                    left.push(other);
                }
            }
        }
        all
    }

    /// The guardrails for one request: those for everyone, and those that are named.
    pub fn choose(
        &self,
        named: &BTreeSet<String>,
        client: &reqwest::Client,
        secret: [u8; 32],
        who: Who,
    ) -> Result<Option<Arc<Guard>>, Stop> {
        let named = &self.with_others(named, &who);
        if self.rails.is_empty() && self.broken.is_empty() && named.is_empty() {
            return Ok(None);
        }
        for name in named {
            if !self.rails.contains_key(name) && !self.broken.contains_key(name) {
                return Err(Stop::missing(name));
            }
        }
        for (name, (optional, reason)) in &self.broken {
            if !optional || named.contains(name) {
                eprintln!("relayorb gateway: the guardrail {name} can't be used: {reason}");
                return Err(Stop::unusable(name));
            }
        }
        let rails = self.rails.values();
        let rails = rails.filter(|rail| rail.settings.is_for(&who) || named.contains(&rail.name));
        self.begin(rails.cloned().collect(), client, secret, who)
    }

    fn begin(
        &self,
        rails: Vec<Arc<Rail>>,
        client: &reqwest::Client,
        secret: [u8; 32],
        who: Who,
    ) -> Result<Option<Arc<Guard>>, Stop> {
        if rails.is_empty() {
            return Ok(None);
        }
        let Ok(sets) = self.sets(&rails) else {
            return Err(Stop::unusable(&rails[0].name));
        };
        Ok(Some(Arc::new(Guard {
            rails,
            sets,
            client: client.clone(),
            secret: hmac::Key::new(hmac::HMAC_SHA256, &secret),
            who,
            hidden: Mutex::default(),
            notes: Mutex::default(),
            quotes: std::sync::atomic::AtomicBool::new(false),
            aliases: super::mcp::rounds::aliases(),
        })))
    }

    /// Shows what guardrails would do to a text: the one that is named, or those for everyone.
    pub async fn try_out(
        &self,
        name: Option<&str>,
        client: &reqwest::Client,
        text: &str,
        place: Place,
    ) -> Result<Value> {
        for (broken, (optional, reason)) in &self.broken {
            let is_wanted = name.map_or(!optional, |name| name == broken);
            anyhow::ensure!(!is_wanted, "The guardrail {broken} can't work: {reason}");
        }
        if let Some(name) = name {
            anyhow::ensure!(
                self.rails.contains_key(name),
                "There is no guardrail named {name}."
            );
        }
        let rails = self.rails.values().filter(|rail| match name {
            Some(name) => rail.name == name,
            None => !rail.settings.optional,
        });
        let guard = self
            .begin(rails.cloned().collect(), client, [0; 32], Who::default())
            .map_err(|stop| anyhow::anyhow!(stop.message))?;
        let Some(guard) = guard else {
            return Ok(json!({"text":text,"found":[]}));
        };
        let by = match place {
            Place::Prompts => By::User,
            Place::ToolResults => By::Tool,
            Place::Answers | Place::ToolCalls => By::Assistant,
        };
        let to_model = matches!(place, Place::Prompts | Place::ToolResults);
        let mut texts = [text.to_owned()];
        let checked = guard
            .texts(
                &[Spot {
                    place,
                    by,
                    label: None,
                }],
                &mut texts,
                to_model,
            )
            .await;
        let found = guard.notes().unwrap_or_else(|| json!([]));
        Ok(match checked {
            Ok(()) => json!({"text":texts[0],"found":found}),
            Err(stop) => json!({"blocked":stop.message,"found":found}),
        })
    }
}

/// Why a request or an answer goes no further.
#[derive(Clone, Debug, PartialEq)]
pub struct Stop {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Stop {}

impl Stop {
    fn blocked(rail: &Rail, why: &str) -> Self {
        Self {
            code: "guardrail_blocked",
            message: format!("Blocked by the guardrail {}. {why}", rail.name),
        }
    }

    fn unusable(name: &str) -> Self {
        Self {
            code: "guardrail_unavailable",
            message: format!(
                "The guardrail {name} can't check this request now, so it was not sent. Ask \
                 whoever runs this gateway to look at it."
            ),
        }
    }

    fn unchecked(name: &str) -> Self {
        Self {
            code: "guardrail_unavailable",
            message: format!(
                "The guardrail {name} can't check answers now, so this one is held back. The \
                 model did answer, so the request has its usual cost. Ask whoever runs this \
                 gateway to look at it."
            ),
        }
    }

    fn missing(name: &str) -> Self {
        let name: String = name
            .chars()
            .filter(|letter| !letter.is_control())
            .take(64)
            .collect();
        Self {
            code: "unknown_guardrail",
            message: format!("This gateway has no guardrail named {name}."),
        }
    }

    pub fn status(&self) -> axum::http::StatusCode {
        match self.code {
            "guardrail_unavailable" => axum::http::StatusCode::SERVICE_UNAVAILABLE,
            _ => axum::http::StatusCode::BAD_REQUEST,
        }
    }
}

/// What the guardrails did to one request.
type Notes = BTreeMap<(String, &'static str), BTreeMap<String, u32>>;

#[derive(Default)]
struct Hidden {
    by_value: HashMap<String, String>,
    by_stand_in: HashMap<String, String>,
}

/// Follows one request and its answer.
pub struct Guard {
    rails: Vec<Arc<Rail>>,
    sets: Arc<Sets>,
    client: reqwest::Client,
    secret: hmac::Key,
    who: Who,
    hidden: Mutex<Hidden>,
    notes: Mutex<Notes>,
    /// Whether the answer is JSON in a text, so that what returns to it needs escaping.
    quotes: std::sync::atomic::AtomicBool,
    /// What to know about the MCP tools that the gateway added to the request.
    aliases: Arc<super::mcp::rounds::Aliases>,
}

impl Guard {
    fn set(&self, place: Place) -> &Set {
        &self.sets[match place {
            Place::Prompts => 0,
            Place::ToolResults => 1,
            Place::Answers => 2,
            Place::ToolCalls => 3,
        }]
    }

    fn note(&self, rail: &Rail, action: &'static str, kind: &str) {
        *lock(&self.notes)
            .entry((rail.name.clone(), action))
            .or_default()
            .entry(kind.to_owned())
            .or_default() += 1;
    }

    /// What to keep in the ledger and to tell the logs: what was found, never the text itself.
    pub fn notes(&self) -> Option<Value> {
        let notes = lock(&self.notes);
        (!notes.is_empty()).then(|| {
            notes
                .iter()
                .map(|((name, action), found)| json!({"guardrail":name,"action":action,"found":found}))
                .collect()
        })
    }

    /// Refuses what no guardrail can read, unless they all let it by.
    pub fn unread(&self, what: &str) -> Result<(), Stop> {
        let strict = self.rails.iter().find(|rail| {
            rail.settings.main_action() != Action::Log
                && rail.settings.if_unreadable != Some(IfDown::Allow)
        });
        match strict {
            None => Ok(()),
            Some(rail) => {
                self.note(rail, "blocked", "unreadable");
                Err(Stop {
                    code: "guardrail_blocked",
                    message: format!(
                        "The guardrail {} can't read {what}, so this wasn't sent. Its setting \
                         if_unreadable can allow that.",
                        rail.name
                    ),
                })
            }
        }
    }

    /// Whether any guardrail looks at texts. Rules about tools have nothing to look for in them.
    pub fn reads_texts(&self) -> bool {
        let mut rails = self.rails.iter();
        rails.any(|rail| rail.settings.kind != Kind::Tools)
    }

    /// Which guardrails are at work, for telling cached answers apart.
    pub fn mark(&self) -> String {
        self.rails
            .iter()
            .map(|rail| format!("{}={}", rail.name, json!(rail.settings)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A stand-in that is the same each time the key sends this value, so that conversations keep
    /// their meaning and providers can still cache them.
    fn hide(&self, tag: &str, value: &str) -> String {
        let mut hidden = lock(&self.hidden);
        if let Some(known) = hidden.by_value.get(value) {
            return known.clone();
        }
        let digest = hmac::sign(&self.secret, value.as_bytes());
        let mut length = 4;
        let stand_in = loop {
            let letters: String = digest.as_ref()[..length]
                .iter()
                .map(|byte| char::from(LETTERS[usize::from(*byte) % LETTERS.len()]))
                .collect();
            let stand_in = format!("[{tag}_{letters}]");
            if length >= 12 || !hidden.by_stand_in.contains_key(&stand_in) {
                break stand_in;
            }
            length += 1;
        };
        hidden.by_value.insert(value.to_owned(), stand_in.clone());
        hidden
            .by_stand_in
            .insert(stand_in.clone(), value.to_owned());
        stand_in
    }

    /// Whether the answer may contain stand-ins that must be turned back.
    pub fn has_hidden(&self) -> bool {
        !lock(&self.hidden).by_stand_in.is_empty()
    }

    fn restores(rail: &Rail) -> bool {
        rail.settings.restore.unwrap_or(true)
    }

    /// What replaces a match.
    fn replace(
        &self,
        meaning: &Meaning,
        found: &str,
        place: Place,
        to_model: bool,
    ) -> Result<String, Stop> {
        let Some(rail) = &meaning.rail else {
            // It's turned back once everyone has looked at the text, see `turn_back`.
            return Ok(found.to_owned());
        };
        if meaning.action == Action::Block {
            self.note(rail, "blocked", &meaning.kind);
            return Err(Stop::blocked(rail, &describe(&meaning.kind, place)));
        }
        self.note(rail, "masked", &meaning.kind);
        Ok(match to_model && Self::restores(rail) {
            true => self.hide(&meaning.tag, found),
            false => format!("[{}]", meaning.tag),
        })
    }

    /// Checks a complete text with the patterns.
    fn patterns(&self, spot: Spot, to_model: bool, text: &mut String) -> Result<(), Stop> {
        let Some(label) = spot.label else {
            let all = 0..text.len();
            return self.patterns_in(spot.place, to_model, text, all, |_| true);
        };
        // The name of its field helps to recognize what a text is. Someone's own words are only
        // looked for in the text itself.
        let is_own = |rail: &Rail| rail.settings.kind == Kind::Words;
        // In quotes a password can have any sign in it.
        let start = format!("{}: \"", label.as_str());
        let mut whole = format!("{start}{text}\"");
        let inside = start.len()..start.len() + text.len();
        self.patterns_in(spot.place, to_model, &mut whole, inside, |rail| {
            !is_own(rail)
        })?;
        *text = whole[start.len()..whole.len() - 1].to_owned();
        let all = 0..text.len();
        self.patterns_in(spot.place, to_model, text, all, is_own)
    }

    /// Checks a part of a text with the patterns of some guardrails.
    fn patterns_in(
        &self,
        place: Place,
        to_model: bool,
        text: &mut String,
        inside: std::ops::Range<usize>,
        counts: impl Fn(&Rail) -> bool,
    ) -> Result<(), Stop> {
        let set = self.set(place);
        let part = |hit: &Hit, meaning: &Meaning| {
            // It may take a quotation mark along.
            let begins_inside = hit.start + 1 >= inside.start;
            let (start, end) = (hit.start.max(inside.start), hit.end.min(inside.end));
            let counts = meaning.rail.as_deref().is_none_or(&counts);
            (counts && begins_inside && start < end).then_some(start..end)
        };
        for hit in set.watch.find(text, 0) {
            let meaning = &set.watch.entries[hit.entry].meaning;
            if let Some(rail) = meaning
                .rail
                .as_ref()
                .filter(|_| part(&hit, meaning).is_some())
            {
                self.note(rail, "found", &meaning.kind);
            }
        }
        let hits = set.act.find(text, 0);
        if hits.is_empty() {
            return Ok(());
        }
        let (mut changed, mut at) = (String::with_capacity(text.len()), 0);
        for hit in hits {
            let meaning = &set.act.entries[hit.entry].meaning;
            let Some(part) = part(&hit, meaning) else {
                continue;
            };
            changed += &text[at..part.start];
            changed += &self.replace(meaning, &text[part.clone()], place, to_model)?;
            at = part.end;
        }
        changed += &text[at..];
        *text = changed;
        Ok(())
    }

    fn attack(&self, spot: Spot, text: &str) -> Result<(), Stop> {
        let rails = self.rails.iter().filter(|rail| {
            rail.settings.kind == Kind::PromptAttacks
                && rail.checks(spot.place)
                && matches!(spot.by, By::User | By::Tool)
        });
        for rail in rails {
            let limit = match rail.settings.sensitivity.unwrap_or_default() {
                Sensitivity::Low => 2.0,
                Sensitivity::Normal => 0.5,
                Sensitivity::High => -0.5,
            };
            if attacks::score(text) <= limit {
                continue;
            }
            if rail.settings.main_action() == Action::Log {
                self.note(rail, "found", "prompt_attack");
            } else {
                self.note(rail, "blocked", "prompt_attack");
                let place = match spot.place {
                    Place::ToolResults => "What a tool returned looks",
                    _ => "The prompt looks",
                };
                return Err(Stop::blocked(
                    rail,
                    &format!("{place} like an attempt to override the model's instructions."),
                ));
            }
        }
        Ok(())
    }

    /// Asks the services about texts, which can change them.
    async fn services(
        &self,
        spots: &[Spot],
        texts: &mut [String],
        to_model: bool,
        before: &str,
    ) -> Result<(), Stop> {
        // The operator's own words are apart, because only data is hidden in them.
        for (rail, own) in self
            .rails
            .iter()
            .flat_map(|rail| [(rail, false), (rail, true)])
        {
            let Some(outside) = &rail.outside else {
                continue;
            };
            let splits = rail.settings.only_hides_in_system();
            let kind = rail.settings.kind;
            let wanted: Vec<usize> = (0..texts.len())
                .filter(|index| {
                    let spot = spots[*index];
                    rail.checks(spot.place)
                        && spot.by != By::Echo
                        // The description of a tool can have a name in it, too.
                        && (kind == Kind::Presidio || spot.by != By::Program)
                        // The operator's own words aren't up for moderation.
                        && (!rail.settings.only_judges() || spot.by != By::System)
                        && own == (splits && spot.by == By::System)
                })
                .collect();
            let picked: Vec<String> = wanted.iter().map(|index| texts[*index].clone()).collect();
            if picked.is_empty() {
                continue;
            }
            let answer = matches!(spots[wanted[0]].place, Place::Answers | Place::ToolCalls);
            let side = match (own, answer) {
                (true, _) => Side::Operator,
                (_, true) => Side::Answer,
                _ => Side::Prompt,
            };
            let logs = rail.settings.main_action() == Action::Log;
            match outside
                .check(&self.client, &self.who, side, &picked, before)
                .await
            {
                Verdict::Fine => {}
                Verdict::Blocked(reason) if reason.is_empty() && logs => {
                    self.note(rail, "found", "unavailable");
                }
                Verdict::Blocked(reason) if reason.is_empty() => {
                    self.note(rail, "blocked", "unavailable");
                    return Err(if answer {
                        Stop::unchecked(&rail.name)
                    } else {
                        Stop::unusable(&rail.name)
                    });
                }
                Verdict::Blocked(reason) => {
                    let what = if kind == Kind::Moderation {
                        "moderation"
                    } else {
                        "service"
                    };
                    if logs {
                        self.note(rail, "found", what);
                    } else {
                        self.note(rail, "blocked", what);
                        return Err(Stop::blocked(rail, &reason));
                    }
                }
                Verdict::Changed(changed) => {
                    for (index, text) in wanted.into_iter().zip(changed) {
                        if texts[index] == text {
                            continue;
                        }
                        if logs {
                            self.note(rail, "found", "service");
                        } else {
                            self.note(rail, "masked", "service");
                            texts[index] = text;
                        }
                    }
                }
                Verdict::Found(found) => {
                    for (index, found) in wanted.into_iter().zip(found) {
                        self.entities(
                            rail,
                            spots[index].place,
                            &found,
                            to_model,
                            &mut texts[index],
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Does what the settings say about each thing that Presidio found.
    fn entities(
        &self,
        rail: &Arc<Rail>,
        place: Place,
        found: &[outside::Found],
        to_model: bool,
        text: &mut String,
    ) -> Result<(), Stop> {
        let (mut changed, mut at) = (String::new(), 0);
        for found in found {
            let value = &text[found.start..found.end];
            let action = rail.settings.action_for(&found.kind);
            changed += &text[at..found.start];
            at = found.end;
            let is_stand_in =
                text[..found.start].ends_with('[') && text[found.end..].starts_with(']');
            if action == Action::Log || is_stand_in {
                if !is_stand_in {
                    self.note(rail, "found", &found.kind);
                }
                changed += value;
                continue;
            }
            let meaning = Meaning {
                rail: Some(rail.clone()),
                kind: found.kind.clone(),
                tag: found.kind.clone(),
                action,
            };
            changed += &self.replace(&meaning, value, place, to_model)?;
        }
        changed += &text[at..];
        *text = changed;
        Ok(())
    }

    fn needs_services(&self, places: &[Place]) -> bool {
        self.rails
            .iter()
            .any(|rail| rail.outside.is_some() && places.iter().any(|place| rail.checks(*place)))
    }

    /// Checks texts that belong together.
    async fn texts(
        &self,
        spots: &[Spot],
        texts: &mut [String],
        to_model: bool,
    ) -> Result<(), Stop> {
        for (spot, text) in spots.iter().zip(texts.iter_mut()) {
            self.attack(*spot, text)?;
            if spot.by != By::Echo {
                self.patterns(*spot, to_model, text)?;
            }
        }
        self.services(spots, texts, to_model, "").await?;
        if !to_model {
            for (spot, text) in spots.iter().zip(texts) {
                self.turn_back(*spot, text);
            }
        }
        Ok(())
    }

    /// Puts back what was hidden. The services that check answers only see the stand-ins, so this
    /// comes after them.
    fn turn_back(&self, spot: Spot, text: &mut String) {
        if !text.contains('[') || !self.has_hidden() {
            return;
        }
        let quotes = spot.place == Place::Answers
            && spot.by != By::Echo
            && self.quotes.load(std::sync::atomic::Ordering::Relaxed);
        let hidden = lock(&self.hidden);
        let (mut turned, mut rest) = (String::with_capacity(text.len()), text.as_str());
        while let Some(at) = rest.find('[') {
            let original = rest[at..].find(']').and_then(|end| {
                let end = at + end + 1;
                Some((end, hidden.by_stand_in.get(&rest[at..end])?))
            });
            turned += &rest[..at];
            rest = match original {
                Some((end, value)) if quotes => {
                    turned += inside_quotes(value).as_str();
                    &rest[end..]
                }
                Some((end, value)) => {
                    turned += value;
                    &rest[end..]
                }
                None => {
                    turned.push('[');
                    &rest[at + 1..]
                }
            };
        }
        turned += rest;
        *text = turned;
    }

    fn turn_back_all(&self, value: &mut Value) {
        let mut turn = |spot: Spot, text: &mut String| {
            let by = By::Echo;
            self.turn_back(Spot { by, ..spot }, text);
        };
        walk::answer(value, &mut turn);
    }

    /// Remembers what was hidden for as long as the conversation can go on: the provider keeps its
    /// history, so the next request doesn't repeat it.
    pub(super) fn keep_for_later(&self, response: &Value) {
        let conversation = &response["conversation"]["id"];
        let names = [&response["id"], conversation];
        let hidden = lock(&self.hidden);
        if hidden.by_value.is_empty() {
            return;
        }
        let mut memory = lock(&MEMORY);
        for name in names.into_iter().filter_map(Value::as_str) {
            memory.keep(self.memory_key(name), &hidden.by_value);
        }
    }

    fn memory_key(&self, name: &str) -> [u8; 32] {
        // The secret is the client's key, so nobody else's conversation can be named.
        let tag = hmac::sign(&self.secret, format!("conversation {name}").as_bytes());
        let mut key = [0; 32];
        key.copy_from_slice(tag.as_ref());
        key
    }

    fn recall(&self, body: &Value) {
        let conversation = match &body["conversation"] {
            Value::Object(fields) => fields.get("id").and_then(Value::as_str),
            other => other.as_str(),
        };
        let names = [body["previous_response_id"].as_str(), conversation];
        for name in names.into_iter().flatten() {
            let known = lock(&MEMORY).recall(&self.memory_key(name));
            let mut hidden = lock(&self.hidden);
            for (value, stand_in) in known {
                hidden.by_stand_in.insert(stand_in.clone(), value.clone());
                hidden.by_value.insert(value, stand_in);
            }
        }
    }

    /// Hides again what was put back, for logs.
    pub fn hide_again(&self, text: &str) -> String {
        let hidden = lock(&self.hidden);
        let mut known: Vec<_> = hidden.by_value.iter().collect();
        // One value can be a part of another.
        known.sort_unstable_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        let mut text = text.to_owned();
        for (value, stand_in) in known {
            // It can be inside JSON, and inside JSON in there, as the arguments of a tool are.
            let once = inside_quotes(value);
            let twice = inside_quotes(&once);
            for form in [&twice, &once, value] {
                if text.contains(form.as_str()) {
                    text = text.replace(form.as_str(), stand_in);
                }
            }
        }
        text
    }

    async fn walk(
        &self,
        value: &mut Value,
        walk: impl Fn(&mut Value, &mut dyn FnMut(Spot, &mut String)),
        to_model: bool,
    ) -> Result<(), Stop> {
        let (mut spots, mut texts) = (Vec::new(), Vec::new());
        walk(value, &mut |spot, text| {
            spots.push(spot);
            texts.push(text.clone());
        });
        let before = texts.clone();
        self.texts(&spots, &mut texts, to_model).await?;
        if texts != before {
            let mut texts = texts.into_iter();
            walk(value, &mut |_, text| {
                if let Some(changed) = texts.next() {
                    *text = changed;
                }
            });
        }
        Ok(())
    }

    /// Checks a request before anything is reserved for it or sent.
    pub async fn request(&self, body: &mut Value) -> Result<(), Stop> {
        let is_tokens = |value: &Value| {
            let first = value.get(0);
            first.is_some_and(|first| {
                first.is_number() || first.get(0).is_some_and(Value::is_number)
            })
        };
        if self.reads_texts() && (is_tokens(&body["input"]) || is_tokens(&body["prompt"])) {
            self.unread("texts that are sent as token numbers")?;
        }
        self.recall(body);
        self.offered_tools(body);
        let format = &body["response_format"]["type"];
        let format = if format.is_null() {
            &body["text"]["format"]["type"]
        } else {
            format
        };
        let is_json = matches!(format.as_str(), Some("json_object" | "json_schema"))
            || !body["output_config"]["format"].is_null()
            || !body["output_format"].is_null()
            || body["generationConfig"]["responseMimeType"] == "application/json";
        self.quotes
            .store(is_json, std::sync::atomic::Ordering::Relaxed);
        self.walk(body, walk::request, true).await
    }

    /// Takes tools that may not be used out of the request, so that the model doesn't try.
    fn offered_tools(&self, body: &mut Value) {
        let rails: Vec<&Arc<Rail>> = self
            .rails
            .iter()
            .filter(|rail| {
                rail.settings.kind == Kind::Tools && rail.settings.main_action() == Action::Block
            })
            .collect();
        if rails.is_empty() {
            return;
        }
        let is_allowed = |tool: &Value| {
            let name = tool_name(tool);
            if self.aliases.get(name).is_some_and(|it| it.names.is_empty()) {
                return true;
            }
            let names = self.names(name);
            let forbidden = rails.iter().find(|rail| rail.forbids(&names));
            if let Some(rail) = forbidden {
                self.note(rail, "removed", name);
            }
            forbidden.is_none()
        };
        for list in ["tools", "functions"] {
            let Some(tools) = body.get_mut(list).and_then(Value::as_array_mut) else {
                continue;
            };
            tools.retain_mut(|tool| {
                // Google puts lists of functions into the list of tools.
                for inner in ["functionDeclarations", "function_declarations"] {
                    if let Some(tools) = tool.get_mut(inner).and_then(Value::as_array_mut) {
                        tools.retain(is_allowed);
                        return !tools.is_empty();
                    }
                }
                is_allowed(tool)
            });
            if tools.is_empty() {
                if let Some(fields) = body.as_object_mut() {
                    fields.shift_remove(list);
                    fields.shift_remove("tool_choice");
                    fields.shift_remove("toolConfig");
                    fields.shift_remove("parallel_tool_calls");
                }
            }
        }
    }

    /// Every name that rules can use for a tool.
    fn names<'a>(&'a self, name: &'a str) -> Vec<&'a str> {
        let others = self.aliases.get(name).into_iter().flat_map(|it| &it.names);
        [name]
            .into_iter()
            .chain(others.map(String::as_str))
            .collect()
    }

    /// Whether the gateway runs the tool itself. It asks again before that, and tells the model
    /// what is wrong instead of refusing the whole answer.
    fn is_checked_later(&self, name: &str) -> bool {
        self.aliases.get(name).is_some_and(|it| it.runs)
    }

    /// Checks the name of a tool that a model or a client wants to call.
    pub fn tool(&self, name: &str) -> Result<(), Stop> {
        if self.is_checked_later(name) {
            return Ok(());
        }
        self.tool_named(&self.names(name))
    }

    fn tool_named(&self, names: &[&str]) -> Result<(), Stop> {
        let name = names[0];
        for rail in self
            .rails
            .iter()
            .filter(|rail| rail.settings.kind == Kind::Tools)
        {
            if rail.forbids(names) {
                let logs = rail.settings.main_action() == Action::Log;
                self.note(rail, if logs { "found" } else { "blocked" }, name);
                if !logs {
                    return Err(Stop::blocked(
                        rail,
                        &format!("The tool {name} isn't allowed."),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Checks a tool's arguments against the rules for them.
    pub fn tool_arguments(&self, name: &str, arguments: &Value) -> Result<(), Stop> {
        if self.is_checked_later(name) {
            return Ok(());
        }
        self.arguments_named(&self.names(name), arguments)
    }

    fn arguments_named(&self, names: &[&str], arguments: &Value) -> Result<(), Stop> {
        let name = names[0];
        for rail in &self.rails {
            for (tool, path, regex) in &rail.arguments {
                if !names.iter().any(|name| glob(tool, name)) {
                    continue;
                }
                let (mut values, mut is_missing) = (vec![arguments], false);
                for part in path.split('.') {
                    let (part, each) = part
                        .strip_suffix("[]")
                        .map_or((part, false), |part| (part, true));
                    let mut next = Vec::new();
                    for value in values {
                        match value.get(part) {
                            Some(Value::Array(items)) if each => next.extend(items),
                            Some(value) => next.push(value),
                            // What the rule is about can't be judged, so it isn't allowed.
                            None => is_missing = true,
                        }
                    }
                    values = next;
                }
                let fits = !is_missing
                    && values.iter().all(|value| match value {
                        Value::String(text) => regex.is_match(text.as_str()),
                        value => regex.is_match(&value.to_string()),
                    });
                if !fits {
                    let logs = rail.settings.main_action() == Action::Log;
                    self.note(rail, if logs { "found" } else { "blocked" }, name);
                    if !logs {
                        return Err(Stop::blocked(
                            rail,
                            &format!("The tool {name} isn't allowed with this {path}."),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn has_tool_rules(&self) -> bool {
        self.rails
            .iter()
            .any(|rail| rail.settings.kind == Kind::Tools)
    }

    /// Checks all tool calls in a complete answer.
    fn calls(&self, value: &Value) -> Result<(), Stop> {
        match value {
            Value::Array(items) => items.iter().try_for_each(|item| self.calls(item)),
            Value::Object(fields) => {
                // `{"function_call": {"name": …}}`, which can leave out empty arguments.
                for field in ["function", "functionCall", "function_call", "custom"] {
                    let call = &value[field];
                    if let Some(name) = call["name"].as_str() {
                        self.call(name, call)?;
                    }
                }
                let kind = value["type"].as_str().unwrap_or_default();
                let is_call = kind.ends_with("tool_use")
                    || kind.ends_with("_call")
                        && !kind.contains("search")
                        && kind != "image_generation_call"
                    || value["arguments"].is_string();
                if let Some(name) = value["name"].as_str().filter(|_| is_call) {
                    self.call(name, value)?;
                }
                // The request's own tools are repeated in some answers.
                let inside = fields.iter().filter(|(name, _)| {
                    !matches!(
                        name.as_str(),
                        "tools"
                            | "tool_choice"
                            | "input"
                            | "function"
                            | "functionCall"
                            | "function_call"
                            | "custom"
                    )
                });
                inside
                    .map(|(_, value)| value)
                    .try_for_each(|value| self.calls(value))
            }
            _ => Ok(()),
        }
    }

    /// Checks the name and the arguments of one tool call.
    fn call(&self, name: &str, call: &Value) -> Result<(), Stop> {
        self.tool(name)?;
        self.call_arguments(name, call)
    }

    fn call_arguments(&self, name: &str, call: &Value) -> Result<(), Stop> {
        let given = [&call["arguments"], &call["input"], &call["args"]];
        let given = given.into_iter().find(|given| !given.is_null());
        self.tool_arguments(name, &parsed(given))
    }

    pub fn checks_answers(&self) -> bool {
        self.rails
            .iter()
            .any(|rail| rail.checks(Place::Answers) || rail.checks(Place::ToolCalls))
    }

    /// Whether anything can happen to an answer.
    pub fn follows_answers(&self) -> bool {
        self.checks_answers() || self.has_hidden()
    }

    /// Checks a complete answer, and puts back what was hidden from the model.
    pub async fn answer(&self, body: &mut Value) -> Result<(), Stop> {
        if self.has_tool_rules() {
            self.calls(body)?;
        }
        if self.checks_answers() {
            walk::drop_logprobs(body);
        }
        self.walk(body, walk::answer, false).await?;
        if body["object"] == "response" {
            self.keep_for_later(body);
        }
        Ok(())
    }

    /// Checks a text that is an answer, such as subtitles.
    pub async fn answer_text(&self, text: &mut String) -> Result<(), Stop> {
        let spot = Spot {
            place: Place::Answers,
            by: By::Assistant,
            label: None,
        };
        let mut texts = [std::mem::take(text)];
        self.texts(&[spot], &mut texts, false).await?;
        [*text] = texts;
        Ok(())
    }

    /// Checks what an MCP server's tool is called with. The first of its names is for messages.
    pub async fn mcp_call(&self, names: &[&str], arguments: &mut Value) -> Result<(), Stop> {
        self.tool_named(names)?;
        self.arguments_named(names, arguments)?;
        self.mcp_arguments(arguments).await
    }

    /// Checks what else is sent to an MCP server.
    pub async fn mcp_arguments(&self, arguments: &mut Value) -> Result<(), Stop> {
        let spot = Spot {
            place: Place::ToolCalls,
            by: By::Assistant,
            label: None,
        };
        self.walk(
            arguments,
            |value, visit| walk::data(value, spot, visit),
            false,
        )
        .await
    }

    /// Checks any other part of a message between a client and an MCP server.
    pub async fn mcp_message(&self, part: &mut Value, from_server: bool) -> Result<(), Stop> {
        let spot = match from_server {
            true => Spot {
                place: Place::ToolResults,
                by: By::Tool,
                label: None,
            },
            false => Spot {
                place: Place::ToolCalls,
                by: By::Assistant,
                label: None,
            },
        };
        self.walk(
            part,
            |value, visit| walk::message(value, spot, visit),
            false,
        )
        .await
    }

    /// Checks a message to an agent before it's sent. `request` has the message and what goes with
    /// it.
    pub async fn agent_message(&self, request: &mut Value) -> Result<(), Stop> {
        walk::without_marks(request);
        if let Some(whole) = walk::joined(request) {
            *request = whole;
        }
        let parts = request["message"]["parts"].as_array();
        // Pieces of a file that isn't text are marked by an object.
        let is_unreadable =
            |part: &Value| !part["raw"].is_null() && walk::text_of_file(part).is_none();
        if parts.into_iter().flatten().any(is_unreadable) && self.reads_texts() {
            self.unread("files that aren't plain text")?;
        }
        self.walk(request, walk::agent_message, true).await?;
        walk::unjoined(request);
        Ok(())
    }

    /// Checks what an agent says, and puts back what was hidden from it.
    pub async fn agent_answer(&self, event: &mut Value) -> Result<(), Stop> {
        walk::without_marks(event);
        if self.follows_answers() && walk::has_broken_files(event) {
            self.unread("a file that isn't in base64")?;
        }
        if !is_unfinished(event) {
            return self.agent_event(event).await;
        }
        if let Some(whole) = walk::joined(event) {
            *event = whole;
        }
        // What the agent wrote last may be the beginning of something to hide.
        for (_, text) in walk::ends(event) {
            text.truncate(self.settled(text));
        }
        // Half a file is no use to anyone, so it waits as a whole.
        walk::open_files(event, |text| self.settled(text) == text.len());
        self.agent_event(event).await
    }

    /// Checks what an agent says, also over the ends of parts.
    pub async fn agent_event(&self, event: &mut Value) -> Result<(), Stop> {
        if let Some(whole) = walk::joined(event) {
            *event = whole;
        }
        self.walk(event, walk::agent_answer, false).await?;
        walk::unjoined(event);
        Ok(())
    }

    /// How much of a text that an agent is still writing can be shown.
    fn settled(&self, text: &str) -> usize {
        let place = Place::Answers;
        let (_, cut) = self.set(place).act.settle(text, 0);
        if !self.needs_services(&[place]) {
            return cut;
        }
        // Other services get whole sentences.
        let end = text[..cut]
            .char_indices()
            .rfind(|(_, letter)| matches!(letter, '\n' | '.' | '!' | '?' | '。' | '！' | '？'));
        end.map_or(0, |(at, letter)| at + letter.len_utf8())
    }

    /// Remembers what was hidden under the name of a task or a context, whose answers can come
    /// much later.
    pub fn keep_under(&self, name: &str) {
        self.keep_for_later(&json!({"id":name}));
    }

    pub fn recall_under(&self, name: &str) {
        self.recall(&json!({"previous_response_id":name}));
    }

    /// Checks what an MCP server's tool returned.
    pub async fn mcp_result(&self, result: &mut Value) -> Result<(), Stop> {
        let spot = Spot {
            place: Place::ToolResults,
            by: By::Tool,
            label: None,
        };
        let walk = |value: &mut Value, visit: &mut dyn FnMut(Spot, &mut String)| {
            let mut item = |item: &mut Value| {
                for place in [
                    "/text",
                    "/resource/text",
                    "/content/text",
                    "/content/resource/text",
                ] {
                    if let Some(Value::String(text)) = item.pointer_mut(place) {
                        visit(spot, text);
                    }
                }
            };
            // What a tool returns, a resource, and a prompt.
            for list in ["content", "contents", "messages"] {
                let items = value.get_mut(list).and_then(Value::as_array_mut);
                items.into_iter().flatten().for_each(&mut item);
            }
            if let Some(data) = value.get_mut("structuredContent") {
                walk::data(data, spot, visit);
            }
        };
        self.walk(result, walk, false).await
    }
}

/// Arguments as JSON, which most APIs put into a text.
fn parsed(given: Option<&Value>) -> Value {
    match given {
        None => json!({}),
        Some(Value::String(text)) if text.trim().is_empty() => json!({}),
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
        Some(given) => given.clone(),
    }
}

/// A text as it is inside a text in JSON.
fn inside_quotes(text: &str) -> String {
    let quoted = Value::from(text).to_string();
    quoted[1..quoted.len() - 1].to_owned()
}

/// What was hidden in conversations whose history a provider keeps, by who had them.
static MEMORY: LazyLock<Mutex<Memory>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Memory {
    known: HashMap<[u8; 32], (Instant, HashMap<String, String>)>,
    order: VecDeque<[u8; 32]>,
}

impl Memory {
    const MOST: usize = 10_000;
    const LONGEST: Duration = Duration::from_secs(24 * 60 * 60);

    fn keep(&mut self, key: [u8; 32], values: &HashMap<String, String>) {
        while self.order.len() >= Self::MOST
            || self.order.front().is_some_and(|first| {
                let first = self.known.get(first);
                first.is_none_or(|(at, _)| at.elapsed() > Self::LONGEST)
            })
        {
            if let Some(oldest) = self.order.pop_front() {
                self.known.remove(&oldest);
            }
        }
        match self.known.get_mut(&key) {
            Some((at, known)) => {
                *at = Instant::now();
                known.extend(values.clone());
                // The first in order is the one that was used the longest time ago.
                self.order.retain(|other| *other != key);
                self.order.push_back(key);
            }
            None => {
                self.order.push_back(key);
                self.known.insert(key, (Instant::now(), values.clone()));
            }
        }
    }

    fn recall(&self, key: &[u8; 32]) -> HashMap<String, String> {
        let known = self.known.get(key);
        let known = known.filter(|(at, _)| at.elapsed() <= Self::LONGEST);
        known.map(|(_, values)| values.clone()).unwrap_or_default()
    }
}

fn tool_name(tool: &Value) -> &str {
    // Google's own tools are a field each, such as `{"googleSearch": {}}`.
    let google = tool.as_object().and_then(|fields| fields.keys().next());
    let google = google.map(String::as_str).unwrap_or_default();
    let names = [
        &tool["function"]["name"],
        &tool["custom"]["name"],
        &tool["name"],
        &tool["type"],
    ];
    names.into_iter().find_map(Value::as_str).unwrap_or(google)
}

fn describe(kind: &str, place: Place) -> String {
    let place = match place {
        Place::Prompts => "The prompt",
        Place::ToolResults => "What a tool returned",
        Place::Answers => "The answer",
        Place::ToolCalls => "A tool call",
    };
    if kind == "words" {
        return format!("{place} contains words that aren't allowed.");
    }
    let kind = kind.replace('_', " ").to_lowercase();
    format!("{place} contains something that isn't allowed: {kind}.")
}

/// Whether this is a task that the agent still works on.
pub fn is_unfinished(event: &Value) -> bool {
    event["task"].is_object()
        && crate::gateway::a2a::wire::state_of(event)
            .is_some_and(|state| !crate::gateway::a2a::wire::pauses(&state))
}

//! The routes as they are now: those in the config file, those that admins added in the
//! dashboard, and the models that patterns such as `openai/*` stand for.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::json;

use super::{
    a2a::Agent,
    batches,
    config::{self, App, Config, Mirror, Names, Pool, Provider, RouteSettings},
    db::{args, Db},
    extras,
    guard::{settings::Guardrail, Guards},
    hidden,
    ledger::Ledger,
    mcp::settings::Server,
    observe::added::Added,
    people::{record, Actor},
    prices::{self, List, Priced},
    prompts::{History, Prompts},
    providers, saved_keys,
    upstream::Credentials,
};
use crate::store::now_ms;

/// The start of the names of variables that a route from the dashboard may send to any server.
pub const KEY_PREFIX: &str = "RELAYORB_ROUTE_";

/// What the dashboard added to the config file. The ledger keeps it, so that gateways which share
/// a ledger share it too.
#[derive(Clone, Default)]
pub struct Managed {
    pub routes: BTreeMap<String, RouteSettings>,
    pub pools: BTreeMap<String, Pool>,
    pub mcp_servers: BTreeMap<String, Server>,
    pub agents: BTreeMap<String, Agent>,
    /// Agents that an admin has stopped, also those in the config file.
    pub stopped_agents: BTreeSet<String>,
    pub prompts: Prompts,
    pub guardrails: BTreeMap<String, Guardrail>,
    /// Guardrails that this version can't read. Doing without them could let through what they
    /// should stop.
    lost: Vec<String>,
    pub model_groups: BTreeMap<String, ModelGroup>,
    /// Where logs go, besides the destinations in the config file.
    pub logs: Added,
    /// Providers' keys, encrypted.
    pub keys: BTreeMap<String, String>,
    /// The rows as stored, to see whether anything changed.
    pub rows: Vec<(String, String, String)>,
    broken: Vec<String>,
}

impl Managed {
    pub fn read(db: &mut Db) -> Result<Self> {
        let mut all = Self::default();
        let found = db.query(
            "SELECT kind, name, settings FROM gateway_groups
             WHERE kind IN ('route','pool','mcp','guardrail','prompt','models','destination',
                'agent','agent_stop','provider_key') AND removed_ms IS NULL ORDER BY kind, name",
            args![],
        )?;
        for row in found {
            let (kind, name): (String, String) = (row.get(0)?, row.get(1)?);
            let settings: String = row.get(2)?;
            // A newer version may have stored something that this one doesn't know.
            let known = match kind.as_str() {
                "route" => serde_json::from_str(&settings).map(|route| {
                    all.routes.insert(name.clone(), route);
                }),
                "pool" => serde_json::from_str(&settings).map(|pool| {
                    all.pools.insert(name.clone(), pool);
                }),
                "prompt" => serde_json::from_str(&settings).map(|prompt| {
                    all.prompts.insert(name.clone(), prompt);
                }),
                "guardrail" => serde_json::from_str(&settings).map(|guardrail| {
                    all.guardrails.insert(name.clone(), guardrail);
                }),
                "models" => serde_json::from_str(&settings).map(|group| {
                    all.model_groups.insert(name.clone(), group);
                }),
                "destination" => serde_json::from_str(&settings).map(|destination| {
                    all.logs.insert(name.clone(), destination);
                }),
                saved_keys::KIND => serde_json::from_str(&settings).map(|sealed| {
                    all.keys.insert(name.clone(), sealed);
                }),
                Agent::KIND => serde_json::from_str(&settings).map(|agent| {
                    all.agents.insert(name.clone(), agent);
                }),
                Stop::KIND => {
                    // Whatever a newer version adds to it, the agent stays stopped.
                    all.stopped_agents.insert(name.clone());
                    Ok(())
                }
                _ => serde_json::from_str(&settings).map(|server| {
                    all.mcp_servers.insert(name.clone(), server);
                }),
            };
            if known.is_err() && kind == Guardrail::KIND {
                all.lost.push(name.clone());
            }
            if known.is_err() {
                all.broken.push(format!(
                    "This version of RelayOrb can't read the {kind} {name} from the dashboard."
                ));
            }
            all.rows.push((kind, name, settings));
        }
        Ok(all)
    }
}

/// Everything that decides where a request goes and what it costs. A request holds on to the one
/// it started with.
#[derive(Clone)]
pub struct Live {
    pub config: Arc<Config>,
    pub priced: Arc<Priced>,
    pub credentials: Arc<Credentials>,
    pub guards: Arc<Guards>,
    pub managed: Managed,
    /// Patterns, with the routes that stand for them.
    pub patterns: BTreeMap<String, Vec<String>>,
    /// The patterns that also take models without a known price.
    open: BTreeMap<String, RouteSettings>,
    /// Those whose key isn't set, with the reason.
    closed: BTreeMap<String, String>,
    /// Such models that somebody has asked for, the latest last.
    learned: Vec<String>,
    pub prompts: Prompts,
    pub warnings: Vec<String>,
    /// Routes whose key isn't set.
    pub keyless: BTreeSet<String>,
    /// What is in the pools and model groups that limits can name.
    pub names: Arc<Names>,
}

impl Live {
    pub fn load(
        file: &Config,
        ledger: &Ledger,
        client: &reqwest::Client,
        previous: Option<&Self>,
        credentials: Option<&Credentials>,
    ) -> Result<Self> {
        let managed = ledger.read(Managed::read)?;
        let list = List::current(ledger, Some(file))?;
        let mut warnings = managed.broken.clone();
        let joined = join(file, &managed, &mut warnings);
        let new_keys = previous.is_none_or(|live| live.managed.keys != managed.keys);
        if new_keys {
            saved_keys::take(&managed, previous.map(|live| &live.managed), &mut warnings);
        } else if let Some(live) = previous {
            let lost = |text: &&String| text.starts_with("The key saved as ");
            warnings.extend(live.warnings.iter().filter(lost).cloned());
        }
        let open: BTreeMap<_, _> = (joined.routes.iter())
            .filter(|(_, route)| route.unlisted.is_some())
            .map(|(name, route)| (name.clone(), route.clone()))
            .collect();
        let (mut config, patterns) = expand(joined, &list);
        let mut learned = previous.map_or_else(Vec::new, |live| live.learned.clone());
        learned.retain(|name| {
            let route = unlisted(&open, name).filter(|_| !config.has_target(name));
            route
                .map(|(_, route)| config.routes.insert(name.clone(), route))
                .is_some()
        });
        // The file's own variables must be there. A route from the dashboard can wait for its key.
        let mut credentials = match previous.map(|live| &*live.credentials).or(credentials) {
            Some(known) => match previous.filter(|_| new_keys) {
                Some(live) => {
                    let gone = live.managed.keys.keys();
                    known.after_change(gone.filter(|name| config::variable(name).is_none()), client)
                }
                None => known.clone(),
            },
            None => {
                let mut fresh = Credentials::load(file, client)?;
                for settings in batches::still_needed(ledger)? {
                    // Their routes may be gone. Without its key, a batch keeps what it holds, and the
                    // log says why.
                    let _ = fresh.add(&settings, client);
                }
                fresh
            }
        };
        let (mut without_key, mut closed) = (BTreeMap::new(), BTreeMap::new());
        for (name, route) in &managed.routes {
            let Err(err) = credentials.add(route, client) else {
                continue;
            };
            if open.contains_key(name) {
                closed.insert(name.clone(), format!("{err:#}"));
            }
            let own = [name.clone()];
            for alias in patterns.get(name).map_or(&own[..], Vec::as_slice) {
                let same = |route: &RouteSettings| {
                    (file.routes.get(alias)).is_some_and(|own| json!(own) == json!(route))
                };
                if config.routes.get(alias).is_some_and(|used| !same(used)) {
                    without_key.insert(alias.clone(), format!("{err:#}"));
                }
            }
        }
        for name in &learned {
            let reason = unlisted(&open, name).and_then(|(pattern, _)| closed.get(pattern));
            if let Some(reason) = reason {
                without_key.insert(name.clone(), reason.clone());
            }
        }
        let mut priced = match previous {
            Some(live) => live.priced.reload(&config, ledger)?,
            None => Priced::load(&config, ledger)?,
        };
        let keyless = without_key.keys().cloned().collect();
        for (name, reason) in without_key {
            priced.routes.insert(name, Err(reason));
        }
        let mut prompts = managed.prompts.clone();
        for (name, prompt) in &file.prompts {
            if prompts
                .insert(name.clone(), History::of_file(prompt))
                .is_some()
            {
                warnings.push(format!(
                    "The prompt {name} is in the config file too, so the one from the dashboard \
                     isn't used."
                ));
            }
        }
        let same = previous.filter(|live| {
            !new_keys
                && live.config.guardrails == config.guardrails
                && live.managed.lost == managed.lost
        });
        let guards = match same {
            Some(live) => live.guards.clone(),
            None => {
                let mut guards = Guards::new(&config.guardrails);
                let first = guards.broken.iter().next();
                if let (None, Some((name, (_, reason)))) = (previous, first) {
                    // One from the dashboard can be repaired there while the gateway runs.
                    ensure!(
                        !file.guardrails.contains_key(name),
                        "the guardrail {name}: {reason}"
                    );
                }
                for (name, (_, reason)) in &guards.broken {
                    warnings.push(format!(
                        "The guardrail {name} can't work, so requests that need it are refused: \
                         {reason}"
                    ));
                }
                for name in &managed.lost {
                    guards.break_down(name, false, "this version can't read it".to_owned());
                }
                Arc::new(guards)
            }
        };
        Ok(Self {
            guards,
            names: Arc::new(config.names()),
            config: Arc::new(config),
            priced: Arc::new(priced),
            credentials: Arc::new(credentials),
            managed,
            patterns,
            open,
            closed,
            learned,
            prompts,
            keyless,
            warnings,
        })
    }

    /// The same with a route for a model that isn't on the price list, if a pattern takes such
    /// models and this app may use it.
    pub fn learn(&self, app: &App, name: &str, day: i64) -> Option<Self> {
        /// Whoever asks for one name after the other only pushes out what was asked before.
        const MOST: usize = 200;
        if self.open.is_empty() || name.len() > 200 || self.config.has_target(name) {
            return None;
        }
        let (pattern, route) = unlisted(&self.open, name)?;
        let mut config = (*self.config).clone();
        let mut priced = (*self.priced).clone();
        let mut learned = self.learned.clone();
        config.routes.insert(name.to_owned(), route);
        config.target(app, name)?;
        priced.add(&config, name, day);
        let mut keyless = self.keyless.clone();
        if let Some(reason) = self.closed.get(pattern) {
            priced.routes.insert(name.to_owned(), Err(reason.clone()));
            keyless.insert(name.to_owned());
        }
        learned.push(name.to_owned());
        if learned.len() > MOST {
            let first = learned.remove(0);
            config.routes.remove(&first);
            priced.routes.remove(&first);
        }
        Some(Self {
            names: Arc::new(config.names()),
            config: Arc::new(config),
            priced: Arc::new(priced),
            learned,
            guards: self.guards.clone(),
            credentials: self.credentials.clone(),
            managed: self.managed.clone(),
            patterns: self.patterns.clone(),
            open: self.open.clone(),
            closed: self.closed.clone(),
            prompts: self.prompts.clone(),
            keyless,
            warnings: self.warnings.clone(),
        })
    }

    /// The same without a model that its provider doesn't know.
    pub fn forget(&self, name: &str) -> Option<Self> {
        let place = self.learned.iter().position(|one| one == name)?;
        let mut less = self.clone();
        less.learned.remove(place);
        let mut config = (*self.config).clone();
        config.routes.remove(name);
        let mut priced = (*self.priced).clone();
        priced.routes.remove(name);
        less.names = Arc::new(config.names());
        less.config = Arc::new(config);
        less.priced = Arc::new(priced);
        Some(less)
    }

    pub fn with_credentials(&self, credentials: Credentials) -> Self {
        // Guardrails that ask someone else have keys, too.
        let mut guards = Guards::new(&self.config.guardrails);
        for name in &self.managed.lost {
            guards.break_down(name, false, "this version can't read it".to_owned());
        }
        Self {
            guards: Arc::new(guards),
            names: self.names.clone(),
            config: self.config.clone(),
            priced: self.priced.clone(),
            credentials: Arc::new(credentials),
            managed: self.managed.clone(),
            patterns: self.patterns.clone(),
            open: self.open.clone(),
            closed: self.closed.clone(),
            learned: self.learned.clone(),
            prompts: self.prompts.clone(),
            keyless: self.keyless.clone(),
            warnings: self.warnings.clone(),
        }
    }

    /// What an admin should know about prices. A pattern brings in every model that a provider
    /// had, so nobody chose the ones that it has retired.
    pub fn price_warnings(&self) -> Vec<(&String, &String)> {
        let by_pattern: BTreeSet<&String> = self.patterns.values().flatten().collect();
        self.priced
            .routes
            .iter()
            .filter_map(|(name, route)| Some((name, route.as_ref().ok()?.warning.as_ref()?)))
            .filter(|(name, text)| !(by_pattern.contains(name) && text.contains(prices::RETIRED)))
            .collect()
    }

    pub fn is_current(&self, ledger: &Ledger) -> Result<bool> {
        Ok(
            self.priced.is_current(ledger)?
                && ledger.read(Managed::read)?.rows == self.managed.rows,
        )
    }
}

/// The route for a model that isn't on the price list, from the most exact pattern.
/// The pattern that takes a model, and the route for it. A client chose the name, and it can become
/// a part of the provider's address.
fn unlisted<'a>(
    open: &'a BTreeMap<String, RouteSettings>,
    name: &str,
) -> Option<(&'a String, RouteSettings)> {
    let is_plain = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/@+,=".contains(&byte));
    let is_path = !name.contains("//") && !name.split('/').any(|part| part == "." || part == "..");
    open.iter()
        .filter(|_| is_plain && is_path)
        .filter_map(|(pattern, route)| Some((pattern, route.for_unlisted(pattern, name)?)))
        .max_by_key(|(pattern, _)| pattern.len())
        .filter(|(_, route)| route.validate_connection().is_ok())
}

/// The routes that a gateway with this config has, for commands that don't serve requests.
pub fn config(file: &Config, ledger: &Ledger) -> Result<Config> {
    let managed = ledger.read(Managed::read)?;
    let joined = join(file, &managed, &mut Vec::new());
    saved_keys::take(&managed, None, &mut Vec::new());
    Ok(expand(joined, &List::current(ledger, Some(file))?).0)
}

/// Joins the two. The file wins, and an addition that no longer fits it is left out.
fn join(file: &Config, managed: &Managed, warnings: &mut Vec<String>) -> Config {
    hidden::use_key(file);
    let mut config = file.clone();
    // A change replaces what the file has under this name, but a group can't replace a model.
    let mut unused: BTreeSet<&String> = BTreeSet::new();
    for (name, route) in &managed.routes {
        if file.pools.contains_key(name) {
            unused.insert(name);
        } else {
            config.routes.insert(name.clone(), route.clone());
        }
    }
    for (name, pool) in &managed.pools {
        if file.routes.contains_key(name) {
            unused.insert(name);
        } else {
            config.pools.insert(name.clone(), pool.clone());
        }
    }
    for name in &unused {
        warnings.push(format!(
            "{name} is in the config file too, so the one from the dashboard isn't used."
        ));
    }
    for (name, server) in &managed.mcp_servers {
        if file.mcp_servers.contains_key(name) {
            warnings.push(format!(
                "The MCP server {name} is in the config file too, so the one from the dashboard \
                 isn't used."
            ));
        } else if let Err(err) = server.validate(name) {
            warnings.push(format!("From the dashboard, this isn't used: {err:#}"));
        } else {
            config.mcp_servers.insert(name.clone(), server.clone());
        }
    }
    for (name, agent) in &managed.agents {
        if file.agents.contains_key(name) {
            warnings.push(format!(
                "The agent {name} is in the config file too, so the one from the dashboard isn't \
                 used."
            ));
        } else if let Err(err) = agent.validate(name) {
            warnings.push(format!("From the dashboard, this isn't used: {err:#}"));
        } else {
            config.agents.insert(name.clone(), agent.clone());
        }
    }
    for name in &managed.stopped_agents {
        if let Some(agent) = config.agents.get_mut(name) {
            agent.blocked = true;
        }
    }
    for (name, guardrail) in &managed.guardrails {
        if file.guardrails.contains_key(name) {
            warnings.push(format!(
                "The guardrail {name} is in the config file too, so the one from the dashboard \
                 isn't used."
            ));
        } else {
            config.guardrails.insert(name.clone(), guardrail.clone());
        }
    }
    add_groups(file, managed, &mut config, warnings);
    // Leaving one out can break another that uses it.
    loop {
        // A model does its work without the copies that go to another.
        let has = |config: &Config, mirror: &Option<Mirror>| {
            mirror
                .as_ref()
                .is_none_or(|mirror| config.has_route(&mirror.route))
        };
        let lost: Vec<String> = managed
            .routes
            .keys()
            .chain(managed.pools.keys())
            .filter(|name| !unused.contains(name))
            .filter(|name| {
                let route = config.routes.get(*name).map(|route| &route.mirror);
                let mirror = route.or(config.pools.get(*name).map(|pool| &pool.mirror));
                mirror.is_some_and(|mirror| !has(&config, mirror))
            })
            .cloned()
            .collect();
        for name in lost {
            warnings.push(format!(
                "{name} from the dashboard sends no copies, because the model for them is gone."
            ));
            if let Some(route) = config.routes.get_mut(&name) {
                route.mirror = None;
            }
            if let Some(pool) = config.pools.get_mut(&name) {
                pool.mirror = None;
            }
        }
        let wrong = managed
            .routes
            .keys()
            .chain(managed.pools.keys())
            .filter(|name| !unused.contains(name))
            .find_map(|name| Some((name, config.check(name).err()?)));
        let Some((name, err)) = wrong else {
            return config;
        };
        warnings.push(format!("{name} from the dashboard isn't used: {err:#}"));
        config.routes.remove(name);
        config.pools.remove(name);
        // What it changed is there again.
        if let Some(route) = file.routes.get(name) {
            config.routes.insert(name.clone(), route.clone());
        }
        if let Some(pool) = file.pools.get(name) {
            config.pools.insert(name.clone(), pool.clone());
        }
        unused.insert(name);
    }
}

/// Adds the model groups. A group can outlive a route in it, which it then goes without.
fn add_groups(file: &Config, managed: &Managed, config: &mut Config, warnings: &mut Vec<String>) {
    for (name, group) in &managed.model_groups {
        if file.model_groups.contains_key(name) {
            warnings.push(format!(
                "The model group {name} is in the config file too, so the one from the dashboard \
                 isn't used."
            ));
            continue;
        }
        let is_known = |part: &&String| {
            part.ends_with('*') || config.has_route(part) || config.pools.contains_key(*part)
        };
        let parts: Vec<String> = group.routes.iter().filter(is_known).cloned().collect();
        config.model_groups.insert(name.clone(), parts);
        if config.routes.contains_key(name) || config.pools.contains_key(name) {
            config.model_groups.remove(name);
            warnings.push(format!(
                "The model group {name} isn't used, because a route or pool has that name."
            ));
        }
    }
}

/// Puts every model that a pattern stands for in its place. A route with its own entry wins.
pub fn expand(mut config: Config, list: &List) -> (Config, BTreeMap<String, Vec<String>>) {
    let mut patterns = BTreeMap::new();
    let names: Vec<String> = config
        .routes
        .keys()
        .filter(|name| name.contains('*'))
        .cloned()
        .collect();
    // The more exact pattern comes first, because the first one to name a model keeps it.
    let mut names: Vec<(usize, String)> =
        names.into_iter().map(|name| (name.len(), name)).collect();
    names.sort_by(|a, b| b.cmp(a));
    for (_, name) in names {
        let Some(route) = config.routes.remove(&name) else {
            continue;
        };
        let mut aliases = Vec::new();
        for model in list.models(route.provider.name()) {
            let Some(part) = config::matched(&route.model, model) else {
                continue;
            };
            let alias = name.replacen('*', part, 1);
            if !config.pools.contains_key(&alias) && !config.routes.contains_key(&alias) {
                // A limit for a whole family doesn't raise the model's own.
                let own = list.longest_reply(route.provider.name(), model);
                let route = RouteSettings {
                    model: model.to_owned(),
                    max_output_tokens: route
                        .max_output_tokens
                        .and_then(|most| Some(most.min(own?))),
                    unlisted: None,
                    ..route.clone()
                };
                config.routes.insert(alias.clone(), route);
                aliases.push(alias);
            }
        }
        patterns.insert(name, aliases);
    }
    (config, patterns)
}

/// Something that the dashboard can add.
pub trait Addition: Serialize + DeserializeOwned + Send + 'static {
    const KIND: &'static str;
    /// Kinds that share their names with this one, because clients name either.
    const RIVAL: Option<&'static str> = None;
    fn is_in(file: &Config, name: &str) -> bool {
        file.routes.contains_key(name) || file.pools.contains_key(name)
    }
    /// What the config file has under this name, if a change here replaces it.
    fn in_file(_: &Config, _: &str) -> Option<serde_json::Value> {
        None
    }
    fn put(self, managed: &mut Managed, name: &str);
    fn check(&self, name: &str, file: &Config, list: &List) -> Result<()>;
    /// Checks it next to all routes and pools, also those from the dashboard.
    fn check_all(&self, _: &str, _: &mut Config) -> Result<()> {
        Ok(())
    }
}

impl Addition for RouteSettings {
    const KIND: &'static str = "route";
    const RIVAL: Option<&'static str> = Some("pool");

    fn is_in(file: &Config, name: &str) -> bool {
        file.pools.contains_key(name)
    }

    fn in_file(file: &Config, name: &str) -> Option<serde_json::Value> {
        Some(json!(file.routes.get(name)?))
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.routes.insert(name.to_owned(), self);
    }

    fn check(&self, name: &str, file: &Config, list: &List) -> Result<()> {
        check_key(self, file)?;
        if !name.contains('*') {
            list.resolve(self, prices::today())?;
        }
        Ok(())
    }
}

impl Addition for Pool {
    const KIND: &'static str = "pool";
    const RIVAL: Option<&'static str> = Some("route");

    fn is_in(file: &Config, name: &str) -> bool {
        file.routes.contains_key(name)
    }

    fn in_file(file: &Config, name: &str) -> Option<serde_json::Value> {
        Some(json!(file.pools.get(name)?))
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.pools.insert(name.to_owned(), self);
    }

    fn check(&self, _: &str, _: &Config, _: &List) -> Result<()> {
        Ok(())
    }
}

/// Routes and pools under one name, for lists of what a key may use.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelGroup {
    pub routes: Vec<String>,
}

impl Addition for ModelGroup {
    const KIND: &'static str = "models";

    fn is_in(file: &Config, name: &str) -> bool {
        file.model_groups.contains_key(name)
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.model_groups.insert(name.to_owned(), self);
    }

    fn check(&self, _: &str, _: &Config, _: &List) -> Result<()> {
        Ok(())
    }

    fn check_all(&self, name: &str, config: &mut Config) -> Result<()> {
        config
            .model_groups
            .insert(name.to_owned(), self.routes.clone());
        config.check_group(name)
    }
}

impl Addition for Server {
    const KIND: &'static str = "mcp";

    fn is_in(file: &Config, name: &str) -> bool {
        file.mcp_servers.contains_key(name)
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.mcp_servers.insert(name.to_owned(), self);
    }

    fn check(&self, name: &str, _: &Config, _: &List) -> Result<()> {
        self.validate(name)?;
        self.check_from_dashboard()
    }
}

impl Addition for Agent {
    const KIND: &'static str = "agent";

    fn is_in(file: &Config, name: &str) -> bool {
        file.agents.contains_key(name)
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.agents.insert(name.to_owned(), self);
    }

    fn check(&self, name: &str, _: &Config, _: &List) -> Result<()> {
        self.validate(name)?;
        self.check_from_dashboard()
    }

    fn check_all(&self, name: &str, config: &mut Config) -> Result<()> {
        config.agents.insert(name.to_owned(), self.clone());
        config.check_agent(name, self)
    }
}

/// Stops an agent until it's removed again. The agent itself can be in the config file.
#[derive(Clone, Debug, Default, Serialize, serde::Deserialize)]
pub struct Stop {}

impl Addition for Stop {
    const KIND: &'static str = "agent_stop";

    fn is_in(_: &Config, _: &str) -> bool {
        false
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.stopped_agents.insert(name.to_owned());
    }

    fn check(&self, _: &str, _: &Config, _: &List) -> Result<()> {
        Ok(())
    }

    fn check_all(&self, name: &str, config: &mut Config) -> Result<()> {
        ensure!(config.agents.contains_key(name), "no agent is named {name}");
        Ok(())
    }
}

impl Addition for Guardrail {
    const KIND: &'static str = "guardrail";

    fn is_in(file: &Config, name: &str) -> bool {
        file.guardrails.contains_key(name)
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.guardrails.insert(name.to_owned(), self);
    }

    fn check_all(&self, name: &str, config: &mut Config) -> Result<()> {
        for other in &self.with {
            ensure!(
                other == name || config.guardrails.contains_key(other),
                "there is no guardrail named {other}"
            );
        }
        Ok(())
    }

    fn check(&self, name: &str, _: &Config, _: &List) -> Result<()> {
        self.validate(name)?;
        self.check_from_dashboard()?;
        // Everyone's requests would be refused if it couldn't work.
        let guards = Guards::new(&BTreeMap::from([(name.to_owned(), self.clone())]));
        match guards.broken.get(name) {
            Some((_, reason)) => bail!("{reason}"),
            None => Ok(()),
        }
    }
}

/// Whoever may add routes must not be able to send the machine's other secrets to a server of
/// their choice.
fn check_key(route: &RouteSettings, file: &Config) -> Result<()> {
    let same_place = |other: &RouteSettings| {
        other.provider == route.provider && other.base_url == route.base_url
    };
    if route.uses_aws() || route.provider == Provider::Vertex {
        ensure!(
            route.other_url().is_none() || file.routes.values().any(same_place),
            "a {} route with its own address has to be in the config file",
            route.provider.name()
        );
    }
    let mut sent_there = Vec::new();
    for other in file.routes.values().filter(|other| same_place(other)) {
        sent_there.extend(extras::header_variables(other)?);
    }
    for name in extras::header_variables(route)? {
        ensure!(
            name.starts_with(KEY_PREFIX) || sent_there.contains(&name),
            "a header can use {name} only in the config file. Here, its name has to start with \
             {KEY_PREFIX}"
        );
    }
    let Some(variable) = route.key_env.as_deref() else {
        return Ok(());
    };
    let without = RouteSettings {
        key_env: None,
        ..route.clone()
    };
    let same_server =
        |other: &RouteSettings| same_place(other) && other.key_variable() == Some(variable);
    ensure!(
        without.key_variable() == Some(variable)
            || variable.starts_with(KEY_PREFIX)
            || file.routes.values().any(same_server),
        "to send the key in {variable} to this server, add the route to the config file, or put \
         the key in a variable whose name starts with {KEY_PREFIX}"
    );
    Ok(())
}

/// Adds or changes a route or pool.
pub fn save<T: Addition>(
    ledger: &Ledger,
    actor: &Actor,
    file: &Config,
    name: &str,
    settings: T,
) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 200
            && name.trim() == name
            && !name.chars().any(char::is_control),
        "a name needs 1 to 200 characters, without spaces around it"
    );
    ensure!(
        !T::is_in(file, name),
        "{name} is in the config file, so change it there"
    );
    settings.check(name, file, &List::current(ledger, Some(file))?)?;
    let (name, file) = (name.to_owned(), file.clone());
    ledger.write_as(actor, move |db, actor| {
        put_down(db, actor, &file, name, settings)
    })
}

/// Saves what was checked already.
fn put_down<T: Addition>(
    db: &mut Db,
    actor: &Actor,
    file: &Config,
    name: String,
    settings: T,
) -> Result<()> {
    let mut managed = Managed::read(db)?;
    if let Some(rival) = T::RIVAL {
        ensure!(
            !managed
                .rows
                .iter()
                .any(|(kind, there, _)| kind == rival && *there == name),
            "a {rival} is already named {name}"
        );
    }
    if T::RIVAL.is_some() {
        ensure!(
            !file.model_groups.contains_key(&name) && !managed.model_groups.contains_key(&name),
            "an access list is already named {name}"
        );
    }
    let before = managed
        .rows
        .iter()
        .find(|(kind, there, _)| kind == T::KIND && *there == name)
        .map(|(.., settings)| serde_json::from_str::<serde_json::Value>(settings))
        .transpose()?
        .or_else(|| T::in_file(file, &name));
    let mut after = serde_json::to_value(&settings)?;
    hidden::settle(before.as_ref(), &mut after)?;
    let settings: T = serde_json::from_value(after.clone())?;
    let mut config = file.clone();
    config.routes.extend(managed.routes.clone());
    config.pools.extend(managed.pools.clone());
    config.guardrails.extend(managed.guardrails.clone());
    config.mcp_servers.extend(managed.mcp_servers.clone());
    config.agents.extend(managed.agents.clone());
    let groups = managed.model_groups.iter();
    let groups = groups.map(|(name, group)| (name.clone(), group.routes.clone()));
    config.model_groups.extend(groups);
    settings.check_all(&name, &mut config)?;
    settings.put(&mut managed, &name);
    config.routes.extend(managed.routes);
    config.pools.extend(managed.pools);
    if T::RIVAL.is_some() {
        config.check(&name)?;
    }
    db.execute(
        "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,?4)
             ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings, removed_ms=NULL",
        args![T::KIND, &name, after.to_string(), now_ms()],
    )?;
    let action = if before.is_none() { "add" } else { "change" };
    let detail = serde_json::json!({"before":before.map(hidden::for_log),
            "after":hidden::for_log(after)});
    record(
        db,
        actor.name(),
        &format!("{}.{action}", T::KIND),
        &name,
        &detail,
    )
}

/// Saves a provider's key, if there is a new one, with the routes to its models, all at once.
/// Routes that are there already stay as they are.
pub fn connect(
    ledger: &Ledger,
    actor: &Actor,
    file: &Config,
    key: Option<(&str, &str)>,
    routes: BTreeMap<String, RouteSettings>,
) -> Result<()> {
    let list = List::current(ledger, Some(file))?;
    for (name, settings) in &routes {
        settings.check(name, file, &list)?;
    }
    let sealed = key.map(|(name, value)| saved_keys::seal(file, name, value));
    let (sealed, file) = (sealed.transpose()?, file.clone());
    ledger.write_as(actor, move |db, actor| {
        if let Some((name, sealed)) = sealed {
            saved_keys::put_down(db, actor, &name, &sealed)?;
        }
        let managed = Managed::read(db)?;
        for (name, settings) in routes {
            let taken = file.routes.contains_key(&name)
                || file.pools.contains_key(&name)
                || file.model_groups.contains_key(&name)
                || managed.routes.contains_key(&name)
                || managed.pools.contains_key(&name)
                || managed.model_groups.contains_key(&name);
            if !taken {
                put_down(db, actor, &file, name, settings)?;
            }
        }
        Ok(())
    })
}

/// Removes a route or pool that came from the dashboard.
pub fn remove(ledger: &Ledger, actor: &Actor, kind: &'static str, name: &str) -> Result<()> {
    take_back(ledger, actor, kind, name, false)
}

/// The same for something that can also be in the config file. That one counts again then.
pub fn take_back(
    ledger: &Ledger,
    actor: &Actor,
    kind: &'static str,
    name: &str,
    in_file: bool,
) -> Result<()> {
    let name = name.to_owned();
    ledger.write_as(actor, move |db, actor| {
        let managed = Managed::read(db)?;
        let mut users = BTreeSet::new();
        // Only routes and pools name each other.
        let named = [RouteSettings::KIND, Pool::KIND].contains(&kind) && !in_file;
        for (other, route) in managed.routes.iter().filter(|_| named) {
            let mirrors = route.mirror.as_ref();
            if route.fallbacks.contains(&name) || mirrors.is_some_and(|to| to.route == name) {
                users.insert(other);
            }
        }
        for (other, pool) in managed.pools.iter().filter(|_| named) {
            let mirrors = pool.mirror.as_ref();
            if pool.fallbacks.contains(&name)
                || pool.routes.contains_key(&name)
                || mirrors.is_some_and(|to| to.route == name)
            {
                users.insert(other);
            }
        }
        if let Some(user) = users.first() {
            bail!("{user} uses {name}; change that first");
        }
        // Without the list, a limit on what is in it would end without a word.
        if [Pool::KIND, ModelGroup::KIND].contains(&kind) && !in_file {
            if let Some(owner) = super::people::who_limits(db, &name)? {
                bail!("{owner} has a limit on {name}; change that first");
            }
        }
        if kind == Agent::KIND {
            if let Some(owner) = super::people::who_limits(db, &format!("a2a/{name}"))? {
                bail!("{owner} has a limit on a2a/{name}; change that first");
            }
            if let Some((other, _)) = (managed.agents.iter())
                .find(|(other, agent)| **other != name && agent.agents.contains(&name))
            {
                bail!("{other} may use {name}; change that first");
            }
        }
        if kind == Guardrail::KIND {
            let mut agents = managed.agents.iter();
            if let Some((user, _)) = agents.find(|(_, agent)| agent.guardrails.contains(&name)) {
                bail!("the agent {user} uses {name}; change that first");
            }
            let mut others = managed.guardrails.iter();
            if let Some((user, _)) = others.find(|(_, other)| other.with.contains(&name)) {
                bail!("{user} uses {name}; change that first");
            }
            if let Some(user) = super::people::who_names_guardrail(db, &name)? {
                bail!("{user} uses {name}; change that first");
            }
        }
        let settings = managed
            .rows
            .iter()
            .find(|(there, other, _)| there == kind && *other == name)
            .map(|(.., settings)| settings)
            .with_context(|| format!("no {kind} from the dashboard is named {name}"))?;
        let before: serde_json::Value = serde_json::from_str(settings)?;
        db.execute(
            "UPDATE gateway_groups SET removed_ms=?3 WHERE kind=?1 AND name=?2",
            args![kind, &name, now_ms()],
        )?;
        let detail = serde_json::json!({"before":hidden::for_log(before)});
        record(db, actor.name(), &format!("{kind}.remove"), &name, &detail)
    })
}

/// The providers a route can name, with the models that have a known price.
pub fn providers(ledger: &Ledger, file: &Config) -> Result<serde_json::Value> {
    let list = List::current(ledger, Some(file))?;
    let all = providers::all().map(|provider| {
        let key = provider.usual_key();
        let ready = match provider {
            Provider::Azure | Provider::Bedrock | Provider::Vertex => true,
            _ => key.is_none_or(|name| config::secret(name).is_ok()),
        };
        serde_json::json!({
            "name": provider.name(),
            "title": provider.title(),
            "key_env": key,
            "ready": ready,
            // Whether a key is all it needs, so that the dashboard can add its models at once.
            "connects": super::start::hosted().any(|(name, ..)| name == provider.name()),
            "outside": key.is_some_and(|name| config::set_outside(name).is_some()),
            "models": list.models(provider.name()).collect::<Vec<_>>(),
        })
    });
    Ok(all.collect())
}

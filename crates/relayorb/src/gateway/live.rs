//! The routes as they are now: those in the config file, those that admins added in the
//! dashboard, and the models that patterns such as `openai/*` stand for.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};

use super::{
    batches,
    config::{self, Config, Pool, Provider, RouteSettings},
    db::{args, Db},
    ledger::Ledger,
    people::{record, Actor},
    prices::{self, List, Priced},
    providers,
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
    /// The rows as stored, to see whether anything changed.
    rows: Vec<(String, String, String)>,
    broken: Vec<String>,
}

impl Managed {
    pub fn read(db: &mut Db) -> Result<Self> {
        let mut all = Self::default();
        let found = db.query(
            "SELECT kind, name, settings FROM gateway_groups
             WHERE kind IN ('route','pool') AND removed_ms IS NULL ORDER BY kind, name",
            args![],
        )?;
        for row in found {
            let (kind, name): (String, String) = (row.get(0)?, row.get(1)?);
            let settings: String = row.get(2)?;
            // A newer version may have stored something that this one doesn't know.
            let known = if kind == "route" {
                serde_json::from_str(&settings).map(|route| {
                    all.routes.insert(name.clone(), route);
                })
            } else {
                serde_json::from_str(&settings).map(|pool| {
                    all.pools.insert(name.clone(), pool);
                })
            };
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
pub struct Live {
    pub config: Arc<Config>,
    pub priced: Arc<Priced>,
    pub credentials: Arc<Credentials>,
    pub managed: Managed,
    /// Patterns, with the routes that stand for them.
    pub patterns: BTreeMap<String, Vec<String>>,
    pub warnings: Vec<String>,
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
        let (config, patterns) = expand(joined, &list);
        // The file's own variables must be there. A route from the dashboard can wait for its key.
        let mut credentials = match previous.map(|live| &*live.credentials).or(credentials) {
            Some(known) => known.clone(),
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
        let mut without_key = BTreeMap::new();
        for (name, route) in &managed.routes {
            let Err(err) = credentials.add(route, client) else {
                continue;
            };
            let own = [name.clone()];
            for alias in patterns.get(name).map_or(&own[..], Vec::as_slice) {
                if config.routes.contains_key(alias) && !file.routes.contains_key(alias) {
                    without_key.insert(alias.clone(), format!("{err:#}"));
                }
            }
        }
        let mut priced = match previous {
            Some(live) => live.priced.reload(&config, ledger)?,
            None => Priced::load(&config, ledger)?,
        };
        for (name, reason) in without_key {
            priced.routes.insert(name, Err(reason));
        }
        Ok(Self {
            config: Arc::new(config),
            priced: Arc::new(priced),
            credentials: Arc::new(credentials),
            managed,
            patterns,
            warnings,
        })
    }

    pub fn is_current(&self, ledger: &Ledger) -> Result<bool> {
        Ok(
            self.priced.is_current(ledger)?
                && ledger.read(Managed::read)?.rows == self.managed.rows,
        )
    }
}

/// The routes that a gateway with this config has, for commands that don't serve requests.
pub fn config(file: &Config, ledger: &Ledger) -> Result<Config> {
    let managed = ledger.read(Managed::read)?;
    let joined = join(file, &managed, &mut Vec::new());
    Ok(expand(joined, &List::current(ledger, Some(file))?).0)
}

/// Joins the two. The file wins, and an addition that no longer fits it is left out.
fn join(file: &Config, managed: &Managed, warnings: &mut Vec<String>) -> Config {
    let mut config = file.clone();
    let taken = |name: &String| file.routes.contains_key(name) || file.pools.contains_key(name);
    for (name, route) in managed.routes.iter().filter(|(name, _)| !taken(name)) {
        config.routes.insert(name.clone(), route.clone());
    }
    for (name, pool) in managed.pools.iter().filter(|(name, _)| !taken(name)) {
        config.pools.insert(name.clone(), pool.clone());
    }
    for name in managed.routes.keys().chain(managed.pools.keys()) {
        if taken(name) {
            warnings.push(format!(
                "{name} is in the config file too, so the one from the dashboard isn't used."
            ));
        }
    }
    // Leaving one out can break another that uses it.
    loop {
        let wrong = managed
            .routes
            .keys()
            .chain(managed.pools.keys())
            .filter(|name| !taken(name))
            .find_map(|name| Some((name.clone(), config.check(name).err()?)));
        let Some((name, err)) = wrong else {
            return config;
        };
        warnings.push(format!("{name} from the dashboard isn't used: {err:#}"));
        config.routes.remove(&name);
        config.pools.remove(&name);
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
    fn put(self, managed: &mut Managed, name: &str);
    fn check(&self, name: &str, file: &Config, list: &List) -> Result<()>;
}

impl Addition for RouteSettings {
    const KIND: &'static str = "route";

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

    fn put(self, managed: &mut Managed, name: &str) {
        managed.pools.insert(name.to_owned(), self);
    }

    fn check(&self, _: &str, _: &Config, _: &List) -> Result<()> {
        Ok(())
    }
}

/// Whoever may add routes must not be able to send the machine's other secrets to a server of
/// their choice.
fn check_key(route: &RouteSettings, file: &Config) -> Result<()> {
    if matches!(route.provider, Provider::Bedrock | Provider::Vertex) {
        ensure!(
            route.base_url.is_none(),
            "a {} route with its own address has to be in the config file",
            route.provider.name()
        );
    }
    let Some(variable) = route.key_env.as_deref() else {
        return Ok(());
    };
    let without = RouteSettings {
        key_env: None,
        ..route.clone()
    };
    let same_server = |other: &RouteSettings| {
        other.provider == route.provider
            && other.base_url == route.base_url
            && other.key_variable() == Some(variable)
    };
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
        !file.routes.contains_key(name) && !file.pools.contains_key(name),
        "{name} is in the config file, so change it there"
    );
    settings.check(name, file, &List::current(ledger, Some(file))?)?;
    let (name, file) = (name.to_owned(), file.clone());
    ledger.write_as(actor, move |db, actor| {
        let mut managed = Managed::read(db)?;
        let other = if T::KIND == "route" { "pool" } else { "route" };
        ensure!(
            !managed
                .rows
                .iter()
                .any(|(kind, there, _)| kind == other && *there == name),
            "a {other} is already named {name}"
        );
        let before = managed
            .rows
            .iter()
            .find(|(kind, there, _)| kind == T::KIND && *there == name)
            .map(|(.., settings)| serde_json::from_str::<serde_json::Value>(settings))
            .transpose()?;
        let after = serde_json::to_value(&settings)?;
        settings.put(&mut managed, &name);
        let mut config = file.clone();
        config.routes.extend(managed.routes);
        config.pools.extend(managed.pools);
        config.check(&name)?;
        db.execute(
            "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,?4)
             ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings, removed_ms=NULL",
            args![T::KIND, &name, after.to_string(), now_ms()],
        )?;
        let action = if before.is_none() { "add" } else { "change" };
        let detail = serde_json::json!({"before":before,"after":after});
        record(
            db,
            actor.name(),
            &format!("{}.{action}", T::KIND),
            &name,
            &detail,
        )
    })
}

/// Removes a route or pool that came from the dashboard.
pub fn remove(ledger: &Ledger, actor: &Actor, kind: &'static str, name: &str) -> Result<()> {
    let name = name.to_owned();
    ledger.write_as(actor, move |db, actor| {
        let managed = Managed::read(db)?;
        let mut users = BTreeSet::new();
        for (other, route) in &managed.routes {
            if route.fallbacks.contains(&name) {
                users.insert(other);
            }
        }
        for (other, pool) in &managed.pools {
            if pool.fallbacks.contains(&name) || pool.routes.contains_key(&name) {
                users.insert(other);
            }
        }
        if let Some(user) = users.first() {
            bail!("{user} uses {name}; change that first");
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
        let detail = serde_json::json!({"before":before});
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
            "models": list.models(provider.name()).collect::<Vec<_>>(),
        })
    });
    Ok(all.collect())
}

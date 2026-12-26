//! Commands that manage keys, teams, users and limits while the gateway runs.

use std::path::Path;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand, ValueEnum};

use super::{
    admin,
    config::{App, Config, Limits},
    ledger::{Ledger, Scope, Totals},
    live, parse_usd,
    people::{Actor, Role, Team, TeamRole, User, Whole},
    usd,
};
use crate::store::now_ms;

pub const TERMINAL: Actor = Actor::Operator("command line");

#[derive(Subcommand)]
pub enum KeyAction {
    /// Create a key and print it once
    Create {
        name: String,
        /// Route or pool the key may use (repeatable) [default: all of them]
        #[arg(long = "route", value_name = "ROUTE")]
        routes: Vec<String>,
        /// The team whose limits the key shares
        #[arg(long)]
        team: Option<String>,
        /// The user whose limits the key shares
        #[arg(long)]
        user: Option<String>,
        #[command(flatten)]
        limits: LimitArgs,
        #[command(flatten)]
        cache: CacheArg,
        /// Stop accepting the key after this many days
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=36_500))]
        expires_days: Option<u32>,
    },
    /// Change some of a key's limits, effective on its next request
    Update {
        name: String,
        /// Route or pool the key may use, instead of the current ones (repeatable)
        #[arg(long = "route", value_name = "ROUTE")]
        routes: Vec<String>,
        #[command(flatten)]
        limits: LimitArgs,
        #[command(flatten)]
        cache: CacheArg,
    },
    /// Replace a key's secret and keep its limits and spending
    Rotate { name: String },
    /// Stop accepting a key
    Revoke { name: String },
    /// Show every key with its limits and spending
    List,
}

#[derive(Args)]
pub struct CacheArg {
    /// Answer repeated identical requests from memory for this many seconds; 0 turns it off
    #[arg(long)]
    cache_ttl: Option<u32>,
}

#[derive(Subcommand)]
pub enum TeamAction {
    /// Add a team, or change some of its limits
    Set {
        name: String,
        /// Route or pool the team's keys may use (repeatable) [default: all of them]
        #[arg(long = "route", value_name = "ROUTE")]
        routes: Vec<String>,
        #[command(flatten)]
        limits: LimitArgs,
    },
    /// Remove a team and revoke its keys
    Remove { name: String },
    /// Show every team with its limits, spending and members
    List,
}

#[derive(Subcommand)]
pub enum UserAction {
    /// Add a user, or change some of their settings
    Set {
        /// Email address, or another name
        name: String,
        /// What the user may do in the dashboard [default when adding: member]
        #[arg(long)]
        role: Option<Role>,
        /// Put the user in a team (repeatable). TEAM:lead lets them manage its members and keys
        #[arg(long = "team", value_name = "TEAM[:lead]")]
        teams: Vec<String>,
        /// Take the user out of a team and revoke their keys in it (repeatable)
        #[arg(long = "leave", value_name = "TEAM")]
        leave: Vec<String>,
        /// Route or pool the user's keys may use (repeatable) [default: all of them]
        #[arg(long = "route", value_name = "ROUTE")]
        routes: Vec<String>,
        /// Whether the user's keys and sessions work
        #[arg(long, value_enum)]
        access: Option<Access>,
        #[command(flatten)]
        limits: LimitArgs,
    },
    /// Make a link that signs a user in to the dashboard once, within 24 hours
    Link {
        name: String,
        /// The address that people use, such as https://ai.example.com, if it isn't this machine
        #[arg(long)]
        url: Option<String>,
    },
    /// Remove a user and revoke their keys
    Remove { name: String },
    /// Show every user with their limits, spending and teams
    List,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum Access {
    On,
    Off,
}

#[derive(Args)]
pub struct LimitArgs {
    /// Requests allowed in any 60 seconds
    #[arg(long)]
    rpm: Option<u32>,
    /// Tokens allowed in any 60 seconds, counted as requests finish; 0 removes it
    #[arg(long)]
    tpm: Option<u64>,
    /// Requests that may run at once; 0 removes it
    #[arg(long)]
    parallel: Option<u32>,
    /// Lifetime budget in dollars; 0 removes it
    #[arg(long, value_parser = parse_usd)]
    budget_usd: Option<i64>,
    /// Budget for each UTC day in dollars; 0 removes it
    #[arg(long, value_parser = parse_usd)]
    daily_usd: Option<i64>,
    /// Budget for each week from Monday in dollars; 0 removes it
    #[arg(long, value_parser = parse_usd)]
    weekly_usd: Option<i64>,
    /// Budget for each UTC month in dollars; 0 removes it
    #[arg(long, value_parser = parse_usd)]
    monthly_usd: Option<i64>,
}

/// Sets what was given, and removes what was given as zero.
fn set<T: Copy + PartialEq + Default>(value: Option<T>, field: &mut Option<T>) {
    if let Some(value) = value {
        *field = (value != T::default()).then_some(value);
    }
}

impl LimitArgs {
    fn apply(&self, limits: &mut Limits) {
        set(self.rpm, &mut limits.requests_per_minute);
        set(self.tpm, &mut limits.tokens_per_minute);
        set(self.parallel, &mut limits.parallel_requests);
        set(self.budget_usd, &mut limits.budget_micros);
        set(self.daily_usd, &mut limits.daily_budget_micros);
        set(self.weekly_usd, &mut limits.weekly_budget_micros);
        set(self.monthly_usd, &mut limits.monthly_budget_micros);
    }

    fn apply_to_key(&self, app: &mut App) {
        let mut limits = app.limits();
        self.apply(&mut limits);
        app.set_limits(&limits);
    }

    fn sets_budget(&self) -> bool {
        [
            self.budget_usd,
            self.daily_usd,
            self.weekly_usd,
            self.monthly_usd,
        ]
        .iter()
        .any(Option::is_some)
    }

    fn any(&self) -> bool {
        let mut limits = Limits::default();
        self.apply(&mut limits);
        limits.any()
            || self.sets_budget()
            || self.rpm.is_some()
            || self.tpm.is_some()
            || self.parallel.is_some()
    }
}

/// Lines that show limits next to what was used of them.
fn show_limits(limits: &Limits, totals: &Totals) {
    for (period, budget, spent) in totals.budgets(limits) {
        println!("  {period}  {} of {}", usd(spent), usd(budget));
    }
    let rates: Vec<String> = [
        limits.requests_per_minute.map(|most| format!("{most} rpm")),
        limits.tokens_per_minute.map(|most| format!("{most} tpm")),
        limits
            .parallel_requests
            .map(|most| format!("{most} at once")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !rates.is_empty() {
        println!("  {}", rates.join("  "));
    }
}

pub fn keys(action: KeyAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    let name = match &action {
        KeyAction::Update { name, .. }
        | KeyAction::Rotate { name }
        | KeyAction::Revoke { name } => Some(name),
        KeyAction::Create { .. } | KeyAction::List => None,
    };
    let fixed = Config::read(config).map(|config| config.apps);
    let fixed = fixed.unwrap_or_default();
    if let Some(name) = name.filter(|name| fixed.contains_key(*name)) {
        bail!(
            "{name} is set in {}. Change it there and restart the gateway",
            config.display()
        );
    }
    match action {
        KeyAction::Create {
            name,
            routes,
            team,
            user,
            limits,
            cache,
            expires_days,
        } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            let mut app = App {
                allowed_routes: if routes.is_empty() {
                    vec!["*".to_owned()]
                } else {
                    routes
                },
                cache_ttl_seconds: cache.cache_ttl.unwrap_or(0),
                team,
                user,
                ..App::default()
            };
            limits.apply_to_key(&mut app);
            let expires = expires_days.map(|days| now_ms() + i64::from(days) * 86_400_000);
            let key = admin::create_key(&config, &ledger, &TERMINAL, &name, &app, expires)?;
            eprintln!("Created {name}. The key is shown only this once:");
            println!("{key}");
        }
        KeyAction::Update {
            name,
            routes,
            limits,
            cache,
        } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            let sets_budget = limits.sets_budget();
            admin::update_key(
                &config,
                &ledger,
                &TERMINAL,
                &name,
                sets_budget,
                move |mut app| {
                    if !routes.is_empty() {
                        app.allowed_routes = routes;
                    }
                    app.cache_ttl_seconds = cache.cache_ttl.unwrap_or(app.cache_ttl_seconds);
                    limits.apply_to_key(&mut app);
                    Ok(app)
                },
            )?;
            println!("Updated {name}");
        }
        KeyAction::Rotate { name } => {
            let key = ledger.rotate_key(&TERMINAL, &name)?;
            eprintln!("The old key has stopped working. The new one is shown only this once:");
            println!("{key}");
        }
        KeyAction::Revoke { name } => {
            ledger.revoke_key(&TERMINAL, &name)?;
            println!("Revoked {name}");
        }
        KeyAction::List => {
            let keys = ledger.keys()?;
            let scopes = keys
                .iter()
                .map(|key| Scope::Key(key.name.clone()))
                .collect();
            for (key, totals) in keys.iter().zip(ledger.all_totals(scopes)?) {
                let state = match (key.revoked_ms, key.expires_ms) {
                    (Some(_), _) => "revoked".to_owned(),
                    (None, Some(expires)) if expires <= now_ms() => "expired".to_owned(),
                    (None, Some(expires)) => {
                        format!("active until {} UTC", crate::show::format_utc(expires))
                    }
                    (None, None) => "active".to_owned(),
                };
                let owner: String = [("team", &key.settings.team), ("user", &key.settings.user)]
                    .into_iter()
                    .filter_map(|(label, name)| Some(format!("  {label} {}", name.as_ref()?)))
                    .collect();
                println!(
                    "{}  {state}{owner}  routes {}",
                    key.name,
                    key.settings.allowed_routes.join(",")
                );
                show_limits(&key.settings.limits(), &totals);
            }
            let scopes = fixed.keys().cloned().map(Scope::Key).collect();
            for ((name, app), totals) in fixed.iter().zip(ledger.all_totals(scopes)?) {
                println!(
                    "{name}  active, set in {}  routes {}",
                    config.display(),
                    app.allowed_routes.join(",")
                );
                show_limits(&app.limits(), &totals);
            }
        }
    }
    Ok(())
}

pub fn teams(action: TeamAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    match action {
        TeamAction::Set {
            name,
            routes,
            limits,
        } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            ledger.save_group::<Team>(&TERMINAL, &config, &name, move |team| {
                let mut team = team.unwrap_or_default();
                limits.apply(&mut team.limits);
                if !routes.is_empty() {
                    team.allowed_routes = routes;
                }
                Ok(team)
            })?;
            println!("Saved team {name}");
        }
        TeamAction::Remove { name } => {
            ledger.remove_group::<Team>(&TERMINAL, &name)?;
            println!("Removed team {name} and revoked its keys");
        }
        TeamAction::List => {
            let users = ledger.groups::<User>()?;
            for team in ledger.groups::<Team>()? {
                println!("{}", team.name);
                show_limits(&team.settings.limits, &team.totals);
                if !team.settings.allowed_routes.is_empty() {
                    println!("  routes {}", team.settings.allowed_routes.join(","));
                }
                for user in &users {
                    match user.settings.teams.get(&team.name) {
                        Some(TeamRole::Lead) => println!("  {}  lead", user.name),
                        Some(TeamRole::Member) => println!("  {}", user.name),
                        None => {}
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn users(action: UserAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    match action {
        UserAction::Set {
            name,
            role,
            teams,
            leave,
            routes,
            access,
            limits,
        } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            let name = name.to_ascii_lowercase();
            let teams = teams
                .iter()
                .map(|team| match team.split_once(':') {
                    None => Ok((team.clone(), TeamRole::Member)),
                    Some((team, "lead")) => Ok((team.to_owned(), TeamRole::Lead)),
                    Some((_, other)) => bail!("unknown team role {other}; write TEAM or TEAM:lead"),
                })
                .collect::<Result<Vec<_>>>()?;
            ledger.save_user(&TERMINAL, &config, &name, move |user| {
                let mut user = user.unwrap_or_default();
                user.role = role.unwrap_or(user.role);
                user.teams.extend(teams);
                user.teams.retain(|team, _| !leave.contains(team));
                if !routes.is_empty() {
                    user.allowed_routes = routes;
                }
                if let Some(access) = access {
                    user.disabled = access == Access::Off;
                }
                limits.apply(&mut user.limits);
                Ok(user)
            })?;
            println!("Saved user {name}");
        }
        UserAction::Link { name, url } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            let secret = ledger.sign_in_link(&TERMINAL, &name)?;
            let url = url.or_else(|| Some(config.sso.as_ref()?.public_url.clone()));
            let base = url.unwrap_or_else(|| format!("http://127.0.0.1:{}", config.listen.port()));
            let base = base.trim_end_matches('/');
            eprintln!("This link signs {name} in once, within 24 hours:");
            println!("{base}{}", admin::link_path(&secret));
        }
        UserAction::Remove { name } => {
            ledger.remove_group::<User>(&TERMINAL, &name)?;
            println!("Removed user {name} and revoked their keys");
        }
        UserAction::List => {
            for user in ledger.groups::<User>()? {
                let role = user
                    .settings
                    .role
                    .to_possible_value()
                    .context("every role has a name")?;
                let state = if user.settings.disabled {
                    "  access off"
                } else {
                    ""
                };
                println!("{}  {}{state}", user.name, role.get_name());
                show_limits(&user.settings.limits, &user.totals);
                for (team, role) in &user.settings.teams {
                    let lead = if *role == TeamRole::Lead {
                        "  lead"
                    } else {
                        ""
                    };
                    println!("  team {team}{lead}");
                }
            }
        }
    }
    Ok(())
}

/// Shows the limits on the whole gateway, after changing them if asked.
pub fn whole(limits: LimitArgs, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    if limits.any() {
        let config = live::config(&Config::read(config)?, &ledger)?;
        ledger.save_group::<Whole>(&TERMINAL, &config, "", move |whole| {
            let mut whole = whole.unwrap_or_default();
            limits.apply(&mut whole.limits);
            Ok(whole)
        })?;
    }
    let (whole, totals) = ledger.whole()?;
    println!("Everything through this gateway");
    if whole.limits.any() {
        show_limits(&whole.limits, &totals);
    } else {
        println!("  {} spent, no limit", usd(totals.spent_micros));
    }
    Ok(())
}

pub fn audit(limit: u32, json: bool, db: &Path) -> Result<()> {
    let rows = Ledger::open(db)?.audit(None, limit)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for row in rows {
        println!(
            "{} UTC  {}  {}  {}",
            crate::show::format_utc(row.at_ms),
            row.actor,
            row.action,
            row.target
        );
    }
    Ok(())
}

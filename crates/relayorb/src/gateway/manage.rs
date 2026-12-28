//! Commands that manage keys, teams, users and limits while the gateway runs.

use std::{collections::BTreeMap, path::Path};

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand, ValueEnum};

use super::{
    admin, admin_limits,
    config::{self, App, Config, Limits, Temporary},
    db::postgres_url,
    guard::{walk::Place, Guards},
    ledger::{by_pool, By, Format, Ledger, Scope, Totals, UsageFilter},
    live::{self, Addition},
    observe::{self, added::Destination},
    parse_usd,
    people::{Actor, Customer, Organization, Role, Tag, Team, TeamRole, User, Whole},
    saved_keys, secrets, usd, LoggingAction,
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
        models: ModelArgs,
        #[command(flatten)]
        about: AboutArgs,
        #[command(flatten)]
        chosen: ChosenArg,
        #[command(flatten)]
        mcp: McpArg,
        #[command(flatten)]
        agents: AgentArg,
        #[command(flatten)]
        rails: GuardrailArg,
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
        models: ModelArgs,
        #[command(flatten)]
        about: AboutArgs,
        #[command(flatten)]
        mcp: McpArg,
        #[command(flatten)]
        agents: AgentArg,
        #[command(flatten)]
        rails: GuardrailArg,
        #[command(flatten)]
        cache: CacheArg,
    },
    /// Replace a key's secret and keep its limits and spending
    Rotate {
        name: String,
        #[command(flatten)]
        chosen: ChosenArg,
    },
    /// Refuse a key until it's allowed again
    Block { name: String },
    /// Accept a key that was blocked
    Allow { name: String },
    /// Count a key's spending from zero again. Its requests stay in the reports
    Reset { name: String },
    /// Stop accepting a key
    Revoke { name: String },
    /// Show every key with its limits and spending
    List,
}

#[derive(Args)]
pub struct McpArg {
    /// MCP server, or one of its tools as SERVER/TOOL, that may be used (repeatable). A * stands
    /// for any text; `none` stands for no server at all
    #[arg(long = "mcp", value_name = "SERVER[/TOOL]")]
    servers: Vec<String>,
}

impl McpArg {
    fn apply(self, allowed: &mut Option<Vec<String>>) {
        if self.servers == ["none"] {
            *allowed = Some(Vec::new());
        } else if !self.servers.is_empty() {
            *allowed = Some(self.servers);
        }
    }
}

#[derive(Args)]
pub struct AgentArg {
    /// Agent that may be used (repeatable). A * stands for any text; `none` stands for no agent
    #[arg(long = "agent", value_name = "AGENT")]
    agents: Vec<String>,
}

impl AgentArg {
    fn apply(self, allowed: &mut Option<Vec<String>>) {
        if self.agents == ["none"] {
            *allowed = Some(Vec::new());
        } else if !self.agents.is_empty() {
            *allowed = Some(self.agents);
        }
    }
}

#[derive(Args)]
pub struct GuardrailArg {
    /// Guardrail that checks its requests, besides those that check everyone's (repeatable);
    /// `none` takes them all away
    #[arg(long = "guardrail", value_name = "NAME")]
    guardrails: Vec<String>,
}

impl GuardrailArg {
    fn apply(self, names: &mut Vec<String>) {
        if self.guardrails == ["none"] {
            names.clear();
        } else if !self.guardrails.is_empty() {
            *names = self.guardrails;
        }
    }
}

#[derive(Subcommand)]
// Read once from the command line, so the size doesn't matter.
#[allow(clippy::large_enum_variant)]
pub enum AgentAction {
    /// Ask every agent for its card, and show what they may use
    Check {
        /// Only this one
        name: Option<String>,
    },
    /// Add an agent, or change some of its settings
    Set {
        name: String,
        /// Where the agent is
        #[arg(long)]
        url: Option<String>,
        /// Where its card is, if not under the URL at .well-known/agent-card.json
        #[arg(long)]
        card_url: Option<String>,
        /// Header sent with every request (repeatable). ${RELAYORB_AGENT_…} stands for a variable. An
        /// empty value removes it
        #[arg(long = "header", value_name = "NAME=VALUE", value_parser = parse_pair)]
        headers: Vec<(String, String)>,
        /// Model that it may use on its caller's budget (repeatable); `none` for none
        #[arg(long = "model", value_name = "ROUTE")]
        models: Vec<String>,
        /// MCP server or tool that it may use on its caller's budget (repeatable); `none` for none
        #[arg(long = "mcp", value_name = "SERVER[/TOOL]")]
        mcp: Vec<String>,
        /// Agent that it may call on its caller's budget (repeatable); `none` for none
        #[arg(long = "agent", value_name = "AGENT")]
        agents: Vec<String>,
        /// Let it use only what its caller may use too
        #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
        callers_access: Option<bool>,
        #[command(flatten)]
        rails: GuardrailArg,
        /// Dollars that each message costs
        #[arg(long, value_name = "USD", value_parser = super::parse_usd)]
        price: Option<i64>,
        /// The most dollars that one message may cost, with all that it leads to
        #[arg(long, value_name = "USD", value_parser = super::parse_usd)]
        max_cost: Option<i64>,
        /// The most calls that one message may lead to
        #[arg(long)]
        max_calls: Option<u32>,
        /// Let every key use it
        #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
        everyone: Option<bool>,
        /// Show its card to anyone who can reach the gateway
        #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
        public_card: Option<bool>,
        #[command(flatten)]
        limits: LimitArgs,
    },
    /// Refuse every message to an agent, also one from the config file
    Block { name: String },
    /// Accept messages to an agent that was blocked
    Allow { name: String },
    /// Remove an agent that was added here or in the dashboard
    Remove { name: String },
}

fn replace(list: Vec<String>, now: &mut Vec<String>) {
    if list == ["none"] {
        now.clear();
    } else if !list.is_empty() {
        *now = list;
    }
}

pub async fn agents(
    action: Option<AgentAction>,
    config: &Path,
    db: &Path,
    json: bool,
) -> Result<()> {
    let ledger = Ledger::open(db)?;
    let file = Config::read(config)?;
    let known = |name: &str| -> Result<()> {
        let live = live::config(&file, &ledger)?;
        ensure!(live.agents.contains_key(name), "no agent is named {name}");
        Ok(())
    };
    match action.unwrap_or(AgentAction::Check { name: None }) {
        AgentAction::Check { name } => {
            super::secrets::load(file.secrets.as_ref()).await?;
            super::a2a::admin::check(&file, &ledger, name, json).await?;
        }
        AgentAction::Set {
            name,
            url,
            card_url,
            headers,
            models,
            mcp,
            agents,
            callers_access,
            rails,
            price,
            max_cost,
            max_calls,
            everyone,
            public_card,
            limits,
        } => {
            let managed = ledger.read(live::Managed::read)?;
            let mut agent = managed.agents.get(&name).cloned().unwrap_or_default();
            if let Some(url) = url {
                agent.url = url;
            }
            ensure!(!agent.url.is_empty(), "a new agent needs --url");
            super::hidden::use_key(&file);
            super::hidden::hide_saved(&mut agent.headers);
            agent.card_url = card_url.or(agent.card_url);
            for (header, value) in headers {
                (agent.headers).retain(|other, _| !other.eq_ignore_ascii_case(&header));
                if !value.is_empty() {
                    agent.headers.insert(header, value);
                }
            }
            replace(models, &mut agent.models);
            replace(mcp, &mut agent.mcp);
            replace(agents, &mut agent.agents);
            rails.apply(&mut agent.guardrails);
            agent.call_price_micros = price.or(agent.call_price_micros);
            agent.max_cost_micros = max_cost.or(agent.max_cost_micros);
            agent.max_calls = max_calls.or(agent.max_calls);
            agent.callers_access = callers_access.unwrap_or(agent.callers_access);
            agent.everyone = everyone.unwrap_or(agent.everyone);
            agent.public_card = public_card.unwrap_or(agent.public_card);
            limits.apply(&mut agent.limits);
            live::save(&ledger, &TERMINAL, &file, &name, agent)?;
            println!("Saved agent {name}");
        }
        AgentAction::Block { name } => {
            known(&name)?;
            live::save(&ledger, &TERMINAL, &file, &name, live::Stop {})?;
            println!("Blocked {name}");
        }
        AgentAction::Allow { name } => {
            known(&name)?;
            live::remove(
                &ledger,
                &TERMINAL,
                <live::Stop as live::Addition>::KIND,
                &name,
            )?;
            println!("{name} works again");
        }
        AgentAction::Remove { name } => {
            live::remove(&ledger, &TERMINAL, "agent", &name)?;
            println!("Removed agent {name}");
        }
    }
    Ok(())
}

#[derive(Subcommand)]
pub enum GuardrailAction {
    /// Show every guardrail, and whether it works
    List,
    /// Show what guardrails do to a text, without sending it to a model
    Try {
        /// The text, or - to read it from standard input
        text: String,
        /// Only this guardrail [default: all that check everyone's requests]
        #[arg(long)]
        name: Option<String>,
        /// Where the text is
        #[arg(long, value_enum, default_value = "prompts")]
        place: Place,
    },
}

#[derive(Args)]
pub struct CacheArg {
    /// Answer repeated identical requests from memory for this many seconds; 0 turns it off
    #[arg(long)]
    cache_ttl: Option<u32>,
    /// Also answer questions that mean the same, from 0.5 to 1 for how alike they must be; 0 turns
    /// it off. Needs cache.semantic_route in the config
    #[arg(long, value_name = "LEAST")]
    cache_similarity: Option<f64>,
}

impl CacheArg {
    fn apply(&self, app: &mut App) {
        app.cache_ttl_seconds = self.cache_ttl.unwrap_or(app.cache_ttl_seconds);
        set(self.cache_similarity, &mut app.cache_similarity);
    }
}

#[derive(Args)]
pub struct ChosenArg {
    /// Use the key in this environment variable instead of a random one
    #[arg(long, value_name = "VARIABLE")]
    key_env: Option<String>,
}

impl ChosenArg {
    /// The chosen key, unless an app in the config file or the admin has the same.
    fn read(&self, config: &Config) -> Result<Option<String>> {
        let Some(name) = &self.key_env else {
            return Ok(None);
        };
        let key = config::secret(name)?;
        let apps = config.apps.values().map(|app| app.key_env.as_deref());
        let mut taken = apps
            .chain([
                config.admin_key_env.as_deref(),
                config.scim.as_ref().map(|scim| scim.key_env.as_str()),
            ])
            .flatten()
            .filter_map(config::variable);
        ensure!(
            taken.all(|other| other != key),
            "this key was already used; choose another"
        );
        Ok(Some(key))
    }
}

/// What people and programs should know about a key.
#[derive(Args)]
pub struct AboutArgs {
    /// Tag for everything the key does, instead of its current ones (repeatable). `none` removes
    /// them
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// A note for people
    #[arg(long)]
    note: Option<String>,
    /// Something for other programs (repeatable). An empty value removes it
    #[arg(long, value_name = "NAME=VALUE", value_parser = parse_pair)]
    metadata: Vec<(String, String)>,
    /// Accept requests only from an agent with the pass that the gateway gave it, so that they count
    /// for whoever called the agent
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    needs_pass: Option<bool>,
    /// Let the key work without any budget. What it spends is counted all the same
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    no_budget: Option<bool>,
}

fn parse_pair(text: &str) -> Result<(String, String)> {
    let (name, value) = text.split_once('=').context("write NAME=VALUE")?;
    Ok((name.to_owned(), value.to_owned()))
}

impl AboutArgs {
    fn apply(self, app: &mut App) {
        if self.tags == ["none"] {
            app.tags.clear();
        } else if !self.tags.is_empty() {
            app.tags = self.tags;
        }
        if let Some(note) = self.note {
            app.note = note;
        }
        if let Some(needs_pass) = self.needs_pass {
            app.needs_pass = needs_pass;
        }
        if let Some(no_budget) = self.no_budget {
            app.no_budget = no_budget;
        }
        for (name, value) in self.metadata {
            if value.is_empty() {
                app.metadata.remove(&name);
            } else {
                app.metadata.insert(name, value.into());
            }
        }
    }
}

/// Limits for something with a name, or None to remove them.
type Named = (String, Option<Limits>);

#[derive(Args)]
pub struct ModelArgs {
    /// Limits on one route, pool or model group, such as gpt-5:rpm=10,daily=2.50 (repeatable).
    /// They can be rpm, tpm, parallel, budget, daily, weekly and monthly. gpt-5:none removes them
    #[arg(long = "model-limit", value_name = "MODEL:LIMITS", value_parser = parse_named)]
    models: Vec<Named>,
}

/// Reads limits such as `NAME:rpm=10,daily=2.50`.
fn parse_named(text: &str) -> Result<Named> {
    let (name, limits) = text
        .rsplit_once(':')
        .context("write NAME:LIMITS, such as gpt-5:rpm=10,daily=2.50")?;
    ensure!(!name.is_empty(), "the name before the colon is missing");
    Ok((name.to_owned(), parse_limits(limits)?))
}

fn parse_limits(text: &str) -> Result<Option<Limits>> {
    if text == "none" {
        return Ok(None);
    }
    let mut limits = Limits::default();
    for part in text.split(',') {
        let (name, value) = part.split_once('=').context("write limits as rpm=10")?;
        match name {
            "rpm" => limits.requests_per_minute = Some(value.parse()?),
            "tpm" => limits.tokens_per_minute = Some(value.parse()?),
            "parallel" => limits.parallel_requests = Some(value.parse()?),
            "budget" => limits.budget_micros = Some(parse_usd(value)?),
            "daily" => limits.daily_budget_micros = Some(parse_usd(value)?),
            "weekly" => limits.weekly_budget_micros = Some(parse_usd(value)?),
            "monthly" => limits.monthly_budget_micros = Some(parse_usd(value)?),
            _ => bail!(
                "unknown limit {name}; use rpm, tpm, parallel, budget, daily, weekly or monthly"
            ),
        }
    }
    Ok(Some(limits))
}

fn set_named(changes: Vec<Named>, all: &mut BTreeMap<String, Limits>) {
    for (name, limits) in changes {
        match limits {
            Some(limits) => all.insert(name, limits),
            None => all.remove(&name),
        };
    }
}

#[derive(Subcommand)]
// Read once from the command line, so the size doesn't matter.
#[allow(clippy::large_enum_variant)]
pub enum OrganizationAction {
    /// Add an organization, or change some of its limits
    Set {
        name: String,
        /// Route or pool that its teams may use (repeatable) [default: all of them]
        #[arg(long = "route", value_name = "ROUTE")]
        routes: Vec<String>,
        /// Whether the keys of its teams work
        #[arg(long, value_enum)]
        access: Option<Access>,
        /// A note for people
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        limits: LimitArgs,
        #[command(flatten)]
        models: ModelArgs,
        #[command(flatten)]
        mcp: McpArg,
        #[command(flatten)]
        agents: AgentArg,
        #[command(flatten)]
        rails: GuardrailArg,
    },
    /// Count its spending from zero again. Its requests stay in the reports
    Reset { name: String },
    /// Remove an organization that has no teams
    Remove { name: String },
    /// Show every organization with its limits, spending, teams and admins
    List,
}

#[derive(Subcommand)]
// Read once from the command line, so the size doesn't matter.
#[allow(clippy::large_enum_variant)]
pub enum TeamAction {
    /// Add a team, or change some of its limits
    Set {
        name: String,
        /// Route or pool the team's keys may use (repeatable) [default: all of them]
        #[arg(long = "route", value_name = "ROUTE")]
        routes: Vec<String>,
        /// Limits on what each user may use of the team's money, such as monthly=20, or none
        #[arg(long, value_name = "LIMITS")]
        each_member: Option<String>,
        /// Limits for one user in the team instead of those, such as ana@example.com:monthly=50
        /// (repeatable). USER:none gives them the usual ones again
        #[arg(long = "member-limit", value_name = "USER:LIMITS", value_parser = parse_named)]
        members: Vec<Named>,
        /// Put the team in this organization, or in none
        #[arg(long, value_name = "ORGANIZATION")]
        organization: Option<String>,
        #[command(flatten)]
        limits: LimitArgs,
        #[command(flatten)]
        models: ModelArgs,
        #[command(flatten)]
        mcp: McpArg,
        #[command(flatten)]
        agents: AgentArg,
        #[command(flatten)]
        rails: GuardrailArg,
    },
    /// Count a team's spending from zero again. Its requests stay in the reports
    Reset { name: String },
    /// Remove a team and revoke its keys
    Remove { name: String },
    /// Show every team with its limits, spending and members
    List,
}

#[derive(Subcommand)]
// Read once from the command line, so the size doesn't matter.
#[allow(clippy::large_enum_variant)]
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
        /// Let the user manage the teams of an organization (repeatable). `none` takes all of them
        /// away
        #[arg(long = "runs", value_name = "ORGANIZATION")]
        runs: Vec<String>,
        /// Route or pool the user's keys may use (repeatable) [default: all of them]
        #[arg(long = "route", value_name = "ROUTE")]
        routes: Vec<String>,
        /// Whether the user's keys and sessions work
        #[arg(long, value_enum)]
        access: Option<Access>,
        #[command(flatten)]
        limits: LimitArgs,
        #[command(flatten)]
        models: ModelArgs,
        #[command(flatten)]
        mcp: McpArg,
        #[command(flatten)]
        agents: AgentArg,
        #[command(flatten)]
        rails: GuardrailArg,
    },
    /// Make a link that signs a user in to the dashboard once, within 24 hours
    Link {
        name: String,
        /// The address that people use, such as https://ai.example.com, if it isn't this machine
        #[arg(long)]
        url: Option<String>,
    },
    /// Count a user's spending from zero again. Their requests stay in the reports
    Reset { name: String },
    /// Remove a user and revoke their keys
    Remove { name: String },
    /// Show every user with their limits, spending and teams
    List,
}

#[derive(Subcommand)]
pub enum CustomerAction {
    /// Give a customer limits of their own, which replace the usual ones for customers
    Set {
        /// The name that apps send with their requests
        name: String,
        #[command(flatten)]
        limits: LimitArgs,
        /// A note for people
        #[arg(long)]
        note: Option<String>,
    },
    /// Refuse everything that is for a customer
    Block { name: String },
    /// Serve a customer that was blocked
    Allow { name: String },
    /// Count a customer's spending from zero again. Their requests stay in the reports
    Reset { name: String },
    /// Remove a customer's own settings, so that the usual limits count again
    Remove { name: String },
    /// Show every customer with settings of their own
    List,
}

#[derive(Subcommand)]
pub enum ProviderKeyAction {
    /// Save a key under the name of its variable, such as OPENAI_API_KEY. It is asked for, or read
    /// from a pipe
    Set { name: String },
    /// Forget a key
    Remove { name: String },
    /// Show which keys are saved
    List,
}

pub fn provider_keys(action: Option<ProviderKeyAction>, config: &Path, db: &Path) -> Result<()> {
    let file = Config::read(config)?;
    let ledger = Ledger::open(db)?;
    match action.unwrap_or(ProviderKeyAction::List) {
        ProviderKeyAction::Set { name } => {
            let value = saved_keys::ask(&name)?;
            saved_keys::save(&ledger, &TERMINAL, &file, &name, &value)?;
            println!("Saved {name}. A running gateway uses it within a second");
        }
        ProviderKeyAction::Remove { name } => {
            saved_keys::remove(&ledger, &TERMINAL, &file, &name)?;
            println!("Removed {name}");
        }
        ProviderKeyAction::List => {
            super::hidden::use_key(&file);
            let all = saved_keys::list(&ledger)?;
            for key in all.as_array().into_iter().flatten() {
                let state = match (key["readable"] == true, key["used"] == true) {
                    (false, _) => "can't be read, because the admin key has changed",
                    (_, false) => "not used, because it is also set where the gateway runs",
                    _ => "in use",
                };
                println!("{}\t{state}", key["name"].as_str().unwrap_or_default());
            }
        }
    }
    Ok(())
}

#[derive(Subcommand)]
pub enum TagAction {
    /// Limit everything that has a tag, whichever key it comes from
    Set {
        name: String,
        #[command(flatten)]
        limits: LimitArgs,
    },
    /// Count a tag's spending from zero again. Its requests stay in the reports
    Reset { name: String },
    /// Remove a tag's limits
    Remove { name: String },
    /// Show every tag that has limits
    List,
}

#[derive(Args)]
pub struct WholeArgs {
    #[command(flatten)]
    limits: LimitArgs,
    #[command(flatten)]
    models: ModelArgs,
    /// Limits on what goes to one provider, such as openai:daily=50 (repeatable). openai:none
    /// removes them
    #[arg(long = "provider-limit", value_name = "PROVIDER:LIMITS", value_parser = parse_named)]
    providers: Vec<Named>,
    /// Limits for each customer without limits of their own, such as rpm=20,daily=1, or none
    #[arg(long, value_name = "LIMITS")]
    each_customer: Option<String>,
    /// Count the gateway's spending from zero again. Its requests stay in the reports
    #[arg(long)]
    reset_spending: bool,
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
    /// Calls of MCP tools allowed in any 60 seconds; 0 removes it
    #[arg(long)]
    tool_rpm: Option<u32>,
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
    /// Raise each budget by this many dollars for a while; 0 ends it now
    #[arg(long, value_parser = parse_usd)]
    extra_usd: Option<i64>,
    /// How long the extra money is there
    #[arg(long, requires = "extra_usd", default_value_t = 24,
        value_parser = clap::value_parser!(u32).range(1..=8_760))]
    extra_hours: u32,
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
        set(self.tool_rpm, &mut limits.tool_calls_per_minute);
        set(self.budget_usd, &mut limits.budget_micros);
        set(self.daily_usd, &mut limits.daily_budget_micros);
        set(self.weekly_usd, &mut limits.weekly_budget_micros);
        set(self.monthly_usd, &mut limits.monthly_budget_micros);
        if let Some(add_micros) = self.extra_usd {
            limits.temporary_budget = (add_micros > 0).then(|| Temporary {
                add_micros,
                until_ms: now_ms() + i64::from(self.extra_hours) * 3_600_000,
            });
        }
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
            || self.tool_rpm.is_some()
            || self.extra_usd.is_some()
    }
}

fn show_tools(allowed: Option<&Vec<String>>) {
    match allowed {
        Some(list) if list.is_empty() => println!("  no MCP servers"),
        Some(list) => println!("  MCP {}", list.join(",")),
        None => {}
    }
}

fn show_agents(allowed: Option<&Vec<String>>) {
    match allowed {
        Some(list) if list.is_empty() => println!("  no agents"),
        Some(list) => println!("  agents {}", list.join(",")),
        None => {}
    }
}

fn show_guardrails(names: &[String]) {
    if !names.is_empty() {
        println!("  guardrails {}", names.join(","));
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
        limits
            .tool_calls_per_minute
            .map(|most| format!("{most} tool calls a minute")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !rates.is_empty() {
        println!("  {}", rates.join("  "));
    }
    let raise = limits.temporary_budget;
    if let Some(raise) = raise.filter(|raise| raise.until_ms > now_ms()) {
        println!(
            "  includes {} extra until {} UTC",
            usd(raise.add_micros),
            crate::show::format_utc(raise.until_ms)
        );
    }
}

/// Lines for limits on single models, members or providers.
fn show_named(what: &str, all: &BTreeMap<String, Limits>) {
    for (name, limits) in all {
        println!("  {what} {name}  {}", describe(limits));
    }
}

/// Limits in one line, as they are written on the command line.
fn describe(limits: &Limits) -> String {
    let count = |name, most: Option<u64>| most.map(|most| format!("{name}={most}"));
    let money = |name, most: Option<i64>| {
        most.map(|most| format!("{name}={}", super::short_usd(most).trim_start_matches('$')))
    };
    let all = [
        count("rpm", limits.requests_per_minute.map(u64::from)),
        count("tpm", limits.tokens_per_minute),
        count("parallel", limits.parallel_requests.map(u64::from)),
        money("budget", limits.budget_micros),
        money("daily", limits.daily_budget_micros),
        money("weekly", limits.weekly_budget_micros),
        money("monthly", limits.monthly_budget_micros),
    ];
    all.into_iter().flatten().collect::<Vec<_>>().join(",")
}

/// Starts counting the spending of something from zero again.
fn reset(ledger: &Ledger, kind: &str, name: &str) -> Result<()> {
    let scope = admin_limits::scope(ledger, kind, name, false)?;
    ledger.reset_spending(&TERMINAL, scope)?;
    println!("The spending of {name} counts from zero again");
    Ok(())
}

pub fn keys(action: KeyAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    let name = match &action {
        KeyAction::Update { name, .. }
        | KeyAction::Rotate { name, .. }
        | KeyAction::Block { name }
        | KeyAction::Allow { name }
        | KeyAction::Revoke { name } => Some(name),
        KeyAction::Reset { .. } => None,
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
            models,
            about,
            chosen,
            mcp,
            agents,
            rails,
            cache,
            expires_days,
        } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            let chosen = chosen.read(&config)?;
            let is_chosen = chosen.is_some();
            let mut app = App {
                allowed_routes: if routes.is_empty() {
                    vec!["*".to_owned()]
                } else {
                    routes
                },
                team,
                user,
                ..App::default()
            };
            limits.apply_to_key(&mut app);
            set_named(models.models, &mut app.per_model);
            about.apply(&mut app);
            cache.apply(&mut app);
            mcp.apply(&mut app.allowed_mcp);
            agents.apply(&mut app.allowed_agents);
            rails.apply(&mut app.guardrails);
            let expires = expires_days.map(|days| now_ms() + i64::from(days) * 86_400_000);
            let key = admin::create_key(&config, &ledger, &TERMINAL, &name, &app, expires, chosen)?;
            if is_chosen {
                println!("Created {name}");
                return Ok(());
            }
            eprintln!("Created {name}. The key is shown only this once:");
            println!("{key}");
        }
        KeyAction::Update {
            name,
            routes,
            limits,
            models,
            about,
            mcp,
            agents,
            rails,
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
                    limits.apply_to_key(&mut app);
                    set_named(models.models, &mut app.per_model);
                    about.apply(&mut app);
                    cache.apply(&mut app);
                    mcp.apply(&mut app.allowed_mcp);
                    agents.apply(&mut app.allowed_agents);
                    rails.apply(&mut app.guardrails);
                    Ok(app)
                },
            )?;
            println!("Updated {name}");
        }
        KeyAction::Block { name } => {
            set_blocked(config, &ledger, &name, true)?;
            println!("Blocked {name}");
        }
        KeyAction::Allow { name } => {
            set_blocked(config, &ledger, &name, false)?;
            println!("{name} works again");
        }
        KeyAction::Reset { name } => {
            let scope = admin_limits::scope(&ledger, "key", &name, fixed.contains_key(&name))?;
            ledger.reset_spending(&TERMINAL, scope)?;
            println!("The spending of {name} counts from zero again");
        }
        KeyAction::Rotate { name, chosen } => {
            let is_chosen = chosen.key_env.is_some();
            let chosen = match is_chosen {
                true => chosen.read(&Config::read(config)?)?,
                false => None,
            };
            let key = ledger.rotate_key(&TERMINAL, &name, chosen)?;
            if is_chosen {
                println!("The old key of {name} has stopped working");
                return Ok(());
            }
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
                    (None, Some(_)) if key.settings.blocked => "blocked".to_owned(),
                    (None, Some(expires)) => {
                        format!("active until {} UTC", crate::show::format_utc(expires))
                    }
                    (None, None) if key.settings.blocked => "blocked".to_owned(),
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
                show_named("model", &key.settings.per_model);
                show_tools(key.settings.allowed_mcp.as_ref());
                show_agents(key.settings.allowed_agents.as_ref());
                show_guardrails(&key.settings.guardrails);
                if !key.settings.tags.is_empty() {
                    println!("  tags {}", key.settings.tags.join(", "));
                }
                if !key.settings.note.is_empty() {
                    println!("  {}", key.settings.note.replace('\n', "\n  "));
                }
            }
            let scopes = fixed.keys().cloned().map(Scope::Key).collect();
            for ((name, app), totals) in fixed.iter().zip(ledger.all_totals(scopes)?) {
                println!(
                    "{name}  active, set in {}  routes {}",
                    config.display(),
                    app.allowed_routes.join(",")
                );
                show_limits(&app.limits(), &totals);
                show_named("model", &app.per_model);
                show_tools(app.allowed_mcp.as_ref());
                show_agents(app.allowed_agents.as_ref());
                show_guardrails(&app.guardrails);
            }
        }
    }
    Ok(())
}

fn set_blocked(config: &Path, ledger: &Ledger, name: &str, blocked: bool) -> Result<()> {
    let config = live::config(&Config::read(config)?, ledger)?;
    admin::update_key(&config, ledger, &TERMINAL, name, false, move |mut app| {
        app.blocked = blocked;
        Ok(app)
    })
}

pub fn teams(action: TeamAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    match action {
        TeamAction::Set {
            name,
            routes,
            each_member,
            members,
            organization,
            limits,
            models,
            mcp,
            agents,
            rails,
        } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            let each_member = each_member.as_deref().map(parse_limits).transpose()?;
            ledger.save_group::<Team>(&TERMINAL, &config, &name, move |team| {
                let mut team = team.unwrap_or_default();
                limits.apply(&mut team.limits);
                set_named(models.models, &mut team.per_model);
                set_named(members, &mut team.members);
                if let Some(limits) = each_member {
                    team.per_member = limits.unwrap_or_default();
                }
                mcp.apply(&mut team.allowed_mcp);
                agents.apply(&mut team.allowed_agents);
                rails.apply(&mut team.guardrails);
                if let Some(name) = organization {
                    team.organization = Some(name).filter(|name| name != "none");
                }
                if !routes.is_empty() {
                    team.allowed_routes = routes;
                }
                Ok(team)
            })?;
            println!("Saved team {name}");
        }
        TeamAction::Reset { name } => reset(&ledger, "team", &name)?,
        TeamAction::Remove { name } => {
            ledger.remove_group::<Team>(&TERMINAL, &name)?;
            println!("Removed team {name} and revoked its keys");
        }
        TeamAction::List => {
            let users = ledger.groups::<User>()?;
            for team in ledger.groups::<Team>()? {
                match &team.settings.organization {
                    Some(above) => println!("{}  in {above}", team.name),
                    None => println!("{}", team.name),
                }
                show_limits(&team.settings.limits, &team.totals);
                show_named("model", &team.settings.per_model);
                if team.settings.per_member.any() {
                    println!("  each member  {}", describe(&team.settings.per_member));
                }
                show_named("member", &team.settings.members);
                show_tools(team.settings.allowed_mcp.as_ref());
                show_agents(team.settings.allowed_agents.as_ref());
                show_guardrails(&team.settings.guardrails);
                if !team.settings.allowed_routes.is_empty() {
                    println!("  routes {}", team.settings.allowed_routes.join(","));
                }
                const MOST: usize = 20;
                let mut members = 0;
                for user in &users {
                    match user.settings.teams.get(&team.name) {
                        Some(TeamRole::Lead) => println!("  {}  lead", user.name),
                        Some(TeamRole::Member) => {
                            members += 1;
                            if members <= MOST {
                                println!("  {}", user.name);
                            }
                        }
                        None => {}
                    }
                }
                if members > MOST {
                    println!("  and {} more members", members - MOST);
                }
            }
        }
    }
    Ok(())
}

pub fn organizations(action: OrganizationAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    match action {
        OrganizationAction::Set {
            name,
            routes,
            access,
            note,
            limits,
            models,
            mcp,
            agents,
            rails,
        } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            ledger.save_group::<Organization>(&TERMINAL, &config, &name, move |known| {
                let mut one = known.unwrap_or_default();
                limits.apply(&mut one.limits);
                set_named(models.models, &mut one.per_model);
                mcp.apply(&mut one.allowed_mcp);
                agents.apply(&mut one.allowed_agents);
                rails.apply(&mut one.guardrails);
                if !routes.is_empty() {
                    one.allowed_routes = routes;
                }
                if let Some(access) = access {
                    one.disabled = access == Access::Off;
                }
                one.note = note.unwrap_or(one.note);
                Ok(one)
            })?;
            println!("Saved organization {name}");
        }
        OrganizationAction::Reset { name } => reset(&ledger, "organization", &name)?,
        OrganizationAction::Remove { name } => {
            ledger.remove_group::<Organization>(&TERMINAL, &name)?;
            println!("Removed organization {name}");
        }
        OrganizationAction::List => {
            let (teams, users) = (ledger.groups::<Team>()?, ledger.groups::<User>()?);
            for one in ledger.groups::<Organization>()? {
                let state = match one.settings.disabled {
                    true => "  access off",
                    false => "",
                };
                println!("{}{state}", one.name);
                show_limits(&one.settings.limits, &one.totals);
                show_named("model", &one.settings.per_model);
                show_tools(one.settings.allowed_mcp.as_ref());
                show_agents(one.settings.allowed_agents.as_ref());
                show_guardrails(&one.settings.guardrails);
                if !one.settings.allowed_routes.is_empty() {
                    println!("  routes {}", one.settings.allowed_routes.join(","));
                }
                for team in &teams {
                    if team.settings.organization.as_ref() == Some(&one.name) {
                        println!("  team {}", team.name);
                    }
                }
                for user in &users {
                    if user.settings.organizations.contains(&one.name) {
                        println!("  {}  admin", user.name);
                    }
                }
                if !one.settings.note.is_empty() {
                    println!("  {}", one.settings.note.replace('\n', "\n  "));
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
            runs,
            routes,
            access,
            limits,
            models,
            mcp,
            agents,
            rails,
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
                if runs.iter().any(|name| name == "none") {
                    user.organizations.clear();
                }
                let runs = runs.into_iter().filter(|name| name != "none");
                user.organizations.extend(runs);
                if !routes.is_empty() {
                    user.allowed_routes = routes;
                }
                if let Some(access) = access {
                    user.disabled = access == Access::Off;
                }
                limits.apply(&mut user.limits);
                set_named(models.models, &mut user.per_model);
                mcp.apply(&mut user.allowed_mcp);
                agents.apply(&mut user.allowed_agents);
                rails.apply(&mut user.guardrails);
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
        UserAction::Reset { name } => reset(&ledger, "user", &name)?,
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
                show_named("model", &user.settings.per_model);
                show_tools(user.settings.allowed_mcp.as_ref());
                show_agents(user.settings.allowed_agents.as_ref());
                show_guardrails(&user.settings.guardrails);
                for (team, role) in &user.settings.teams {
                    let lead = if *role == TeamRole::Lead {
                        "  lead"
                    } else {
                        ""
                    };
                    println!("  team {team}{lead}");
                }
                for name in &user.settings.organizations {
                    println!("  runs organization {name}");
                }
            }
        }
    }
    Ok(())
}

/// Shows the limits on the whole gateway, after changing them if asked.
pub fn whole(args: WholeArgs, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    let WholeArgs {
        limits,
        models,
        providers,
        each_customer,
        reset_spending,
    } = args;
    if reset_spending {
        ledger.reset_spending(&TERMINAL, Scope::Everything)?;
    }
    let each_customer = each_customer.as_deref().map(parse_limits).transpose()?;
    let has_more = !models.models.is_empty() || !providers.is_empty() || each_customer.is_some();
    if limits.any() || has_more {
        let config = live::config(&Config::read(config)?, &ledger)?;
        ledger.save_group::<Whole>(&TERMINAL, &config, "", move |whole| {
            let mut whole = whole.unwrap_or_default();
            limits.apply(&mut whole.limits);
            set_named(models.models, &mut whole.per_model);
            set_named(providers, &mut whole.per_provider);
            if let Some(limits) = each_customer {
                whole.per_customer = limits.unwrap_or_default();
            }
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
    show_named("model", &whole.per_model);
    show_named("provider", &whole.per_provider);
    if whole.per_customer.any() {
        println!("  each customer  {}", describe(&whole.per_customer));
    }
    Ok(())
}

pub fn customers(action: CustomerAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    let save = |name: &str, change: Box<dyn FnOnce(&mut Customer) + Send>| {
        let config = live::config(&Config::read(config)?, &ledger)?;
        ledger.save_group::<Customer>(&TERMINAL, &config, name, move |customer| {
            let mut customer = customer.unwrap_or_default();
            change(&mut customer);
            Ok(customer)
        })
    };
    match action {
        CustomerAction::Set { name, limits, note } => {
            save(
                &name,
                Box::new(move |customer| {
                    limits.apply(&mut customer.limits);
                    if let Some(note) = note {
                        customer.note = note;
                    }
                }),
            )?;
            println!("Saved customer {name}");
        }
        CustomerAction::Block { name } => {
            save(&name, Box::new(|customer| customer.blocked = true))?;
            println!("Blocked customer {name}");
        }
        CustomerAction::Allow { name } => {
            save(&name, Box::new(|customer| customer.blocked = false))?;
            println!("Customer {name} is served again");
        }
        CustomerAction::Reset { name } => reset(&ledger, "customer", &name)?,
        CustomerAction::Remove { name } => {
            ledger.remove_group::<Customer>(&TERMINAL, &name)?;
            println!("Removed the settings of customer {name}");
        }
        CustomerAction::List => {
            for customer in ledger.groups::<Customer>()? {
                let blocked = if customer.settings.blocked {
                    "  blocked"
                } else {
                    ""
                };
                println!("{}{blocked}", customer.name);
                show_limits(&customer.settings.limits, &customer.totals);
                if !customer.settings.note.is_empty() {
                    println!("  {}", customer.settings.note.replace('\n', "\n  "));
                }
            }
        }
    }
    Ok(())
}

pub fn tags(action: TagAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    match action {
        TagAction::Set { name, limits } => {
            let config = live::config(&Config::read(config)?, &ledger)?;
            ledger.save_group::<Tag>(&TERMINAL, &config, &name, move |tag| {
                let mut tag = tag.unwrap_or_default();
                limits.apply(&mut tag.limits);
                Ok(tag)
            })?;
            println!("Saved tag {name}");
        }
        TagAction::Reset { name } => reset(&ledger, "tag", &name)?,
        TagAction::Remove { name } => {
            ledger.remove_group::<Tag>(&TERMINAL, &name)?;
            println!("Removed the limits of tag {name}");
        }
        TagAction::List => {
            for tag in ledger.groups::<Tag>()? {
                println!("{}", tag.name);
                show_limits(&tag.settings.limits, &tag.totals);
            }
        }
    }
    Ok(())
}

/// Shows usage for each day, in lines for people or as a table for spreadsheets.
pub fn usage(filter: UsageFilter, json: bool, db: &Path, config: &Path) -> Result<()> {
    let as_csv = filter.format == Some(Format::Csv);
    let is_pooled = matches!(filter.by, Some(By::Pool));
    let mut rows = Ledger::open(db)?.usage(&TERMINAL, filter)?;
    if is_pooled {
        rows = by_pool(rows, &Config::read(config)?);
    }
    if as_csv {
        print!("{}", admin_limits::table(&rows));
        return Ok(());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for row in rows {
        println!(
            "{}  {}{}  {} requests  {} in  {} out  {}",
            &crate::show::format_utc(row.day * 86_400_000)[..10],
            row.name,
            row.split
                .map_or(String::new(), |split| format!("  {split}")),
            row.requests,
            row.input_tokens,
            row.output_tokens,
            usd(row.spent_micros)
        );
    }
    Ok(())
}

pub fn audit(limit: u32, json: bool, db: &Path) -> Result<()> {
    let rows = Ledger::open(db)?.audit(None, None, limit)?;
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

pub async fn guardrails(
    action: Option<GuardrailAction>,
    config: &Path,
    db: &Path,
    json: bool,
) -> Result<()> {
    let config = live::config(&Config::read(config)?, &Ledger::open(db)?)?;
    let guards = Guards::new(&config.guardrails);
    let Some(GuardrailAction::Try { text, name, place }) = action else {
        if json {
            println!("{}", serde_json::to_string_pretty(&config.guardrails)?);
            return Ok(());
        }
        if config.guardrails.is_empty() {
            println!("No guardrails yet. Add some to the config file or in the dashboard.");
        }
        for (name, guardrail) in &config.guardrails {
            let who = match guardrail.optional {
                true => "for those that name it",
                false => "for everyone",
            };
            println!("{name}  {}  {who}", guardrail.kind.name());
            if let Some((_, reason)) = guards.broken.get(name) {
                println!("  can't work, so requests that need it are refused: {reason}");
            }
        }
        return Ok(());
    };
    let text = match text.as_str() {
        "-" => std::io::read_to_string(std::io::stdin())?,
        _ => text,
    };
    let client = reqwest::Client::new();
    let result = guards
        .try_out(name.as_deref(), &client, &text, place)
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    match result["blocked"].as_str() {
        Some(reason) => println!("{reason}"),
        None => println!("{}", result["text"].as_str().unwrap_or_default()),
    }
    for note in result["found"].as_array().into_iter().flatten() {
        let found = note["found"].as_object().into_iter().flatten();
        let found: Vec<String> = found
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect();
        eprintln!(
            "{} {}: {}",
            note["guardrail"].as_str().unwrap_or_default(),
            note["action"].as_str().unwrap_or_default(),
            found.join(", ")
        );
    }
    Ok(())
}

pub async fn logging(action: LoggingAction, config: &Path, db: &Path, json: bool) -> Result<()> {
    let config = Config::read(config)?;
    match action {
        LoggingAction::Test => {
            secrets::load(config.secrets.as_ref()).await?;
            // Looking for destinations doesn't create a ledger.
            let added = match postgres_url(db).is_some() || db.exists() {
                true => Ledger::open(db)?.read(live::Managed::read)?.logs,
                false => BTreeMap::new(),
            };
            observe::test_destinations(&config, &added, &config::variable).await
        }
        LoggingAction::List => {
            let added = Ledger::open(db)?.read(live::Managed::read)?.logs;
            if json {
                println!("{}", serde_json::to_string_pretty(&added)?);
                return Ok(());
            }
            if added.is_empty() {
                println!("Only the destinations in the config file, if it has any.");
            }
            for (name, settings) in added {
                println!("{name}  {}", serde_json::to_string(&settings)?);
            }
            Ok(())
        }
        LoggingAction::Set {
            name,
            settings,
            teams,
            keys,
        } => {
            let settings = match settings.as_str() {
                "-" => std::io::read_to_string(std::io::stdin())?,
                _ => settings,
            };
            let mut settings: serde_json::Value =
                serde_json::from_str(&settings).context("the settings aren't valid JSON")?;
            if !teams.is_empty() || !keys.is_empty() {
                settings["only"] = serde_json::json!({"teams":teams,"keys":keys});
            }
            let settings: Destination =
                serde_json::from_value(settings).context("the settings of the destination")?;
            live::save(&Ledger::open(db)?, &TERMINAL, &config, &name, settings)?;
            println!("Saved {name}. Running gateways use it within seconds.");
            Ok(())
        }
        LoggingAction::Remove { name } => {
            live::remove(&Ledger::open(db)?, &TERMINAL, Destination::KIND, &name)?;
            println!("Removed {name}");
            Ok(())
        }
    }
}

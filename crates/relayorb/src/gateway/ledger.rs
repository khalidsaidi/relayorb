//! What was reserved and spent, and by whom. SQLite by default, PostgreSQL for several gateways.
//!
//! One thread makes every change. It takes all reservations and settlements that are waiting,
//! decides them in order against fresh balances, and saves them with one commit. A reservation is
//! answered only after that commit, so a crash can't forget it.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    a2a::{
        self,
        chain::{Fence, Link},
    },
    config::{common, Api, App, Limits, Names, RouteSettings, Usage, MOST_TAGS},
    db::{args, postgres_url, refuses_the_data, Args, Db, Row},
    keys, mcp,
    mcp::settings::Access,
    media::MediaUnits,
    observe::kept,
    people::{self, Actor, Team, User},
    prices::PriceState,
    short_usd,
};
use crate::store::now_ms;

const DAY_MS: i64 = 86_400_000;
const LINGER: Duration = Duration::from_millis(5);
/// Changes saved with one commit.
const BATCH: usize = 512;
const READERS: usize = 3;
const KEY_MEMORY: Duration = Duration::from_secs(1);
/// How often a gateway tells the others on the same PostgreSQL ledger that it's running.
const HEARTBEAT: Duration = Duration::from_secs(10);
/// How long after its last sign of life a gateway's open requests are charged in full.
const SILENCE_MS: i64 = 60_000;

/// Clones share the ledger's threads.
#[derive(Clone)]
pub struct Ledger {
    path: Arc<PathBuf>,
    writer: mpsc::Sender<Job>,
    reader: mpsc::Sender<Work>,
    /// Changes that were handed to the writer and aren't saved yet.
    unsaved: Arc<AtomicU64>,
    known_keys: Arc<Mutex<KnownKeys>>,
    /// What each key was charged beyond its exact costs, in millionths of a micro.
    ahead: Arc<Mutex<HashMap<String, i128>>>,
    /// Until when the machines that run code for models are paid.
    machines: Arc<Mutex<HashMap<String, Instant>>>,
}

type KnownKeys = HashMap<[u8; 32], (Instant, Caller)>;
type Work = Box<dyn FnOnce(&mut Db) + Send>;

enum Job {
    Admit(Box<Ask>, oneshot::Sender<Result<Admission>>),
    Finish(Box<Finish>),
    Provider(ProviderNote),
    /// What guardrails did to the request with this ID.
    Guarded(String, String),
    Reject(Box<Rejection>),
    /// A reservation whose commit was lost. Nobody was told about it, so nothing was sent.
    Forget(String),
    /// Work that needs the ledger to itself.
    Alone(Work),
    /// Answered once everything before it is saved.
    Flush(mpsc::Sender<()>),
    Serve(mpsc::Sender<Result<()>>),
}

impl Job {
    fn has_someone_waiting(&self) -> bool {
        match self {
            Self::Finish(_)
            | Self::Provider(_)
            | Self::Guarded(..)
            | Self::Reject(_)
            | Self::Forget(_) => false,
            Self::Admit(..) | Self::Alone(_) | Self::Flush(_) | Self::Serve(_) => true,
        }
    }
}

/// The key that sent a request, with its settings.
#[derive(Clone, Default)]
pub struct Caller {
    pub name: String,
    pub app: App,
    /// Whether the ledger holds the key's settings. Otherwise the config file does.
    pub stored: bool,
    /// The MCP tools that the key, its team and its user may use.
    pub tools: Access,
    /// The guardrails that the key, its team and its user name.
    pub guardrails: BTreeSet<String>,
    /// The lists of routes that its team and its user may use, next to its own.
    pub bounds: Vec<Vec<String>>,
    /// The customer of the app that this request is for.
    pub customer: Option<String>,
    /// The tags of the request itself, next to those of the key.
    pub tags: Vec<String>,
    /// What is in the pools and model groups that limits can name.
    pub names: Arc<Names>,
    /// The agents that the key, its team and its user may use.
    pub agents: Access,
    /// The chain of calls that the request belongs to.
    pub link: Option<Arc<Link>>,
    /// Limits of an agent for everyone together.
    pub shared_limits: Option<(String, Limits)>,
}

/// Gives a reservation back when whoever asked for it is gone before the answer, such as a client
/// that hung up.
struct Unclaimed<'a>(Option<(&'a Ledger, String)>);

impl Drop for Unclaimed<'_> {
    fn drop(&mut self) {
        if let Some((ledger, id)) = self.0.take() {
            // This comes after the reservation in the queue.
            let _ = ledger.send(Job::Forget(id));
        }
    }
}

struct Ask {
    id: String,
    caller: Caller,
    claim: Claim,
}

pub struct Finish {
    pub id: String,
    pub outcome: &'static str,
    pub usage: Option<Usage>,
    /// What counts toward tokens per minute. An estimate if the provider reported no usage.
    pub tokens: u64,
    pub cost: i64,
    /// Whose tokens per minute this counts toward.
    pub counts_for: Vec<Scope>,
}

struct ProviderNote {
    id: String,
    status: u16,
    request_id: Option<String>,
}

struct Rejection {
    id: String,
    caller: Caller,
    outcome: &'static str,
    /// The route, or just the name that was asked for.
    selection: Option<(String, Option<Served>)>,
}

pub enum Admission {
    Accepted(Grant),
    /// Names the limit that was reached.
    RateLimited(String, String),
    /// Says whose budget ran out, and by how much. Then the budget itself, unless there is none.
    OverBudget(String, String, Option<(Scope, &'static str)>),
    /// There is enough budget, but other requests hold it now. Only for claims that don't record
    /// a shortfall.
    Held(String, String),
    /// The key stopped working after the request arrived.
    Revoked,
    /// An admin blocked the customer that the request is for.
    Blocked(String, String),
    /// The chain of calls that the request belongs to has made as many as it may.
    Stopped(String, String),
}

#[derive(Clone, Default)]
pub struct Grant {
    pub id: String,
    /// The key that asked.
    pub app: String,
    /// What the request may cost.
    pub reserve: i64,
    /// Those with a limit on tokens per minute.
    pub counts_for: Vec<Scope>,
    pub room: Headroom,
}

/// What the tightest limits per minute are, and what they leave after this request.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Headroom {
    pub requests: Option<(u64, u64)>,
    pub tokens: Option<(u64, u64)>,
}

/// Something with limits of its own. A request must fit all of its scopes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    Key(String),
    User(String),
    Team(String),
    /// Several teams together.
    Organization(String),
    Everything,
    /// A user's share of what a team may use: the team, then the user.
    Member(String, String),
    /// What someone does with a route, a pool or a model group.
    Model(Box<Scope>, String),
    Provider(String),
    /// A customer of the apps, whichever key asks for them.
    Customer(String),
    Tag(String),
    /// A chain of calls, or the part of one that a call of an agent led to.
    Chain(Fence),
}

impl Scope {
    fn code(&self) -> String {
        match self {
            Self::Key(name) => format!("key:{name}"),
            Self::User(name) => format!("user:{name}"),
            Self::Team(name) => format!("team:{name}"),
            Self::Organization(name) => format!("organization:{name}"),
            Self::Everything => "all".to_owned(),
            Self::Member(team, user) => format!("member:{team}/{user}"),
            Self::Model(of, name) => format!("{} model {name}", of.code()),
            Self::Provider(name) => format!("provider:{name}"),
            Self::Customer(name) => format!("customer:{name}"),
            Self::Tag(name) => format!("tag:{name}"),
            Self::Chain(fence) => format!("chain:{}/{}", fence.chain, fence.path),
        }
    }

    /// What kind of scope this is, and its name, for people and for other programs.
    pub fn kind_and_name(&self) -> (&'static str, String) {
        match self {
            Self::Key(name) => ("key", name.clone()),
            Self::User(name) => ("user", name.clone()),
            Self::Team(name) => ("team", name.clone()),
            Self::Organization(name) => ("organization", name.clone()),
            Self::Everything => ("gateway", String::new()),
            Self::Member(team, user) => ("team_member", format!("{team}/{user}")),
            Self::Model(of, name) => {
                let (kind, whose) = match of.kind_and_name() {
                    ("key", whose) => ("key_model", whose),
                    ("user", whose) => ("user_model", whose),
                    ("team", whose) => ("team_model", whose),
                    ("organization", whose) => ("organization_model", whose),
                    (_, _) => return ("gateway_model", name.clone()),
                };
                (kind, format!("{whose}/{name}"))
            }
            Self::Provider(name) => ("provider", name.clone()),
            Self::Customer(name) => ("customer", name.clone()),
            Self::Tag(name) => ("tag", name.clone()),
            Self::Chain(fence) => ("chain", fence.chain.clone()),
        }
    }

    /// The scope as the subject of a sentence for an admin.
    pub fn describe(&self) -> String {
        match self {
            Self::Key(name) => format!("Key {name}"),
            Self::Everything => "The whole gateway".to_owned(),
            Self::Model(of, name) => format!("{}, with {name},", of.describe()),
            Self::Provider(name) => format!("Everything sent to {name}"),
            other => other.owner(),
        }
    }

    /// The scope whose requests can use up this one's budget.
    pub fn owner_of_limits(&self) -> &Self {
        match self {
            Self::Model(of, _) => of,
            Self::Provider(_)
            | Self::Customer(_)
            | Self::Tag(_)
            | Self::Member(..)
            | Self::Chain(_) => &Self::Everything,
            own => own,
        }
    }

    /// Who has the limit, which can be on single models.
    pub fn whose(&self) -> &Self {
        match self {
            Self::Model(of, _) => of,
            own => own,
        }
    }

    /// Whether this limits only some models, so that a request can still fit another.
    fn is_about_models(&self) -> bool {
        matches!(self, Self::Model(..) | Self::Provider(_))
    }

    /// Whether what it spent is nobody's business but the admins'.
    fn is_shared(&self) -> bool {
        match self {
            Self::Everything | Self::Organization(_) | Self::Provider(_) | Self::Tag(_) => true,
            Self::Model(of, _) => of.is_shared(),
            _ => false,
        }
    }

    /// The name in the table of groups.
    fn group(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Key(_) => None,
            Self::User(name) => Some(("user", name)),
            Self::Team(name) => Some(("team", name)),
            Self::Organization(name) => Some(("organization", name)),
            Self::Everything => Some(("all", "")),
            Self::Customer(name) => Some(("customer", name)),
            Self::Tag(name) => Some(("tag", name)),
            // Another scope has their limits.
            Self::Member(..) | Self::Model(..) | Self::Provider(_) | Self::Chain(_) => None,
        }
    }

    fn owner(&self) -> String {
        match self {
            Self::Key(_) => "This key".to_owned(),
            Self::User(name) => format!("User {name}"),
            Self::Team(name) => format!("Team {name}"),
            Self::Organization(name) => format!("Organization {name}"),
            Self::Everything => "This gateway".to_owned(),
            Self::Member(team, user) => format!("User {user} in team {team}"),
            Self::Model(of, name) => format!("{}'s use of {name}", of.owner()),
            Self::Provider(name) => format!("This gateway's use of {name}"),
            Self::Customer(name) => format!("Customer {name}"),
            Self::Tag(name) => format!("Tag {name}"),
            Self::Chain(fence) => fence.owner(),
        }
    }

    /// Whose budget it is, in words.
    fn budget(&self, period: &str) -> String {
        match self {
            Self::Model(of, name) => {
                format!("{}'s remaining {period} budget for {name}", of.owner())
            }
            Self::Provider(name) => {
                format!("This gateway's remaining {period} budget for {name}")
            }
            Self::Member(team, user) => {
                format!("User {user}'s remaining {period} budget in team {team}")
            }
            Self::Chain(fence) => format!("What is left for {}", fence.owner()),
            other => format!("{}'s remaining {period} budget", other.owner()),
        }
    }
}

#[derive(Serialize)]
struct AdmissionReceipt {
    schema: &'static str,
    outcome: &'static str,
    /// Whose limits these are, when they aren't the app's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    /// Whose rate limit this is, when it isn't the budget's owner.
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_scope: Option<String>,
    /// The limit that was reached, when it isn't requests per minute.
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requests_per_minute: Option<u32>,
    requests_in_window: u32,
    budget_micros: String,
    spent_micros: String,
    held_micros: String,
    required_micros: String,
    /// Left out for a lifetime budget, the only kind before v0.5.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    period: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    other_budgets: Vec<ReceiptBudget>,
}

/// Another budget that the request also had to fit.
#[derive(Serialize)]
struct ReceiptBudget {
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    period: &'static str,
    budget_micros: String,
    spent_micros: String,
    /// Left out when this budget shares the holds above.
    #[serde(skip_serializing_if = "Option::is_none")]
    held_micros: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Totals {
    pub spent_micros: i64,
    pub spent_today_micros: i64,
    pub spent_this_week_micros: i64,
    pub spent_this_month_micros: i64,
    pub held_micros: i64,
    /// Requests that are running now.
    pub open_requests: u32,
    /// Those that a client sent itself, with messages to agents, and without what agents ask for
    /// on its behalf.
    #[serde(skip)]
    begun: u32,
}

/// The name under which the ledger keeps calls of MCP tools, where models have their provider.
pub const TOOLS: &str = "mcp";
/// What the ledger calls the provider behind a path that is passed on as it is.
pub const PASS_THROUGH: &str = "pass_through";

/// The name under which the ledger keeps calls of agents.
pub const AGENTS: &str = "a2a";
/// How a limit names an agent, where others name a route.
pub const AGENT_PREFIX: &str = "a2a/";

/// Who does the work, as the ledger names them.
#[derive(Clone)]
pub struct Served {
    pub provider: &'static str,
    pub model: String,
    /// What would make a request like this hold less.
    pub advice: &'static str,
}

const FEWER_TOKENS: &str =
    " A lower output limit on the request, or max_output_tokens on its route, holds less.";

impl Served {
    pub fn by(route: &RouteSettings, api: Api) -> Self {
        Self {
            advice: match api {
                Api::Ocr => " Naming the pages to read holds less.",
                Api::Images | Api::ImageEdits => {
                    " Fewer images, a smaller size or a lower quality costs less."
                }
                Api::Speech => " A shorter text costs less.",
                Api::Transcriptions | Api::Translations => " A shorter recording costs less.",
                Api::Embeddings | Api::Moderations | Api::Rerank | Api::RerankV2 => {
                    " A shorter input holds less."
                }
                _ => FEWER_TOKENS,
            },
            ..route.into()
        }
    }

    fn is_tool(&self) -> bool {
        self.provider == TOOLS
    }

    fn is_agent(&self) -> bool {
        self.provider == AGENTS
    }
}

impl From<&RouteSettings> for Served {
    fn from(route: &RouteSettings) -> Self {
        Self {
            provider: route.provider.name(),
            model: route.model.clone(),
            advice: FEWER_TOKENS,
        }
    }
}

/// What one provider attempt asks of a budget.
pub struct Claim {
    pub retry_of: Option<String>,
    pub alias: String,
    pub served: Served,
    pub reserve: i64,
    /// Whether to keep a denial for lack of budget. Another route may still fit the request.
    pub record_shortfall: bool,
    /// Less than `reserve`, if the request can also do with that much. It then holds what is left.
    pub least: Option<i64>,
}

impl Totals {
    fn set_spent(&mut self, [spent, today, week, month]: [i64; 4]) {
        self.spent_micros = spent;
        self.spent_today_micros = today;
        self.spent_this_week_micros = week;
        self.spent_this_month_micros = month;
    }

    fn remaining(&self, budget: i64, spent: i64) -> i128 {
        i128::from(budget) - i128::from(spent) - i128::from(self.held_micros)
    }

    /// Something free, such as a cached answer, fits even an overdrawn budget.
    fn fits(&self, budget: i64, spent: i64, reserve: i64) -> bool {
        reserve <= 0 || self.remaining(budget, spent) >= i128::from(reserve)
    }

    /// Each budget these limits set, with what was spent in its period.
    pub fn budgets(&self, limits: &Limits) -> impl Iterator<Item = (&'static str, i64, i64)> {
        let raise = limits.raised_by(now_ms());
        [
            ("lifetime", limits.budget_micros, self.spent_micros),
            ("daily", limits.daily_budget_micros, self.spent_today_micros),
            (
                "weekly",
                limits.weekly_budget_micros,
                self.spent_this_week_micros,
            ),
            (
                "monthly",
                limits.monthly_budget_micros,
                self.spent_this_month_micros,
            ),
        ]
        .into_iter()
        .filter_map(move |(period, budget, spent)| {
            Some((period, budget?.saturating_add(raise), spent))
        })
    }
}

#[derive(Serialize)]
pub struct RequestRow {
    pub id: String,
    pub started_ms: i64,
    /// How long it took. None while it runs, and for requests from before version 1.2.
    pub took_ms: Option<i64>,
    pub app: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    pub route: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub outcome: String,
    pub provider_status: Option<u16>,
    pub provider_request_id: Option<String>,
    pub reserved_micros: Option<i64>,
    pub cost_micros: Option<i64>,
    pub usage: Option<Usage>,
    /// The first attempt's request ID when this row is a retry or fallback.
    pub retry_of: Option<String>,
    /// The provider's ID of the batch that this row pays for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    /// What guardrails found and did, without the text itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// The chain of calls that it belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain: Option<String>,
    /// The call of an agent that made this request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RequestFilter {
    pub chain: Option<String>,
    pub app: Option<String>,
    pub team: Option<String>,
    pub user: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub outcome: Option<String>,
    /// Requests in which this guardrail found something. `*` stands for any.
    pub guardrail: Option<String>,
    pub customer: Option<String>,
    pub tag: Option<String>,
    pub id: Option<String>,
    /// Only calls of tools, or only what isn't one.
    pub kind: Option<Sort>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub offset: Option<u32>,
    pub limit: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    Tools,
    Agents,
    Models,
}

/// How a model did lately.
#[derive(Serialize)]
pub struct Performance {
    pub route: String,
    pub provider: String,
    pub model: String,
    pub requests: u64,
    pub failed: u64,
    /// Half of the answers were complete by then.
    pub typical_ms: Option<i64>,
    /// 95 of 100 were complete by then.
    pub slow_ms: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct UsageFilter {
    pub days: Option<u32>,
    pub by: Option<By>,
    /// Splits each of these further, such as each user by model. Not for customers and tags.
    pub split: Option<By>,
    /// Only the key, team, tag or whatever `by` says that has this name.
    pub name: Option<String>,
    pub format: Option<Format>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Json,
    Csv,
}

#[derive(Clone, Copy, Default, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Key,
    Team,
    Organization,
    User,
    Customer,
    Tag,
    Provider,
    #[default]
    Model,
    /// The routes as they are called in the config.
    Route,
    /// The same by the names that clients use, so that the routes of a pool count together.
    Pool,
}

/// Adds up the routes that clients know by one name.
pub fn by_pool(rows: Vec<UsageRow>, config: &super::config::Config) -> Vec<UsageRow> {
    let mut whole: Vec<UsageRow> = Vec::new();
    for mut row in rows {
        row.name = config.public_name(&row.name).to_owned();
        let same = |other: &&mut UsageRow| {
            (other.day, &other.name, &other.split) == (row.day, &row.name, &row.split)
        };
        match whole.iter_mut().find(same) {
            Some(sum) => {
                sum.requests += row.requests;
                sum.input_tokens += row.input_tokens;
                sum.output_tokens += row.output_tokens;
                sum.spent_micros += row.spent_micros;
            }
            None => whole.push(row),
        }
    }
    whole
}

#[derive(Serialize)]
pub struct UsageRow {
    pub day: i64,
    pub date: String,
    pub name: String,
    /// What `split` asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split: Option<String>,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub spent_micros: i64,
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_requests (
        id TEXT PRIMARY KEY,
        started_ms INTEGER NOT NULL,
        app TEXT NOT NULL,
        route TEXT,
        provider TEXT,
        model TEXT,
        outcome TEXT NOT NULL,
        provider_status INTEGER,
        provider_request_id TEXT,
        reserved_micros INTEGER,
        cost_micros INTEGER,
        input_tokens INTEGER,
        cache_read_tokens INTEGER,
        cache_write_tokens INTEGER,
        output_tokens INTEGER
    );
    CREATE INDEX IF NOT EXISTS gateway_requests_app_time
        ON gateway_requests(app, started_ms DESC);
    CREATE INDEX IF NOT EXISTS gateway_requests_holds
        ON gateway_requests(app, reserved_micros) WHERE outcome IN ('pending','unresolved');
    CREATE TABLE IF NOT EXISTS gateway_admission_receipts (
        request_id TEXT PRIMARY KEY,
        receipt TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS gateway_keys (
        name TEXT PRIMARY KEY,
        digest BLOB NOT NULL UNIQUE,
        settings TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        expires_ms INTEGER,
        revoked_ms INTEGER
    );
    CREATE TABLE IF NOT EXISTS gateway_prices (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        list TEXT,
        published TEXT NOT NULL DEFAULT '',
        fetched_ms INTEGER,
        tried_ms INTEGER,
        error TEXT
    );
    INSERT INTO gateway_prices (id) VALUES (1) ON CONFLICT DO NOTHING;
    CREATE TABLE IF NOT EXISTS gateway_spend (
        app TEXT NOT NULL,
        day INTEGER NOT NULL,
        spent_micros INTEGER NOT NULL,
        PRIMARY KEY (app, day)
    );";

/// Columns introduced after v0.4.0. Existing ledgers gain them on open.
const ADDED_COLUMNS: [(&str, &str); 26] = [
    ("cache_write_1h_tokens", "INTEGER"),
    ("web_searches", "INTEGER"),
    ("retry_of", "TEXT"),
    ("team", "TEXT"),
    ("member", "TEXT"),
    ("instance", "TEXT"),
    ("image_input_tokens", "INTEGER"),
    ("image_output_tokens", "INTEGER"),
    ("audio_input_tokens", "INTEGER"),
    ("audio_output_tokens", "INTEGER"),
    ("images", "INTEGER"),
    ("characters", "INTEGER"),
    ("audio_seconds", "INTEGER"),
    ("reranks", "INTEGER"),
    ("batch", "TEXT"),
    ("guardrails", "TEXT"),
    ("customer", "TEXT"),
    // A JSON list.
    ("tags", "TEXT"),
    // The chain of calls that a request belongs to, the call of an agent that made it, and all
    // such calls on the way there.
    ("chain", "TEXT"),
    ("parent", "TEXT"),
    ("path", "TEXT"),
    // The trace that whoever began the chain put it in.
    ("trace", "TEXT"),
    ("ended_ms", "INTEGER"),
    // The one that the team was in at the time.
    ("organization", "TEXT"),
    ("video_seconds", "INTEGER"),
    ("pages", "INTEGER"),
];

/// The same columns as in `gateway_usage`, with the route, which only the requests have.
const ROUTE_USAGE: &str = "(SELECT started_ms, started_ms/86400000 AS day, app,
    COALESCE(team,'') AS team, COALESCE(member,'') AS member, COALESCE(provider,'') AS provider,
    COALESCE(model,'') AS model, COALESCE(route,'') AS route, 1 AS requests,
    COALESCE(input_tokens+cache_read_tokens+cache_write_tokens
        +COALESCE(cache_write_1h_tokens,0),0) AS input_tokens,
    COALESCE(output_tokens,0) AS output_tokens, cost_micros AS spent_micros
    FROM gateway_requests WHERE cost_micros IS NOT NULL) AS route_usage";

const SCHEMA_V1: &str = "CREATE INDEX IF NOT EXISTS gateway_requests_time
        ON gateway_requests(started_ms DESC);
    CREATE INDEX IF NOT EXISTS gateway_requests_team_holds ON gateway_requests(team)
        WHERE team IS NOT NULL AND outcome IN ('pending','unresolved');
    CREATE INDEX IF NOT EXISTS gateway_requests_member_holds ON gateway_requests(member)
        WHERE member IS NOT NULL AND outcome IN ('pending','unresolved');
    CREATE TABLE IF NOT EXISTS gateway_group_spend (
        scope TEXT NOT NULL,
        day INTEGER NOT NULL,
        spent_micros INTEGER NOT NULL,
        PRIMARY KEY (scope, day)
    );
    CREATE TABLE IF NOT EXISTS gateway_usage (
        day INTEGER NOT NULL,
        app TEXT NOT NULL,
        team TEXT NOT NULL,
        member TEXT NOT NULL,
        provider TEXT NOT NULL,
        model TEXT NOT NULL,
        requests INTEGER NOT NULL,
        input_tokens INTEGER NOT NULL,
        output_tokens INTEGER NOT NULL,
        spent_micros INTEGER NOT NULL,
        PRIMARY KEY (day, app, team, member, provider, model)
    );
    CREATE TABLE IF NOT EXISTS gateway_minutes (
        scope TEXT NOT NULL,
        second INTEGER NOT NULL,
        calls INTEGER NOT NULL,
        tokens INTEGER NOT NULL,
        PRIMARY KEY (scope, second)
    );
    CREATE TABLE IF NOT EXISTS gateway_instances (
        id TEXT PRIMARY KEY,
        seen_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS gateway_alerts (
        id TEXT PRIMARY KEY,
        claimed_ms INTEGER NOT NULL,
        sent_ms INTEGER,
        expires_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS gateway_files (
        id TEXT PRIMARY KEY,
        app TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        route TEXT NOT NULL,
        settings TEXT NOT NULL,
        endpoint TEXT,
        reserved_micros INTEGER,
        object TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS gateway_files_app ON gateway_files(app, created_ms DESC);
    CREATE TABLE IF NOT EXISTS gateway_vector_stores (
        id TEXT PRIMARY KEY,
        app TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        route TEXT NOT NULL,
        settings TEXT NOT NULL,
        account TEXT NOT NULL,
        bytes INTEGER NOT NULL,
        object TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS gateway_batches (
        id TEXT PRIMARY KEY,
        app TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        route TEXT NOT NULL,
        settings TEXT NOT NULL,
        endpoint TEXT NOT NULL,
        request_id TEXT NOT NULL,
        reserved_micros INTEGER NOT NULL,
        input_file TEXT,
        object TEXT NOT NULL,
        checked_ms INTEGER NOT NULL,
        settled_ms INTEGER
    );
    CREATE INDEX IF NOT EXISTS gateway_batches_app ON gateway_batches(app, created_ms DESC);
    CREATE INDEX IF NOT EXISTS gateway_batches_open ON gateway_batches(checked_ms)
        WHERE settled_ms IS NULL;";

/// Spending by route, member, provider, customer and tag, for limits on each of them.
const SCHEMA_V2: &str = "CREATE TABLE IF NOT EXISTS gateway_scope_spend (
        scope TEXT NOT NULL,
        route TEXT NOT NULL,
        day INTEGER NOT NULL,
        spent_micros INTEGER NOT NULL,
        PRIMARY KEY (scope, route, day)
    );
    CREATE TABLE IF NOT EXISTS gateway_videos (
        id TEXT PRIMARY KEY,
        app TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        route TEXT NOT NULL,
        settings TEXT NOT NULL,
        request_id TEXT NOT NULL,
        reserved_micros INTEGER NOT NULL,
        provider_id TEXT NOT NULL,
        units TEXT NOT NULL,
        url TEXT,
        object TEXT NOT NULL,
        checked_ms INTEGER NOT NULL,
        settled_ms INTEGER
    );
    CREATE INDEX IF NOT EXISTS gateway_videos_app ON gateway_videos(app, created_ms DESC);
    CREATE INDEX IF NOT EXISTS gateway_videos_open ON gateway_videos(checked_ms)
        WHERE settled_ms IS NULL;
    CREATE TABLE IF NOT EXISTS gateway_label_usage (
        label TEXT NOT NULL,
        day INTEGER NOT NULL,
        app TEXT NOT NULL,
        team TEXT NOT NULL,
        member TEXT NOT NULL,
        requests INTEGER NOT NULL,
        input_tokens INTEGER NOT NULL,
        output_tokens INTEGER NOT NULL,
        spent_micros INTEGER NOT NULL,
        PRIMARY KEY (label, day, app, team, member)
    );
    CREATE INDEX IF NOT EXISTS gateway_label_usage_day ON gateway_label_usage(day);
    CREATE INDEX IF NOT EXISTS gateway_requests_retries ON gateway_requests(retry_of)
        WHERE retry_of IS NOT NULL;
    CREATE TABLE IF NOT EXISTS gateway_file_labels (
        id TEXT PRIMARY KEY,
        said TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS gateway_resets (
        scope TEXT NOT NULL,
        route TEXT NOT NULL,
        sums TEXT NOT NULL,
        PRIMARY KEY (scope, route)
    );";

/// The scopes in `gateway_scope_spend` that a row counts for. A key's or a team's spending is kept
/// for each route.
macro_rules! scope_rows {
    ($row:literal) => {
        concat!(
            "SELECT 'key:' || ",
            $row,
            "app AS scope, COALESCE(",
            $row,
            "route,'') AS route
             UNION ALL SELECT 'all', COALESCE(",
            $row,
            "route,'')
             UNION ALL SELECT 'team:' || ",
            $row,
            "team, COALESCE(",
            $row,
            "route,'')
             UNION ALL SELECT 'user:' || ",
            $row,
            "member, COALESCE(",
            $row,
            "route,'')
             UNION ALL SELECT 'member:' || ",
            $row,
            "team || '/' || ",
            $row,
            "member, ''
             UNION ALL SELECT 'provider:' || ",
            $row,
            "provider, ''"
        )
    };
}

/// Fills the new sums from the rows that are there when they're first added.
fn fill_scope_spend(db: &mut Db) -> Result<()> {
    let sums = [
        ("'key:' || app", "COALESCE(route,'')"),
        ("'all'", "COALESCE(route,'')"),
        ("'team:' || team", "COALESCE(route,'')"),
        ("'user:' || member", "COALESCE(route,'')"),
        ("'member:' || team || '/' || member", "''"),
        ("'provider:' || provider", "''"),
    ];
    for (scope, route) in sums {
        db.batch(&format!(
            "INSERT INTO gateway_scope_spend
             SELECT {scope}, {route}, started_ms/86400000, SUM(cost_micros) FROM gateway_requests
             WHERE cost_micros <> 0 AND {scope} IS NOT NULL GROUP BY 1, 2, 3"
        ))?;
    }
    Ok(())
}

const SQLITE_SCOPE_TRIGGER: &str = concat!(
    "CREATE TRIGGER IF NOT EXISTS gateway_scope_spend_update
        AFTER UPDATE OF cost_micros ON gateway_requests BEGIN
        INSERT INTO gateway_scope_spend
            SELECT scope, route, new.started_ms/86400000,
                COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0)
            FROM (",
    scope_rows!("new."),
    ")
            WHERE scope IS NOT NULL
                AND COALESCE(new.cost_micros,0) <> COALESCE(old.cost_micros,0)
        ON CONFLICT (scope, route, day) DO UPDATE
            SET spent_micros = spent_micros + excluded.spent_micros;
        INSERT INTO gateway_label_usage
            SELECT label, new.started_ms/86400000, new.app, COALESCE(new.team,''),
                COALESCE(new.member,''), old.cost_micros IS NULL,
                COALESCE(new.input_tokens+new.cache_read_tokens+new.cache_write_tokens
                    +COALESCE(new.cache_write_1h_tokens,0),0)
                - COALESCE(old.input_tokens+old.cache_read_tokens+old.cache_write_tokens
                    +COALESCE(old.cache_write_1h_tokens,0),0),
                COALESCE(new.output_tokens,0) - COALESCE(old.output_tokens,0),
                COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0)
            FROM (SELECT 'customer:' || new.customer AS label
                  UNION SELECT 'tag:' || value FROM json_each(new.tags))
            WHERE label IS NOT NULL
        ON CONFLICT (label, day, app, team, member) DO UPDATE SET
            requests = requests + excluded.requests,
            input_tokens = input_tokens + excluded.input_tokens,
            output_tokens = output_tokens + excluded.output_tokens,
            spent_micros = spent_micros + excluded.spent_micros;
    END;"
);

/// Apart from the older trigger, which an older gateway on the same ledger would put back.
const POSTGRES_SCOPE_TRIGGER: &str = concat!(
    "CREATE OR REPLACE FUNCTION gateway_scope_spend_update() RETURNS trigger AS $$
    DECLARE change BIGINT := COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0);
    BEGIN
        INSERT INTO gateway_scope_spend AS sums
            SELECT scope, route, new.started_ms/86400000, change
            FROM (",
    scope_rows!("new."),
    ") AS scopes
            WHERE scope IS NOT NULL AND change <> 0
        ON CONFLICT (scope, route, day) DO UPDATE
            SET spent_micros = sums.spent_micros + excluded.spent_micros;
        INSERT INTO gateway_label_usage AS usage
            SELECT label, new.started_ms/86400000, new.app, COALESCE(new.team,''),
                COALESCE(new.member,''), CASE WHEN old.cost_micros IS NULL THEN 1 ELSE 0 END,
                COALESCE(new.input_tokens+new.cache_read_tokens+new.cache_write_tokens
                    +COALESCE(new.cache_write_1h_tokens,0),0)
                - COALESCE(old.input_tokens+old.cache_read_tokens+old.cache_write_tokens
                    +COALESCE(old.cache_write_1h_tokens,0),0),
                COALESCE(new.output_tokens,0) - COALESCE(old.output_tokens,0), change
            FROM (SELECT 'customer:' || new.customer AS label
                  UNION SELECT 'tag:' || tag
                    FROM json_array_elements_text(COALESCE(new.tags,'[]')::json) AS tags(tag)
                 ) AS labels
            WHERE label IS NOT NULL
        ON CONFLICT (label, day, app, team, member) DO UPDATE SET
            requests = usage.requests + excluded.requests,
            input_tokens = usage.input_tokens + excluded.input_tokens,
            output_tokens = usage.output_tokens + excluded.output_tokens,
            spent_micros = usage.spent_micros + excluded.spent_micros;
        RETURN NULL;
    END $$ LANGUAGE plpgsql;
    CREATE OR REPLACE TRIGGER gateway_scope_spend_update AFTER UPDATE OF cost_micros
        ON gateway_requests FOR EACH ROW EXECUTE FUNCTION gateway_scope_spend_update();"
);

/// Triggers keep daily sums, so they can't drift from the rows, whatever writes to the ledger.
const SQLITE_TRIGGERS: &str = "CREATE TRIGGER IF NOT EXISTS gateway_spend_update
        AFTER UPDATE OF cost_micros ON gateway_requests BEGIN
        INSERT INTO gateway_spend VALUES (new.app, new.started_ms/86400000,
            COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0))
        ON CONFLICT (app, day) DO UPDATE SET spent_micros = spent_micros + excluded.spent_micros;
    END;
    CREATE TRIGGER IF NOT EXISTS gateway_group_spend_update
        AFTER UPDATE OF cost_micros ON gateway_requests BEGIN
        INSERT INTO gateway_group_spend
            SELECT scope, new.started_ms/86400000,
                COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0)
            FROM (SELECT 'all' AS scope UNION ALL SELECT 'team:' || new.team
                  UNION ALL SELECT 'user:' || new.member)
            WHERE scope IS NOT NULL
        ON CONFLICT (scope, day) DO UPDATE SET spent_micros = spent_micros + excluded.spent_micros;
        INSERT INTO gateway_usage VALUES (new.started_ms/86400000, new.app,
            COALESCE(new.team,''), COALESCE(new.member,''), COALESCE(new.provider,''),
            COALESCE(new.model,''), old.cost_micros IS NULL,
            COALESCE(new.input_tokens+new.cache_read_tokens+new.cache_write_tokens
                +COALESCE(new.cache_write_1h_tokens,0),0)
            - COALESCE(old.input_tokens+old.cache_read_tokens+old.cache_write_tokens
                +COALESCE(old.cache_write_1h_tokens,0),0),
            COALESCE(new.output_tokens,0) - COALESCE(old.output_tokens,0),
            COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0))
        ON CONFLICT (day, app, team, member, provider, model) DO UPDATE SET
            requests = requests + excluded.requests,
            input_tokens = input_tokens + excluded.input_tokens,
            output_tokens = output_tokens + excluded.output_tokens,
            spent_micros = spent_micros + excluded.spent_micros;
    END;";

const POSTGRES_TRIGGERS: &str =
    "CREATE OR REPLACE FUNCTION gateway_spend_update() RETURNS trigger AS $$
    DECLARE change BIGINT := COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0);
    BEGIN
        INSERT INTO gateway_spend VALUES (new.app, new.started_ms/86400000, change)
        ON CONFLICT (app, day) DO UPDATE
            SET spent_micros = gateway_spend.spent_micros + excluded.spent_micros;
        INSERT INTO gateway_group_spend
            SELECT scope, new.started_ms/86400000, change
            FROM (VALUES ('all'), ('team:' || new.team), ('user:' || new.member)) AS scopes(scope)
            WHERE scope IS NOT NULL
        ON CONFLICT (scope, day) DO UPDATE
            SET spent_micros = gateway_group_spend.spent_micros + excluded.spent_micros;
        INSERT INTO gateway_usage AS usage VALUES (new.started_ms/86400000, new.app,
            COALESCE(new.team,''), COALESCE(new.member,''), COALESCE(new.provider,''),
            COALESCE(new.model,''), CASE WHEN old.cost_micros IS NULL THEN 1 ELSE 0 END,
            COALESCE(new.input_tokens+new.cache_read_tokens+new.cache_write_tokens
                +COALESCE(new.cache_write_1h_tokens,0),0)
            - COALESCE(old.input_tokens+old.cache_read_tokens+old.cache_write_tokens
                +COALESCE(old.cache_write_1h_tokens,0),0),
            COALESCE(new.output_tokens,0) - COALESCE(old.output_tokens,0), change)
        ON CONFLICT (day, app, team, member, provider, model) DO UPDATE SET
            requests = usage.requests + excluded.requests,
            input_tokens = usage.input_tokens + excluded.input_tokens,
            output_tokens = usage.output_tokens + excluded.output_tokens,
            spent_micros = usage.spent_micros + excluded.spent_micros;
        RETURN NULL;
    END $$ LANGUAGE plpgsql;
    CREATE OR REPLACE TRIGGER gateway_spend_update AFTER UPDATE OF cost_micros ON gateway_requests
        FOR EACH ROW EXECUTE FUNCTION gateway_spend_update();";

pub(super) fn has_column(db: &mut Db, table: &str, column: &str) -> Result<bool> {
    let sql = if db.is_postgres() {
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=current_schema()
         AND table_name=?1 AND column_name=?2)"
    } else {
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)"
    };
    db.query_one(sql, args![table, column])?.get(0)
}

/// What organizations spend, apart from the rest, which an older gateway on the same ledger would put
/// back without it.
const SQLITE_ORGANIZATION_TRIGGER: &str =
    "CREATE TRIGGER IF NOT EXISTS gateway_organization_spend_update
        AFTER UPDATE OF cost_micros ON gateway_requests WHEN new.organization IS NOT NULL BEGIN
        INSERT INTO gateway_scope_spend VALUES ('organization:' || new.organization,
            COALESCE(new.route,''), new.started_ms/86400000,
            COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0))
        ON CONFLICT (scope, route, day) DO UPDATE
            SET spent_micros = spent_micros + excluded.spent_micros;
        INSERT INTO gateway_label_usage VALUES ('organization:' || new.organization,
            new.started_ms/86400000, new.app, COALESCE(new.team,''), COALESCE(new.member,''),
            old.cost_micros IS NULL,
            COALESCE(new.input_tokens+new.cache_read_tokens+new.cache_write_tokens
                +COALESCE(new.cache_write_1h_tokens,0),0)
            - COALESCE(old.input_tokens+old.cache_read_tokens+old.cache_write_tokens
                +COALESCE(old.cache_write_1h_tokens,0),0),
            COALESCE(new.output_tokens,0) - COALESCE(old.output_tokens,0),
            COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0))
        ON CONFLICT (label, day, app, team, member) DO UPDATE SET
            requests = requests + excluded.requests,
            input_tokens = input_tokens + excluded.input_tokens,
            output_tokens = output_tokens + excluded.output_tokens,
            spent_micros = spent_micros + excluded.spent_micros;
    END;";

const POSTGRES_ORGANIZATION_TRIGGER: &str =
    "CREATE OR REPLACE FUNCTION gateway_organization_spend_update() RETURNS trigger AS $$
    DECLARE change BIGINT := COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0);
    BEGIN
        INSERT INTO gateway_scope_spend AS sums VALUES ('organization:' || new.organization,
            COALESCE(new.route,''), new.started_ms/86400000, change)
        ON CONFLICT (scope, route, day) DO UPDATE
            SET spent_micros = sums.spent_micros + excluded.spent_micros;
        INSERT INTO gateway_label_usage AS usage VALUES ('organization:' || new.organization,
            new.started_ms/86400000, new.app, COALESCE(new.team,''), COALESCE(new.member,''),
            CASE WHEN old.cost_micros IS NULL THEN 1 ELSE 0 END,
            COALESCE(new.input_tokens+new.cache_read_tokens+new.cache_write_tokens
                +COALESCE(new.cache_write_1h_tokens,0),0)
            - COALESCE(old.input_tokens+old.cache_read_tokens+old.cache_write_tokens
                +COALESCE(old.cache_write_1h_tokens,0),0),
            COALESCE(new.output_tokens,0) - COALESCE(old.output_tokens,0), change)
        ON CONFLICT (label, day, app, team, member) DO UPDATE SET
            requests = usage.requests + excluded.requests,
            input_tokens = usage.input_tokens + excluded.input_tokens,
            output_tokens = usage.output_tokens + excluded.output_tokens,
            spent_micros = usage.spent_micros + excluded.spent_micros;
        RETURN NULL;
    END $$ LANGUAGE plpgsql;
    CREATE OR REPLACE TRIGGER gateway_organization_spend_update AFTER UPDATE OF cost_micros
        ON gateway_requests FOR EACH ROW WHEN (new.organization IS NOT NULL)
        EXECUTE FUNCTION gateway_organization_spend_update();";

fn has_trigger(db: &mut Db, name: &str) -> Result<bool> {
    db.query_one(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name=?1)",
        args![name],
    )?
    .get(0)
}

/// A mark on a PostgreSQL ledger that has everything this version needs.
fn schema_mark() -> String {
    let parts = [
        SCHEMA,
        SCHEMA_V1,
        people::SCHEMA,
        super::scim::SCHEMA,
        mcp::oauth::SCHEMA,
        POSTGRES_TRIGGERS,
        SCHEMA_V2,
        kept::SCHEMA,
        POSTGRES_SCOPE_TRIGGER,
        POSTGRES_ORGANIZATION_TRIGGER,
        super::cache::SCHEMA,
        a2a::store::SCHEMA,
        super::conversations::SCHEMA,
        "granted, account of a task, cap",
    ];
    let columns = ADDED_COLUMNS.map(|(column, kind)| format!("{column} {kind}"));
    let all = format!("{}{}", parts.concat(), columns.concat());
    let digest = super::config::digest(&all);
    let short: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("relayorb {short}")
}

/// Creates the tables, or brings those of an earlier version up to date.
fn upgrade(db: &mut Db) -> Result<()> {
    // The gateway and its commands may open an older ledger at the same time.
    db.transaction(|db| {
        if db.is_postgres() {
            // Even a change that changes nothing waits for whoever reads the table, such as a
            // backup, and every gateway would wait with it.
            let mark = schema_mark();
            let found: Option<String> = db
                .query_one(
                    "SELECT obj_description(to_regclass('gateway_requests'), 'pg_class')",
                    args![],
                )?
                .get(0)?;
            if found.as_deref() == Some(mark.as_str()) {
                return keys::fill_grants(db);
            }
            let postgres = |sql: &str| sql.replace("INTEGER", "BIGINT").replace("BLOB", "BYTEA");
            // The order of arrival, which SQLite has without asking.
            db.batch(&postgres(SCHEMA).replacen(
                "output_tokens BIGINT",
                "output_tokens BIGINT, rowid BIGSERIAL",
                1,
            ))?;
            for (column, kind) in ADDED_COLUMNS {
                if !has_column(db, "gateway_requests", column)? {
                    db.batch(&postgres(&format!(
                        "ALTER TABLE gateway_requests ADD COLUMN {column} {kind}"
                    )))?;
                }
            }
            db.batch(&postgres(SCHEMA_V1))?;
            db.batch(&postgres(people::SCHEMA))?;
            db.batch(&postgres(super::scim::SCHEMA))?;
            db.batch(&postgres(mcp::oauth::SCHEMA))?;
            if !has_column(db, "gateway_keys", "granted")? {
                db.batch("ALTER TABLE gateway_keys ADD COLUMN granted TEXT")?;
            }
            if !has_column(db, "gateway_keys", "cap")? {
                db.batch("ALTER TABLE gateway_keys ADD COLUMN cap TEXT")?;
            }
            if !has_column(db, "gateway_groups", "removed_ms")? {
                db.batch("ALTER TABLE gateway_groups ADD COLUMN removed_ms BIGINT")?;
            }
            keys::fill_grants(db)?;
            db.batch(POSTGRES_TRIGGERS)?;
            db.batch(&postgres(super::cache::SCHEMA))?;
            db.batch(&postgres(kept::SCHEMA))?;
            db.batch(&postgres(a2a::store::SCHEMA))?;
            db.batch(&postgres(super::conversations::SCHEMA))?;
            a2a::store::upgrade(db)?;
            let is_new = !has_column(db, "gateway_scope_spend", "scope")?;
            db.batch(&postgres(SCHEMA_V2))?;
            if is_new {
                fill_scope_spend(db)?;
            }
            db.batch(POSTGRES_SCOPE_TRIGGER)?;
            db.batch(POSTGRES_ORGANIZATION_TRIGGER)?;
            return db.batch(&format!("COMMENT ON TABLE gateway_requests IS '{mark}'"));
        }
        db.batch(SCHEMA)?;
        for (column, kind) in ADDED_COLUMNS {
            if !has_column(db, "gateway_requests", column)? {
                db.batch(&format!(
                    "ALTER TABLE gateway_requests ADD COLUMN {column} {kind}"
                ))?;
            }
        }
        db.batch(SCHEMA_V1)?;
        db.batch(people::SCHEMA)?;
        db.batch(super::scim::SCHEMA)?;
        db.batch(mcp::oauth::SCHEMA)?;
        if !has_column(db, "gateway_keys", "granted")? {
            db.batch("ALTER TABLE gateway_keys ADD COLUMN granted TEXT")?;
        }
        if !has_column(db, "gateway_keys", "cap")? {
            db.batch("ALTER TABLE gateway_keys ADD COLUMN cap TEXT")?;
        }
        if !has_column(db, "gateway_groups", "removed_ms")? {
            db.batch("ALTER TABLE gateway_groups ADD COLUMN removed_ms INTEGER")?;
        }
        keys::fill_grants(db)?;
        // Sums start from the rows that are there when their trigger is first added.
        if !has_trigger(db, "gateway_spend_update")? {
            db.batch(
                "INSERT INTO gateway_spend
                 SELECT app, started_ms/86400000, SUM(cost_micros) FROM gateway_requests
                 WHERE cost_micros IS NOT NULL GROUP BY 1, 2",
            )?;
        }
        if !has_trigger(db, "gateway_group_spend_update")? {
            db.batch(
                "INSERT INTO gateway_group_spend
                 SELECT 'all', day, SUM(spent_micros) FROM gateway_spend GROUP BY day;
                 INSERT INTO gateway_usage
                 SELECT started_ms/86400000, app, '', '', COALESCE(provider,''),
                    COALESCE(model,''), COUNT(*),
                    COALESCE(SUM(input_tokens+cache_read_tokens+cache_write_tokens
                        +COALESCE(cache_write_1h_tokens,0)),0),
                    COALESCE(SUM(output_tokens),0), SUM(cost_micros)
                 FROM gateway_requests WHERE cost_micros IS NOT NULL GROUP BY 1, 2, 5, 6",
            )?;
        }
        db.batch(SQLITE_TRIGGERS)?;
        db.batch(super::cache::SCHEMA)?;
        db.batch(kept::SCHEMA)?;
        db.batch(a2a::store::SCHEMA)?;
        db.batch(super::conversations::SCHEMA)?;
        a2a::store::upgrade(db)?;
        db.batch(SCHEMA_V2)?;
        if !has_trigger(db, "gateway_scope_spend_update")? {
            fill_scope_spend(db)?;
        }
        db.batch(SQLITE_SCOPE_TRIGGER)?;
        db.batch(SQLITE_ORGANIZATION_TRIGGER)
    })
}

impl Ledger {
    /// Opens a file, or a PostgreSQL database when `path` is its address.
    pub fn open(path: &Path) -> Result<Self> {
        let path = Arc::new(path.to_owned());
        // A PostgreSQL connection has a runtime of its own, which can't start inside another.
        let opened = path.clone();
        let db = std::thread::spawn(move || {
            let mut db = Db::open(&opened)?;
            upgrade(&mut db)?;
            anyhow::Ok(db)
        })
        .join()
        .map_err(|_| anyhow!("could not open the ledger"))??;
        let unsaved = Arc::new(AtomicU64::new(0));
        let (writer, jobs) = mpsc::channel();
        let state = Writer {
            path: path.clone(),
            db: Some(db),
            reopening: Reopening::default(),
            unsaved: unsaved.clone(),
            instance: Uuid::new_v4().to_string(),
            serving: false,
            beat: Instant::now(),
            swept: 0,
            late: Vec::new(),
        };
        std::thread::Builder::new()
            .name("ledger".into())
            .spawn(move || state.run(&jobs))?;
        let (reader, work) = mpsc::channel::<Work>();
        let work = Arc::new(Mutex::new(work));
        for _ in 0..READERS {
            let (path, work) = (path.clone(), work.clone());
            std::thread::Builder::new()
                .name("ledger reader".into())
                .spawn(move || read(&path, &work))?;
        }
        Ok(Self {
            path,
            writer,
            reader,
            unsaved,
            known_keys: Arc::default(),
            ahead: Arc::default(),
            machines: Arc::default(),
        })
    }

    /// What to charge for an exact cost. Rounding up the sum of a key's requests, and not each of
    /// them, keeps many small ones from costing a multiple of their price.
    pub fn whole_micros(&self, key: &str, exact: i128) -> Result<i64> {
        let mut all = self.ahead.lock().unwrap_or_else(PoisonError::into_inner);
        let ahead = all.entry(key.to_owned()).or_default();
        let cost = super::config::micros((exact - *ahead).max(0))?;
        *ahead += i128::from(cost) * 1_000_000 - exact;
        Ok(cost)
    }

    /// Whether a provider's machine has to be paid, which then counts for this long.
    pub fn pay_machine(&self, id: &str, lasts: Duration) -> bool {
        let now = Instant::now();
        let mut paid = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
        paid.retain(|_, until| *until > now);
        if paid.contains_key(id) {
            return false;
        }
        paid.insert(id.to_owned(), now + lasts);
        true
    }

    fn send(&self, job: Job) -> Result<()> {
        self.unsaved.fetch_add(1, Ordering::SeqCst);
        self.writer.send(job).map_err(|_| {
            self.unsaved.fetch_sub(1, Ordering::SeqCst);
            anyhow!("the ledger has stopped")
        })
    }

    /// Waits until every change made so far is saved.
    pub fn flush(&self, limit: Duration) -> Result<()> {
        if self.unsaved.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        let (done, saved) = mpsc::channel();
        self.send(Job::Flush(done))?;
        saved
            .recv_timeout(limit)
            .context("the ledger is still saving")
    }

    /// Makes a change in a transaction of its own.
    pub(super) fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Db) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, receive) = mpsc::channel();
        self.send(Job::Alone(Box::new(move |db| {
            let _ = send.send(db.transaction(work));
        })))?;
        let result = receive.recv().context("the ledger isn't available")?;
        // A changed key must not go on with its old settings.
        self.known_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        result
    }

    /// Makes a change for someone, unless their access has changed since their request came in.
    pub(super) fn write_as<T: Send + 'static>(
        &self,
        actor: &Actor,
        work: impl FnOnce(&mut Db, &Actor) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let actor = actor.clone();
        self.write(move |db| {
            actor.check_unchanged(db)?;
            work(db, &actor)
        })
    }

    /// Makes a change that is about neither keys nor money, and waits until it's saved.
    pub(super) async fn store<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Db) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, receive) = oneshot::channel();
        self.send(Job::Alone(Box::new(move |db| {
            let _ = send.send(db.transaction(work));
        })))?;
        receive.await.context("the ledger isn't available")?
    }

    /// Hands over a change that nobody waits for and that is about neither keys nor money.
    pub(super) fn keep(
        &self,
        work: impl FnOnce(&mut Db) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.send(Job::Alone(Box::new(move |db| {
            if let Err(err) = db.transaction(work) {
                super::http::complain(&format!("{err:#}"));
            }
        })))
    }

    /// Reads without waiting for changes that aren't saved yet.
    pub(super) async fn peek<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Db) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, receive) = oneshot::channel();
        self.reader
            .send(Box::new(move |db| {
                let _ = send.send(db.snapshot(work));
            }))
            .map_err(|_| anyhow!("the ledger has stopped"))?;
        receive.await.context("the ledger isn't available")?
    }

    /// Reads one consistent view that includes every change made so far.
    pub(super) fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Db) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.flush(Duration::from_secs(20))?;
        let (send, receive) = mpsc::channel();
        self.reader
            .send(Box::new(move |db| {
                let _ = send.send(db.snapshot(work));
            }))
            .map_err(|_| anyhow!("the ledger has stopped"))?;
        receive.recv().context("the ledger isn't available")?
    }

    /// Takes over as a serving gateway. Requests that were in flight when a gateway stopped are
    /// charged at their full reservation, because the provider's charge can no longer be learned.
    /// With SQLite, the serving process holds the ledger's exclusive lock before calling this.
    pub fn recover(&self) -> Result<()> {
        let (send, receive) = mpsc::channel();
        self.send(Job::Serve(send))?;
        receive.recv().context("the ledger isn't available")?
    }

    pub fn is_shared(&self) -> bool {
        postgres_url(&self.path).is_some()
    }

    pub fn price_state(&self) -> Result<PriceState> {
        self.read(|db| {
            let row = db.query_one(
                "SELECT list, fetched_ms, tried_ms, error FROM gateway_prices WHERE id=1",
                args![],
            )?;
            Ok(PriceState {
                list: row.get(0)?,
                fetched_ms: row.get(1)?,
                tried_ms: row.get(2)?,
                error: row.get(3)?,
            })
        })
    }

    #[cfg(test)]
    pub fn save_prices(&self, list: &str, published: &str, was: Option<&str>) -> Result<bool> {
        self.replace_prices(list, published, was, None)
    }

    /// Saves a price list that was checked against `replacing`, the saved one at that time. Does
    /// nothing and returns false if another process has saved a different one since. `change`
    /// says who changed what, for the record.
    pub fn replace_prices(
        &self,
        list: &str,
        published: &str,
        replacing: Option<&str>,
        change: Option<(&'static str, serde_json::Value)>,
    ) -> Result<bool> {
        let version = published.to_owned();
        let args = args![list, published, now_ms(), replacing];
        self.write(move |db| {
            let saved = db.execute(
                "UPDATE gateway_prices
                 SET list=?1, published=?2, fetched_ms=?3, tried_ms=?3, error=NULL
                 WHERE id=1 AND list IS NOT DISTINCT FROM ?4",
                args,
            )?;
            if let Some((actor, detail)) = change.filter(|_| saved == 1) {
                people::record(db, actor, "prices.change", &version, &detail)?;
            }
            Ok(saved == 1)
        })
    }

    pub fn note_price_failure(&self, error: &str) -> Result<()> {
        let args = args![now_ms(), error];
        self.write(|db| {
            db.execute(
                "UPDATE gateway_prices SET tried_ms=?1, error=?2 WHERE id=1",
                args,
            )?;
            Ok(())
        })
    }

    /// Records a request that was refused before it could reserve anything, and returns its ID.
    pub fn reject(
        &self,
        caller: &Caller,
        outcome: &'static str,
        selection: Option<(&str, Option<Served>)>,
    ) -> Result<String> {
        let id = Uuid::now_v7().to_string();
        self.send(Job::Reject(Box::new(Rejection {
            id: id.clone(),
            caller: caller.clone(),
            outcome,
            selection: selection.map(|(name, served)| {
                // The client chose this name, and PostgreSQL can't keep every character.
                let name = name.chars().filter(|letter| !letter.is_control());
                (name.take(200).collect(), served)
            }),
        })))?;
        Ok(id)
    }

    /// Reserves funds for one provider attempt, and answers once the reservation is saved. The
    /// client's request counts toward the rate limit once, so attempts that name an earlier one
    /// in `retry_of` skip that check.
    pub async fn admit(&self, caller: &Caller, claim: Claim) -> Result<Admission> {
        // Starts with the time, which keeps the index quick to extend.
        let id = Uuid::now_v7().to_string();
        self.admit_as(id, caller, claim).await
    }

    /// Like `admit`, for a request whose ID is known already.
    pub async fn admit_as(&self, id: String, caller: &Caller, claim: Claim) -> Result<Admission> {
        let (send, receive) = oneshot::channel();
        let ask = Ask {
            id,
            caller: caller.clone(),
            claim,
        };
        let mut unclaimed = Unclaimed(Some((self, ask.id.clone())));
        self.send(Job::Admit(Box::new(ask), send))?;
        let answer = receive.await;
        unclaimed.0 = None;
        answer.context("the ledger isn't available")?
    }

    /// Records what the provider said when it began to answer.
    pub fn note_provider(&self, id: &str, status: u16, request_id: Option<String>) -> Result<()> {
        self.send(Job::Provider(ProviderNote {
            id: id.to_owned(),
            status,
            request_id,
        }))
    }

    /// How often each guardrail did what, since a time.
    pub fn guardrail_notes(
        &self,
        since_ms: i64,
    ) -> Result<BTreeMap<String, BTreeMap<String, u64>>> {
        self.read(move |db| {
            let mut all: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
            // The same few notes come up again and again.
            for row in db.query(
                "SELECT guardrails, COUNT(*) FROM gateway_requests
                 WHERE started_ms >= ?1 AND guardrails IS NOT NULL GROUP BY guardrails",
                args![since_ms],
            )? {
                let notes: serde_json::Value = serde_json::from_str(&row.get::<String>(0)?)?;
                let requests = u64::try_from(row.get::<i64>(1)?)?;
                for note in notes.as_array().into_iter().flatten() {
                    if let (Some(name), Some(action)) =
                        (note["guardrail"].as_str(), note["action"].as_str())
                    {
                        *all.entry(name.to_owned())
                            .or_default()
                            .entry(action.to_owned())
                            .or_default() += requests;
                    }
                }
            }
            Ok(all)
        })
    }

    /// Records what guardrails did to a request that has a row already.
    pub fn note_guardrails(&self, id: &str, notes: &serde_json::Value) {
        // It is told apart from the settlement on purpose: failing to write this down must not
        // fail the request.
        let _ = self.send(Job::Guarded(id.to_owned(), notes.to_string()));
    }

    /// Replaces a reservation with what the request cost. This returns before it is saved, and
    /// saving is tried until it works. Until then the whole reservation counts as spent.
    pub fn finish(&self, finish: Finish) -> Result<()> {
        self.send(Job::Finish(Box::new(finish)))
    }

    pub fn reconcile(&self, actor: &Actor, id: &str, cost: i64) -> Result<()> {
        ensure!(cost >= 0, "cost must be nonnegative");
        let id = id.to_owned();
        self.write_as(actor, move |db, actor| {
            let running = db.query(
                "SELECT 1 FROM gateway_requests WHERE id=?1 AND outcome='unresolved'
                 AND instance=?2 AND started_ms > ?3",
                args![&id, BATCH_ROW, now_ms() - 2 * DAY_MS],
            )?;
            ensure!(
                running.is_empty(),
                "request {id} pays for a batch that is still running; its cost is recorded when \
                 the batch ends"
            );
            // A batch that ends after all still replaces this with the real cost.
            let changed = db.execute(
                "UPDATE gateway_requests SET outcome='reconciled', cost_micros=?2,
                    instance=CASE WHEN instance='batch' THEN instance END
                 WHERE id=?1
                 AND outcome IN ('unresolved','interrupted_estimate','completed_estimate',
                    'video_failed_estimate')",
                args![&id, cost],
            )?;
            ensure!(
                changed == 1,
                "no unresolved or estimated request with ID {id}"
            );
            let detail = serde_json::json!({"cost_micros":cost});
            people::record(db, actor.name(), "request.reconcile", &id, &detail)
        })
    }

    pub fn report(&self, app: Option<&str>, limit: u32) -> Result<Vec<RequestRow>> {
        let app = app.map(str::to_owned);
        self.read(move |db| report(db, app.as_deref(), i64::from(limit), false))
    }

    pub fn diagnose(
        path: &Path,
        app: Option<&str>,
    ) -> Result<(Option<RequestRow>, Vec<RequestRow>)> {
        let app = app.map(str::to_owned);
        look(path, move |db| {
            // Read the request and its app's outstanding holds from one snapshot.
            db.snapshot(|db| {
                let latest = report(db, app.as_deref(), 1, false)?.pop();
                let holds = match &latest {
                    Some(request) => report(db, Some(&request.app), i64::MAX, true)?,
                    None => Vec::new(),
                };
                Ok((latest, holds))
            })
        })
    }

    pub fn admission_receipt(
        path: &Path,
        app: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<String> {
        let args = args![app, request_id];
        look(path, move |db| {
            if !db.is_postgres() {
                let has_receipts: bool = db
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                         WHERE type='table' AND name='gateway_admission_receipts')",
                        args![],
                    )?
                    .get(0)?;
                ensure!(has_receipts, "this ledger predates admission receipts; run the updated gateway to capture a new denial");
            }
            db.query(
                "SELECT receipt FROM gateway_admission_receipts AS receipts
                 JOIN gateway_requests AS requests ON requests.id=receipts.request_id
                 WHERE (CAST(?1 AS TEXT) IS NULL OR requests.app=CAST(?1 AS TEXT))
                 AND (CAST(?2 AS TEXT) IS NULL OR requests.id=CAST(?2 AS TEXT))
                 ORDER BY requests.started_ms DESC, requests.rowid DESC LIMIT 1",
                args,
            )?
            .pop()
            .context("no budget or rate denial with a captured receipt matched this selection")?
            .get(0)
        })
    }

    #[cfg(test)]
    pub fn totals(&self, app: &str) -> Result<Totals> {
        Ok(self.all_totals(vec![Scope::Key(app.to_owned())])?.remove(0))
    }

    /// Whether the ledger answers right now, and has taken every change so far.
    pub fn ping(&self) -> Result<()> {
        self.read(|db| db.query("SELECT 1", args![]).map(drop))
    }

    pub fn is_postgres(&self) -> bool {
        postgres_url(&self.path).is_some()
    }

    pub fn all_totals(&self, scopes: Vec<Scope>) -> Result<Vec<Totals>> {
        self.read(move |db| totals(db, &scopes, now_ms()))
    }

    /// Requests that `actor` may see, newest first.
    pub fn requests(&self, actor: &Actor, filter: RequestFilter) -> Result<Vec<RequestRow>> {
        let mut args = Vec::new();
        let mut condition = String::from("1=1");
        for (column, wanted) in [
            ("app", filter.app),
            ("team", filter.team),
            ("member", filter.user),
            ("model", filter.model),
            ("provider", filter.provider),
            ("customer", filter.customer),
            ("chain", filter.chain),
        ] {
            if let Some(wanted) = wanted.filter(|wanted| !wanted.is_empty()) {
                args.push(wanted.into());
                condition += &format!(" AND {column}=?{}", args.len());
            }
        }
        // Someone who looks for one request may have either ID.
        if let Some(id) = filter.id.filter(|id| !id.trim().is_empty()) {
            args.push(id.trim().into());
            let place = args.len();
            condition += &format!(" AND (id=?{place} OR provider_request_id=?{place})");
        }
        // An answer that was stopped keeps the outcome of the call that was paid for.
        const STOPPED: &str = "\"action\":\"blocked\"";
        match filter.outcome.filter(|outcome| !outcome.is_empty()) {
            Some(outcome) if outcome == "guardrail_blocked" => {
                condition += &format!(
                    " AND (outcome='guardrail_blocked' OR (guardrails IS NOT NULL
                       AND REPLACE(guardrails, '{STOPPED}', '') <> guardrails))"
                );
            }
            // Several, with commas between them.
            Some(outcomes) => {
                let mut places = Vec::new();
                for outcome in outcomes.split(',').take(50) {
                    args.push(outcome.to_owned().into());
                    places.push(format!("?{}", args.len()));
                }
                condition += &format!(" AND outcome IN ({})", places.join(","));
            }
            None => {}
        }
        match filter.guardrail.filter(|name| !name.is_empty()) {
            Some(name) if name == "*" => condition += " AND guardrails IS NOT NULL",
            Some(name) => {
                args.push(format!("\"guardrail\":{}", serde_json::to_string(&name)?).into());
                condition += &format!(
                    " AND guardrails IS NOT NULL
                      AND REPLACE(guardrails, ?{}, '') <> guardrails",
                    args.len()
                );
            }
            None => {}
        }
        if let Some(tag) = filter.tag.filter(|tag| !tag.is_empty()) {
            // The list is stored as JSON, so the tag is looked for as it's written there.
            args.push(serde_json::to_string(&tag)?.into());
            condition += &format!(
                " AND tags IS NOT NULL AND REPLACE(tags, ?{}, '') <> tags",
                args.len()
            );
        }
        condition += match filter.kind {
            Some(Sort::Tools) => " AND provider='mcp'",
            Some(Sort::Agents) => " AND provider='a2a'",
            Some(Sort::Models) => " AND (provider IS NULL OR provider NOT IN ('mcp','a2a'))",
            None => "",
        };
        for (sign, moment) in [(">=", filter.since_ms), ("<", filter.until_ms)] {
            if let Some(moment) = moment {
                args.push(moment.into());
                condition += &format!(" AND started_ms{sign}?{}", args.len());
            }
        }
        condition += &actor.sight(&mut args);
        let (limit, offset) = (filter.limit.unwrap_or(50), filter.offset.unwrap_or(0));
        self.read(move |db| rows(db, &condition, args, limit.into(), offset.into()))
    }

    /// How often each model failed lately, and how long it took.
    pub fn performance(&self, actor: &Actor, hours: u32) -> Result<Vec<Performance>> {
        // The newest tell enough where there are more.
        const MOST: usize = 200_000;
        const FAILED: [&str; 4] = [
            "provider_rejected",
            "provider_error",
            "upstream_error",
            "unanswered",
        ];
        let hours = i64::from(hours.clamp(1, 24 * 90));
        let mut args = args![now_ms() - hours * 3_600_000];
        let sight = actor.sight(&mut args);
        let ran = [
            "completed",
            "completed_estimate",
            "interrupted",
            "interrupted_estimate",
        ];
        let known: Vec<String> = (ran.iter().chain(&FAILED))
            .map(|outcome| format!("'{outcome}'"))
            .collect();
        let query = format!(
            "SELECT route, provider, model, outcome, ended_ms - started_ms FROM gateway_requests
             WHERE started_ms>=?1 AND route IS NOT NULL AND ended_ms IS NOT NULL
               AND provider NOT IN ('mcp','a2a') AND outcome IN ({}){sight}
             ORDER BY started_ms DESC LIMIT {MOST}",
            known.join(",")
        );
        type Seen = (u64, Vec<i64>);
        let seen = self.read(move |db| {
            let mut seen: BTreeMap<(String, String, String), Seen> = BTreeMap::new();
            for row in db.query(&query, args)? {
                let outcome: String = row.get(3)?;
                let name = (
                    row.get(0)?,
                    row.get::<Option<String>>(1)?.unwrap_or_default(),
                    row.get::<Option<String>>(2)?.unwrap_or_default(),
                );
                let (failed, times) = seen.entry(name).or_default();
                match outcome.as_str() {
                    outcome if FAILED.contains(&outcome) => *failed += 1,
                    // Those that broke off say nothing about how long an answer takes.
                    outcome if outcome.starts_with("interrupted") => times.push(-1),
                    _ => times.push(row.get::<i64>(4)?.max(0)),
                }
            }
            Ok(seen)
        })?;
        let mut all: Vec<Performance> = seen
            .into_iter()
            .map(|((route, provider, model), (failed, mut times))| {
                let requests = failed + times.len() as u64;
                times.retain(|time| *time >= 0);
                times.sort_unstable();
                let at = |percent: usize| {
                    let place = (times.len() * percent).div_ceil(100).saturating_sub(1);
                    times.get(place).copied()
                };
                Performance {
                    route,
                    provider,
                    model,
                    requests,
                    failed,
                    typical_ms: at(50),
                    slow_ms: at(95),
                }
            })
            .collect();
        all.sort_by_key(|one| std::cmp::Reverse(one.requests));
        Ok(all)
    }

    /// Requests, tokens and spending per day, grouped as asked.
    pub fn usage(&self, actor: &Actor, filter: UsageFilter) -> Result<Vec<UsageRow>> {
        let today = now_ms() / DAY_MS;
        let days = i64::from(filter.days.unwrap_or(30).clamp(1, 400));
        let mut args = args![today - days];
        let sight = actor.sight(&mut args);
        let by = filter.by.unwrap_or_default();
        // How the ledger names customers and tags begins with the kind.
        let labels = match by {
            By::Customer => Some("customer:"),
            By::Tag => Some("tag:"),
            By::Organization => Some("organization:"),
            _ => None,
        };
        let column = |by| match by {
            By::Customer | By::Tag | By::Organization => "label",
            By::Key => "app",
            By::Team => "team",
            By::User => "member",
            By::Provider => "provider",
            By::Model => "model",
            By::Route | By::Pool => "route",
        };
        let group = column(by);
        ensure!(
            !matches!(filter.split, Some(By::Pool)),
            "split by route instead of pool"
        );
        let split = filter.split.map(column).filter(|split| *split != group);
        ensure!(
            split != Some("label")
                && (group != "label" || !matches!(split, Some("provider" | "model" | "route"))),
            "customers, tags and organizations can only be split by key, team or user"
        );
        let split = split.map_or(String::new(), |split| format!(", {split}"));
        let (table, kind) = match labels {
            Some(start) => (
                "gateway_label_usage",
                format!(" AND SUBSTR(label,1,{}) = '{start}'", start.len()),
            ),
            None if group == "route" || split == ", route" => {
                args.push(((today - days + 1) * DAY_MS).into());
                (ROUTE_USAGE, format!(" AND started_ms >= ?{}", args.len()))
            }
            None => ("gateway_usage", String::new()),
        };
        let skipped = labels.map_or(0, str::len);
        let sight = match filter.name.filter(|name| !name.is_empty()) {
            Some(name) => {
                args.push(format!("{}{name}", labels.unwrap_or_default()).into());
                format!("{sight} AND {group}=?{}", args.len())
            }
            None => sight,
        };
        let sql = format!(
            "SELECT day, {group}, CAST(SUM(requests) AS BIGINT), CAST(SUM(input_tokens) AS BIGINT),
                CAST(SUM(output_tokens) AS BIGINT), CAST(SUM(spent_micros) AS BIGINT){split}
             FROM {table} WHERE day > ?1{kind}{sight} GROUP BY day, {group}{split}
             ORDER BY day, {group}{split}"
        );
        self.read(move |db| {
            db.query(&sql, args)?
                .iter()
                .map(|row| {
                    Ok(UsageRow {
                        day: row.get(0)?,
                        date: crate::show::format_utc(row.get::<i64>(0)? * DAY_MS)[..10].to_owned(),
                        name: row.get::<String>(1)?.split_off(skipped),
                        split: (!split.is_empty()).then(|| row.get(6)).transpose()?,
                        requests: row.get(2)?,
                        input_tokens: row.get(3)?,
                        output_tokens: row.get(4)?,
                        spent_micros: row.get(5)?,
                    })
                })
                .collect()
        })
    }

    /// Spend per app for each of the last `days` UTC days, as (day number, app, micros).
    pub fn daily_spend(&self, days: i64) -> Result<Vec<(i64, String, i64)>> {
        self.read(move |db| {
            db.query(
                "SELECT day, app, spent_micros FROM gateway_spend
                 WHERE day > ?1 AND spent_micros <> 0 ORDER BY day, app",
                args![now_ms() / DAY_MS - days],
            )?
            .iter()
            .map(|row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .collect()
        })
    }

    /// Which MCP servers and which agents each key of a user may use. Without keys, what one would
    /// get.
    pub fn access_of(&self, user: &str) -> Result<Vec<(Access, Access)>> {
        let name = user.to_owned();
        self.read(move |db| {
            let Some(user) = people::group::<User>(db, &name)? else {
                return Ok(Vec::new());
            };
            let mut all = Vec::new();
            for key in super::keys::list(db)? {
                if key.revoked_ms.is_some() || key.settings.user.as_ref() != Some(&name) {
                    continue;
                }
                let (mut tools, mut agents) = (Access::default(), Access::default());
                tools.add(key.settings.allowed_mcp);
                agents.add(key.settings.allowed_agents);
                if let Some(team) = &key.settings.team {
                    let team = people::group::<Team>(db, team)?.unwrap_or_default();
                    let above = team.above(db)?.unwrap_or_default();
                    for (mcp, all) in [
                        (team.allowed_mcp, team.allowed_agents),
                        (above.allowed_mcp, above.allowed_agents),
                    ] {
                        tools.add(mcp);
                        agents.add(all);
                    }
                }
                tools.add(user.allowed_mcp.clone());
                agents.add(user.allowed_agents.clone());
                all.push((tools, agents));
            }
            if all.is_empty() {
                let one = |list: Option<Vec<String>>| Access(list.into_iter().collect());
                all.push((one(user.allowed_mcp), one(user.allowed_agents)));
            }
            Ok(all)
        })
    }

    /// Finds the active key that a client sent, by its digest. A key that was found is remembered
    /// for a second. Every reservation still checks that the key works and what its limits are.
    pub fn authenticate(&self, digest: &[u8; 32]) -> Result<Option<Caller>> {
        let args = args![digest, now_ms()];
        let found = self.read(|db| {
            db.query(
                "SELECT name, settings FROM gateway_keys WHERE digest=?1 AND revoked_ms IS NULL
                 AND (expires_ms IS NULL OR expires_ms > ?2)",
                args,
            )?
            .first()
            .map(|row| {
                let app: App = serde_json::from_str(&row.get::<String>(1)?)?;
                let caller = Caller {
                    name: row.get(0)?,
                    app,
                    stored: true,
                    ..Caller::default()
                };
                bounded(db, caller)
            })
            .transpose()
            .map(Option::flatten)
        })?;
        if let Some(caller) = &found {
            self.remember(digest, caller);
        }
        Ok(found)
    }

    /// Adds what a caller's team and user allow to one that isn't in the ledger, and remembers it
    /// for a second.
    pub fn welcome(&self, digest: &[u8; 32], caller: Caller) -> Result<Option<Caller>> {
        let found = self.read(move |db| bounded(db, caller))?;
        if let Some(caller) = &found {
            self.remember(digest, caller);
        }
        Ok(found)
    }

    pub(super) fn remember(&self, digest: &[u8; 32], caller: &Caller) {
        let mut keys = self
            .known_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        keys.retain(|_, (found, _)| found.elapsed() < KEY_MEMORY);
        keys.insert(*digest, (Instant::now(), caller.clone()));
    }

    /// A key that `authenticate` found within the last second.
    pub fn known_key(&self, digest: &[u8; 32]) -> Option<Caller> {
        self.known_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(digest)
            .filter(|(found, _)| found.elapsed() < KEY_MEMORY)
            .map(|(_, caller)| caller.clone())
    }
}

/// Adds what a caller's team and user allow. None if the caller, its team or its user may not use
/// the gateway now.
pub(super) fn bounded(db: &mut Db, mut caller: Caller) -> Result<Option<Caller>> {
    if caller.app.blocked {
        return Ok(None);
    }
    caller.tools = Access::default();
    caller.tools.add(caller.app.allowed_mcp.clone());
    caller.agents = Access::default();
    caller.agents.add(caller.app.allowed_agents.clone());
    caller.guardrails = caller.app.guardrails.iter().cloned().collect();
    if let Some(team) = &caller.app.team {
        let Some(team) = people::group::<Team>(db, team)? else {
            return Ok(None);
        };
        if team.organization.is_some() {
            // One that is gone allows nothing.
            let Some(above) = team.above(db)?.filter(|above| !above.disabled) else {
                return Ok(None);
            };
            caller.bounds.push(above.allowed_routes);
            caller.tools.add(above.allowed_mcp);
            caller.agents.add(above.allowed_agents);
            caller.guardrails.extend(above.guardrails);
        }
        caller.bounds.push(team.allowed_routes);
        caller.tools.add(team.allowed_mcp);
        caller.agents.add(team.allowed_agents);
        caller.guardrails.extend(team.guardrails);
    }
    if let Some(user) = &caller.app.user {
        let user = people::group::<User>(db, user)?.filter(|user| !user.disabled);
        let Some(user) = user else {
            return Ok(None);
        };
        caller.bounds.push(user.allowed_routes);
        caller.tools.add(user.allowed_mcp);
        caller.agents.add(user.allowed_agents);
        caller.guardrails.extend(user.guardrails);
    }
    caller.bounds.retain(|allowed| !allowed.is_empty());
    Ok(Some(caller))
}

impl Caller {
    /// Gives it the access of the last of these agents, which work for each other. False if that one
    /// may do nothing now.
    pub fn act_as(&mut self, agents: &[String], config: &super::config::Config) -> bool {
        let Some(last) = agents.last() else {
            return true;
        };
        if (config.agents.get(last)).is_none_or(|agent| agent.blocked) {
            return false;
        }
        let every = config.a2a.as_ref().is_some_and(|all| all.callers_access);
        for name in agents {
            // One that is gone allows nothing, unless the next one has its own access.
            let gone = super::a2a::settings::Agent::default();
            let agent = config.agents.get(name).unwrap_or(&gone);
            if every || agent.callers_access {
                self.bounds.push(agent.models.clone());
                self.tools.within(&agent.mcp);
                self.agents.within(&agent.agents);
            } else {
                self.bounds.clear();
                self.app.allowed_routes.clone_from(&agent.models);
                self.tools = Access(vec![agent.mcp.clone()]);
                self.agents = Access(vec![agent.agents.clone()]);
            }
        }
        true
    }

    /// Narrows the key's routes to what its team and user may use as well. Model groups have to be
    /// taken apart for that, which needs the config.
    pub fn narrow(&mut self, config: &super::config::Config) {
        let mut allowed = config.without_groups(&self.app.allowed_routes);
        for bound in &self.bounds {
            allowed = common(&allowed, &config.without_groups(bound));
        }
        self.app.allowed_routes = allowed;
    }

    /// The tags that a request of this caller has.
    pub fn all_tags(&self) -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        for tag in self.app.tags.iter().chain(&self.tags) {
            if !all.contains(tag) {
                all.push(tag.clone());
            }
        }
        all.truncate(2 * MOST_TAGS);
        all
    }
}

/// Looks at a ledger that may belong to an older version, without changing it.
fn look<T: Send + 'static>(
    path: &Path,
    work: impl FnOnce(&mut Db) -> Result<T> + Send + 'static,
) -> Result<T> {
    let path = path.to_owned();
    std::thread::spawn(move || work(&mut Db::open_read_only(&path)?))
        .join()
        .map_err(|_| anyhow!("could not read the ledger"))?
}

/// How long requests wait for a database that is gone for a moment, such as when it restarts or a
/// standby takes over.
const PATIENCE: Duration = Duration::from_secs(10);

/// Opens a lost connection again.
#[derive(Default)]
struct Reopening {
    down_since: Option<Instant>,
}

impl Reopening {
    /// Waits only at the start of an outage. Later, whoever asks hears at once that it's down.
    fn open(&mut self, path: &Path) -> Option<Db> {
        loop {
            let err = match Db::open(path) {
                Ok(db) => {
                    self.down_since = None;
                    return Some(db);
                }
                Err(err) => err,
            };
            let since = *self.down_since.get_or_insert_with(Instant::now);
            if postgres_url(path).is_none() || since.elapsed() > PATIENCE {
                super::http::complain(&format!("{err:#}"));
                return None;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Runs a reader thread.
fn read(path: &Path, work: &Mutex<mpsc::Receiver<Work>>) {
    let mut db: Option<Db> = None;
    let mut reopening = Reopening::default();
    let mut used = Instant::now();
    loop {
        let next = work.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(next) = next else { return };
        if let Some(db) = db
            .as_mut()
            .filter(|_| used.elapsed() > Duration::from_secs(1))
        {
            db.probe();
        }
        if db.as_ref().is_none_or(Db::is_lost) {
            db = reopening.open(path);
        }
        // Dropping the work without a connection tells whoever waits for it.
        if let Some(db) = &mut db {
            next(db);
            used = Instant::now();
        }
    }
}

/// The state of the thread that makes all changes.
struct Writer {
    path: Arc<PathBuf>,
    db: Option<Db>,
    reopening: Reopening,
    unsaved: Arc<AtomicU64>,
    instance: String,
    /// Whether this process answers requests, rather than running one command.
    serving: bool,
    beat: Instant,
    swept: i64,
    /// Settlements that couldn't be saved yet.
    late: Vec<Job>,
}

impl Writer {
    fn run(mut self, jobs: &mpsc::Receiver<Job>) {
        let mut wait = Duration::from_millis(100);
        loop {
            let mut batch = std::mem::take(&mut self.late);
            let retried = !batch.is_empty();
            let patience = if retried { wait } else { HEARTBEAT };
            match jobs.recv_timeout(patience) {
                Ok(job) => batch.push(job),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) if retried => {
                    std::thread::sleep(wait);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            // Settlements that nobody waits for share the commit of the next reservation, if one
            // comes soon.
            let gathered = Instant::now();
            while !batch.iter().any(Job::has_someone_waiting) {
                let left = LINGER.saturating_sub(gathered.elapsed());
                match jobs.recv_timeout(left) {
                    Ok(job) => batch.push(job),
                    Err(_) => break,
                }
            }
            batch.extend(jobs.try_iter().take(BATCH));
            self.keep_alive();
            let mut together = Vec::new();
            for job in batch {
                match job {
                    Job::Alone(work) => {
                        self.save(std::mem::take(&mut together));
                        if let Some(db) = self.connection() {
                            work(db);
                        }
                        self.done(1);
                    }
                    Job::Flush(saved) => {
                        self.save(std::mem::take(&mut together));
                        self.done(1);
                        if self.late.is_empty() {
                            let _ = saved.send(());
                        }
                    }
                    Job::Serve(done) => {
                        self.save(std::mem::take(&mut together));
                        let _ = done.send(self.serve());
                        self.done(1);
                    }
                    job => together.push(job),
                }
            }
            self.save(together);
            wait = if self.late.is_empty() {
                Duration::from_millis(100)
            } else {
                (wait * 2).min(Duration::from_secs(5))
            };
        }
    }

    fn done(&self, jobs: usize) {
        self.unsaved.fetch_sub(jobs as u64, Ordering::SeqCst);
    }

    fn connection(&mut self) -> Option<&mut Db> {
        if self.db.as_ref().is_none_or(Db::is_lost) {
            self.db = self.reopening.open(&self.path);
        }
        self.db.as_mut()
    }

    fn serve(&mut self) -> Result<()> {
        self.serving = true;
        let instance = self.instance.clone();
        let db = self.connection().context("the ledger isn't available")?;
        if db.is_postgres() {
            db.transaction(|db| heartbeat(db, &instance))?;
            return db.transaction(sweep);
        }
        db.transaction(|db| {
            db.execute(
                "UPDATE gateway_requests SET outcome='interrupted_estimate',
                    cost_micros=reserved_micros WHERE outcome='pending'",
                args![],
            )?;
            Ok(())
        })
    }

    /// Several gateways can share a PostgreSQL ledger. Each says that it's alive, and charges the
    /// open requests of any that has been silent for a minute.
    fn keep_alive(&mut self) {
        if !self.serving || postgres_url(&self.path).is_none() || self.beat.elapsed() < HEARTBEAT {
            return;
        }
        self.beat = Instant::now();
        let instance = self.instance.clone();
        if let Some(db) = self.connection() {
            let alive = db
                .transaction(|db| heartbeat(db, &instance))
                .and_then(|()| db.transaction(sweep));
            if let Err(err) = alive {
                super::http::complain(&format!("{err:#}"));
            }
        }
    }

    /// Saves changes with one commit, and answers whoever waits for them after it.
    fn save(&mut self, jobs: Vec<Job>) {
        let (count, late) = (jobs.len(), self.late.len());
        self.apply(jobs);
        // What is late is unsaved again.
        self.unsaved
            .fetch_add((self.late.len() - late) as u64, Ordering::SeqCst);
        self.done(count);
    }

    fn apply(&mut self, jobs: Vec<Job>) {
        if jobs.is_empty() {
            return;
        }
        let (instance, now) = (self.instance.clone(), now_ms());
        let sweep_minutes = now - self.swept > 60_000;
        let result = match self.connection() {
            Some(db) => db.transaction(|db| {
                if sweep_minutes {
                    db.execute(
                        "DELETE FROM gateway_minutes WHERE second < ?1",
                        args![now / 1000 - 120],
                    )?;
                }
                // The wait for the ledger can cross midnight, so only now is the time to use.
                decide(db, &jobs, &instance, now_ms())
            }),
            None => Err(anyhow!("the ledger isn't available")),
        };
        match result {
            Ok(decisions) => {
                if sweep_minutes {
                    self.swept = now;
                }
                let answers = jobs.into_iter().filter_map(|job| match job {
                    Job::Admit(_, answer) => Some(answer),
                    _ => None,
                });
                for (answer, decision) in answers.zip(decisions) {
                    let _ = answer.send(decision);
                }
            }
            // One value that can't be saved must not hold up the rest.
            Err(err) if jobs.len() > 1 && refuses_the_data(&err) => {
                for job in jobs {
                    self.apply(vec![job]);
                }
            }
            Err(err) => {
                super::http::complain(&format!("could not save to the ledger: {err:#}"));
                let hopeless = refuses_the_data(&err);
                for job in jobs {
                    match job {
                        Job::Reject(_) | Job::Provider(_) | Job::Guarded(..) if hopeless => {}
                        Job::Admit(ask, answer) => {
                            let _ = answer.send(Err(anyhow!("the ledger isn't available")));
                            // The commit may have gone through before the connection failed.
                            self.late.push(Job::Forget(ask.id));
                        }
                        job => self.late.push(job),
                    }
                }
            }
        }
    }
}

/// The database's own clock, so that gateways with different clocks agree on who is silent.
const DATABASE_NOW: &str = "CAST(EXTRACT(EPOCH FROM clock_timestamp())*1000 AS BIGINT)";

fn heartbeat(db: &mut Db, instance: &str) -> Result<()> {
    db.execute(
        &format!(
            "INSERT INTO gateway_instances VALUES (?1, {DATABASE_NOW})
             ON CONFLICT (id) DO UPDATE SET seen_ms=excluded.seen_ms"
        ),
        args![instance],
    )?;
    Ok(())
}

fn sweep(db: &mut Db) -> Result<()> {
    let gone = format!(
        "NOT EXISTS (SELECT 1 FROM gateway_instances AS alive WHERE alive.id=instance
         AND alive.seen_ms > {DATABASE_NOW} - {SILENCE_MS})"
    );
    // A gateway that was only cut off can still replace this with the real cost.
    db.execute(
        &format!(
            "UPDATE gateway_requests SET outcome='interrupted_estimate',
                cost_micros=reserved_micros, instance='lost:' || instance
             WHERE outcome='pending' AND {gone}"
        ),
        args![],
    )?;
    db.execute(
        &format!("DELETE FROM gateway_instances WHERE seen_ms < {DATABASE_NOW} - 86400000"),
        args![],
    )?;
    Ok(())
}

/// A scope's limits and balances during one batch.
struct Balance {
    limits: Limits,
    totals: Totals,
    calls: u32,
    tokens: u64,
    new_calls: u32,
    tool_calls: u32,
    new_tool_calls: u32,
    /// How many calls a chain has made.
    steps: u32,
}

/// Where the calls of tools are counted, apart from requests to models.
fn tool_window(scope: &Scope) -> String {
    format!("tools {}", scope.code())
}

/// Settles a row that is pending, or that `?10` says is still open.
const FINISH: &str = "UPDATE gateway_requests SET outcome=?2, cost_micros=?3, input_tokens=?4,
        cache_read_tokens=?5, cache_write_tokens=?6, output_tokens=?7, cache_write_1h_tokens=?8,
        web_searches=?9, instance=NULL, image_input_tokens=?11, image_output_tokens=?12,
        audio_input_tokens=?13, audio_output_tokens=?14, images=?15, characters=?16,
        audio_seconds=?17, reranks=?18, ended_ms=?19, video_seconds=?20, pages=?21
    WHERE id=?1 AND (outcome='pending' OR instance=?10)";

fn finish_args(finish: &Finish, open_as: &str) -> Args {
    let usage = finish.usage;
    // Text requests leave the columns for media empty.
    let media = usage
        .map(|usage| usage.media)
        .filter(|media| !media.is_empty());
    args![
        &finish.id,
        finish.outcome,
        finish.cost,
        usage.map(|usage| usage.input),
        usage.map(|usage| usage.cache_read),
        usage.map(|usage| usage.cache_write),
        usage.map(|usage| usage.output),
        usage.map(|usage| usage.cache_write_1h),
        usage.map(|usage| usage.web_searches),
        open_as,
        media.map(|media| media.image_input_tokens),
        media.map(|media| media.image_output_tokens),
        media.map(|media| media.audio_input_tokens),
        media.map(|media| media.audio_output_tokens),
        media.map(|media| media.images),
        media.map(|media| media.characters),
        media.map(|media| media.audio_seconds),
        media.map(|media| media.reranks),
        now_ms(),
        media.map(|media| media.video_seconds),
        media.map(|media| media.pages),
    ]
}

/// The instance of rows whose batch is still running at a provider.
const BATCH_ROW: &str = "batch";

/// Keeps a reservation until its batch ends. Recovery charges pending rows and leaves
/// unresolved ones alone, and both count as held.
pub fn hold_for_batch(db: &mut Db, id: &str, batch: &str) -> Result<()> {
    db.execute(
        "UPDATE gateway_requests SET batch=?2, instance=?3, outcome='unresolved'
         WHERE id=?1 AND outcome='pending'",
        args![id, batch, BATCH_ROW],
    )?;
    Ok(())
}

/// Settles a batch, and says which team and user paid unless it was already settled.
pub fn settle_batch(
    db: &mut Db,
    finish: &Finish,
    estimated: bool,
) -> Result<Option<(Option<String>, Option<String>)>> {
    if estimated {
        // What a person entered is better than an estimate.
        db.execute(
            "UPDATE gateway_requests SET instance=NULL WHERE id=?1 AND outcome='reconciled'",
            args![&finish.id],
        )?;
    }
    if db.execute(FINISH, finish_args(finish, BATCH_ROW))? == 0 {
        return Ok(None);
    }
    let row = db.query_one(
        "SELECT team, member FROM gateway_requests WHERE id=?1",
        args![&finish.id],
    )?;
    Ok(Some((row.get(0)?, row.get(1)?)))
}

/// Applies jobs in order inside a transaction. Returns an answer for each reservation.
fn decide(db: &mut Db, jobs: &[Job], instance: &str, now: i64) -> Result<Vec<Result<Admission>>> {
    let second = now / 1000;
    // Money that was released by a settlement can be reserved again in the same batch.
    let (mut finished, mut forgotten, mut notes) = (Vec::new(), Vec::new(), Vec::new());
    let (mut asks, mut rejected) = (Vec::new(), Vec::new());
    let mut guarded = Vec::new();
    let mut unclaimed = BTreeSet::new();
    let mut tokens: BTreeMap<String, u64> = BTreeMap::new();
    for job in jobs {
        match job {
            Job::Finish(finish) => {
                finished.push(finish_args(finish, &format!("lost:{instance}")));
                for scope in &finish.counts_for {
                    let used = tokens.entry(scope.code()).or_default();
                    *used = used.saturating_add(finish.tokens);
                }
            }
            Job::Forget(id) => {
                forgotten.push(args![id]);
                unclaimed.insert(id);
            }
            Job::Provider(note) => {
                notes.push(args![&note.id, note.status, note.request_id.clone()]);
            }
            Job::Guarded(id, notes) => guarded.push(args![id, notes]),
            Job::Admit(ask, _) => asks.push(ask.as_ref()),
            Job::Reject(rejection) => rejected.push(rejection.as_ref()),
            Job::Alone(_) | Job::Flush(_) | Job::Serve(_) => {}
        }
    }
    db.execute_many(
        "UPDATE gateway_requests SET provider_status=?2, provider_request_id=?3 WHERE id=?1",
        notes,
    )?;
    // Settling again changes nothing, so it's safe to retry after a commit whose answer was lost.
    db.execute_many(FINISH, finished)?;
    db.execute_many(
        "DELETE FROM gateway_requests WHERE id=?1 AND outcome='pending'",
        forgotten,
    )?;

    count(
        db,
        second,
        tokens.into_iter().map(|(scope, tokens)| (scope, 0, tokens)),
    )?;

    // Keys that others vouch for can share a name and differ in the rest. Each is checked with its
    // own settings, so they take turns.
    let turns = turns(&asks);
    let mut answers: Vec<Option<Result<Admission>>> = asks.iter().map(|_| None).collect();
    for turn in 0..=turns.iter().copied().max().unwrap_or(0) {
        let mine = |place: &usize| turns[*place] == turn;
        let places: Vec<usize> = (0..asks.len()).filter(mine).collect();
        let asks = places.iter().map(|place| asks[*place]).collect();
        let answered = answer(db, asks, &unclaimed, instance, now)?;
        for (place, answer) in places.into_iter().zip(answered) {
            answers[place] = Some(answer);
        }
    }
    let rows = rejected.into_iter().map(|rejection| {
        let tags = rejection.caller.all_tags();
        row(
            &rejection.id,
            now,
            &scopes(&rejection.caller.name, &rejection.caller.app),
            (rejection.caller.customer.as_deref(), tags.as_slice()),
            rejection.outcome,
            rejection
                .selection
                .as_ref()
                .map(|(alias, served)| (alias, served.as_ref())),
            None,
            None,
            rejection.caller.link.as_deref(),
        )
    });
    db.execute_many(INSERT_REQUEST, rows.collect())?;
    // Last, because a refusal gets its row above.
    db.execute_many(
        "UPDATE gateway_requests SET guardrails=?2 WHERE id=?1",
        guarded,
    )?;
    Ok(answers.into_iter().flatten().collect())
}

const INSERT_REQUEST: &str = "INSERT INTO gateway_requests (id, started_ms, app, team, member,
        outcome, route, provider, model, reserved_micros, instance, retry_of, customer, tags,
        chain, parent, path, trace, organization)
     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
     ON CONFLICT (id) DO NOTHING";

/// When each request has its turn. Those in one turn don't have callers with the same name and
/// other settings.
fn turns(asks: &[&Ask]) -> Vec<usize> {
    let mut known: HashMap<&str, Vec<&App>> = HashMap::new();
    asks.iter()
        .map(|ask| {
            // The ledger has the settings of the others.
            if ask.caller.stored {
                return 0;
            }
            let apps = known.entry(&ask.caller.name).or_default();
            let place = apps.iter().position(|app| **app == ask.caller.app);
            place.unwrap_or_else(|| {
                apps.push(&ask.caller.app);
                apps.len() - 1
            })
        })
        .collect()
}

/// Decides about requests, and writes down what came of them.
fn answer(
    db: &mut Db,
    asks: Vec<&Ask>,
    unclaimed: &BTreeSet<&String>,
    instance: &str,
    now: i64,
) -> Result<Vec<Result<Admission>>> {
    let second = now / 1000;
    let mut callers = current_callers(db, &asks, now)?;
    let (mut balances, bounds) = balances(db, &asks, &mut callers, now)?;
    let known_routes = known_routes(db, &asks, &balances)?;

    let (mut answers, mut rows, mut receipts) = (Vec::new(), Vec::new(), Vec::new());
    for (ask, bound) in asks.into_iter().zip(&bounds) {
        let Ask { id, caller, claim } = ask;
        let current = callers.get(&caller.name).and_then(Option::as_ref);
        let Some(current) = current.filter(|_| !unclaimed.contains(id)) else {
            answers.push(Ok(Admission::Revoked));
            continue;
        };
        let scopes = &bound.scopes;
        let tags = caller.all_tags();
        let labels = (caller.customer.as_deref(), tags.as_slice());
        if let Some(customer) = &bound.blocked {
            let message = format!("Customer {customer} is blocked.");
            rows.push(row(
                id,
                now,
                scopes,
                labels,
                "blocked",
                Some((&claim.alias, Some(&claim.served))),
                None,
                claim.retry_of.as_deref(),
                caller.link.as_deref(),
            ));
            answers.push(Ok(Admission::Blocked(id.clone(), message)));
            continue;
        }
        let ended = scopes.iter().find_map(|scope| match scope {
            Scope::Chain(fence) if claim.retry_of.is_none() => {
                // The call of the agent itself is there too, but isn't one that it made.
                let own = i64::from(fence.agent.is_some());
                let steps = (i64::from(balances.get(scope)?.steps) - own).max(0);
                let most = fence.most_calls.filter(|most| steps >= i64::from(*most))?;
                Some(format!(
                    "{} has made {steps} calls, and {most} is its limit. This stops agents that \
                     call each other without end.",
                    fence.subject()
                ))
            }
            _ => None,
        });
        if let Some(message) = ended {
            rows.push(row(
                id,
                now,
                scopes,
                labels,
                "chain_limit",
                Some((&claim.alias, Some(&claim.served))),
                None,
                None,
                caller.link.as_deref(),
            ));
            answers.push(Ok(Admission::Stopped(id.clone(), message)));
            continue;
        }
        let mine: Vec<(&Scope, &Balance)> = scopes
            .iter()
            .filter_map(|scope| Some((scope, balances.get(scope)?)))
            .collect();
        let first_attempt = claim.retry_of.is_none();
        // A fallback is the first request to its own route.
        let first_on_route = first_attempt || !known_routes.contains(id);
        let counts = |scope: &Scope| match scope.is_about_models() {
            true => first_on_route,
            false => first_attempt,
        };
        let is_tool = claim.served.is_tool();
        let is_agent = claim.served.is_agent();
        // Agents work through other requests, which mustn't wait for a message to end.
        let is_begun = !is_tool && (caller.link.as_ref()).is_none_or(|link| link.parent.is_none());
        // How many run at once matters for every attempt, and the rest only for the first.
        let limited = mine.iter().find_map(|(scope, balance)| {
            let about_models = scope.is_about_models();
            let running = [
                (!is_agent || about_models).then_some(balance.totals.open_requests),
                (is_begun && !about_models).then_some(balance.totals.begun),
            ];
            let running = running.into_iter().flatten().max();
            Some((*scope, balance.reached(is_tool, counts(scope), running)?))
        });
        // The tightest budget decides, and it's the one a denial reports.
        let budgets: Vec<_> = mine
            .iter()
            .flat_map(|(scope, balance)| {
                balance
                    .totals
                    .budgets(&balance.limits)
                    .map(move |(period, budget, spent)| {
                        (*scope, &balance.totals, period, budget, spent)
                    })
            })
            .collect();
        let tightest = budgets
            .iter()
            .min_by_key(|(_, totals, _, budget, spent)| totals.remaining(*budget, *spent));
        // A key that a member made or gave more than an admin did lives off its team or user.
        let covered = budgets.iter().any(|(scope, ..)| match scope {
            Scope::Team(_) | Scope::Organization(_) | Scope::User(_) => true,
            Scope::Everything => current.within_grant,
            Scope::Key(_) => current.within_grant && current.has_grant,
            // These only narrow what others may spend.
            _ => false,
        });
        // Whoever has the key can't lift the budgets that an admin set beside this.
        let covered = covered || current.no_budget && current.within_grant;
        let mut reserve = claim.reserve;
        let mut exhausted = tightest
            .filter(|(_, totals, _, budget, spent)| !totals.fits(*budget, *spent, claim.reserve));
        // Whether it would fit if nobody else held anything.
        let is_held = |amount: i64| {
            budgets.iter().all(|(_, _, _, budget, spent)| {
                i128::from(*budget) - i128::from(*spent) >= i128::from(amount)
            })
        };
        let least = claim.least.filter(|least| *least < claim.reserve);
        if let (Some((_, totals, _, budget, spent)), Some(least)) = (exhausted, least) {
            let left = i64::try_from(totals.remaining(*budget, *spent)).unwrap_or(0);
            // Waiting for the others gives a better answer, unless the wait is over.
            if left >= least && (claim.record_shortfall || !is_held(claim.reserve)) {
                (reserve, exhausted) = (left, None);
            }
        }
        let (answer, outcome) = if let Some((scope, (limit, most))) = &limited {
            let mut message = format!("{} has reached its {limit} limit", scope.owner());
            // As with budgets, what holds for everyone isn't every app's business.
            if !scope.is_shared() {
                message += &format!(" of {most}");
            }
            message += match limit.ends_with("minute") {
                true => ". It counts the last 60 seconds.",
                false => ". Try again when another request has ended.",
            };
            if scope.is_about_models() && !claim.record_shortfall {
                // Another route may still take the request.
                answers.push(Ok(Admission::OverBudget(id.clone(), message, None)));
                continue;
            }
            (Admission::RateLimited(id.clone(), message), "rate_limited")
        } else if let Some((scope, totals, period, budget, spent)) = exhausted {
            let mut message = format!(
                "{} cannot cover the request and its outstanding reservations.",
                scope.budget(period)
            );
            // What the whole gateway spends isn't every app's business.
            if !scope.is_shared() {
                message += &format!(
                    " It could cost up to {}, and {} of {} is left.",
                    short_usd(claim.reserve),
                    short_usd(
                        i64::try_from(totals.remaining(*budget, *spent).max(0)).unwrap_or(i64::MAX)
                    ),
                    short_usd(*budget)
                );
                {
                    message += claim.served.advice;
                }
            }
            let budget = Some(((*scope).clone(), *period));
            let answer = Admission::OverBudget(id.clone(), message, budget);
            if !claim.record_shortfall {
                // What agents hold comes back when they are done, and they may be waiting for this.
                let agents = match caller
                    .link
                    .as_ref()
                    .is_some_and(|link| link.parent.is_some())
                {
                    true => held_by_agents(db, &caller.name)?,
                    false => 0,
                };
                let is_held = is_held(least.unwrap_or(claim.reserve).saturating_add(agents));
                answers.push(Ok(match answer {
                    Admission::OverBudget(id, message, _) if is_held => {
                        Admission::Held(id, message)
                    }
                    answer => answer,
                }));
                continue;
            }
            (answer, "over_budget")
        } else if !covered && claim.reserve > 0 {
            // The team's or user's budget that the key relied on was removed.
            let message = if budgets.is_empty() {
                "This key has no budget, and neither does its team, its user or the gateway. Give \
                 one of them a budget."
            } else {
                "This key's team or user no longer has a budget, and the key's own was not set by \
                 an admin. Ask an admin to give one of them a budget."
            }
            .to_owned();
            (
                Admission::OverBudget(id.clone(), message, None),
                "over_budget",
            )
        } else {
            let grant = Grant {
                id: id.clone(),
                app: caller.name.clone(),
                reserve,
                counts_for: mine
                    .iter()
                    .filter(|(_, balance)| balance.limits.tokens_per_minute.is_some())
                    .map(|(scope, _)| (*scope).clone())
                    .collect(),
                room: room(&mine, first_attempt),
            };
            (Admission::Accepted(grant), "pending")
        };
        let accepted = outcome == "pending";
        rows.push(row(
            id,
            now,
            scopes,
            labels,
            outcome,
            Some((&claim.alias, Some(&claim.served))),
            accepted.then_some((reserve, instance)),
            claim.retry_of.as_deref(),
            caller.link.as_deref(),
        ));
        if let Some((scope, totals, period, budget, spent)) =
            tightest.filter(|_| !accepted && (covered || limited.is_some()))
        {
            // A rate limit can belong to someone else than the tightest budget.
            let rate_scope = limited.as_ref().map_or(*scope, |(scope, _)| *scope);
            let calls = balances.get(rate_scope);
            let named = |scope: &Scope| (!matches!(scope, Scope::Key(_))).then(|| scope.code());
            let receipt = AdmissionReceipt {
                schema: "relayorb.admission.v1",
                outcome,
                scope: named(scope),
                rate_scope: Some(rate_scope)
                    .filter(|rate_scope| rate_scope != scope)
                    .map(Scope::code),
                limit: limited
                    .as_ref()
                    .map(|(_, (limit, _))| *limit)
                    .filter(|limit| *limit != REQUESTS_PER_MINUTE),
                requests_per_minute: calls.and_then(|balance| balance.limits.requests_per_minute),
                requests_in_window: calls.map_or(0, |balance| balance.calls),
                budget_micros: budget.to_string(),
                spent_micros: spent.to_string(),
                held_micros: totals.held_micros.to_string(),
                required_micros: claim.reserve.to_string(),
                period: Some(*period).filter(|period| *period != "lifetime"),
                other_budgets: budgets
                    .iter()
                    .filter(|(other, _, name, ..)| (other, name) != (scope, period))
                    .map(|(other, totals, period, budget, spent)| ReceiptBudget {
                        scope: named(other),
                        held_micros: (other != scope).then(|| totals.held_micros.to_string()),
                        period,
                        budget_micros: budget.to_string(),
                        spent_micros: spent.to_string(),
                    })
                    .collect(),
            };
            receipts.push(args![id, serde_json::to_string(&receipt)?]);
        }
        if accepted {
            for scope in scopes {
                if matches!(scope, Scope::Chain(_)) {
                    continue;
                }
                if let Some(balance) = balances.get_mut(scope) {
                    balance.totals.held_micros =
                        balance.totals.held_micros.saturating_add(claim.reserve);
                    if is_tool {
                        balance.tool_calls += 1;
                        balance.new_tool_calls += 1;
                        continue;
                    }
                    if !is_agent || scope.is_about_models() {
                        balance.totals.open_requests += 1;
                    }
                    if is_begun && !scope.is_about_models() {
                        balance.totals.begun += 1;
                    }
                    if counts(scope) {
                        balance.calls += 1;
                        balance.new_calls += 1;
                    }
                }
            }
            if let Some(link) = &caller.link {
                // Also the parts of the chain that only others in this batch asked about.
                for (scope, balance) in &mut balances {
                    let Scope::Chain(fence) = scope else { continue };
                    if fence.holds(link) {
                        let held = &mut balance.totals.held_micros;
                        *held = held.saturating_add(claim.reserve);
                        balance.steps += u32::from(first_attempt);
                    }
                }
            }
        }
        answers.push(Ok(answer));
    }
    db.execute_many(INSERT_REQUEST, rows)?;
    db.execute_many(
        "INSERT INTO gateway_admission_receipts (request_id, receipt) VALUES (?1, ?2)
         ON CONFLICT DO NOTHING",
        receipts,
    )?;
    let calls = balances
        .iter()
        .filter(|(_, balance)| balance.limits.requests_per_minute.is_some())
        .map(|(scope, balance)| (scope.code(), balance.new_calls, 0));
    let tool_calls = balances
        .iter()
        .filter(|(_, balance)| balance.limits.tool_calls_per_minute.is_some())
        .map(|(scope, balance)| (tool_window(scope), balance.new_tool_calls, 0));
    count(db, second, calls.chain(tool_calls))?;
    Ok(answers)
}

/// Adds requests and tokens to the scopes' sliding windows.
fn count(db: &mut Db, second: i64, used: impl Iterator<Item = (String, u32, u64)>) -> Result<()> {
    db.execute_many(
        "INSERT INTO gateway_minutes AS minutes VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (scope, second) DO UPDATE SET calls = minutes.calls + excluded.calls,
            tokens = minutes.tokens + excluded.tokens",
        used.filter(|(_, calls, tokens)| *calls > 0 || *tokens > 0)
            .map(|(scope, calls, tokens)| args![scope, second, calls, tokens])
            .collect(),
    )?;
    Ok(())
}

const REQUESTS_PER_MINUTE: &str = "requests-per-minute";

impl Balance {
    /// The rate limit that leaves no room for another request.
    fn reached(
        &self,
        is_tool: bool,
        is_first: bool,
        running: Option<u32>,
    ) -> Option<(&'static str, u64)> {
        if is_tool {
            let most = self.limits.tool_calls_per_minute?;
            return (self.tool_calls >= most).then_some(("tool-calls-per-minute", most.into()));
        }
        let Limits {
            requests_per_minute,
            tokens_per_minute,
            parallel_requests,
            ..
        } = self.limits;
        let calls = requests_per_minute.filter(|most| is_first && self.calls >= *most);
        let tokens = tokens_per_minute.filter(|most| is_first && self.tokens >= *most);
        let open = parallel_requests.filter(|most| running.is_some_and(|open| open >= *most));
        calls
            .map(|most| (REQUESTS_PER_MINUTE, most.into()))
            .or(tokens.map(|most| ("tokens-per-minute", most)))
            .or(open.map(|most| ("parallel requests", most.into())))
    }
}

/// The route that each retry's request went to first. Only limits on models ask for it.
/// The retries whose request has been at the same route before.
fn known_routes(
    db: &mut Db,
    asks: &[&Ask],
    balances: &BTreeMap<Scope, Balance>,
) -> Result<BTreeSet<String>> {
    let matters = balances.iter().any(|(scope, balance)| {
        let limits = &balance.limits;
        scope.is_about_models()
            && (limits.requests_per_minute.is_some()
                || limits.tokens_per_minute.is_some()
                || limits.parallel_requests.is_some())
    });
    let retries: Vec<(&&Ask, &String)> = asks
        .iter()
        .filter(|_| matters)
        .filter_map(|ask| Some((ask, ask.claim.retry_of.as_ref()?)))
        .collect();
    let found = db.query_many(
        "SELECT 1 FROM gateway_requests WHERE id=?1 AND route=?2
         UNION ALL SELECT 1 FROM gateway_requests WHERE retry_of=?1 AND route=?2
            AND outcome NOT IN ('rate_limited','over_budget','blocked')",
        retries
            .iter()
            .map(|(ask, first)| args![*first, &ask.claim.alias])
            .collect(),
    )?;
    let known = retries.into_iter().zip(found);
    Ok(known
        .filter(|(_, rows)| !rows.is_empty())
        .map(|((ask, _), _)| ask.id.clone())
        .collect())
}

/// What the tightest limits per minute leave once this request has begun.
fn room(mine: &[(&Scope, &Balance)], counts: bool) -> Headroom {
    let tightest =
        |all: &mut dyn Iterator<Item = (u64, u64)>| all.min_by_key(|(limit, left)| (*left, *limit));
    Headroom {
        requests: tightest(&mut mine.iter().filter_map(|(_, balance)| {
            let limit = balance.limits.requests_per_minute?;
            let used = balance.calls + u32::from(counts);
            Some((limit.into(), limit.saturating_sub(used).into()))
        })),
        tokens: tightest(&mut mine.iter().filter_map(|(_, balance)| {
            let limit = balance.limits.tokens_per_minute?;
            Some((limit, limit.saturating_sub(balance.tokens)))
        })),
    }
}

#[allow(clippy::too_many_arguments)]
fn row(
    id: &str,
    now: i64,
    // The key, and the team and user whose budgets were checked, which are the ones that pay.
    scopes: &[Scope],
    (customer, tags): (Option<&str>, &[String]),
    outcome: &str,
    selection: Option<(&String, Option<&Served>)>,
    held: Option<(i64, &str)>,
    retry_of: Option<&str>,
    link: Option<&Link>,
) -> Args {
    let (mut key, mut team, mut user, mut organization) = (None, None, None, None);
    for scope in scopes {
        match scope {
            Scope::Key(name) => key = Some(name.clone()),
            Scope::Team(name) => team = Some(name.clone()),
            Scope::Organization(name) => organization = Some(name.clone()),
            Scope::User(name) => user = Some(name.clone()),
            _ => {}
        }
    }
    // Only text goes in, so this can't fail.
    let tags = (!tags.is_empty()).then(|| serde_json::to_string(tags).unwrap_or_default());
    args![
        id,
        now,
        key,
        team,
        user,
        outcome,
        selection.map(|(alias, _)| alias),
        selection.and_then(|(_, served)| Some(served?.provider)),
        selection.and_then(|(_, served)| Some(&served?.model)),
        held.map(|(reserve, _)| reserve),
        held.map(|(_, instance)| instance),
        retry_of,
        customer,
        tags,
        link.map(|link| &link.chain),
        link.and_then(|link| link.parent.clone()),
        link.map(|link| &link.path),
        link.filter(|link| link.trace != a2a::chain::trace_of(&link.chain))
            .map(|link| &link.trace),
        organization,
    ]
}

/// The part of the settings of a user, a team, a customer, a tag or the gateway that decides about
/// requests.
#[derive(Default, Deserialize)]
#[serde(default)]
struct GroupLimits {
    limits: Limits,
    disabled: bool,
    blocked: bool,
    per_model: BTreeMap<String, Limits>,
    per_provider: BTreeMap<String, Limits>,
    per_customer: Limits,
    per_member: Limits,
    members: BTreeMap<String, Limits>,
    /// Of a team.
    organization: Option<String>,
}

/// What a request has to fit.
#[derive(Default)]
struct Bound {
    scopes: Vec<Scope>,
    /// The customer it's for, if that one is blocked.
    blocked: Option<String>,
}

/// A key's settings as they are now.
struct Current {
    limits: Limits,
    per_model: BTreeMap<String, Limits>,
    /// Every scope that its requests must fit.
    scopes: Vec<Scope>,
    /// Whether its own budgets are no more than what an admin gave it.
    within_grant: bool,
    /// Whether an admin gave it a budget of its own.
    has_grant: bool,
    /// Whether an admin lets it work without any budget.
    no_budget: bool,
}

/// Each key as it is now. None if it stopped working.
type Callers = BTreeMap<String, Option<Current>>;

fn current_callers(db: &mut Db, asks: &[&Ask], now: i64) -> Result<Callers> {
    let mut callers = Callers::new();
    let mut stored = Vec::new();
    for caller in asks.iter().map(|ask| &ask.caller) {
        if callers.contains_key(&caller.name) {
            continue;
        }
        callers.insert(
            caller.name.clone(),
            Some(Current {
                limits: caller.app.limits(),
                per_model: caller.app.per_model.clone(),
                scopes: scopes(&caller.name, &caller.app),
                within_grant: true,
                has_grant: true,
                no_budget: caller.app.no_budget,
            }),
        );
        if caller.stored {
            stored.push(caller.name.clone());
        }
    }
    let found = db.query_many(
        "SELECT settings, granted FROM gateway_keys WHERE name=?1 AND revoked_ms IS NULL
         AND (expires_ms IS NULL OR expires_ms > ?2)",
        stored.iter().map(|name| args![name, now]).collect(),
    )?;
    for (name, rows) in stored.into_iter().zip(found) {
        let current = rows.first().and_then(|row| {
            let app: App = serde_json::from_str(&row.get::<String>(0).ok()?).ok()?;
            if app.blocked {
                return None;
            }
            let limits = app.limits();
            let (within_grant, has_grant) = match row.get::<Option<String>>(1).ok()? {
                Some(granted) => keys::compare(&granted, &limits).ok()?,
                // An older gateway on the same ledger made this key.
                None => (true, true),
            };
            Some(Current {
                scopes: scopes(&name, &app),
                limits,
                per_model: app.per_model,
                within_grant,
                has_grant,
                no_budget: app.no_budget,
            })
        });
        callers.insert(name, current);
    }
    Ok(callers)
}

pub fn scopes(name: &str, app: &App) -> Vec<Scope> {
    let mut scopes = vec![Scope::Key(name.to_owned())];
    scopes.extend(app.user.clone().map(Scope::User));
    scopes.extend(app.team.clone().map(Scope::Team));
    scopes.push(Scope::Everything);
    scopes
}

/// Reads the limits of these. The keys of those that go to `stopped` don't work.
fn read_rules(
    db: &mut Db,
    groups: BTreeSet<Scope>,
    rules: &mut BTreeMap<Scope, GroupLimits>,
    stopped: &mut BTreeSet<Scope>,
) -> Result<()> {
    let settings = db.query_many(
        "SELECT settings FROM gateway_groups WHERE kind=?1 AND name=?2 AND removed_ms IS NULL",
        groups
            .iter()
            .filter_map(Scope::group)
            .map(|(kind, name)| args![kind, name])
            .collect(),
    )?;
    for (scope, rows) in groups.into_iter().zip(settings) {
        let found: Option<GroupLimits> = rows
            .first()
            .map(|row| anyhow::Ok(serde_json::from_str(&row.get::<String>(0)?)?))
            .transpose()
            .with_context(|| format!("read the limits of {}", scope.code()))?;
        match found {
            Some(group) if !group.disabled => {
                rules.insert(scope, group);
            }
            None if !matches!(
                scope,
                Scope::User(_) | Scope::Team(_) | Scope::Organization(_)
            ) => {}
            _ => {
                stopped.insert(scope);
            }
        }
    }
    Ok(())
}

/// The scopes of each request, and the balances of those that have limits.
fn balances(
    db: &mut Db,
    asks: &[&Ask],
    callers: &mut Callers,
    now: i64,
) -> Result<(BTreeMap<Scope, Balance>, Vec<Bound>)> {
    let second = now / 1000;
    let labels = |ask: &&Ask| {
        let customer = ask.caller.customer.clone().map(Scope::Customer);
        let tags = ask.caller.all_tags().into_iter().map(Scope::Tag);
        customer.into_iter().chain(tags)
    };
    let groups: BTreeSet<Scope> = callers
        .values()
        .flatten()
        .flat_map(|caller| caller.scopes.iter().cloned())
        .chain(asks.iter().flat_map(labels))
        .filter(|scope| scope.group().is_some())
        .collect();
    let mut rules: BTreeMap<Scope, GroupLimits> = BTreeMap::new();
    let mut stopped = BTreeSet::new();
    read_rules(db, groups, &mut rules, &mut stopped)?;
    // The team says which organization it's in.
    let mut above = BTreeSet::new();
    for caller in callers.values_mut().flatten() {
        let mut teams = caller.scopes.iter();
        let team = teams.position(|scope| matches!(scope, Scope::Team(_)));
        let found = team.and_then(|team| {
            let rules = rules.get(&caller.scopes[team])?;
            Some((team, Scope::Organization(rules.organization.clone()?)))
        });
        if let Some((team, scope)) = found {
            above.insert(scope.clone());
            caller.scopes.insert(team + 1, scope);
        }
    }
    read_rules(db, above, &mut rules, &mut stopped)?;
    // The keys of a user or team that is gone or disabled don't work.
    for caller in callers.values_mut() {
        if caller
            .as_ref()
            .is_some_and(|caller| caller.scopes.iter().any(|scope| stopped.contains(scope)))
        {
            *caller = None;
        }
    }
    let mut limits: BTreeMap<Scope, Limits> = BTreeMap::new();
    let bounds: Vec<Bound> = asks
        .iter()
        .map(|ask| {
            let current = callers.get(&ask.caller.name).and_then(Option::as_ref);
            current.map_or_else(Bound::default, |current| {
                bound(ask, current, &rules, &mut limits)
            })
        })
        .collect();
    let names = asks.last().map(|ask| ask.caller.names.clone());
    let names = names.unwrap_or_default();
    let tools = asks.iter().any(|ask| ask.claim.served.is_tool());
    // Balances matter only where something limits them.
    limits.retain(|_, limits| limits.any());
    let wanted: Vec<Scope> = limits.keys().cloned().collect();
    let totals = totals_with(db, &wanted, &names, now)?;
    let windows = db.query_many(
        "SELECT CAST(COALESCE(SUM(calls),0) AS BIGINT), CAST(COALESCE(SUM(tokens),0) AS BIGINT)
         FROM gateway_minutes WHERE scope=?1 AND second > ?2",
        wanted
            .iter()
            .map(|scope| args![scope.code(), second - 60])
            .collect(),
    )?;
    let mut tool_calls = BTreeMap::new();
    let limited = |scope: &&Scope| {
        let limits = limits.get(scope);
        tools && limits.is_some_and(|limits| limits.tool_calls_per_minute.is_some())
    };
    for scope in wanted.iter().filter(limited) {
        let used: u32 = db
            .query_one(
                "SELECT CAST(COALESCE(SUM(calls),0) AS BIGINT) FROM gateway_minutes
                 WHERE scope=?1 AND second > ?2",
                args![tool_window(scope), second - 60],
            )?
            .get(0)?;
        tool_calls.insert(scope.clone(), used);
    }
    let mut balances: BTreeMap<Scope, Balance> = wanted
        .into_iter()
        .zip(totals)
        .zip(windows)
        .map(|((scope, totals), window)| {
            let window = window.first().context("the ledger returned no row")?;
            let balance = Balance {
                limits: limits.remove(&scope).unwrap_or_default(),
                totals,
                calls: window.get(0)?,
                tokens: window.get(1)?,
                new_calls: 0,
                tool_calls: tool_calls.remove(&scope).unwrap_or(0),
                new_tool_calls: 0,
                steps: 0,
            };
            Ok((scope, balance))
        })
        .collect::<Result<_>>()?;
    let chains: BTreeSet<&Scope> = bounds
        .iter()
        .flat_map(|bound| &bound.scopes)
        .filter(|scope| matches!(scope, Scope::Chain(_)))
        .collect();
    for scope in chains {
        let Scope::Chain(fence) = scope else { continue };
        let (spent, held, steps) = a2a::store::so_far(db, fence)?;
        let balance = Balance {
            limits: Limits {
                budget_micros: fence.most_micros,
                ..Limits::default()
            },
            totals: Totals {
                spent_micros: spent,
                held_micros: held,
                ..Totals::default()
            },
            calls: 0,
            tokens: 0,
            new_calls: 0,
            tool_calls: 0,
            new_tool_calls: 0,
            steps,
        };
        balances.insert(scope.clone(), balance);
    }
    Ok((balances, bounds))
}

/// What the calls of agents hold that are under way for a key.
fn held_by_agents(db: &mut Db, key: &str) -> Result<i64> {
    db.query_one(
        "SELECT CAST(COALESCE(SUM(reserved_micros),0) AS BIGINT) FROM gateway_requests
         WHERE app=?1 AND outcome IN ('pending','unresolved') AND provider='a2a'",
        args![key],
    )?
    .get(0)
}

/// Everything that a request has to fit, whose limits go into `limits`.
fn bound(
    ask: &Ask,
    current: &Current,
    rules: &BTreeMap<Scope, GroupLimits>,
    limits: &mut BTreeMap<Scope, Limits>,
) -> Bound {
    let mut bound = Bound {
        scopes: current.scopes.clone(),
        blocked: None,
    };
    let mut also = |scope: Scope, its: &Limits| {
        if its.any() {
            limits.insert(scope.clone(), its.clone());
            bound.scopes.push(scope);
        }
    };
    let (alias, served) = (&ask.claim.alias, &ask.claim.served);
    let (mut team, mut user) = (None, None);
    let mut own = Vec::new();
    for scope in &current.scopes {
        let (its, per_model) = match (scope, rules.get(scope)) {
            (Scope::Key(_), _) => (&current.limits, &current.per_model),
            (_, Some(group)) => (&group.limits, &group.per_model),
            (_, None) => continue,
        };
        own.push((scope.clone(), its.clone()));
        match scope {
            Scope::Team(name) => team = Some((name, rules.get(scope))),
            Scope::User(name) => user = Some(name),
            _ => {}
        }
        let covering = per_model
            .iter()
            .filter(|(name, _)| !served.is_tool() && ask.caller.names.covers(name, alias));
        for (name, its) in covering {
            also(Scope::Model(Box::new(scope.clone()), name.clone()), its);
        }
    }
    if let (Some((team, Some(rules))), Some(user)) = (team, user) {
        let its = rules.members.get(user).unwrap_or(&rules.per_member);
        also(Scope::Member(team.clone(), user.clone()), its);
    }
    let whole = rules.get(&Scope::Everything);
    if let Some(its) = whole.and_then(|whole| whole.per_provider.get(served.provider)) {
        also(Scope::Provider(served.provider.to_owned()), its);
    }
    let mut blocked = None;
    if let Some(name) = &ask.caller.customer {
        let scope = Scope::Customer(name.clone());
        // A customer with limits of its own doesn't have the usual ones.
        let own = rules.get(&scope);
        blocked = own.filter(|own| own.blocked).map(|_| name.clone());
        let its = own.map(|own| &own.limits).filter(|own| own.any());
        if let Some(its) = its.or(whole.map(|whole| &whole.per_customer)) {
            also(scope, its);
        }
    }
    for tag in ask.caller.all_tags() {
        let scope = Scope::Tag(tag);
        if let Some(group) = rules.get(&scope) {
            also(scope, &group.limits);
        }
    }
    if let Some((name, its)) = &ask.caller.shared_limits {
        let scope = Scope::Model(Box::new(Scope::Everything), name.clone());
        let its = match limits.get(&scope) {
            Some(other) => its.tighter(other),
            None => its.clone(),
        };
        if its.any() && !bound.scopes.contains(&scope) {
            bound.scopes.push(scope.clone());
        }
        limits.insert(scope, its);
    }
    limits.extend(own);
    let fences = ask.caller.link.iter().flat_map(|link| &link.fences);
    bound.scopes.extend(fences.cloned().map(Scope::Chain));
    bound.blocked = blocked;
    bound
}

/// The first day of the month that a day belongs to. Days count from 1970-01-01.
pub fn month_start(day: i64) -> i64 {
    // Counts years from March, so that a leap day comes last.
    let shifted = day + 719_468;
    let era_day = shifted.rem_euclid(146_097);
    let year = (era_day - era_day / 1_460 + era_day / 36_524 - era_day / 146_096) / 365;
    let year_day = era_day - (365 * year + year / 4 - year / 100);
    let month = (5 * year_day + 2) / 153;
    day - (year_day - (153 * month + 2) / 5)
}

/// Mondays start a week, and 1970-01-01 was a Thursday.
pub fn week_start(day: i64) -> i64 {
    day - (day + 3).rem_euclid(7)
}

/// What each scope has spent and reserved, in the periods that `now` is in.
pub fn totals(db: &mut Db, scopes: &[Scope], now: i64) -> Result<Vec<Totals>> {
    totals_with(db, scopes, &Names::default(), now)
}

/// The sums of one table for the last periods, where `?1` names the scope.
fn sums(table: &str, column: &str, more: &str) -> String {
    format!(
        "SELECT CAST(COALESCE(SUM(spent_micros),0) AS BIGINT),
            CAST(COALESCE(SUM(CASE WHEN day=?2 THEN spent_micros END),0) AS BIGINT),
            CAST(COALESCE(SUM(CASE WHEN day>=?3 THEN spent_micros END),0) AS BIGINT),
            CAST(COALESCE(SUM(CASE WHEN day>=?4 THEN spent_micros END),0) AS BIGINT){more}
         FROM {table} WHERE {column}=?1"
    )
}

fn four(row: &Row) -> Result<[i64; 4]> {
    Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?])
}

/// Where the spending of a scope is added up. None for a model, whose routes are added up here.
fn source(scope: &Scope) -> Option<(&'static str, &'static str, String)> {
    Some(match scope {
        Scope::Key(name) => ("gateway_spend", "app", name.clone()),
        Scope::User(_) | Scope::Team(_) | Scope::Everything => {
            ("gateway_group_spend", "scope", scope.code())
        }
        Scope::Member(..) | Scope::Provider(_) => ("gateway_scope_spend", "scope", scope.code()),
        Scope::Customer(_) | Scope::Tag(_) | Scope::Organization(_) => {
            ("gateway_label_usage", "label", scope.code())
        }
        Scope::Model(..) | Scope::Chain(_) => return None,
    })
}

/// What a scope had spent when an admin set its spending back: the day, then the sums for its
/// whole life, that day, that week and that month.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Reset(i64, [i64; 4]);

impl Reset {
    /// What was spent since. The history itself stays as it is.
    fn since(self, spent: [i64; 4], today: i64) -> [i64; 4] {
        let Self(day, before) = self;
        let applies = [
            true,
            day == today,
            day >= week_start(today),
            day >= month_start(today),
        ];
        std::array::from_fn(|period| {
            spent[period].saturating_sub(if applies[period] { before[period] } else { 0 })
        })
    }
}

/// An open request, or several that are alike.
struct Open {
    app: String,
    team: Option<String>,
    organization: Option<String>,
    member: Option<String>,
    provider: Option<String>,
    route: String,
    customer: Option<String>,
    tags: Vec<String>,
    held: i64,
    running: u32,
    /// Calls of agents.
    agents: u32,
    /// Those of both that no agent asked for.
    begun: u32,
}

impl Open {
    fn all(db: &mut Db) -> Result<Vec<Self>> {
        db.query(
            "SELECT app, team, member, provider, COALESCE(route,''), customer, tags,
                CAST(COALESCE(SUM(reserved_micros),0) AS BIGINT),
                COUNT(CASE WHEN outcome='pending' AND COALESCE(provider,'') NOT IN ('mcp','a2a')
                    THEN 1 END),
                COUNT(CASE WHEN outcome='pending' AND provider='a2a' THEN 1 END),
                COUNT(CASE WHEN outcome='pending' AND parent IS NULL
                    AND COALESCE(provider,'')<>'mcp' THEN 1 END), organization
             FROM gateway_requests WHERE outcome IN ('pending','unresolved')
             GROUP BY app, team, member, provider, route, customer, tags, organization",
            args![],
        )?
        .iter()
        .map(|row| {
            Ok(Self {
                app: row.get(0)?,
                team: row.get(1)?,
                member: row.get(2)?,
                provider: row.get(3)?,
                route: row.get(4)?,
                customer: row.get(5)?,
                tags: labels(row.get(6)?)?,
                held: row.get(7)?,
                running: row.get(8)?,
                agents: row.get(9)?,
                begun: row.get(10)?,
                organization: row.get(11)?,
            })
        })
        .collect()
    }

    fn is_in(&self, scope: &Scope, names: &Names) -> bool {
        let same = |found: &Option<String>, name: &String| found.as_ref() == Some(name);
        match scope {
            Scope::Key(name) => self.app == *name,
            Scope::User(name) => same(&self.member, name),
            Scope::Team(name) => same(&self.team, name),
            Scope::Organization(name) => same(&self.organization, name),
            Scope::Everything => true,
            Scope::Member(team, user) => same(&self.team, team) && same(&self.member, user),
            Scope::Provider(name) => same(&self.provider, name),
            Scope::Customer(name) => same(&self.customer, name),
            Scope::Tag(name) => self.tags.contains(name),
            // Only a reservation asks about chains, and it adds them up itself.
            Scope::Chain(_) => false,
            Scope::Model(of, name) => {
                // An MCP server can have the name of a route.
                self.provider.as_deref() != Some(TOOLS)
                    && self.is_in(of, names)
                    && names.covers(name, &self.route)
            }
        }
    }
}

/// Tags as the ledger holds them.
fn labels(stored: Option<String>) -> Result<Vec<String>> {
    Ok(stored.map_or(Ok(Vec::new()), |stored| serde_json::from_str(&stored))?)
}

/// Like `totals`. `names` says what is in the pools and groups that limits on models name.
pub fn totals_with(db: &mut Db, scopes: &[Scope], names: &Names, now: i64) -> Result<Vec<Totals>> {
    let today = now / DAY_MS;
    let mut found = vec![Totals::default(); scopes.len()];
    let periods = |name: String| args![name, today, week_start(today), month_start(today)];
    for (table, column) in [
        ("gateway_spend", "app"),
        ("gateway_group_spend", "scope"),
        ("gateway_scope_spend", "scope"),
        ("gateway_label_usage", "label"),
    ] {
        let (mut places, mut spenders) = (Vec::new(), Vec::new());
        for (place, scope) in scopes.iter().enumerate() {
            if let Some((_, _, name)) = source(scope).filter(|(its, ..)| *its == table) {
                places.push(place);
                let mut args = periods(name);
                args.push(scope.code().into());
                spenders.push(args);
            }
        }
        let reset = ", (SELECT sums FROM gateway_resets WHERE scope=?5 AND route='')";
        let spent = db.query_many(&sums(table, column, reset), spenders)?;
        for (place, rows) in places.into_iter().zip(&spent) {
            let row = rows.first().context("the ledger returned no row")?;
            let mut spent = four(row)?;
            if let Some(reset) = row.get::<Option<String>>(4)? {
                spent = serde_json::from_str::<Reset>(&reset)?.since(spent, today);
            }
            found[place].set_spent(spent);
        }
    }
    add_models(db, scopes, names, today, &mut found)?;
    for (kind, owner) in [
        ("key", "app=?1 AND"),
        ("user", "member=?1 AND"),
        ("team", "team=?1 AND"),
        ("all", ""),
    ] {
        let (mut places, mut holders) = (Vec::new(), Vec::new());
        for (place, scope) in scopes.iter().enumerate() {
            let (this, args) = match scope {
                Scope::Key(name) => ("key", args![name]),
                Scope::User(name) => ("user", args![name]),
                Scope::Team(name) => ("team", args![name]),
                Scope::Everything => ("all", args![]),
                _ => continue,
            };
            if this == kind {
                places.push(place);
                holders.push(args);
            }
        }
        // The condition has to match the partial indexes, or this reads the whole history.
        let held = db.query_many(
            &format!(
                "SELECT CAST(COALESCE(SUM(reserved_micros),0) AS BIGINT),
                    COUNT(CASE WHEN outcome='pending'
                        AND COALESCE(provider,'') NOT IN ('mcp','a2a') THEN 1 END),
                    COUNT(CASE WHEN outcome='pending' AND parent IS NULL
                        AND COALESCE(provider,'')<>'mcp' THEN 1 END)
                 FROM gateway_requests WHERE {owner} outcome IN ('pending','unresolved')"
            ),
            holders,
        )?;
        for (place, held) in places.into_iter().zip(&held) {
            let held = held.first().context("the ledger returned no row")?;
            found[place].held_micros = held.get(0)?;
            found[place].open_requests = held.get(1)?;
            found[place].begun = held.get(2)?;
        }
    }
    // The others have no index of their own. Few requests are open at any time.
    let has_index = |scope: &Scope| {
        matches!(
            scope,
            Scope::Key(_) | Scope::User(_) | Scope::Team(_) | Scope::Everything
        )
    };
    if !scopes.iter().all(has_index) {
        let open = Open::all(db)?;
        for (scope, totals) in scopes.iter().zip(&mut found) {
            for open in open
                .iter()
                .filter(|open| !has_index(scope) && open.is_in(scope, names))
            {
                totals.held_micros = totals.held_micros.saturating_add(open.held);
                totals.open_requests += open.running;
                totals.begun += open.begun;
                if scope.is_about_models() {
                    totals.open_requests += open.agents;
                }
            }
        }
    }
    Ok(found)
}

/// Adds up what the scopes that are about models spent on the routes that they cover.
fn add_models(
    db: &mut Db,
    scopes: &[Scope],
    names: &Names,
    today: i64,
    found: &mut [Totals],
) -> Result<()> {
    let owners: BTreeSet<&Scope> = scopes
        .iter()
        .filter_map(|scope| match scope {
            Scope::Model(of, _) => Some(&**of),
            _ => None,
        })
        .collect();
    let codes: Vec<String> = owners.iter().map(|owner| owner.code()).collect();
    let spent = db.query_many(
        &(sums("gateway_scope_spend", "scope", ", route") + " GROUP BY route"),
        codes
            .iter()
            .map(|code| args![code, today, week_start(today), month_start(today)])
            .collect(),
    )?;
    let resets = db.query_many(
        "SELECT route, sums FROM gateway_resets WHERE scope=?1",
        codes.iter().map(|code| args![code]).collect(),
    )?;
    let mut by_route: BTreeMap<&Scope, Vec<(String, [i64; 4])>> = BTreeMap::new();
    for ((owner, spent), resets) in owners.into_iter().zip(&spent).zip(&resets) {
        let resets: HashMap<String, Reset> = resets
            .iter()
            .map(|row| Ok((row.get(0)?, serde_json::from_str(&row.get::<String>(1)?)?)))
            .collect::<Result<_>>()?;
        let routes = spent.iter().map(|row| {
            let route: String = row.get(4)?;
            let spent = four(row)?;
            let spent = match resets.get(&route).filter(|_| !route.is_empty()) {
                Some(reset) => reset.since(spent, today),
                None => spent,
            };
            Ok((route, spent))
        });
        by_route.insert(owner, routes.collect::<Result<_>>()?);
    }
    for (scope, totals) in scopes.iter().zip(found) {
        let Scope::Model(of, name) = scope else {
            continue;
        };
        let mut sum = [0_i64; 4];
        for (route, spent) in by_route.get(&**of).into_iter().flatten() {
            if names.covers(name, route) {
                for (sum, spent) in sum.iter_mut().zip(spent) {
                    *sum = sum.saturating_add(*spent);
                }
            }
        }
        totals.set_spent(sum);
    }
    Ok(())
}

impl Ledger {
    /// Starts counting a scope's spending from zero again. The requests and the usage reports stay
    /// as they are. What runs now counts once it's done.
    pub fn reset_spending(&self, actor: &Actor, scope: Scope) -> Result<()> {
        ensure!(actor.is_admin(), "only an admin can set spending back");
        self.write_as(actor, move |db, actor| {
            let today = now_ms() / DAY_MS;
            let (table, column, name) =
                source(&scope).context("set back the spending of its key, team or user instead")?;
            let periods = |name: String| args![name, today, week_start(today), month_start(today)];
            let before = totals(db, std::slice::from_ref(&scope), now_ms())?.swap_remove(0);
            let whole = four(&db.query_one(&sums(table, column, ""), periods(name))?)?;
            let mut resets = vec![(String::new(), whole)];
            // Its limits on single models start again as well.
            for row in db.query(
                &(sums("gateway_scope_spend", "scope", ", route")
                    + " AND route<>'' GROUP BY route"),
                periods(scope.code()),
            )? {
                resets.push((row.get(4)?, four(&row)?));
            }
            let rows = resets.into_iter().map(|(route, sums)| {
                let sums = serde_json::to_string(&Reset(today, sums))?;
                Ok(args![scope.code(), route, sums])
            });
            db.execute_many(
                "INSERT INTO gateway_resets VALUES (?1,?2,?3)
                 ON CONFLICT (scope, route) DO UPDATE SET sums=excluded.sums",
                rows.collect::<Result<_>>()?,
            )?;
            let (kind, name) = scope.kind_and_name();
            // The alerts about its budgets are news again when it gets there once more.
            let models = match scope {
                Scope::Everything => "budget:gateway_model:".to_owned(),
                _ => format!("budget:{kind}_model:{name}/"),
            };
            for start in [format!("budget:{kind}:{name}:"), models] {
                db.execute(
                    "DELETE FROM gateway_alerts WHERE SUBSTR(id, 1, LENGTH(CAST(?1 AS TEXT)))=?1",
                    args![start],
                )?;
            }
            let detail = serde_json::json!({"spent_micros":before.spent_micros});
            people::record(db, actor.name(), &format!("{kind}.reset"), &name, &detail)
        })
    }
}

fn report(db: &mut Db, app: Option<&str>, limit: i64, holds_only: bool) -> Result<Vec<RequestRow>> {
    let mut args = Vec::new();
    let mut condition = String::from("1=1");
    if let Some(app) = app {
        args.push(app.into());
        condition += " AND app=?1";
    }
    if holds_only {
        condition += " AND outcome IN ('pending','unresolved')";
    }
    rows(db, &condition, args, limit, 0)
}

pub fn rows(
    db: &mut Db,
    condition: &str,
    mut args: Args,
    limit: i64,
    offset: i64,
) -> Result<Vec<RequestRow>> {
    // Diagnosis opens the ledger read-only, so it may still have the v0.4.0 columns.
    let mut added = Vec::new();
    for (column, kind) in ADDED_COLUMNS {
        added.push(if has_column(db, "gateway_requests", column)? {
            column.to_owned()
        } else {
            format!("CAST(NULL AS {kind})")
        });
    }
    args.extend(args![limit, offset]);
    let sql = format!(
        "SELECT id, started_ms, app, route, provider, model, outcome, provider_status,
            provider_request_id, reserved_micros, cost_micros, input_tokens,
            cache_read_tokens, cache_write_tokens, output_tokens, {}
         FROM gateway_requests WHERE {condition}
         ORDER BY started_ms DESC, rowid DESC LIMIT ?{} OFFSET ?{}",
        added.join(", "),
        args.len() - 1,
        args.len()
    );
    db.query(&sql, args)?.iter().map(request_row).collect()
}

fn request_row(row: &Row) -> Result<RequestRow> {
    let amount = |index| Ok::<_, anyhow::Error>(row.get::<Option<u64>>(index)?.unwrap_or(0));
    let usage = match row.get::<Option<u64>>(11)? {
        Some(input) => Some(Usage {
            input,
            cache_read: row.get(12)?,
            cache_write: row.get(13)?,
            output: row.get(14)?,
            cache_write_1h: row.get::<Option<u64>>(15)?.unwrap_or(0),
            web_searches: row.get::<Option<u64>>(16)?.unwrap_or(0),
            media: MediaUnits {
                image_input_tokens: amount(21)?,
                image_output_tokens: amount(22)?,
                audio_input_tokens: amount(23)?,
                audio_output_tokens: amount(24)?,
                images: amount(25)?,
                characters: amount(26)?,
                audio_seconds: amount(27)?,
                reranks: amount(28)?,
                video_seconds: amount(39)?,
                pages: amount(40)?,
                ..MediaUnits::default()
            },
        }),
        None => None,
    };
    let started_ms: i64 = row.get(1)?;
    Ok(RequestRow {
        id: row.get(0)?,
        started_ms,
        app: row.get(2)?,
        route: row.get(3)?,
        provider: row.get(4)?,
        model: row.get(5)?,
        outcome: row.get(6)?,
        provider_status: row.get(7)?,
        provider_request_id: row.get(8)?,
        reserved_micros: row.get(9)?,
        cost_micros: row.get(10)?,
        usage,
        retry_of: row.get(17)?,
        team: row.get(18)?,
        user: row.get(19)?,
        batch: row.get(29)?,
        guardrails: row
            .get::<Option<String>>(30)?
            .and_then(|notes| serde_json::from_str(&notes).ok()),
        customer: row.get(31)?,
        tags: labels(row.get(32)?)?,
        chain: row.get(33)?,
        parent: row.get(34)?,
        took_ms: row
            .get::<Option<i64>>(37)?
            .map(|ended| (ended - started_ms).max(0)),
    })
}

/// Where a test keeps its ledger: a file, or a new database on the PostgreSQL server that
/// `RELAYORB_TEST_POSTGRES` names.
#[cfg(test)]
pub fn test_path(dir: &Path) -> PathBuf {
    let Ok(server) = std::env::var("RELAYORB_TEST_POSTGRES") else {
        return dir.join("gateway.db");
    };
    let name = format!("t{}", Uuid::new_v4().simple());
    let (address, create) = (PathBuf::from(&server), format!("CREATE DATABASE {name}"));
    std::thread::spawn(move || Db::open(&address).unwrap().batch(&create).unwrap())
        .join()
        .unwrap();
    PathBuf::from(format!("{}/{name}", server.rsplit_once('/').unwrap().0))
}

#[cfg(test)]
mod tests {
    use super::{month_start, week_start};

    #[test]
    fn periods_start_on_the_right_day() {
        // 2024-02-29, 2026-12-25 and 2000-03-01.
        for (day, month, week) in [
            (19_782, 19_754, 19_779),
            (20_812, 20_788, 20_808),
            (11_017, 11_017, 11_015),
        ] {
            assert_eq!(month_start(day), month, "{day}");
            assert_eq!(week_start(day), week, "{day}");
        }
    }
}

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
    config::{common, App, Limits, RouteSettings, Usage},
    db::{args, postgres_url, refuses_the_data, Args, Db, Row},
    keys,
    media::MediaUnits,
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
}

type KnownKeys = HashMap<[u8; 32], (Instant, Caller)>;
type Work = Box<dyn FnOnce(&mut Db) + Send>;

enum Job {
    Admit(Box<Ask>, oneshot::Sender<Result<Admission>>),
    Finish(Box<Finish>),
    Provider(ProviderNote),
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
            Self::Finish(_) | Self::Provider(_) | Self::Reject(_) | Self::Forget(_) => false,
            Self::Admit(..) | Self::Alone(_) | Self::Flush(_) | Self::Serve(_) => true,
        }
    }
}

/// The key that sent a request, with its settings.
#[derive(Clone)]
pub struct Caller {
    pub name: String,
    pub app: App,
    /// Whether the ledger holds the key's settings. Otherwise the config file does.
    pub stored: bool,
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
    selection: Option<(String, Option<RouteSettings>)>,
}

pub enum Admission {
    Accepted(Grant),
    /// Names the limit that was reached.
    RateLimited(String, String),
    /// Says whose budget ran out, and by how much. Then the budget itself, unless there is none.
    OverBudget(String, String, Option<(Scope, &'static str)>),
    /// The key stopped working after the request arrived.
    Revoked,
}

#[derive(Clone)]
pub struct Grant {
    pub id: String,
    pub counts_for: Vec<Scope>,
}

/// Something with limits of its own. A request must fit all of its scopes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    Key(String),
    User(String),
    Team(String),
    Everything,
}

impl Scope {
    fn code(&self) -> String {
        match self {
            Self::Key(name) => format!("key:{name}"),
            Self::User(name) => format!("user:{name}"),
            Self::Team(name) => format!("team:{name}"),
            Self::Everything => "all".to_owned(),
        }
    }

    /// The name in the table of groups.
    fn group(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Key(_) => None,
            Self::User(name) => Some(("user", name)),
            Self::Team(name) => Some(("team", name)),
            Self::Everything => Some(("all", "")),
        }
    }

    fn owner(&self) -> String {
        match self {
            Self::Key(_) => "This key".to_owned(),
            Self::User(name) => format!("User {name}"),
            Self::Team(name) => format!("Team {name}"),
            Self::Everything => "This gateway".to_owned(),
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
}

/// What one provider attempt asks of a budget.
pub struct Claim {
    pub retry_of: Option<String>,
    pub alias: String,
    pub route: RouteSettings,
    pub reserve: i64,
    /// Whether to keep a denial for lack of budget. Another route may still fit the request.
    pub record_shortfall: bool,
}

impl Totals {
    fn remaining(&self, budget: i64, spent: i64) -> i128 {
        i128::from(budget) - i128::from(spent) - i128::from(self.held_micros)
    }

    /// Something free, such as a cached answer, fits even an overdrawn budget.
    fn fits(&self, budget: i64, spent: i64, reserve: i64) -> bool {
        reserve <= 0 || self.remaining(budget, spent) >= i128::from(reserve)
    }

    /// Each budget these limits set, with what was spent in its period.
    pub fn budgets(&self, limits: &Limits) -> impl Iterator<Item = (&'static str, i64, i64)> {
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
        .filter_map(|(period, budget, spent)| Some((period, budget?, spent)))
    }
}

#[derive(Serialize)]
pub struct RequestRow {
    pub id: String,
    pub started_ms: i64,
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
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RequestFilter {
    pub app: Option<String>,
    pub team: Option<String>,
    pub user: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub outcome: Option<String>,
    pub id: Option<String>,
    pub offset: Option<u32>,
    pub limit: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct UsageFilter {
    pub days: Option<u32>,
    pub by: Option<By>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Key,
    Team,
    User,
    Provider,
    #[default]
    Model,
}

#[derive(Serialize)]
pub struct UsageRow {
    pub day: i64,
    pub name: String,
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
const ADDED_COLUMNS: [(&str, &str); 15] = [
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
];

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

fn has_column(db: &mut Db, table: &str, column: &str) -> Result<bool> {
    let sql = if db.is_postgres() {
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=current_schema()
         AND table_name=?1 AND column_name=?2)"
    } else {
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)"
    };
    db.query_one(sql, args![table, column])?.get(0)
}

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
        POSTGRES_TRIGGERS,
        "granted",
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
            if !has_column(db, "gateway_keys", "granted")? {
                db.batch("ALTER TABLE gateway_keys ADD COLUMN granted TEXT")?;
            }
            keys::fill_grants(db)?;
            db.batch(POSTGRES_TRIGGERS)?;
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
        if !has_column(db, "gateway_keys", "granted")? {
            db.batch("ALTER TABLE gateway_keys ADD COLUMN granted TEXT")?;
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
        db.batch(SQLITE_TRIGGERS)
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
        })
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
        selection: Option<(&str, Option<&RouteSettings>)>,
    ) -> Result<String> {
        let id = Uuid::now_v7().to_string();
        self.send(Job::Reject(Box::new(Rejection {
            id: id.clone(),
            caller: caller.clone(),
            outcome,
            selection: selection.map(|(name, route)| {
                // The client chose this name, and PostgreSQL can't keep every character.
                let name = name.chars().filter(|letter| !letter.is_control());
                (name.take(200).collect(), route.cloned())
            }),
        })))?;
        Ok(id)
    }

    /// Reserves funds for one provider attempt, and answers once the reservation is saved. The
    /// client's request counts toward the rate limit once, so attempts that name an earlier one
    /// in `retry_of` skip that check.
    pub async fn admit(&self, caller: &Caller, claim: Claim) -> Result<Admission> {
        let (send, receive) = oneshot::channel();
        let ask = Ask {
            // Starts with the time, which keeps the index quick to extend.
            id: Uuid::now_v7().to_string(),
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
                 AND outcome IN ('unresolved','interrupted_estimate','completed_estimate')",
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
            ("outcome", filter.outcome),
            ("id", filter.id),
        ] {
            if let Some(wanted) = wanted.filter(|wanted| !wanted.is_empty()) {
                args.push(wanted.into());
                condition += &format!(" AND {column}=?{}", args.len());
            }
        }
        condition += &actor.sight(&mut args);
        let (limit, offset) = (filter.limit.unwrap_or(50), filter.offset.unwrap_or(0));
        self.read(move |db| rows(db, &condition, args, limit.into(), offset.into()))
    }

    /// Requests, tokens and spending per day, grouped as asked.
    pub fn usage(&self, actor: &Actor, filter: UsageFilter) -> Result<Vec<UsageRow>> {
        let today = now_ms() / DAY_MS;
        let days = i64::from(filter.days.unwrap_or(30).clamp(1, 400));
        let mut args = args![today - days];
        let sight = actor.sight(&mut args);
        let group = match filter.by.unwrap_or_default() {
            By::Key => "app",
            By::Team => "team",
            By::User => "member",
            By::Provider => "provider",
            By::Model => "model",
        };
        let sql = format!(
            "SELECT day, {group}, CAST(SUM(requests) AS BIGINT), CAST(SUM(input_tokens) AS BIGINT),
                CAST(SUM(output_tokens) AS BIGINT), CAST(SUM(spent_micros) AS BIGINT)
             FROM gateway_usage WHERE day > ?1{sight} GROUP BY day, {group} ORDER BY day, {group}"
        );
        self.read(move |db| {
            db.query(&sql, args)?
                .iter()
                .map(|row| {
                    Ok(UsageRow {
                        day: row.get(0)?,
                        name: row.get(1)?,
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
                let mut app: App = serde_json::from_str(&row.get::<String>(1)?)?;
                // The key may use what its team and its user may use as well.
                let mut narrow = |allowed: Vec<String>| {
                    if !allowed.is_empty() {
                        app.allowed_routes = common(&app.allowed_routes, &allowed);
                    }
                };
                if let Some(team) = &app.team {
                    match people::group::<Team>(db, team)? {
                        Some(team) => narrow(team.allowed_routes),
                        None => return Ok(None),
                    }
                }
                if let Some(user) = &app.user {
                    match people::group::<User>(db, user)?.filter(|user| !user.disabled) {
                        Some(user) => narrow(user.allowed_routes),
                        None => return Ok(None),
                    }
                }
                Ok(Some(Caller {
                    name: row.get(0)?,
                    app,
                    stored: true,
                }))
            })
            .transpose()
            .map(Option::flatten)
        })?;
        if let Some(caller) = &found {
            let mut keys = self
                .known_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            keys.retain(|_, (found, _)| found.elapsed() < KEY_MEMORY);
            keys.insert(*digest, (Instant::now(), caller.clone()));
        }
        Ok(found)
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

/// Runs a reader thread.
fn read(path: &Path, work: &Mutex<mpsc::Receiver<Work>>) {
    let mut db: Option<Db> = None;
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
            db = Db::open(path)
                .inspect_err(|err| eprintln!("relayorb gateway: {err:#}"))
                .ok();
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
            self.db = Db::open(&self.path)
                .inspect_err(|err| eprintln!("relayorb gateway: {err:#}"))
                .ok();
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
                eprintln!("relayorb gateway: {err:#}");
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
                eprintln!("relayorb gateway: could not save to the ledger: {err:#}");
                let hopeless = refuses_the_data(&err);
                for job in jobs {
                    match job {
                        Job::Reject(_) | Job::Provider(_) if hopeless => {}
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
}

/// Settles a row that is pending, or that `?10` says is still open.
const FINISH: &str = "UPDATE gateway_requests SET outcome=?2, cost_micros=?3, input_tokens=?4,
        cache_read_tokens=?5, cache_write_tokens=?6, output_tokens=?7, cache_write_1h_tokens=?8,
        web_searches=?9, instance=NULL, image_input_tokens=?11, image_output_tokens=?12,
        audio_input_tokens=?13, audio_output_tokens=?14, images=?15, characters=?16,
        audio_seconds=?17, reranks=?18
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

    let mut callers = current_callers(db, &asks, now)?;
    let scopes: BTreeSet<Scope> = callers
        .values()
        .flatten()
        .flat_map(|caller| &caller.scopes)
        .cloned()
        .collect();
    let mut balances = balances(db, scopes, &mut callers, now)?;

    let (mut answers, mut rows, mut receipts) = (Vec::new(), Vec::new(), Vec::new());
    for ask in asks {
        let Ask { id, caller, claim } = ask;
        let current = callers.get(&caller.name).and_then(Option::as_ref);
        let Some(current) = current.filter(|_| !unclaimed.contains(id)) else {
            answers.push(Ok(Admission::Revoked));
            continue;
        };
        let scopes = &current.scopes;
        let mine: Vec<(&Scope, &Balance)> = scopes
            .iter()
            .filter_map(|scope| Some((scope, balances.get(scope)?)))
            .collect();
        let first_attempt = claim.retry_of.is_none();
        let limited = mine
            .iter()
            .filter(|_| first_attempt)
            .find_map(|(scope, balance)| Some((*scope, balance.reached()?)));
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
            Scope::Team(_) | Scope::User(_) => true,
            Scope::Everything => current.within_grant,
            Scope::Key(_) => current.within_grant && current.has_grant,
        });
        let exhausted = tightest
            .filter(|(_, totals, _, budget, spent)| !totals.fits(*budget, *spent, claim.reserve));
        let (answer, outcome) = if let Some((scope, limit)) = &limited {
            let message = format!("{} has reached its {limit} limit.", scope.owner());
            (Admission::RateLimited(id.clone(), message), "rate_limited")
        } else if let Some((scope, totals, period, budget, spent)) = exhausted {
            let mut message = format!(
                "{}'s remaining {period} budget cannot cover the request and its outstanding \
                 reservations.",
                scope.owner()
            );
            // What the whole gateway spends isn't every app's business.
            if **scope != Scope::Everything {
                message += &format!(
                    " It could cost up to {}, and {} of {} is left.",
                    short_usd(claim.reserve),
                    short_usd(
                        i64::try_from(totals.remaining(*budget, *spent).max(0)).unwrap_or(i64::MAX)
                    ),
                    short_usd(*budget)
                );
            }
            let budget = Some(((*scope).clone(), *period));
            let answer = Admission::OverBudget(id.clone(), message, budget);
            if !claim.record_shortfall {
                answers.push(Ok(answer));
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
                counts_for: mine
                    .iter()
                    .filter(|(_, balance)| balance.limits.tokens_per_minute.is_some())
                    .map(|(scope, _)| (*scope).clone())
                    .collect(),
            };
            (Admission::Accepted(grant), "pending")
        };
        let accepted = outcome == "pending";
        rows.push(row(
            id,
            now,
            scopes,
            outcome,
            Some((&claim.alias, Some(&claim.route))),
            accepted.then_some((claim.reserve, instance)),
            claim.retry_of.as_deref(),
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
                    .map(|(_, limit)| *limit)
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
                if let Some(balance) = balances.get_mut(scope) {
                    balance.totals.held_micros =
                        balance.totals.held_micros.saturating_add(claim.reserve);
                    balance.totals.open_requests += 1;
                    if first_attempt {
                        balance.calls += 1;
                        balance.new_calls += 1;
                    }
                }
            }
        }
        answers.push(Ok(answer));
    }
    for rejection in rejected {
        rows.push(row(
            &rejection.id,
            now,
            &self::scopes(&rejection.caller.name, &rejection.caller.app),
            rejection.outcome,
            rejection
                .selection
                .as_ref()
                .map(|(alias, route)| (alias, route.as_ref())),
            None,
            None,
        ));
    }
    db.execute_many(
        "INSERT INTO gateway_requests (id, started_ms, app, team, member, outcome, route, provider,
            model, reserved_micros, instance, retry_of)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) ON CONFLICT (id) DO NOTHING",
        rows,
    )?;
    db.execute_many(
        "INSERT INTO gateway_admission_receipts (request_id, receipt) VALUES (?1, ?2)
         ON CONFLICT DO NOTHING",
        receipts,
    )?;
    let calls = balances
        .iter()
        .filter(|(_, balance)| balance.limits.requests_per_minute.is_some())
        .map(|(scope, balance)| (scope.code(), balance.new_calls, 0));
    count(db, second, calls)?;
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
    fn reached(&self) -> Option<&'static str> {
        let Limits {
            requests_per_minute,
            tokens_per_minute,
            parallel_requests,
            ..
        } = self.limits;
        if requests_per_minute.is_some_and(|most| self.calls >= most) {
            Some(REQUESTS_PER_MINUTE)
        } else if tokens_per_minute.is_some_and(|most| self.tokens >= most) {
            Some("tokens-per-minute")
        } else if parallel_requests.is_some_and(|most| self.totals.open_requests >= most) {
            Some("parallel requests")
        } else {
            None
        }
    }
}

fn row(
    id: &str,
    now: i64,
    // The key, and the team and user whose budgets were checked, which are the ones that pay.
    scopes: &[Scope],
    outcome: &str,
    selection: Option<(&String, Option<&RouteSettings>)>,
    held: Option<(i64, &str)>,
    retry_of: Option<&str>,
) -> Args {
    let (mut key, mut team, mut user) = (None, None, None);
    for scope in scopes {
        match scope {
            Scope::Key(name) => key = Some(name.clone()),
            Scope::Team(name) => team = Some(name.clone()),
            Scope::User(name) => user = Some(name.clone()),
            Scope::Everything => {}
        }
    }
    args![
        id,
        now,
        key,
        team,
        user,
        outcome,
        selection.map(|(alias, _)| alias),
        selection.and_then(|(_, route)| Some(route?.provider.name())),
        selection.and_then(|(_, route)| Some(&route?.model)),
        held.map(|(reserve, _)| reserve),
        held.map(|(_, instance)| instance),
        retry_of,
    ]
}

/// The part of a user's, a team's or the gateway's settings that decides about requests.
#[derive(Deserialize)]
struct GroupLimits {
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    disabled: bool,
}

/// A key's settings as they are now.
struct Current {
    limits: Limits,
    /// Every scope that its requests must fit.
    scopes: Vec<Scope>,
    /// Whether its own budgets are no more than what an admin gave it.
    within_grant: bool,
    /// Whether an admin gave it a budget of its own.
    has_grant: bool,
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
                scopes: scopes(&caller.name, &caller.app),
                within_grant: true,
                has_grant: true,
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
            let limits = app.limits();
            let (within_grant, has_grant) = match row.get::<Option<String>>(1).ok()? {
                Some(granted) => keys::compare(&granted, &limits).ok()?,
                // An older gateway on the same ledger made this key.
                None => (true, true),
            };
            Some(Current {
                scopes: scopes(&name, &app),
                limits,
                within_grant,
                has_grant,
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

fn balances(
    db: &mut Db,
    scopes: BTreeSet<Scope>,
    callers: &mut Callers,
    now: i64,
) -> Result<BTreeMap<Scope, Balance>> {
    let second = now / 1000;
    let groups: Vec<&Scope> = scopes
        .iter()
        .filter(|scope| scope.group().is_some())
        .collect();
    let settings = db.query_many(
        "SELECT settings FROM gateway_groups WHERE kind=?1 AND name=?2 AND removed_ms IS NULL",
        groups
            .iter()
            .filter_map(|scope| scope.group())
            .map(|(kind, name)| args![kind, name])
            .collect(),
    )?;
    let mut limits = BTreeMap::new();
    let mut stopped = BTreeSet::new();
    for (scope, rows) in groups.into_iter().zip(settings) {
        let found: Option<GroupLimits> = rows
            .first()
            .map(|row| anyhow::Ok(serde_json::from_str(&row.get::<String>(0)?)?))
            .transpose()
            .with_context(|| format!("read the limits of {}", scope.code()))?;
        match found {
            Some(group) if !group.disabled => {
                limits.insert(scope.clone(), group.limits);
            }
            None if *scope == Scope::Everything => {}
            _ => {
                stopped.insert(scope.clone());
            }
        }
    }
    // The keys of a user or team that is gone or disabled don't work.
    for caller in callers.values_mut() {
        if caller
            .as_ref()
            .is_some_and(|caller| caller.scopes.iter().any(|scope| stopped.contains(scope)))
        {
            *caller = None;
        }
    }
    for (name, caller) in callers.iter() {
        if let Some(caller) = caller {
            limits.insert(Scope::Key(name.clone()), caller.limits.clone());
        }
    }
    // Balances matter only where something limits them.
    let wanted: Vec<Scope> = scopes
        .into_iter()
        .filter(|scope| limits.get(scope).is_some_and(Limits::any))
        .collect();
    let totals = totals(db, &wanted, now)?;
    let windows = db.query_many(
        "SELECT CAST(COALESCE(SUM(calls),0) AS BIGINT), CAST(COALESCE(SUM(tokens),0) AS BIGINT)
         FROM gateway_minutes WHERE scope=?1 AND second > ?2",
        wanted
            .iter()
            .map(|scope| args![scope.code(), second - 60])
            .collect(),
    )?;
    wanted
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
            };
            Ok((scope, balance))
        })
        .collect()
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
    let today = now / DAY_MS;
    let mut found = vec![Totals::default(); scopes.len()];
    for (kind, table, column, owner) in [
        ("key", "gateway_spend", "app", "app=?1 AND"),
        ("user", "gateway_group_spend", "scope", "member=?1 AND"),
        ("team", "gateway_group_spend", "scope", "team=?1 AND"),
        ("all", "gateway_group_spend", "scope", ""),
    ] {
        let (mut places, mut spenders, mut holders) = (Vec::new(), Vec::new(), Vec::new());
        for (place, scope) in scopes.iter().enumerate() {
            let (this, name) = match scope {
                Scope::Key(name) => ("key", name.as_str()),
                Scope::User(name) => ("user", name.as_str()),
                Scope::Team(name) => ("team", name.as_str()),
                Scope::Everything => ("all", ""),
            };
            if this != kind {
                continue;
            }
            let spender = match scope {
                Scope::Key(name) => name.clone(),
                scope => scope.code(),
            };
            places.push(place);
            spenders.push(args![spender, today, week_start(today), month_start(today)]);
            holders.push(if kind == "all" { args![] } else { args![name] });
        }
        let spent = db.query_many(
            &format!(
                "SELECT CAST(COALESCE(SUM(spent_micros),0) AS BIGINT),
                    CAST(COALESCE(SUM(CASE WHEN day=?2 THEN spent_micros END),0) AS BIGINT),
                    CAST(COALESCE(SUM(CASE WHEN day>=?3 THEN spent_micros END),0) AS BIGINT),
                    CAST(COALESCE(SUM(CASE WHEN day>=?4 THEN spent_micros END),0) AS BIGINT)
                 FROM {table} WHERE {column}=?1"
            ),
            spenders,
        )?;
        // The condition has to match the partial indexes, or this reads the whole history.
        let held = db.query_many(
            &format!(
                "SELECT CAST(COALESCE(SUM(reserved_micros),0) AS BIGINT),
                    COUNT(CASE WHEN outcome='pending' THEN 1 END)
                 FROM gateway_requests WHERE {owner} outcome IN ('pending','unresolved')"
            ),
            holders,
        )?;
        for ((place, spent), held) in places.into_iter().zip(&spent).zip(&held) {
            let (spent, held) = spent
                .first()
                .zip(held.first())
                .context("the ledger returned no row")?;
            found[place] = Totals {
                spent_micros: spent.get(0)?,
                spent_today_micros: spent.get(1)?,
                spent_this_week_micros: spent.get(2)?,
                spent_this_month_micros: spent.get(3)?,
                held_micros: held.get(0)?,
                open_requests: held.get(1)?,
            };
        }
    }
    Ok(found)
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

fn rows(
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
                image_micros: 0,
            },
        }),
        None => None,
    };
    Ok(RequestRow {
        id: row.get(0)?,
        started_ms: row.get(1)?,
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

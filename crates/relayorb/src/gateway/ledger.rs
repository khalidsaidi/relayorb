use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;

use super::{
    config::{App, RouteSettings, Usage},
    prices::PriceState,
};
use crate::store::now_ms;

/// Clones share one connection. SQLite allows one writer at a time, and waiting for a lock here
/// is fair, while many connections polling the file can starve each other.
#[derive(Clone)]
pub struct Ledger(Arc<Mutex<Connection>>);

const DAY_MS: i64 = 86_400_000;

pub enum Admission {
    Accepted(String),
    RateLimited(String),
    /// Carries the budget period that ran out.
    OverBudget(String, &'static str),
}

#[derive(Serialize)]
struct AdmissionReceipt {
    schema: &'static str,
    outcome: &'static str,
    requests_per_minute: u32,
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

/// Another budget of the same app that the request also had to fit.
#[derive(Serialize)]
struct ReceiptBudget {
    period: &'static str,
    budget_micros: String,
    spent_micros: String,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Totals {
    pub spent_micros: i64,
    pub spent_today_micros: i64,
    pub spent_this_month_micros: i64,
    pub held_micros: i64,
}

/// What one provider attempt asks of an app's budget.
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

    /// Each budget the app has, with what was spent in its period.
    pub fn budgets(&self, app: &App) -> impl Iterator<Item = (&'static str, i64, i64)> {
        [
            ("lifetime", app.budget_micros, self.spent_micros),
            ("daily", app.daily_budget_micros, self.spent_today_micros),
            (
                "monthly",
                app.monthly_budget_micros,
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
}

// Columns introduced after v0.4.0. Existing ledgers gain them on open.
const ADDED_COLUMNS: [(&str, &str); 3] = [
    ("cache_write_1h_tokens", "INTEGER"),
    ("web_searches", "INTEGER"),
    ("retry_of", "TEXT"),
];

fn has_column(conn: &Connection, column: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('gateway_requests') WHERE name=?1)",
        [column],
        |row| row.get(0),
    )?)
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        let mut conn =
            Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // The gateway and its commands may open an older ledger at the same time.
        let upgrade = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        upgrade.execute_batch(
            "CREATE TABLE IF NOT EXISTS gateway_requests (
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
            INSERT OR IGNORE INTO gateway_prices (id) VALUES (1);",
        )?;
        for (column, kind) in ADDED_COLUMNS {
            if !has_column(&upgrade, column)? {
                upgrade.execute_batch(&format!(
                    "ALTER TABLE gateway_requests ADD COLUMN {column} {kind}"
                ))?;
            }
        }
        // Daily sums keep admission fast as history grows. A trigger maintains them so they
        // can't drift from the rows, whichever version writes to the ledger.
        upgrade.execute_batch(
            "CREATE TABLE IF NOT EXISTS gateway_spend (
                app TEXT NOT NULL,
                day INTEGER NOT NULL,
                spent_micros INTEGER NOT NULL,
                PRIMARY KEY (app, day)
            ) WITHOUT ROWID;
            INSERT INTO gateway_spend
                SELECT app, started_ms/86400000, SUM(cost_micros) FROM gateway_requests
                WHERE cost_micros IS NOT NULL AND NOT EXISTS
                    (SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name='gateway_spend_update')
                GROUP BY 1, 2;
            CREATE TRIGGER IF NOT EXISTS gateway_spend_update
                AFTER UPDATE OF cost_micros ON gateway_requests BEGIN
                INSERT INTO gateway_spend VALUES (new.app, new.started_ms/86400000,
                    COALESCE(new.cost_micros,0) - COALESCE(old.cost_micros,0))
                ON CONFLICT (app, day) DO UPDATE SET spent_micros = spent_micros + excluded.spent_micros;
            END;",
        )?;
        upgrade.commit()?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    pub(super) fn connection(&self) -> MutexGuard<'_, Connection> {
        // A panic can't leave a half-finished change: open transactions roll back when dropped.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Charges requests that were in flight when the last gateway stopped at their full
    /// reservation, because the provider's charge can no longer be learned.
    /// The serving process holds the ledger's exclusive lock before calling this.
    pub fn recover(&self) -> Result<()> {
        self.connection().execute(
            "UPDATE gateway_requests SET outcome='interrupted_estimate', cost_micros=reserved_micros
             WHERE outcome='pending'",
            [],
        )?;
        Ok(())
    }

    pub fn price_state(&self) -> Result<PriceState> {
        Ok(self.connection().query_row(
            "SELECT list, fetched_ms, tried_ms, error FROM gateway_prices WHERE id=1",
            [],
            |row| {
                Ok(PriceState {
                    list: row.get(0)?,
                    fetched_ms: row.get(1)?,
                    tried_ms: row.get(2)?,
                    error: row.get(3)?,
                })
            },
        )?)
    }

    /// Saves a price list that was checked first. A newer one saved meanwhile stays, unless
    /// `replace` is set.
    pub fn save_prices(&self, list: &str, published: &str, replace: bool) -> Result<()> {
        let connection = self.connection();
        let now = now_ms();
        let saved = connection.execute(
            "UPDATE gateway_prices SET list=?1, published=?2, fetched_ms=?3, tried_ms=?3, error=NULL
             WHERE id=1 AND (published <= ?2 OR ?4)",
            params![list, published, now, replace],
        )?;
        if saved == 0 {
            connection.execute(
                "UPDATE gateway_prices SET tried_ms=?1, error=NULL WHERE id=1",
                [now],
            )?;
        }
        Ok(())
    }

    pub fn note_price_failure(&self, error: &str) -> Result<()> {
        self.connection().execute(
            "UPDATE gateway_prices SET tried_ms=?1, error=?2 WHERE id=1",
            params![now_ms(), error],
        )?;
        Ok(())
    }

    pub fn reject(
        &self,
        app: &str,
        outcome: &str,
        selection: Option<(&str, &RouteSettings)>,
    ) -> Result<()> {
        self.connection().execute(
            "INSERT INTO gateway_requests (id, started_ms, app, outcome, route, provider, model)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                Uuid::new_v4().to_string(),
                now_ms(),
                app,
                outcome,
                selection.map(|(name, _)| name),
                selection.map(|(_, route)| route.provider.name()),
                selection.map(|(_, route)| route.model.as_str()),
            ],
        )?;
        Ok(())
    }

    /// Reserves funds for one provider attempt. The client's request counts toward the rate
    /// limit once, so attempts that name an earlier one in `retry_of` skip that check.
    pub fn admit(&self, app_name: &str, app: &App, claim: &Claim) -> Result<Admission> {
        let Claim {
            retry_of,
            alias,
            route,
            reserve,
            record_shortfall,
        } = claim;
        let mut conn = self.connection();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let id = Uuid::new_v4().to_string();
        let calls: u32 = tx.query_row(
            "SELECT COUNT(*) FROM gateway_requests
             WHERE app = ?1 AND started_ms > ?2 AND reserved_micros IS NOT NULL
             AND retry_of IS NULL",
            params![app_name, now - 60_000],
            |row| row.get(0),
        )?;
        let rate_limited = retry_of.is_none() && calls >= app.requests_per_minute;
        let totals = if rate_limited {
            // The rate decision does not depend on budget accounting.
            totals(&tx, app_name).ok()
        } else {
            Some(totals(&tx, app_name)?)
        };
        // The tightest budget decides, and it's the one a denial reports.
        let tightest = totals.as_ref().and_then(|totals| {
            totals
                .budgets(app)
                .min_by_key(|(_, budget, spent)| totals.remaining(*budget, *spent))
        });
        let exhausted = totals
            .as_ref()
            .zip(tightest)
            .and_then(|(totals, tightest)| {
                let (period, budget, spent) = tightest;
                (!totals.fits(budget, spent, *reserve)).then_some(period)
            });
        let (decision, outcome, held) = if rate_limited {
            (Admission::RateLimited(id.clone()), "rate_limited", None)
        } else if let Some(period) = exhausted {
            if !record_shortfall {
                return Ok(Admission::OverBudget(id, period));
            }
            (
                Admission::OverBudget(id.clone(), period),
                "over_budget",
                None,
            )
        } else {
            (Admission::Accepted(id.clone()), "pending", Some(reserve))
        };
        tx.execute(
            "INSERT INTO gateway_requests (id, started_ms, app, route, provider, model, outcome, reserved_micros, retry_of)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![id, now, app_name, alias, route.provider.name(), route.model, outcome, held, retry_of],
        )?;
        if let Some((totals, (period, budget, spent))) =
            totals.zip(tightest).filter(|_| held.is_none())
        {
            let other_budgets = totals
                .budgets(app)
                .filter(|(other, ..)| *other != period)
                .map(|(period, budget, spent)| ReceiptBudget {
                    period,
                    budget_micros: budget.to_string(),
                    spent_micros: spent.to_string(),
                })
                .collect();
            let receipt = AdmissionReceipt {
                schema: "relayorb.admission.v1",
                outcome,
                requests_per_minute: app.requests_per_minute,
                requests_in_window: calls,
                budget_micros: budget.to_string(),
                spent_micros: spent.to_string(),
                held_micros: totals.held_micros.to_string(),
                required_micros: reserve.to_string(),
                period: Some(period).filter(|period| *period != "lifetime"),
                other_budgets,
            };
            tx.execute(
                "INSERT INTO gateway_admission_receipts (request_id, receipt) VALUES (?1, ?2)",
                params![id, serde_json::to_string(&receipt)?],
            )?;
        }
        tx.commit()?;
        Ok(decision)
    }

    pub fn note_provider(&self, id: &str, status: u16, request_id: Option<&str>) -> Result<()> {
        self.connection().execute(
            "UPDATE gateway_requests SET provider_status=?2, provider_request_id=?3 WHERE id=?1",
            params![id, status, request_id],
        )?;
        Ok(())
    }

    pub fn finish(
        &self,
        id: &str,
        outcome: &str,
        usage: Option<Usage>,
        cost: Option<i64>,
    ) -> Result<()> {
        let changed = self.connection().execute(
            "UPDATE gateway_requests SET outcome=?2, cost_micros=?3, input_tokens=?4,
                cache_read_tokens=?5, cache_write_tokens=?6, output_tokens=?7, cache_write_1h_tokens=?8,
                web_searches=?9
             WHERE id=?1 AND outcome='pending'",
            params![
                id,
                outcome,
                cost,
                usage.map(|value| value.input),
                usage.map(|value| value.cache_read),
                usage.map(|value| value.cache_write),
                usage.map(|value| value.output),
                usage.map(|value| value.cache_write_1h),
                usage.map(|value| value.web_searches)
            ],
        )?;
        ensure!(changed == 1, "request {id} already settled or missing");
        Ok(())
    }

    pub fn reconcile(&self, id: &str, cost: i64) -> Result<()> {
        ensure!(cost >= 0, "cost must be nonnegative");
        let changed = self.connection().execute(
            "UPDATE gateway_requests SET outcome='reconciled', cost_micros=?2
             WHERE id=?1 AND outcome IN ('unresolved','interrupted_estimate','completed_estimate')",
            params![id, cost],
        )?;
        ensure!(
            changed == 1,
            "no unresolved or estimated request with ID {id}"
        );
        Ok(())
    }

    pub fn report(&self, app: Option<&str>, limit: u32) -> Result<Vec<RequestRow>> {
        report(&self.connection(), app, i64::from(limit), false)
    }

    pub fn diagnose(
        path: &Path,
        app: Option<&str>,
    ) -> Result<(Option<RequestRow>, Vec<RequestRow>)> {
        let mut conn = open_read_only(path)?;
        // Read the request and its app's outstanding holds from one snapshot.
        let tx = conn.transaction()?;
        let latest = report(&tx, app, 1, false)?.pop();
        let holds = match &latest {
            Some(request) => report(&tx, Some(&request.app), -1, true)?,
            None => Vec::new(),
        };
        tx.commit()?;
        Ok((latest, holds))
    }

    pub fn admission_receipt(
        path: &Path,
        app: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<String> {
        let conn = open_read_only(path)?;
        let has_receipts: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='gateway_admission_receipts')",
            [],
            |row| row.get(0),
        )?;
        ensure!(has_receipts, "this ledger predates admission receipts; run the updated gateway to capture a new denial");
        conn.query_row(
            "SELECT receipt FROM gateway_admission_receipts AS receipts
             JOIN gateway_requests AS requests ON requests.id=receipts.request_id
             WHERE (?1 IS NULL OR requests.app=?1) AND (?2 IS NULL OR requests.id=?2)
             ORDER BY requests.started_ms DESC, requests.rowid DESC LIMIT 1",
            params![app, request_id],
            |row| row.get(0),
        )
        .optional()?
        .context("no budget or rate denial with a captured receipt matched this selection")
    }

    pub fn totals(&self, app: &str) -> Result<Totals> {
        totals(&self.connection(), app)
    }

    /// Spend per app for each of the last `days` UTC days, as (day number, app, micros).
    pub fn daily_spend(&self, days: i64) -> Result<Vec<(i64, String, i64)>> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT day, app, spent_micros FROM gateway_spend
             WHERE day > ?1 AND spent_micros <> 0 ORDER BY day, app",
        )?;
        let rows = statement.query_map([now_ms() / DAY_MS - days], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open existing gateway ledger {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

fn report(
    conn: &Connection,
    app: Option<&str>,
    limit: i64,
    holds_only: bool,
) -> Result<Vec<RequestRow>> {
    // Diagnosis opens the ledger read-only, so it may still have the v0.4.0 columns.
    let added = ADDED_COLUMNS
        .iter()
        .map(|(column, _)| {
            Ok(if has_column(conn, column)? {
                column
            } else {
                "NULL"
            })
        })
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    let mut statement = conn.prepare(&format!(
        "SELECT id, started_ms, app, route, provider, model, outcome, provider_status,
            provider_request_id, reserved_micros, cost_micros, input_tokens,
            cache_read_tokens, cache_write_tokens, output_tokens, {added}
         FROM gateway_requests WHERE (?1 IS NULL OR app=?1)
         AND (NOT ?3 OR outcome IN ('pending','unresolved'))
         ORDER BY started_ms DESC, rowid DESC LIMIT ?2"
    ))?;
    let records = statement.query_map(params![app, limit, holds_only], |row| {
        let input: Option<u64> = row.get(11)?;
        let usage = if let Some(input) = input {
            Some(Usage {
                input,
                cache_read: row.get(12)?,
                cache_write: row.get(13)?,
                output: row.get(14)?,
                cache_write_1h: row.get::<_, Option<u64>>(15)?.unwrap_or(0),
                web_searches: row.get::<_, Option<u64>>(16)?.unwrap_or(0),
            })
        } else {
            None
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
        })
    })?;
    Ok(records.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn totals(conn: &Connection, app: &str) -> Result<Totals> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(spent_micros),0),
            COALESCE(SUM(spent_micros) FILTER (WHERE day = ?2),0),
            COALESCE(SUM(spent_micros) FILTER (WHERE day >=
                CAST(strftime('%s', ?2*86400, 'unixepoch', 'start of month') AS INTEGER)/86400),0),
            (SELECT COALESCE(SUM(reserved_micros),0) FROM gateway_requests
             WHERE app=?1 AND outcome IN ('pending','unresolved'))
         FROM gateway_spend WHERE app=?1",
        params![app, now_ms() / DAY_MS],
        |row| {
            Ok(Totals {
                spent_micros: row.get(0)?,
                spent_today_micros: row.get(1)?,
                spent_this_month_micros: row.get(2)?,
                held_micros: row.get(3)?,
            })
        },
    )?)
}

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;

use super::config::{App, Route, Usage};
use crate::store::now_ms;

#[derive(Clone)]
pub struct Ledger(PathBuf);

pub enum Admission {
    Accepted(String),
    RateLimited(String),
    OverBudget(String),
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
}

#[derive(Debug, Serialize)]
pub struct Totals {
    pub spent_micros: i64,
    pub held_micros: i64,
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
const ADDED_COLUMNS: [(&str, &str); 2] =
    [("cache_write_1h_tokens", "INTEGER"), ("retry_of", "TEXT")];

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
        let ledger = Self(path.to_path_buf());
        let conn = ledger.connect()?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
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
            CREATE TABLE IF NOT EXISTS gateway_admission_receipts (
                request_id TEXT PRIMARY KEY,
                receipt TEXT NOT NULL
            );",
        )?;
        for (column, kind) in ADDED_COLUMNS {
            if !has_column(&conn, column)? {
                conn.execute_batch(&format!(
                    "ALTER TABLE gateway_requests ADD COLUMN {column} {kind}"
                ))?;
            }
        }
        Ok(ledger)
    }

    fn connect(&self) -> Result<Connection> {
        let conn =
            Connection::open(&self.0).with_context(|| format!("open {}", self.0.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        Ok(conn)
    }

    // The serving process holds the ledger's exclusive lock before recovering prior admissions.
    pub fn recover(&self) -> Result<()> {
        self.connect()?.execute(
            "UPDATE gateway_requests SET outcome = 'unresolved' WHERE outcome = 'pending'",
            [],
        )?;
        Ok(())
    }

    pub fn reject(
        &self,
        app: &str,
        outcome: &str,
        selection: Option<(&str, &Route)>,
    ) -> Result<()> {
        self.connect()?.execute(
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
    pub fn admit(
        &self,
        retry_of: Option<&str>,
        app_name: &str,
        app: &App,
        name: &str,
        route: &Route,
        reserve: i64,
    ) -> Result<Admission> {
        let mut conn = self.connect()?;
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
        let over_budget = totals.as_ref().is_some_and(|totals| {
            i128::from(totals.spent_micros) + i128::from(totals.held_micros) + i128::from(reserve)
                > i128::from(app.budget_micros)
        });
        let (decision, outcome, held) = if rate_limited {
            (Admission::RateLimited(id.clone()), "rate_limited", None)
        } else if over_budget {
            (Admission::OverBudget(id.clone()), "over_budget", None)
        } else {
            (Admission::Accepted(id.clone()), "pending", Some(reserve))
        };
        tx.execute(
            "INSERT INTO gateway_requests (id, started_ms, app, route, provider, model, outcome, reserved_micros, retry_of)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![id, now, app_name, name, route.provider.name(), route.model, outcome, held, retry_of],
        )?;
        if let Some(totals) = totals.filter(|_| held.is_none()) {
            let receipt = AdmissionReceipt {
                schema: "relayorb.admission.v1",
                outcome,
                requests_per_minute: app.requests_per_minute,
                requests_in_window: calls,
                budget_micros: app.budget_micros.to_string(),
                spent_micros: totals.spent_micros.to_string(),
                held_micros: totals.held_micros.to_string(),
                required_micros: reserve.to_string(),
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
        self.connect()?.execute(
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
        let changed = self.connect()?.execute(
            "UPDATE gateway_requests SET outcome=?2, cost_micros=?3, input_tokens=?4,
                cache_read_tokens=?5, cache_write_tokens=?6, output_tokens=?7, cache_write_1h_tokens=?8
             WHERE id=?1 AND outcome='pending'",
            params![
                id,
                outcome,
                cost,
                usage.map(|value| value.input),
                usage.map(|value| value.cache_read),
                usage.map(|value| value.cache_write),
                usage.map(|value| value.output),
                usage.map(|value| value.cache_write_1h)
            ],
        )?;
        ensure!(changed == 1, "request {id} already settled or missing");
        Ok(())
    }

    pub fn reconcile(&self, id: &str, cost: i64) -> Result<()> {
        ensure!(cost >= 0, "cost must be nonnegative");
        let changed = self.connect()?.execute(
            "UPDATE gateway_requests SET outcome='reconciled', cost_micros=?2
             WHERE id=?1 AND outcome='unresolved'",
            params![id, cost],
        )?;
        ensure!(changed == 1, "no unresolved request with ID {id}");
        Ok(())
    }

    pub fn report(&self, app: Option<&str>, limit: u32) -> Result<Vec<RequestRow>> {
        report(&self.connect()?, app, i64::from(limit), false)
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
        totals(&self.connect()?, app)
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
    let added = if has_column(conn, "retry_of")? {
        "cache_write_1h_tokens, retry_of"
    } else {
        "NULL, NULL"
    };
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
            retry_of: row.get(16)?,
        })
    })?;
    Ok(records.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn totals(conn: &Connection, app: &str) -> Result<Totals> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(cost_micros),0),
                COALESCE(SUM(CASE WHEN outcome IN ('pending','unresolved') THEN reserved_micros ELSE 0 END),0)
         FROM gateway_requests WHERE app=?1",
        [app],
        |row| Ok(Totals { spent_micros: row.get(0)?, held_micros: row.get(1)? }),
    )?)
}

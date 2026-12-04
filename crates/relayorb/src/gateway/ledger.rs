use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;

use super::config::{App, Route, Usage};
use crate::store::now_ms;

#[derive(Clone)]
pub struct Ledger(PathBuf);

pub enum Admission {
    Accepted(String),
    RateLimited,
    OverBudget,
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
                ON gateway_requests(app, started_ms DESC);",
        )?;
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

    pub fn admit(
        &self,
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
             WHERE app = ?1 AND started_ms > ?2 AND reserved_micros IS NOT NULL",
            params![app_name, now - 60_000],
            |row| row.get(0),
        )?;
        let (decision, outcome, held) = if calls >= app.requests_per_minute {
            (Admission::RateLimited, "rate_limited", None)
        } else {
            let totals = totals(&tx, app_name)?;
            let committed = i128::from(totals.spent_micros) + i128::from(totals.held_micros);
            if committed + i128::from(reserve) > i128::from(app.budget_micros) {
                (Admission::OverBudget, "over_budget", None)
            } else {
                (Admission::Accepted(id.clone()), "pending", Some(reserve))
            }
        };
        tx.execute(
            "INSERT INTO gateway_requests (id, started_ms, app, route, provider, model, outcome, reserved_micros)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![id, now, app_name, name, route.provider.name(), route.model, outcome, held],
        )?;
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
                cache_read_tokens=?5, cache_write_tokens=?6, output_tokens=?7
             WHERE id=?1 AND outcome='pending'",
            params![
                id,
                outcome,
                cost,
                usage.map(|value| value.input),
                usage.map(|value| value.cache_read),
                usage.map(|value| value.cache_write),
                usage.map(|value| value.output)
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
        let conn = self.connect()?;
        let mut statement = conn.prepare(
            "SELECT id, started_ms, app, route, provider, model, outcome, provider_status,
                provider_request_id, reserved_micros, cost_micros, input_tokens,
                cache_read_tokens, cache_write_tokens, output_tokens
             FROM gateway_requests WHERE (?1 IS NULL OR app=?1) ORDER BY started_ms DESC, rowid DESC LIMIT ?2",
        )?;
        let records = statement.query_map(params![app, limit], |row| {
            let input: Option<u64> = row.get(11)?;
            let usage = if let Some(input) = input {
                Some(Usage {
                    input,
                    cache_read: row.get(12)?,
                    cache_write: row.get(13)?,
                    output: row.get(14)?,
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
            })
        })?;
        Ok(records.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn totals(&self, app: &str) -> Result<Totals> {
        totals(&self.connect()?, app)
    }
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

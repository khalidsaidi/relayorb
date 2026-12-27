//! Prompts and answers in the ledger's own database, for a number of days, so that the dashboard
//! can show them next to their request.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::{content::plain, deliver::Item, lock, Event};
use crate::{
    gateway::{
        db::args,
        ledger::{Ledger, RequestFilter},
        people::Actor,
    },
    store::now_ms,
};

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_contents (
        id TEXT PRIMARY KEY,
        saved_ms INTEGER NOT NULL,
        expires_ms INTEGER NOT NULL,
        input TEXT NOT NULL,
        output TEXT NOT NULL,
        truncated INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS gateway_contents_expires ON gateway_contents(expires_ms);";

const DAY_MS: i64 = 86_400_000;
/// How often to save what came in.
const TICK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1_000 });
const TIDY: Duration = Duration::from_secs(600);
/// The most requests that wait to be saved, and the most memory they take. What comes on top while
/// the database is slow isn't kept.
const WAITING: usize = 10_000;
const WAITING_BYTES: usize = 64 * 1024 * 1024;
/// Budgets are checked in between, so one change stays short.
const AT_ONCE_BYTES: usize = 1024 * 1024;
const AT_ONCE: usize = 200;

#[derive(Default)]
struct Waiting {
    events: Vec<Arc<Event>>,
    bytes: usize,
}

/// Saves the text of requests, and removes it when its time is over.
pub struct Keeper {
    /// None if the config doesn't ask to keep any.
    days: Option<i64>,
    waiting: Mutex<Waiting>,
    /// Whoever holds this is saving.
    turn: tokio::sync::Mutex<()>,
    full: AtomicBool,
}

impl Keeper {
    pub fn new(days: Option<u32>) -> Self {
        Self {
            days: days.map(i64::from),
            waiting: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
            full: AtomicBool::new(false),
        }
    }

    pub fn push(&self, event: &Arc<Event>) {
        let content = event.content.as_ref();
        if self.days.is_none()
            || content.is_none_or(|it| it.input.is_empty() && it.output.is_empty())
        {
            return;
        }
        let mut waiting = lock(&self.waiting);
        let bytes = event.bytes();
        let full = waiting.events.len() >= WAITING || waiting.bytes + bytes > WAITING_BYTES;
        if !full {
            waiting.bytes += bytes;
            waiting.events.push(event.clone());
        }
        drop(waiting);
        if self.full.swap(full, Ordering::Relaxed) != full && full {
            eprintln!("The database is too slow to keep every prompt and answer, so some are lost");
        }
    }

    /// Saves and tidies for as long as the gateway runs.
    pub async fn run(&self, ledger: &Ledger) {
        let mut tidied: Option<Instant> = None;
        loop {
            self.save(ledger).await;
            // Text from before the setting was turned off has to go too.
            if tidied.is_none_or(|when| when.elapsed() > TIDY) {
                tidied = Some(Instant::now());
                self.tidy(ledger).await;
            }
            tokio::time::sleep(TICK).await;
        }
    }

    /// Saves everything that waits.
    pub async fn save(&self, ledger: &Ledger) {
        let Some(days) = self.days else { return };
        let _turn = self.turn.lock().await;
        let events = std::mem::take(&mut *lock(&self.waiting)).events;
        let mut events = events.into_iter().peekable();
        while events.peek().is_some() {
            let (mut some, mut bytes) = (Vec::new(), 0);
            while some.len() < AT_ONCE && bytes < AT_ONCE_BYTES {
                let Some(event) = events.next() else { break };
                bytes += event.bytes();
                some.push(event);
            }
            // Writing long texts as JSON would hold up requests on this thread.
            let rows = tokio::task::spawn_blocking(move || {
                let now = now_ms();
                let row = |event: Arc<Event>| {
                    let content = event.content.as_ref()?;
                    Some(args![
                        &event.id,
                        now,
                        now + days * DAY_MS,
                        plain(&content.input).to_string(),
                        plain(&content.output).to_string(),
                        content.truncated
                    ])
                };
                some.into_iter().filter_map(row).collect::<Vec<_>>()
            });
            let Ok(rows) = rows.await else { continue };
            let (done, saved) = tokio::sync::oneshot::channel();
            let sent = ledger.keep(move |db| {
                let result = db.execute_many(
                    "INSERT INTO gateway_contents
                        (id, saved_ms, expires_ms, input, output, truncated)
                     VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT (id) DO UPDATE SET input=excluded.input, output=excluded.output,
                        truncated=excluded.truncated",
                    rows,
                );
                let _ = done.send(());
                result.map(drop).context("keep prompts and answers")
            });
            if sent.is_ok() {
                let _ = saved.await;
            }
        }
    }

    /// Removes what has been kept long enough, a little at a time.
    pub async fn tidy(&self, ledger: &Ledger) {
        loop {
            let now = now_ms();
            // A setting that was lowered counts for what is there already.
            let oldest = self.days.map_or(0, |days| now - days * DAY_MS);
            let (done, removed) = tokio::sync::oneshot::channel();
            let sent = ledger.keep(move |db| {
                if !db.is_postgres() {
                    // Without this, the text would stay readable in the file for a while.
                    db.batch("PRAGMA secure_delete=ON")?;
                }
                let count = db.execute(
                    "DELETE FROM gateway_contents WHERE id IN (SELECT id FROM gateway_contents
                     WHERE expires_ms <= ?1 OR saved_ms <= ?2 LIMIT 200)",
                    args![now, oldest],
                );
                let _ = done.send(count.as_ref().map_or(0, |count| *count));
                count.map(drop).context("remove old prompts and answers")
            });
            if sent.is_err() || removed.await.unwrap_or(0) == 0 {
                return;
            }
        }
    }
}

/// What was asked and answered, if `actor` may see the request. None if there is no such request
/// for them.
pub fn read(ledger: &Ledger, actor: &Actor, id: String) -> Result<Option<Value>> {
    let filter = RequestFilter {
        id: Some(id.clone()),
        limit: Some(1),
        ..RequestFilter::default()
    };
    if id.is_empty() || ledger.requests(actor, filter)?.is_empty() {
        return Ok(None);
    }
    ledger.read(move |db| {
        let found = db.query(
            "SELECT input, output, truncated, saved_ms, expires_ms FROM gateway_contents
             WHERE id=?1 AND expires_ms > ?2",
            args![id, now_ms()],
        )?;
        let Some(row) = found.first() else {
            return Ok(Some(json!({"kept":false})));
        };
        let messages =
            |index| Ok::<Value, anyhow::Error>(serde_json::from_str(&row.get::<String>(index)?)?);
        Ok(Some(json!({
            "kept": true,
            "input": messages(0)?,
            "output": messages(1)?,
            "truncated": row.get::<i64>(2)? != 0,
            "saved_ms": row.get::<i64>(3)?,
            "expires_ms": row.get::<i64>(4)?,
        })))
    })
}

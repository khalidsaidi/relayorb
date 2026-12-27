//! What the ledger keeps about agents: the passes of calls that are under way, whose tasks are
//! whose, and who wants to hear about them.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    account::{Account, Heard},
    admin::ChainFilter,
    chain::{trace_of, Fence, Link, PASS_PREFIX},
    settings::Agent,
};
use crate::{
    gateway::{
        config::{digest, App, Config},
        db::{args, Db, Row},
        ledger::{bounded, has_column, rows, Caller, Ledger, RequestRow},
        people::Actor,
    },
    store::now_ms,
};

pub const SCHEMA: &str = "CREATE INDEX IF NOT EXISTS gateway_requests_chain
        ON gateway_requests(chain) WHERE chain IS NOT NULL;
    -- Without what was refused, so that an agent that goes on asking doesn't slow anyone down.
    CREATE INDEX IF NOT EXISTS gateway_requests_chain_used
        ON gateway_requests(chain) WHERE chain IS NOT NULL
            AND outcome NOT IN ('rate_limited','over_budget','blocked','chain_limit');
    CREATE TABLE IF NOT EXISTS gateway_passes (
        digest BLOB PRIMARY KEY,
        request TEXT NOT NULL,
        agent TEXT NOT NULL,
        link TEXT NOT NULL,
        holder TEXT NOT NULL,
        expires_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS gateway_passes_request ON gateway_passes(request);
    CREATE INDEX IF NOT EXISTS gateway_passes_time ON gateway_passes(expires_ms);
    CREATE TABLE IF NOT EXISTS gateway_agent_tasks (
        agent TEXT NOT NULL,
        id TEXT NOT NULL,
        context TEXT NOT NULL,
        owner TEXT NOT NULL,
        request TEXT NOT NULL,
        link TEXT NOT NULL,
        state TEXT NOT NULL,
        said_bytes INTEGER NOT NULL,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL,
        PRIMARY KEY (agent, id)
    );
    CREATE INDEX IF NOT EXISTS gateway_agent_tasks_owner
        ON gateway_agent_tasks(owner, agent, updated_ms DESC);
    CREATE TABLE IF NOT EXISTS gateway_agent_contexts (
        agent TEXT NOT NULL,
        id TEXT NOT NULL,
        owner TEXT NOT NULL,
        used_ms INTEGER NOT NULL,
        PRIMARY KEY (agent, id)
    );
    CREATE TABLE IF NOT EXISTS gateway_agent_webhooks (
        agent TEXT NOT NULL,
        task TEXT NOT NULL,
        id TEXT NOT NULL,
        owner TEXT NOT NULL,
        settings TEXT NOT NULL,
        seen TEXT NOT NULL,
        tries INTEGER NOT NULL,
        next_ms INTEGER NOT NULL,
        until_ms INTEGER NOT NULL,
        PRIMARY KEY (agent, task, id)
    );
    CREATE INDEX IF NOT EXISTS gateway_agent_webhooks_due ON gateway_agent_webhooks(next_ms);";

/// Adds what came after the first tables.
pub fn upgrade(db: &mut Db) -> Result<()> {
    if !has_column(db, "gateway_agent_tasks", "account")? {
        db.batch("ALTER TABLE gateway_agent_tasks ADD COLUMN account TEXT")?;
    }
    Ok(())
}

/// How long a pass still works once its call is over, for what an agent does last.
const GRACE_MS: i64 = 60_000;
/// How long the ledger remembers whose a finished task is.
const REMEMBERED_MS: i64 = 90 * 86_400_000;

/// What a part of a chain has spent and holds, and how many calls it has made.
pub fn so_far(db: &mut Db, fence: &Fence) -> Result<(i64, i64, u32)> {
    let row = db.query_one(
        "SELECT CAST(COALESCE(SUM(cost_micros),0) AS BIGINT),
            CAST(COALESCE(SUM(CASE WHEN outcome IN ('pending','unresolved')
                THEN reserved_micros END),0) AS BIGINT),
            COUNT(CASE WHEN retry_of IS NULL THEN 1 END)
         FROM gateway_requests WHERE chain=?1 AND substr(path,1,?3)=?2
            AND outcome NOT IN ('rate_limited','over_budget','blocked','chain_limit')",
        args![&fence.chain, &fence.path, fence.path.len() as u64],
    )?;
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

/// All that a chain did, or as much of it as someone may see.
#[derive(Clone, Debug, Serialize)]
pub struct Whole {
    pub chain: String,
    pub app: String,
    pub started_ms: i64,
    pub requests: u64,
    pub running: u64,
    pub cost_micros: i64,
    pub held_micros: i64,
    pub trace_id: String,
    /// The first agent that was called.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

const WHOLE: &str = "chain, MIN(app), MIN(started_ms), COUNT(*),
    COUNT(CASE WHEN outcome='pending' THEN 1 END),
    CAST(COALESCE(SUM(cost_micros),0) AS BIGINT),
    CAST(COALESCE(SUM(CASE WHEN outcome IN ('pending','unresolved')
        THEN reserved_micros END),0) AS BIGINT), MIN(trace)";

fn whole(db: &mut Db, row: &Row) -> Result<Whole> {
    let chain: String = row.get(0)?;
    let first = db.query(
        "SELECT model FROM gateway_requests WHERE chain=?1 AND provider='a2a'
         ORDER BY started_ms, LENGTH(path), id LIMIT 1",
        args![&chain],
    )?;
    let agent = first.first().map(|row| row.get(0)).transpose()?;
    let trace: Option<String> = row.get(7)?;
    Ok(Whole {
        trace_id: trace.unwrap_or_else(|| trace_of(&chain)),
        chain,
        app: row.get(1)?,
        started_ms: row.get(2)?,
        requests: row.get(3)?,
        running: row.get(4)?,
        cost_micros: row.get(5)?,
        held_micros: row.get(6)?,
        agent,
    })
}

/// How many steps of a chain are read.
const STEPS: i64 = 2_000;

/// The latest chains first.
pub fn chains(db: &mut Db, actor: &Actor, filter: &ChainFilter) -> Result<Vec<Whole>> {
    let mut args = args![filter.since_ms.unwrap_or(0)];
    let mut condition = "chain IS NOT NULL AND started_ms>=?1".to_owned();
    if let Some(app) = filter.app.as_ref().filter(|app| !app.is_empty()) {
        args.push(app.into());
        condition += &format!(" AND app=?{}", args.len());
    }
    condition += &actor.sight(&mut args);
    args.push(i64::from(filter.limit.unwrap_or(50)).into());
    args.push(i64::from(filter.offset.unwrap_or(0)).into());
    let sql = format!(
        "SELECT {WHOLE} FROM gateway_requests WHERE {condition} GROUP BY chain
         ORDER BY MIN(started_ms) DESC, chain LIMIT ?{} OFFSET ?{}",
        args.len() - 1,
        args.len()
    );
    let found = db.query(&sql, args)?;
    found.iter().map(|row| whole(db, row)).collect()
}

/// The chain with this name, or that a request with this ID is in, with its steps from the first
/// on.
pub fn chain(db: &mut Db, actor: &Actor, id: &str) -> Result<Option<(Whole, Vec<RequestRow>)>> {
    let by_request = db.query("SELECT chain FROM gateway_requests WHERE id=?1", args![id])?;
    let chain: Option<String> = match by_request.first() {
        Some(row) => row.get(0)?,
        None => None,
    };
    let mut args = args![chain.unwrap_or_else(|| id.to_owned())];
    let condition = "chain=?1".to_owned() + &actor.sight(&mut args);
    let sql = format!("SELECT {WHOLE} FROM gateway_requests WHERE {condition} GROUP BY chain");
    let found = db.query(&sql, args.clone())?;
    let Some(row) = found.first() else {
        return Ok(None);
    };
    let whole = whole(db, row)?;
    // The newest come first, and of a long chain the first steps say more.
    let skipped = i64::try_from(whole.requests)?.saturating_sub(STEPS).max(0);
    let mut steps = rows(db, &condition, args, STEPS, skipped)?;
    steps.reverse();
    Ok(Some((whole, steps)))
}

/// Whose pass it is: the caller that everything is charged to.
#[derive(Clone, Serialize, Deserialize)]
pub struct Holder {
    name: String,
    /// The settings of a key that neither the ledger nor the config file has.
    app: Option<App>,
    stored: bool,
    customer: Option<String>,
    tags: Vec<String>,
}

impl Holder {
    pub fn of(caller: &Caller, config: &Config) -> Self {
        let known = caller.stored || config.apps.contains_key(&caller.name);
        Self {
            name: caller.name.clone(),
            app: (!known).then(|| caller.app.clone()),
            stored: caller.stored,
            customer: caller.customer.clone(),
            tags: caller.tags.clone(),
        }
    }

    /// The caller as its key is now. None if the key doesn't work any more.
    pub fn caller(self, db: &mut Db, file: &Config) -> Result<Option<Caller>> {
        let app = if self.stored {
            let keys = db.query(
                "SELECT settings FROM gateway_keys WHERE name=?1 AND revoked_ms IS NULL
                 AND (expires_ms IS NULL OR expires_ms > ?2)",
                args![&self.name, now_ms()],
            )?;
            match keys.first() {
                Some(row) => Some(serde_json::from_str(&row.get::<String>(0)?)?),
                None => None,
            }
        } else {
            file.apps.get(&self.name).cloned().or(self.app)
        };
        let Some(app) = app else {
            return Ok(None);
        };
        let caller = Caller {
            name: self.name,
            app,
            stored: self.stored,
            ..Caller::default()
        };
        Ok(bounded(db, caller)?.map(|caller| Caller {
            customer: self.customer,
            tags: self.tags,
            ..caller
        }))
    }
}

/// Makes a pass for the agent whose call is `request`, and answers once it's saved.
pub async fn issue(
    ledger: &Ledger,
    config: &Config,
    caller: &Caller,
    link: Link,
    request: &str,
    agent: &str,
    hours: u32,
) -> Result<String> {
    let mut secret = [0; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut secret)
        .map_err(|_| anyhow::anyhow!("no random numbers"))?;
    let pass = format!("{PASS_PREFIX}{}", hex::encode(secret));
    let holder = Holder::of(caller, config);
    let row = args![
        &digest(&pass),
        request,
        agent,
        serde_json::to_string(&link)?,
        serde_json::to_string(&holder)?,
        now_ms() + i64::from(hours) * 3_600_000,
    ];
    ledger
        .store(move |db| db.execute("INSERT INTO gateway_passes VALUES (?1,?2,?3,?4,?5,?6)", row))
        .await?;
    Ok(pass)
}

/// Lets the passes of a call end soon, because its work is done.
pub fn expire(db: &mut Db, request: &str) -> Result<()> {
    let end = now_ms() + GRACE_MS;
    db.execute(
        "UPDATE gateway_passes SET expires_ms=?2 WHERE request=?1 AND expires_ms>?2",
        args![request, end],
    )?;
    Ok(())
}

/// The caller that a pass stands for. Its limits are those of the first caller's key as they are
/// now. What it may use is up to the agent that has the pass, too.
pub fn holder(db: &mut Db, digest: &[u8; 32], file: &Config) -> Result<Option<Caller>> {
    let found = db.query(
        "SELECT link, holder FROM gateway_passes WHERE digest=?1 AND expires_ms>?2",
        args![digest, now_ms()],
    )?;
    let Some(row) = found.first() else {
        return Ok(None);
    };
    let link: Link = serde_json::from_str(&row.get::<String>(0)?)?;
    let holder: Holder = serde_json::from_str(&row.get::<String>(1)?)?;
    let Some(mut caller) = holder.caller(db, file)? else {
        return Ok(None);
    };
    caller.link = Some(link.into());
    Ok(Some(caller))
}

/// Whose tasks these are. An agent that works for a key doesn't see the key's other tasks.
pub fn owner(caller: &Caller) -> String {
    let link = caller.link.as_ref();
    match link.and_then(|link| link.agents.last()) {
        Some(agent) => format!("{}\n{agent}", caller.name),
        None => caller.name.clone(),
    }
}

/// A task that an agent has made for someone.
#[derive(Clone, Debug)]
pub struct Task {
    pub agent: String,
    pub id: String,
    pub context: String,
    pub owner: String,
    /// The last request that was about it.
    pub request: String,
    pub link: Link,
    /// As in the protocol, such as `TASK_STATE_WORKING`.
    pub state: String,
    /// How much text the message to the agent had, for prices by token.
    pub said_bytes: u64,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub account: Account,
}

const TASK: &str = "SELECT agent, id, context, owner, request, link, state, said_bytes, created_ms,
    updated_ms, account FROM gateway_agent_tasks";

fn task(row: &crate::gateway::db::Row) -> Result<Task> {
    Ok(Task {
        agent: row.get(0)?,
        id: row.get(1)?,
        context: row.get(2)?,
        owner: row.get(3)?,
        request: row.get(4)?,
        link: serde_json::from_str(&row.get::<String>(5)?)?,
        state: row.get(6)?,
        said_bytes: row.get(7)?,
        created_ms: row.get(8)?,
        updated_ms: row.get(9)?,
        account: match row.get::<Option<String>>(10)? {
            Some(text) => serde_json::from_str(&text)?,
            None => Account::default(),
        },
    })
}

/// Finds a task. The caller has to see whether it's theirs.
pub fn find(db: &mut Db, agent: &str, id: &str) -> Result<Option<Task>> {
    let found = db.query(
        &format!("{TASK} WHERE agent=?1 AND id=?2"),
        args![agent, id],
    )?;
    found.first().map(task).transpose()
}

/// Which tasks to list.
pub struct Wanted {
    pub agent: String,
    pub owner: String,
    pub context: Option<String>,
    pub states: Option<String>,
    pub since_ms: Option<i64>,
    /// The time and the ID of the last task on the page before.
    pub after: Option<(i64, String)>,
    pub limit: u32,
}

/// A page of someone's tasks, the last changed first, and how many there are on all pages.
pub fn list(db: &mut Db, wanted: &Wanted) -> Result<(Vec<Task>, u64)> {
    let mut condition = "owner=?1 AND agent=?2".to_owned();
    let mut all = args![&wanted.owner, &wanted.agent];
    let mut also = |text: &str, value: Option<crate::gateway::db::Value>| {
        if let Some(value) = value {
            all.push(value);
            condition += &text.replace("?N", &format!("?{}", all.len()));
        }
    };
    also(" AND context=?N", wanted.context.clone().map(Into::into));
    also(" AND state=?N", wanted.states.clone().map(Into::into));
    also(" AND updated_ms>=?N", wanted.since_ms.map(Into::into));
    let count: u64 = db
        .query_one(
            &format!("SELECT COUNT(*) FROM gateway_agent_tasks WHERE {condition}"),
            all.clone(),
        )?
        .get(0)?;
    if let Some((time, id)) = &wanted.after {
        all.extend(args![*time, id]);
        let last = all.len();
        condition += &format!(
            " AND (updated_ms<?{0} OR (updated_ms=?{0} AND id>?{last}))",
            last - 1
        );
    }
    all.push(wanted.limit.into());
    let sql = format!(
        "{TASK} WHERE {condition} ORDER BY updated_ms DESC, id LIMIT ?{}",
        all.len()
    );
    let tasks = db
        .query(&sql, all)?
        .iter()
        .map(task)
        .collect::<Result<_>>()?;
    Ok((tasks, count))
}

/// Notes that a context is someone's. False if it's someone else's.
pub fn claim_context(db: &mut Db, agent: &str, id: &str, owner: &str) -> Result<bool> {
    let now = now_ms();
    db.execute(
        "INSERT INTO gateway_agent_contexts VALUES (?1,?2,?3,?4)
         ON CONFLICT (agent, id) DO UPDATE SET used_ms=excluded.used_ms
            WHERE gateway_agent_contexts.owner=excluded.owner",
        args![agent, id, owner, now],
    )?;
    let owns: String = db
        .query_one(
            "SELECT owner FROM gateway_agent_contexts WHERE agent=?1 AND id=?2",
            args![agent, id],
        )?
        .get(0)?;
    Ok(owns == owner)
}

/// Keeps a task as the agent last described it, with one more request that is about it. False if
/// it's someone else's.
pub fn keep(db: &mut Db, task: &Task) -> Result<bool> {
    let changed = db.execute(
        "INSERT INTO gateway_agent_tasks (agent, id, context, owner, request, link, state,
            said_bytes, created_ms, updated_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT (agent, id) DO UPDATE SET request=excluded.request, link=excluded.link,
            state=excluded.state, said_bytes=excluded.said_bytes, updated_ms=excluded.updated_ms
            WHERE gateway_agent_tasks.owner=excluded.owner",
        args![
            &task.agent,
            &task.id,
            &task.context,
            &task.owner,
            &task.request,
            serde_json::to_string(&task.link)?,
            &task.state,
            task.said_bytes,
            task.created_ms,
            task.updated_ms,
        ],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    // Written first, the row belongs to this gateway until the end.
    if let Some(mut now) = find(db, &task.agent, &task.id)? {
        (now.account.open).push((task.request.clone(), task.said_bytes));
        save_account(db, &now)?;
    }
    Ok(true)
}

fn save_account(db: &mut Db, task: &Task) -> Result<()> {
    db.execute(
        "UPDATE gateway_agent_tasks SET account=?3 WHERE agent=?1 AND id=?2",
        args![&task.agent, &task.id, serde_json::to_string(&task.account)?],
    )?;
    Ok(())
}

/// The end of a task's work, or of one request about it.
pub struct End {
    pub agent: String,
    pub settings: Agent,
    pub task: String,
    pub state: String,
    /// How requests that waited for this end. None if the agent goes on.
    pub outcome: Option<&'static str>,
    pub heard: Heard,
    /// A request that settles itself.
    pub own: Option<String>,
}

/// Charges what the agent wrote since the last time. Requests that waited for it are settled, and
/// what is left for the request that settles itself is returned, in bytes.
pub fn end(db: &mut Db, end: &End) -> Result<usize> {
    // Written first, the row belongs to this gateway until the end.
    db.execute(
        "UPDATE gateway_agent_tasks SET updated_ms=updated_ms WHERE agent=?1 AND id=?2",
        args![&end.agent, &end.task],
    )?;
    let mut task = find(db, &end.agent, &end.task)?.context("the task is gone")?;
    let mut waiting = Vec::new();
    let mut at_work = Vec::new();
    for (request, said) in std::mem::take(&mut task.account.open) {
        if end.own.as_ref() == Some(&request) {
            continue;
        }
        let row = db.query(
            "SELECT outcome FROM gateway_requests WHERE id=?1",
            args![&request],
        )?;
        let outcome: Option<String> = row.first().map(|row| row.get(0)).transpose()?;
        match outcome.as_deref() {
            Some("task_open") => waiting.push((request, said)),
            Some("pending") => at_work.push((request, said)),
            _ => {}
        }
    }
    // The request that is still being answered hears the end itself.
    if end.own.is_none() && !at_work.is_empty() {
        return Ok(0);
    }
    let mut left = task.account.charge(&end.heard);
    if let Some(outcome) = end.outcome {
        let last = waiting.len();
        for (place, (request, said)) in waiting.drain(..).enumerate() {
            let is_last = end.own.is_none() && place + 1 == last;
            let written = match is_last {
                true => left,
                false => left.min(end.settings.most_written()),
            };
            left -= written;
            let cost = match is_last && outcome == "task_rejected" {
                true => 0,
                false => (end.settings).cost(usize::try_from(said).unwrap_or(usize::MAX), written),
            };
            settle_open(db, &request, outcome, cost)?;
            expire(db, &request)?;
        }
        change(db, &end.agent, &end.task, &end.state)?;
    }
    task.account.open = waiting;
    task.account.open.append(&mut at_work);
    save_account(db, &task)?;
    Ok(left)
}

/// Notes that an agent doesn't know a task any more.
pub fn lose(db: &mut Db, agent: &str, id: &str) -> Result<()> {
    change(db, agent, id, "TASK_STATE_FAILED")?;
    give_up(db, agent, id)
}

/// Lets the requests about a task keep the most that they could cost, as nobody will know better.
fn give_up(db: &mut Db, agent: &str, id: &str) -> Result<()> {
    // Written first, the row belongs to this gateway until the end.
    db.execute(
        "UPDATE gateway_agent_tasks SET updated_ms=updated_ms WHERE agent=?1 AND id=?2",
        args![agent, id],
    )?;
    let Some(mut task) = find(db, agent, id)? else {
        return Ok(());
    };
    for (request, said) in std::mem::take(&mut task.account.open) {
        let row = db.query(
            "SELECT outcome FROM gateway_requests WHERE id=?1",
            args![&request],
        )?;
        let outcome: Option<String> = row.first().map(|row| row.get(0)).transpose()?;
        if outcome.as_deref() == Some("pending") {
            // It's still being answered, and settles itself.
            task.account.open.push((request, said));
            continue;
        }
        db.execute(
            "UPDATE gateway_requests SET outcome='interrupted_estimate'
             WHERE id=?1 AND outcome='task_open'",
            args![&request],
        )?;
        expire(db, &request)?;
    }
    save_account(db, &task)
}

/// Notes a task's new state.
pub fn change(db: &mut Db, agent: &str, id: &str, state: &str) -> Result<()> {
    db.execute(
        "UPDATE gateway_agent_tasks SET state=?3, updated_ms=?4
         WHERE agent=?1 AND id=?2 AND state<>?3",
        args![agent, id, state, now_ms()],
    )?;
    Ok(())
}

/// Replaces what was charged for a task that went on after its answer.
fn settle_open(db: &mut Db, request: &str, outcome: &str, cost: i64) -> Result<()> {
    db.execute(
        "UPDATE gateway_requests SET outcome=?2, cost_micros=?3, ended_ms=?4
         WHERE id=?1 AND outcome='task_open'",
        args![request, outcome, cost, now_ms()],
    )?;
    Ok(())
}

/// Forgets passes that no longer work, and tasks from long ago.
pub fn tidy(db: &mut Db) -> Result<()> {
    let now = now_ms();
    db.execute(
        "DELETE FROM gateway_passes WHERE expires_ms<?1",
        args![now - 86_400_000],
    )?;
    let old = now - REMEMBERED_MS;
    db.execute(
        "DELETE FROM gateway_agent_tasks WHERE updated_ms<?1",
        args![old],
    )?;
    db.execute(
        "DELETE FROM gateway_agent_contexts WHERE used_ms<?1",
        args![old],
    )?;
    // What nobody heard the end of keeps its cost, but nothing works on it any more.
    let sql = format!("{WEBHOOK} WHERE id=?1 AND until_ms<?2");
    for row in &db.query(&sql, args![OWN, now])? {
        let it = webhook(row)?;
        give_up(db, &it.agent, &it.task)?;
    }
    db.execute(
        "DELETE FROM gateway_agent_webhooks WHERE until_ms<?1",
        args![now],
    )?;
    Ok(())
}

/// The ID of the webhook by which the gateway itself follows a task, to learn what it cost.
pub const OWN: &str = "";

/// Where someone wants to hear about a task.
#[derive(Clone, Debug)]
pub struct Webhook {
    pub agent: String,
    pub task: String,
    pub id: String,
    pub owner: String,
    /// The address and its secrets, sealed if the gateway has an admin key.
    pub settings: String,
    /// What was last sent.
    pub seen: String,
    pub tries: u32,
    pub until_ms: i64,
    /// When its turn is, if nobody changes it meanwhile.
    pub next_ms: i64,
}

const WEBHOOK: &str = "SELECT agent, task, id, owner, settings, seen, tries, until_ms, next_ms
    FROM gateway_agent_webhooks";

fn webhook(row: &crate::gateway::db::Row) -> Result<Webhook> {
    Ok(Webhook {
        agent: row.get(0)?,
        task: row.get(1)?,
        id: row.get(2)?,
        owner: row.get(3)?,
        settings: row.get(4)?,
        seen: row.get(5)?,
        tries: row.get(6)?,
        until_ms: row.get(7)?,
        next_ms: row.get(8)?,
    })
}

pub fn add_webhook(db: &mut Db, it: &Webhook) -> Result<()> {
    db.execute(
        "INSERT INTO gateway_agent_webhooks VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT (agent, task, id) DO UPDATE SET settings=excluded.settings,
            seen=excluded.seen, tries=0, next_ms=excluded.next_ms, until_ms=excluded.until_ms",
        args![
            &it.agent,
            &it.task,
            &it.id,
            &it.owner,
            &it.settings,
            &it.seen,
            it.tries,
            now_ms(),
            it.until_ms,
        ],
    )?;
    Ok(())
}

pub fn webhooks(db: &mut Db, agent: &str, task: &str) -> Result<Vec<Webhook>> {
    let sql = format!("{WEBHOOK} WHERE agent=?1 AND task=?2 AND id<>'' ORDER BY id");
    let found = db.query(&sql, args![agent, task])?;
    found.iter().map(webhook).collect()
}

pub fn remove_webhook(db: &mut Db, agent: &str, task: &str, id: &str) -> Result<()> {
    db.execute(
        "DELETE FROM gateway_agent_webhooks WHERE agent=?1 AND task=?2 AND id=?3",
        args![agent, task, id],
    )?;
    Ok(())
}

pub fn has_due_webhooks(db: &mut Db) -> Result<bool> {
    let sql = "SELECT 1 FROM gateway_agent_webhooks WHERE next_ms<=?1 AND until_ms>?1 LIMIT 1";
    Ok(!db.query(sql, args![now_ms()])?.is_empty())
}

/// Takes webhooks whose turn it is. Other gateways leave them alone for `lease_ms`.
pub fn due_webhooks(db: &mut Db, lease_ms: i64, most: usize) -> Result<Vec<Webhook>> {
    let now = now_ms();
    let sql = format!("{WEBHOOK} WHERE next_ms<=?1 AND until_ms>?1 ORDER BY next_ms LIMIT ?2");
    let found = db.query(&sql, args![now, most as u64])?;
    let mut mine = Vec::new();
    for row in &found {
        let mut it = webhook(row)?;
        it.next_ms = now + lease_ms;
        let taken = db.execute(
            "UPDATE gateway_agent_webhooks SET next_ms=?4
             WHERE agent=?1 AND task=?2 AND id=?3 AND next_ms<=?5",
            args![&it.agent, &it.task, &it.id, it.next_ms, now],
        )?;
        if taken > 0 {
            mine.push(it);
        }
    }
    Ok(mine)
}

/// Notes what a webhook got, and when it's next, unless someone has set it anew since.
pub fn webhook_heard(db: &mut Db, it: &Webhook, wait_ms: i64) -> Result<()> {
    db.execute(
        "UPDATE gateway_agent_webhooks SET seen=?4, tries=?5, next_ms=?6
         WHERE agent=?1 AND task=?2 AND id=?3 AND next_ms=?7",
        args![
            &it.agent,
            &it.task,
            &it.id,
            &it.seen,
            it.tries,
            now_ms() + wait_ms,
            it.next_ms,
        ],
    )?;
    Ok(())
}

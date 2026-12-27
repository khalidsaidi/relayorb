//! News about tasks for clients that don't wait. The gateway looks after a task itself and tells
//! the client, so this works with every agent, also with those that have no such thing.

use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    calls::Visit,
    store::{self, Holder, Webhook},
    upstream::forwarded,
    wire::{self, Method, Problem, Version},
};
use crate::{
    gateway::{
        config::digest,
        http::{complain, Gateway},
        mcp::settings::Access,
    },
    store::now_ms,
};

/// How long another gateway leaves a task alone that this one looks after.
const LEASE_MS: i64 = 60_000;
/// How often an address that doesn't answer is tried for one piece of news.
const MOST_TRIES: u32 = 8;
const MOST_PER_TASK: usize = 10;
/// How many tasks are looked after at once.
const AT_ONCE: usize = 64;
/// How long looking after one may take. It ends before another gateway takes over.
const PATIENCE: Duration = Duration::from_secs(45);

/// What the ledger keeps about someone who wants news. It has secrets in it.
#[derive(Serialize, Deserialize)]
struct Subscriber {
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    /// The scheme and the credentials of the Authorization header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authentication: Option<(String, String)>,
    version: Version,
    holder: Holder,
    /// Headers that the caller sent for the agent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
}

const SEALED: &str = "sealed:";

fn place(agent: &str, task: &str) -> String {
    format!("a2a news {agent} {task}")
}

fn invalid(what: impl Into<String>) -> Problem {
    Problem::new(wire::INVALID_PARAMS, what)
}

/// Whether an address belongs to the public internet.
fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(it) => {
            let [a, b, c, _] = it.octets();
            !(it.is_private()
                || it.is_loopback()
                || it.is_link_local()
                || it.is_broadcast()
                || it.is_documentation()
                || it.is_multicast()
                || a == 0
                || a >= 240
                // Shared by providers, for benchmarks, and for protocols.
                || (a == 100 && (64..128).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
                || (a == 192 && b == 0 && c == 0))
        }
        IpAddr::V6(it) => {
            let parts = it.segments();
            // Ways to write an IPv4 address: mapped, NAT64 and 6to4.
            let within = match parts {
                [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
                    Some((high, low))
                }
                [0x2002, high, low, ..] => Some((high, low)),
                _ => None,
            };
            if let Some((high, low)) = within {
                let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
                return is_public(IpAddr::from([a, b, c, d]));
            }
            // Only 2000::/3 is public, without what is for documents and tunnels.
            (parts[0] & 0xe000) == 0x2000
                && !(parts[0] == 0x2001 && (parts[1] == 0xdb8 || parts[1] < 0x200))
        }
    }
}

/// Where to send news. Names are looked up here, so that they can't point elsewhere later.
async fn reach(url: &str, allows_private: bool) -> Result<(reqwest::Url, String, Vec<SocketAddr>)> {
    let url = reqwest::Url::parse(url).context("the address isn't valid")?;
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && allows_private),
        "the address must start with https://"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "the address can't have a password in it. Use authentication"
    );
    let host = url
        .host_str()
        .context("the address has no host")?
        .to_owned();
    let port = url.port_or_known_default().unwrap_or(443);
    let bare = host.trim_matches(['[', ']']);
    let found: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((bare, port)),
    )
    .await
    .context("its name can't be found")?
    .with_context(|| format!("{host} can't be found"))?
    .collect();
    ensure!(!found.is_empty(), "{host} can't be found");
    ensure!(
        allows_private || found.iter().all(|it| is_public(it.ip())),
        "{host} is in a private network. An admin can allow that with a2a.allow_private_webhooks"
    );
    Ok((url, host, found))
}

fn read(visit: &Visit, config: &Value) -> Result<Subscriber, Problem> {
    let text = |value: &Value| {
        value
            .as_str()
            .filter(|it| !it.is_empty())
            .map(str::to_owned)
    };
    let url = text(&config["url"]).ok_or_else(|| invalid("Push notifications need a url."))?;
    let authentication = match &config["authentication"] {
        Value::Null => None,
        it => {
            let scheme = text(&it["scheme"])
                .ok_or_else(|| invalid("The authentication needs a scheme, such as Bearer."))?;
            let credentials = text(&it["credentials"]).ok_or_else(|| {
                invalid(
                    "The authentication needs credentials. RelayOrb sends them in the \
                     Authorization header.",
                )
            })?;
            Some((scheme, credentials))
        }
    };
    let token = text(&config["token"]);
    let version = match config["version"].as_str() {
        Some("0.3") => Version::Old,
        _ => Version::New,
    };
    let has_vault = visit.state.mcp.vault.is_some();
    if (token.is_some() || authentication.is_some()) && !has_vault {
        return Err(invalid(
            "This gateway can't keep the token or credentials of push notifications safe, because \
             it has no admin key. Leave them out, or ask whoever runs it to set admin_key_env.",
        ));
    }
    Ok(Subscriber {
        url,
        token,
        authentication,
        version,
        ..this_gateway(visit)
    })
}

/// What it takes to ask about a task again for the same caller.
fn this_gateway(visit: &Visit) -> Subscriber {
    let has_vault = visit.state.mcp.vault.is_some();
    let mut own = forwarded(&visit.name, &visit.agent, &visit.headers);
    own.remove("a2a-extensions");
    let headers = own
        .iter()
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())));
    Subscriber {
        url: String::new(),
        token: None,
        authentication: None,
        version: Version::New,
        holder: Holder::of(&visit.caller, &visit.state.file),
        headers: match has_vault {
            true => headers.collect(),
            false => BTreeMap::new(),
        },
        secret: has_vault.then(|| hex::encode(visit.secret)),
    }
}

/// Follows a task that goes on after its answer, because its price is only known at its end.
pub async fn follow(visit: &Visit, task: &str) {
    let sealed = seal(&visit.state, &visit.name, task, &this_gateway(visit));
    let saved = async {
        let webhook = Webhook {
            settings: sealed?,
            agent: visit.name.clone(),
            task: task.to_owned(),
            id: store::OWN.to_owned(),
            owner: visit.owner(),
            seen: String::new(),
            tries: 0,
            until_ms: now_ms() + i64::from(visit.handling().task_hours) * 3_600_000,
        };
        let ledger = &visit.state.ledger;
        ledger
            .store(move |db| store::add_webhook(db, &webhook))
            .await
    };
    if let Err(err) = saved.await {
        complain(&format!("agent {}, task {task}: {err:#}", visit.name));
    }
}

/// Says what is wrong with an address before anything is sent to the agent.
pub async fn check(visit: &Visit, config: &Value) -> Result<(), Problem> {
    let subscriber = read(visit, config)?;
    reach(&subscriber.url, visit.handling().allow_private_webhooks)
        .await
        .map_err(|err| invalid(format!("Push notifications can't be sent there: {err:#}.")))?;
    Ok(())
}

/// What a client sees of its own settings. Credentials are only ever written.
fn shown(webhook: &Webhook, subscriber: &Subscriber) -> Value {
    let mut all = json!({"id":webhook.id,"taskId":webhook.task,"url":subscriber.url});
    if let Some(token) = &subscriber.token {
        all["token"] = token.as_str().into();
    }
    if let Some((scheme, _)) = &subscriber.authentication {
        all["authentication"] = json!({"scheme":scheme});
    }
    all
}

fn seal(state: &Gateway, agent: &str, task: &str, subscriber: &Subscriber) -> Result<String> {
    match &state.mcp.vault {
        Some(vault) => {
            let sealed = vault.seal(&place(agent, task), subscriber)?;
            Ok(format!("{SEALED}{}", hex::encode(sealed)))
        }
        None => Ok(serde_json::to_string(subscriber)?),
    }
}

fn open(state: &Gateway, webhook: &Webhook) -> Result<Subscriber> {
    match webhook.settings.strip_prefix(SEALED) {
        Some(sealed) => {
            let vault = state.mcp.vault.as_ref();
            let vault = vault.context("the admin key that protects it is gone")?;
            vault.open(&place(&webhook.agent, &webhook.task), &hex::decode(sealed)?)
        }
        None => Ok(serde_json::from_str(&webhook.settings)?),
    }
}

fn internal(err: &anyhow::Error) -> Problem {
    complain(&format!("{err:#}"));
    Problem::new(
        wire::INTERNAL,
        "RelayOrb could not read or write its ledger.",
    )
}

/// Keeps a client's wish for news about a task.
pub async fn add(visit: &Visit, task: &str, config: Value) -> Result<Value, Problem> {
    let subscriber = read(visit, &config)?;
    let id = config["id"].as_str().filter(|id| !id.is_empty());
    let id = id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    if id.len() > 200 || subscriber.url.len() > 2_000 {
        return Err(invalid("The id or the url is too long."));
    }
    let webhook = Webhook {
        settings: seal(&visit.state, &visit.name, task, &subscriber)
            .map_err(|err| internal(&err))?,
        agent: visit.name.clone(),
        task: task.to_owned(),
        id,
        owner: visit.owner(),
        seen: String::new(),
        tries: 0,
        until_ms: now_ms() + i64::from(visit.handling().task_hours) * 3_600_000,
    };
    let shown = shown(&webhook, &subscriber);
    let has_room = visit
        .state
        .ledger
        .store(move |db| {
            let known = store::webhooks(db, &webhook.agent, &webhook.task)?;
            let is_known = known.iter().any(|it| it.id == webhook.id);
            if !is_known && known.len() >= MOST_PER_TASK {
                return Ok(false);
            }
            store::add_webhook(db, &webhook)?;
            Ok(true)
        })
        .await
        .map_err(|err| internal(&err))?;
    match has_room {
        true => Ok(shown),
        false => Err(invalid(format!(
            "A task can have {MOST_PER_TASK} push notification settings."
        ))),
    }
}

pub async fn list(visit: &Visit, task: &str) -> Result<Vec<Value>, Problem> {
    let (agent, name) = (visit.name.clone(), task.to_owned());
    let found = visit
        .state
        .ledger
        .peek(move |db| store::webhooks(db, &agent, &name))
        .await
        .map_err(|err| internal(&err))?;
    let mut all = Vec::new();
    for webhook in &found {
        let subscriber = open(&visit.state, webhook).map_err(|err| internal(&err))?;
        all.push(shown(webhook, &subscriber));
    }
    Ok(all)
}

pub async fn remove(visit: &Visit, task: &str, id: &str) -> Result<(), Problem> {
    if id == store::OWN {
        return Err(invalid("Name the push notification settings by their id."));
    }
    let (agent, task, id) = (visit.name.clone(), task.to_owned(), id.to_owned());
    visit
        .state
        .ledger
        .store(move |db| store::remove_webhook(db, &agent, &task, &id))
        .await
        .map_err(|err| internal(&err))
}

/// Looks after tasks for as long as the gateway runs.
pub async fn run(state: Arc<Gateway>) {
    let mut failures = 0u32;
    let places = Arc::new(tokio::sync::Semaphore::new(AT_ONCE));
    loop {
        let free = places.available_permits();
        // Asking first keeps a quiet gateway from writing to its ledger every second.
        let due = state.ledger.peek(store::has_due_webhooks).await;
        let found = match due {
            Ok(is_due) if !is_due || free == 0 => Ok(Vec::new()),
            Ok(_) => {
                let take = move |db: &mut _| store::due_webhooks(db, LEASE_MS, free);
                state.ledger.store(take).await
            }
            Err(err) => Err(err),
        };
        match found {
            Ok(found) => {
                failures = 0;
                for webhook in found {
                    // One that is slow keeps nobody else waiting.
                    let (state, place) = (state.clone(), places.clone().acquire_owned().await);
                    tokio::spawn(async move {
                        look_after(state, webhook).await;
                        drop(place);
                    });
                }
            }
            Err(_) => failures = (failures + 1).min(30),
        }
        tokio::time::sleep(Duration::from_secs(1 + u64::from(failures))).await;
    }
}

/// Sends what is new about a task, and says when to look again.
async fn look_after(state: Arc<Gateway>, mut webhook: Webhook) {
    let name = format!("agent {}, task {}", webhook.agent, webhook.task);
    let age = Duration::from_millis(webhook.until_ms.abs_diff(now_ms()));
    let whole = state.config().a2a.clone().unwrap_or_default().task_hours;
    let lived = Duration::from_secs(u64::from(whole) * 3_600).saturating_sub(age);
    // A task that has taken long will probably go on for a while.
    let is_own = webhook.id == store::OWN;
    let usual = match lived.as_secs() {
        0..60 if is_own => 10_000,
        0..60 => 2_000,
        60..600 if is_own => 30_000,
        60..600 => 5_000,
        _ if is_own => 120_000,
        _ => 30_000,
    };
    let looked = tokio::time::timeout(PATIENCE, news(&state, &mut webhook)).await;
    let looked = looked.unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")));
    let wait = match looked {
        // Nothing changes any more. The settings can still be read.
        Ok(true) => webhook.until_ms - now_ms(),
        Ok(false) => usual,
        Err(err) => {
            webhook.tries = (webhook.tries + 1).min(MOST_TRIES);
            if webhook.tries >= MOST_TRIES && !is_own {
                complain(&format!(
                    "{name}: gave up on its push notifications: {err:#}"
                ));
                webhook.until_ms - now_ms()
            } else {
                (2_000 << webhook.tries).min(300_000)
            }
        }
    };
    let saved = state
        .ledger
        .store(move |db| store::webhook_heard(db, &webhook, wait.max(1_000)));
    if let Err(err) = saved.await {
        complain(&format!("{name}: {err:#}"));
    }
}

/// True if there will be no more news.
async fn news(state: &Arc<Gateway>, webhook: &mut Webhook) -> Result<bool> {
    let subscriber = open(state, webhook)?;
    let (agent, id, holder) = (
        webhook.agent.clone(),
        webhook.task.clone(),
        subscriber.holder.clone(),
    );
    let gateway = state.clone();
    let found = state.ledger.peek(move |db| {
        let caller = holder.caller(db, &gateway.file)?;
        Ok((store::find(db, &agent, &id)?, caller))
    });
    // A key that was revoked, or an agent that's gone, ends it.
    let (Some(task), Some(caller)) = found.await? else {
        return Ok(true);
    };
    let config = state.config();
    let Some(settings) = config.agents.get(&webhook.agent).cloned() else {
        return Ok(true);
    };
    let is_own = webhook.id == store::OWN;
    if task.owner != webhook.owner || (is_own && task.account.open.is_empty()) {
        return Ok(true);
    }
    // An agent that made the task has the access of agents, not that of the key it works for.
    let access = match webhook.owner.split_once('\n') {
        Some((_, name)) => match config.agents.get(name) {
            Some(agent) if !agent.blocked => Access(vec![agent.agents.clone()]),
            _ => return Ok(false),
        },
        None => caller.agents.clone(),
    };
    // It can be allowed again, and then the news goes on.
    if settings.blocked || !settings.is_open_to(&webhook.agent, &access) {
        return Ok(false);
    }
    let mut headers = HeaderMap::new();
    for (name, value) in &subscriber.headers {
        let own = format!("x-a2a-{}-{name}", webhook.agent);
        headers.insert(
            HeaderName::from_bytes(own.as_bytes())?,
            HeaderValue::from_str(value)?,
        );
    }
    let mut visit = Visit::new(
        state.clone(),
        caller,
        headers,
        webhook.agent.clone(),
        settings,
    );
    if let Some(secret) = &subscriber.secret {
        hex::decode_to_slice(secret, &mut visit.secret)?;
    }
    if is_own {
        let now = match visit.ask(Method::Get, json!({"id":task.id})).await {
            Ok(now) => now,
            Err(problem) if problem.code == wire::TASK_NOT_FOUND => {
                let lost = visit.lose(&task).await;
                return Ok(lost.unwrap_or(false));
            }
            Err(problem) => anyhow::bail!("{}", problem.message),
        };
        visit
            .observe(&task, &now)
            .await
            .map_err(|problem| anyhow::anyhow!("{}", problem.message))?;
        webhook.tries = 0;
        // The next look finds whether that settled everything.
        return Ok(false);
    }
    let read = visit.read(&task, json!({})).await;
    let mut now = match read {
        Ok(now) => now,
        Err(problem) => {
            let is_lost = problem.code == wire::TASK_NOT_FOUND;
            let is_stopped = problem
                .refusal
                .is_some_and(|(code, _)| code == "guardrail_blocked");
            if !is_lost && !is_stopped {
                anyhow::bail!("{}", problem.message);
            }
            let (agent, id) = (webhook.agent.clone(), webhook.task.clone());
            let task = state.ledger.peek(move |db| store::find(db, &agent, &id));
            let Some(task) = task.await?.filter(|task| wire::is_final(&task.state)) else {
                webhook.tries = 0;
                return Ok(false);
            };
            // Its end is news, even if nothing of it can be shown.
            let why = match is_lost {
                true => "The agent doesn't know this task any more.",
                false => problem.message.as_str(),
            };
            json!({"id":task.id,"contextId":task.context,"status":{"state":task.state,
                "timestamp":crate::gateway::observe::timestamp(
                    task.updated_ms.unsigned_abs().saturating_mul(1_000_000),
                ),
                "message":{"messageId":format!("{}-end", task.id),"role":"ROLE_AGENT",
                    "parts":[{"text":why}]}}})
        }
    };
    let state_now = wire::state_of(&json!({"task":now})).unwrap_or_default();
    let is_over = wire::is_final(&state_now);
    let about = json!([now["status"], now["artifacts"]]).to_string();
    let print = hex::encode(&digest(&about)[..16]);
    if print == webhook.seen {
        webhook.tries = 0;
        return Ok(is_over);
    }
    let content = match subscriber.version {
        Version::New => json!({"task":now}),
        Version::Old => {
            wire::task_down(&mut now);
            now
        }
    };
    let allows_private = visit.handling().allow_private_webhooks;
    deliver(&subscriber, &content, allows_private).await?;
    webhook.seen = print;
    webhook.tries = 0;
    Ok(is_over)
}

async fn deliver(subscriber: &Subscriber, content: &Value, allows_private: bool) -> Result<()> {
    let (url, host, addresses) = reach(&subscriber.url, allows_private).await?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(&host, &addresses)
        .timeout(Duration::from_secs(20))
        .build()?;
    let mut request = client
        .post(url)
        .header(
            header::CONTENT_TYPE,
            match subscriber.version {
                Version::New => "application/a2a+json",
                Version::Old => "application/json",
            },
        )
        .header("a2a-version", subscriber.version.as_str())
        .body(content.to_string());
    if let Some(token) = &subscriber.token {
        request = request.header("x-a2a-notification-token", token);
    }
    if let Some((scheme, credentials)) = &subscriber.authentication {
        request = request.header(header::AUTHORIZATION, format!("{scheme} {credentials}"));
    }
    let answer = request.send().await.map_err(reqwest::Error::without_url)?;
    ensure!(
        answer.status().is_success(),
        "{host} answered with status {}",
        answer.status()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_get_news() {
        for (address, expected) in [
            ("93.184.216.34", true),
            ("10.1.2.3", false),
            ("127.0.0.1", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("0.0.0.0", false),
            ("2606:4700::1111", true),
            ("::1", false),
            ("::ffff:10.0.0.1", false),
            ("::ffff:93.184.216.34", true),
            ("64:ff9b::a00:1", false),
            ("2002:7f00:1::", false),
            ("fd00::1", false),
            ("fe80::1", false),
        ] {
            assert_eq!(is_public(address.parse().unwrap()), expected, "{address}");
        }
    }

    #[tokio::test]
    async fn an_address_is_checked_before_it_is_used() {
        for url in [
            "ftp://example.com",
            "http://93.184.216.34",
            "https://127.0.0.1/x",
            "https://a:b@93.184.216.34",
            "nothing",
        ] {
            assert!(reach(url, false).await.is_err(), "{url}");
        }
        assert!(reach("http://127.0.0.1:9/x", true).await.is_ok());
        assert!(reach("https://93.184.216.34/x", false).await.is_ok());
    }
}

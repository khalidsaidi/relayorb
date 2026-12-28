//! The connections to all MCP servers, and what the servers offer.

use std::{
    collections::HashMap,
    sync::{atomic::AtomicI64, Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use anyhow::Result;
use axum::http::{HeaderMap, HeaderName};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    oauth::Account,
    openapi::Library,
    settings::{Server, Transport},
    upstream::{About, Client, Failure, Link, Target},
    vault::Vault,
    wire::{self, Answer},
};
use crate::gateway::{
    config::{digest, Config},
    ledger::{Caller, Ledger},
};

/// How long lists are used before they are read again. The old ones serve while that happens.
const FRESH: Duration = Duration::from_secs(60);
/// How long a server that failed is left alone.
const PAUSE: Duration = Duration::from_secs(10);
/// How long an unused connection or program is kept.
const IDLE: Duration = Duration::from_secs(600);
/// How long the dashboard waits for a server.
const LOOK: Duration = Duration::from_secs(20);
/// The most pages of a list that a server can make the gateway read.
const PAGES: usize = 200;

pub struct Hub {
    http: reqwest::Client,
    library: Arc<Library>,
    pub vault: Option<Arc<Vault>>,
    links: Mutex<HashMap<LinkKey, Arc<Slot>>>,
    shelves: Mutex<HashMap<ShelfKey, Arc<Shelf>>>,
    accounts: Mutex<HashMap<(String, String), Arc<Account>>>,
    changes: Mutex<HashMap<String, Arc<watch::Sender<u64>>>>,
    /// Counts up whenever any list may look different to someone.
    pub lists: watch::Sender<u64>,
    /// Questions that clients of the older generation are answering.
    pub questions: Mutex<HashMap<String, Question>>,
    /// Calls that wait for a client of the newer generation to come back with an answer.
    pub parked: Mutex<HashMap<String, Parked>>,
    /// Calls that a client of the older generation can cancel.
    pub running: Mutex<HashMap<(String, String), oneshot::Sender<()>>>,
}

pub struct Question {
    /// Whoever was asked. Nobody else can answer.
    pub key: String,
    pub reply: oneshot::Sender<Answer>,
}

pub struct Parked {
    pub key: String,
    pub since: Instant,
    pub reply: oneshot::Sender<Answer>,
    pub rest: mpsc::Receiver<super::calls::Out>,
}

/// What tells connections apart. Two callers share one only if nothing about them differs that
/// the server could notice.
#[derive(Clone, PartialEq, Eq, Hash)]
struct LinkKey {
    server: String,
    /// The settings, so that a change starts over.
    print: String,
    who: String,
    /// Whose account it uses, if people have their own.
    owner: String,
    session: String,
    forwarded: String,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ShelfKey {
    server: String,
    print: String,
    /// Whose account reads the lists, if people have their own.
    owner: String,
    /// What the client can do. Some servers offer more to a client that can answer questions.
    able: String,
    forwarded: String,
}

struct Slot {
    link: tokio::sync::Mutex<Option<Arc<Link>>>,
    used: Mutex<Instant>,
}

/// What a server offers, as last read.
#[derive(Debug, Default, PartialEq)]
pub struct Catalog {
    pub about: About,
    pub tools: Vec<Value>,
    pub prompts: Vec<Value>,
    pub resources: Vec<Value>,
    pub templates: Vec<Value>,
}

impl Catalog {
    pub fn tool(&self, name: &str) -> Option<&Value> {
        self.tools.iter().find(|tool| tool["name"] == name)
    }
}

struct Shelf {
    stock: Mutex<Stock>,
    news: watch::Sender<u64>,
}

#[derive(Default)]
struct Stock {
    catalog: Option<Arc<Catalog>>,
    failure: Option<Failure>,
    read: Option<Instant>,
    /// How often the server had said that its lists changed, when they were read.
    version: u64,
    fetching: bool,
    used: Option<Instant>,
}

/// Who is asking, and through what.
#[derive(Clone)]
pub struct Visitor {
    pub caller: Caller,
    pub client: Client,
    /// Empty without one.
    pub session: String,
    pub headers: HeaderMap,
    /// What its calls have cost so far, in millionths of a dollar.
    pub spent: Arc<AtomicI64>,
}

impl Visitor {
    /// Whose sign-ins the caller uses. All keys of a person share them.
    pub fn owner(&self) -> String {
        match &self.caller.app.user {
            Some(user) => format!("user:{user}"),
            None => format!("key:{}", self.caller.name),
        }
    }

    /// The headers that the client sent for this server, if the config lets it.
    fn forwarded(&self, name: &str, server: &Server) -> HeaderMap {
        let mut found = HeaderMap::new();
        for header in &server.forward_headers {
            let sent = format!("x-mcp-{name}-{header}").to_ascii_lowercase();
            if let (Some(value), Ok(header)) = (
                self.headers.get(&sent),
                HeaderName::from_bytes(header.as_bytes()),
            ) {
                let mut value = value.clone();
                value.set_sensitive(true);
                found.insert(header, value);
            }
        }
        found
    }
}

/// The owner, if people sign in to this server themselves.
fn owner_at(server: &Server, owner: String) -> String {
    if server.has_user_sign_in() {
        owner
    } else {
        String::new()
    }
}

fn short(text: &str) -> String {
    hex::encode(&digest(text)[..12])
}

fn print_of(server: &Server) -> String {
    short(&serde_json::to_string(server).unwrap_or_default())
}

fn print_headers(headers: &HeaderMap) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = headers
        .iter()
        .map(|(name, value)| format!("{name}: {}", hex::encode(value.as_bytes())))
        .collect();
    lines.sort();
    short(&lines.join("\n"))
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Hub {
    pub fn new(secret: Option<&str>) -> Result<Self> {
        let same_origin = reqwest::redirect::Policy::custom(|attempt| {
            // Some frameworks send /mcp on to /mcp/. Secrets must not go anywhere else.
            let first = attempt.previous().first().map(reqwest::Url::origin);
            if attempt.previous().len() > 3 {
                attempt.error("too many redirects")
            } else if first == Some(attempt.url().origin()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        });
        let http = reqwest::Client::builder()
            .redirect(same_origin)
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            library: Arc::default(),
            vault: secret.map(Vault::new).transpose()?.map(Arc::new),
            links: Mutex::default(),
            shelves: Mutex::default(),
            accounts: Mutex::default(),
            changes: Mutex::default(),
            lists: watch::Sender::new(0),
            questions: Mutex::default(),
            parked: Mutex::default(),
            running: Mutex::default(),
        })
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    fn changed(&self, print: &str) -> Arc<watch::Sender<u64>> {
        lock(&self.changes)
            .entry(print.to_owned())
            .or_insert_with(|| Arc::new(watch::Sender::new(0)))
            .clone()
    }

    pub fn account(
        &self,
        ledger: &Ledger,
        name: &str,
        server: &Server,
        owner: &str,
    ) -> Option<Arc<Account>> {
        if server.oauth.is_none() && server.user_token.is_none() {
            return None;
        }
        let key = (format!("{name} {}", print_of(server)), owner.to_owned());
        let mut accounts = lock(&self.accounts);
        if let Some(account) = accounts.get(&key) {
            return Some(account.clone());
        }
        let account = Arc::new(Account::new(
            name,
            server,
            Some(owner.to_owned()),
            ledger.clone(),
            self.vault.clone(),
            self.http.clone(),
        )?);
        accounts.insert(key, account.clone());
        Some(account)
    }

    /// A connection for this visitor, opened if there is none.
    pub async fn link(
        &self,
        ledger: &Ledger,
        name: &str,
        server: &Server,
        visitor: &Visitor,
    ) -> Result<Arc<Link>, Failure> {
        let program = server.transport() == Transport::Stdio;
        // A shared program can't tell its callers apart, so it can't ask them anything.
        let (who, session, client) = if server.shared {
            (String::new(), String::new(), Client::default())
        } else {
            // One program serves all sessions of a key, because each takes a while to start.
            let session = if program { "" } else { &visitor.session };
            let able = short(&visitor.client.capabilities.to_string());
            let session = format!("{session} {able}");
            (visitor.caller.name.clone(), session, visitor.client.clone())
        };
        let forwarded = visitor.forwarded(name, server);
        let key = LinkKey {
            server: name.to_owned(),
            print: print_of(server),
            who,
            owner: owner_at(server, visitor.owner()),
            session,
            forwarded: print_headers(&forwarded),
        };
        self.linked(ledger, key, server, &forwarded, client).await
    }

    async fn linked(
        &self,
        ledger: &Ledger,
        key: LinkKey,
        server: &Server,
        forwarded: &HeaderMap,
        client: Client,
    ) -> Result<Arc<Link>, Failure> {
        let slot = lock(&self.links)
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(Slot {
                    link: tokio::sync::Mutex::default(),
                    used: Mutex::new(Instant::now()),
                })
            })
            .clone();
        *lock(&slot.used) = Instant::now();
        // Those who come while it opens wait for the same connection.
        let mut held = slot.link.lock().await;
        if let Some(link) = held.as_ref().filter(|link| link.is_open()) {
            return Ok(link.clone());
        }
        let target = Target {
            name: &key.server,
            server,
            http: &self.http,
            library: &self.library,
            forwarded,
            account: self.account(ledger, &key.server, server, &key.owner),
            changed: self.changed(&format!("{} {}", key.server, key.print)),
        };
        let link = Arc::new(Link::open(target, client).await?);
        *held = Some(link.clone());
        Ok(link)
    }

    /// What a server offers this visitor. Waits at most `patience` for a server that nobody has
    /// asked yet, and goes on asking after that.
    pub async fn catalog(
        self: &Arc<Self>,
        ledger: &Ledger,
        name: &str,
        server: &Server,
        visitor: &Visitor,
        patience: Duration,
    ) -> Result<Arc<Catalog>, Failure> {
        let forwarded = visitor.forwarded(name, server);
        let owner = owner_at(server, visitor.owner());
        let able = if server.shared {
            Client::default()
        } else {
            Client {
                capabilities: visitor.client.capabilities.clone(),
                ..Client::default()
            }
        };
        self.shelf(ledger, name, server, owner, able, forwarded, patience)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn shelf(
        self: &Arc<Self>,
        ledger: &Ledger,
        name: &str,
        server: &Server,
        owner: String,
        client: Client,
        forwarded: HeaderMap,
        patience: Duration,
    ) -> Result<Arc<Catalog>, Failure> {
        let print = print_of(server);
        let key = ShelfKey {
            server: name.to_owned(),
            print: print.clone(),
            owner,
            able: short(&client.capabilities.to_string()),
            forwarded: print_headers(&forwarded),
        };
        let shelf = lock(&self.shelves)
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(Shelf {
                    stock: Mutex::default(),
                    news: watch::Sender::new(0),
                })
            })
            .clone();
        let version = *self.changed(&format!("{name} {print}")).borrow();
        let mut news = shelf.news.subscribe();
        let begin = {
            let mut stock = lock(&shelf.stock);
            stock.used = Some(Instant::now());
            let age = stock.read.map(|read| read.elapsed());
            let fresh = match &stock.failure {
                Some(Failure::SignIn(_)) => false,
                Some(_) => age.is_some_and(|age| age < PAUSE),
                None => age.is_some_and(|age| age < FRESH) && stock.version == version,
            };
            if fresh {
                match (&stock.catalog, &stock.failure) {
                    (Some(catalog), _) => return Ok(catalog.clone()),
                    (None, Some(failure)) => return Err(failure.clone()),
                    (None, None) => {}
                }
            }
            !std::mem::replace(&mut stock.fetching, true)
        };
        if begin {
            let (hub, ledger, server) = (self.clone(), ledger.clone(), server.clone());
            let shelf = shelf.clone();
            tokio::spawn(async move {
                let read = hub.read(&ledger, &key, &server, &forwarded, client).await;
                let changed = {
                    let mut stock = lock(&shelf.stock);
                    stock.fetching = false;
                    stock.read = Some(Instant::now());
                    stock.version = version;
                    match read {
                        Ok(catalog) => {
                            stock.failure = None;
                            let same = stock.catalog.as_deref() == Some(&catalog);
                            stock.catalog = Some(Arc::new(catalog));
                            !same
                        }
                        Err(failure) => {
                            if stock.failure.as_ref() != Some(&failure) {
                                eprintln!("relayorb gateway: MCP server {}: {failure}", key.server);
                            }
                            // Without a sign-in, what others could use is of no use.
                            if matches!(failure, Failure::SignIn(_)) {
                                stock.catalog = None;
                            }
                            stock.failure = Some(failure);
                            false
                        }
                    }
                };
                shelf.news.send_modify(|count| *count += 1);
                if changed {
                    hub.lists.send_modify(|count| *count += 1);
                }
            });
        }
        // Lists that are a little old are better than a wait.
        let old = |stock: &Stock| {
            stock
                .catalog
                .clone()
                .filter(|_| !matches!(stock.failure, Some(Failure::SignIn(_))))
        };
        if let Some(catalog) = old(&lock(&shelf.stock)) {
            return Ok(catalog);
        }
        let waited = tokio::time::timeout(patience, news.changed()).await;
        let stock = lock(&shelf.stock);
        match (&stock.catalog, &stock.failure) {
            (Some(catalog), _) => Ok(catalog.clone()),
            (None, Some(failure)) if waited.is_ok() => Err(failure.clone()),
            _ => Err(Failure::TimedOut(patience.as_secs())),
        }
    }

    async fn read(
        &self,
        ledger: &Ledger,
        shelf: &ShelfKey,
        server: &Server,
        forwarded: &HeaderMap,
        client: Client,
    ) -> Result<Catalog, Failure> {
        let key = LinkKey {
            server: shelf.server.clone(),
            print: shelf.print.clone(),
            who: if server.shared {
                String::new()
            } else {
                format!("lists for {}", shelf.owner)
            },
            owner: shelf.owner.clone(),
            session: shelf.able.clone(),
            forwarded: shelf.forwarded.clone(),
        };
        let connect = || self.linked(ledger, key.clone(), server, forwarded, client.clone());
        let mut link = connect().await?;
        let tools = match list(&link, "tools", "tools/list", "tools").await {
            // The server may have forgotten the session since the last time.
            Err(_) if !link.is_open() => {
                link = connect().await?;
                list(&link, "tools", "tools/list", "tools").await?
            }
            tools => tools?,
        };
        let http = server.transport() != Transport::Stdio;
        let tools = tools
            .into_iter()
            .filter(|tool| {
                let usable = tool["name"].is_string() && (!http || wire::mirrored(tool).is_some());
                if !usable {
                    eprintln!(
                        "relayorb gateway: MCP server {}: left out the tool {}, whose definition \
                         breaks the protocol's rules",
                        shelf.server, tool["name"]
                    );
                }
                usable
            })
            .collect();
        Ok(Catalog {
            tools,
            prompts: list(&link, "prompts", "prompts/list", "prompts")
                .await
                .unwrap_or_default(),
            resources: list(&link, "resources", "resources/list", "resources")
                .await
                .unwrap_or_default(),
            templates: list(
                &link,
                "resources",
                "resources/templates/list",
                "resourceTemplates",
            )
            .await
            .unwrap_or_default(),
            about: link.about.clone(),
        })
    }

    /// Reads a server's lists again for whoever just signed in or out.
    pub fn forget(&self, name: &str, owner: &str) {
        lock(&self.accounts)
            .retain(|(server, who), _| who != owner || server.split(' ').next() != Some(name));
        lock(&self.shelves).retain(|key, _| key.server != name || key.owner != owner);
        lock(&self.links).retain(|key, _| key.server != name || key.owner != owner);
        self.lists.send_modify(|count| *count += 1);
    }

    /// A server's state, for whoever looks at the dashboard.
    pub async fn state(
        self: &Arc<Self>,
        ledger: &Ledger,
        name: &str,
        server: &Server,
        owner: String,
    ) -> Value {
        let owner = owner_at(server, owner);
        let (client, headers) = (Client::default(), HeaderMap::new());
        let read = self.shelf(ledger, name, server, owner, client, headers, LOOK);
        match read.await {
            Ok(catalog) => {
                let tools = catalog.tools.iter().map(|tool| {
                    let own = tool["name"].as_str().unwrap_or_default();
                    json!({
                        "name": own,
                        "title": tool["title"],
                        "description": tool["description"],
                        "offered": server.offers(own),
                        "price_micros": server.price(own),
                        "annotations": tool["annotations"],
                    })
                });
                json!({
                    "state": "ready",
                    "tools": tools.collect::<Vec<_>>(),
                    "prompts": catalog.prompts.len(),
                    "resources": catalog.resources.len() + catalog.templates.len(),
                    "info": catalog.about.info,
                    "version": catalog.about.version,
                })
            }
            Err(failure) => {
                let person = matches!(failure, Failure::SignIn(_)) && server.has_user_sign_in();
                json!({
                    "state": if person { "sign_in" } else { "failed" },
                    "reason": failure.to_string(),
                    "tools": [],
                })
            }
        }
    }

    /// Forgets the accounts of a key or person who is gone, and what their servers offered.
    pub fn forget_owner(&self, owner: &str) {
        lock(&self.accounts).retain(|(_, who), _| who != owner);
        lock(&self.shelves).retain(|key, _| key.owner != owner);
        lock(&self.links).retain(|key, _| key.owner != owner);
    }

    /// Whether a server refuses a token that someone entered.
    pub async fn refuses(&self, ledger: &Ledger, name: &str, server: &Server, token: &str) -> bool {
        let Some(account) = Account::new(
            name,
            server,
            None,
            ledger.clone(),
            self.vault.clone(),
            self.http.clone(),
        ) else {
            return false;
        };
        let account = account.trying(token);
        if name.starts_with(super::AGENT) {
            return self.agent_refuses(server, &account).await;
        }
        let target = Target {
            name,
            server,
            http: &self.http,
            library: &self.library,
            forwarded: &HeaderMap::new(),
            account: Some(Arc::new(account)),
            changed: Arc::new(watch::Sender::new(0)),
        };
        let asked = async {
            let link = Link::open(target, Client::default()).await?;
            let listed = list(&link, "tools", "tools/list", "tools").await;
            link.close().await;
            listed
        };
        let answer = tokio::time::timeout(LOOK, asked).await;
        matches!(answer, Ok(Err(Failure::SignIn(_))))
    }

    /// Asks an agent for a task that it doesn't have, which changes nothing there.
    async fn agent_refuses(&self, agent: &Server, account: &Account) -> bool {
        let (Ok(mut headers), Ok(secret)) = (super::set_headers(agent), account.secret(None).await)
        else {
            return false;
        };
        headers.insert(account.header(), secret);
        headers.insert("a2a-version", "1.0".parse().unwrap());
        let question = json!({"jsonrpc":"2.0","id":1,"method":"GetTask",
            "params":{"id":"00000000-0000-0000-0000-000000000000"}});
        let url = agent.url.clone().unwrap_or_default();
        let asked = self.http.post(url).headers(headers).json(&question);
        let answer = tokio::time::timeout(LOOK, asked.send()).await;
        matches!(answer, Ok(Ok(answer)) if answer.status().as_u16() == 401)
    }

    /// Lets go of what nobody has used for a while.
    pub async fn tidy(&self) {
        let mut idle = Vec::new();
        lock(&self.links).retain(|_, slot| {
            // Only this list has it, so nobody is using it or about to.
            let unused = Arc::strong_count(slot) == 1 && lock(&slot.used).elapsed() > IDLE;
            let busy = slot.link.try_lock().is_ok_and(|link| {
                link.as_ref()
                    .is_some_and(|link| Arc::strong_count(link) > 1)
            });
            if unused && !busy {
                idle.push(slot.clone());
                return false;
            }
            true
        });
        if !idle.is_empty() {
            // Some servers take their time to say goodbye, and nobody has to wait for that.
            tokio::spawn(close(idle));
        }
        // Connections hold on to theirs.
        lock(&self.accounts).retain(|_, account| Arc::strong_count(account) > 1);
        lock(&self.shelves).retain(|_, shelf| {
            let stock = lock(&shelf.stock);
            stock.fetching || stock.used.is_some_and(|used| used.elapsed() < 6 * IDLE)
        });
        lock(&self.parked).retain(|_, parked| parked.since.elapsed() < 2 * IDLE);
        lock(&self.questions).retain(|_, question| !question.reply.is_closed());
    }

    /// Ends a client's session, and those that were opened for it.
    pub async fn end_session(&self, key: &str, session: &str) {
        let mut ended = Vec::new();
        lock(&self.links).retain(|link, slot| {
            let own = link.who == key && link.session.split(' ').next() == Some(session);
            if own {
                ended.push(slot.clone());
            }
            !own
        });
        close(ended).await;
    }

    /// Tells clients to look again after the config changed.
    pub fn servers_changed(&self, before: &Config, now: &Config) {
        if before.mcp_servers != now.mcp_servers {
            self.lists.send_modify(|count| *count += 1);
        }
    }
}

/// Says goodbye to servers, to all at the same time.
async fn close(slots: Vec<Arc<Slot>>) {
    let closing = slots.iter().map(|slot| async {
        let link = slot.link.lock().await.take();
        if let Some(link) = link {
            link.close().await;
        }
    });
    futures_util::future::join_all(closing).await;
}

/// Reads all pages of one of a server's lists.
async fn list(
    link: &Link,
    capability: &str,
    method: &str,
    field: &str,
) -> Result<Vec<Value>, Failure> {
    if !link.offers(capability) {
        return Ok(Vec::new());
    }
    // Nobody is there to answer a server's questions, and this way it hears so at once.
    let (events, _) = mpsc::channel(1);
    let (mut all, mut cursor) = (Vec::new(), None::<Value>);
    for _ in 0..PAGES {
        let params = cursor.map_or_else(|| json!({}), |cursor| json!({"cursor":cursor}));
        let answer = link.ask(method, params, Vec::new(), &events, true).await?;
        let mut result = match answer {
            Ok(result) => result,
            Err(err) if err.code == wire::METHOD_NOT_FOUND => return Ok(all),
            Err(err) => {
                return Err(Failure::Unreachable(format!(
                    "it refused {method}: {}",
                    err.message
                )))
            }
        };
        if let Value::Array(items) = result[field].take() {
            all.extend(items);
        }
        cursor = result
            .get("nextCursor")
            .filter(|it| it.is_string())
            .cloned();
        if cursor.is_none() {
            break;
        }
    }
    Ok(all)
}

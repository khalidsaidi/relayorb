//! A connection to one MCP server.

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::Duration,
};

use anyhow::Context;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot, watch},
};

use super::{
    engines::Desk,
    oauth::Account,
    openapi::{self, Document, Library, Source},
    settings::{self, Server, Transport},
    wire::{self, Answer, Kind, RpcError},
};

/// How long a server has to say what it is.
const OPENING: Duration = Duration::from_secs(60);
const DEFAULT_SILENCE: Duration = Duration::from_secs(300);
/// How long people have to answer a server's question.
const PATIENCE: Duration = Duration::from_secs(900);
/// The longest message that a server can send.
const LONGEST: usize = 64 * 1024 * 1024;
/// How often a broken stream is taken up again.
const RESUMES: u32 = 5;

/// Why there is no answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The server wants someone to sign in, or doesn't accept the gateway's secret.
    SignIn(String),
    Unreachable(String),
    TimedOut(u64),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignIn(reason) | Self::Unreachable(reason) => f.write_str(reason),
            Self::TimedOut(seconds) => write!(f, "it was silent for {seconds} seconds"),
        }
    }
}

/// What a server sends while it works on a request.
pub enum FromServer {
    Note(Value),
    /// A request of its own, such as a question for the user.
    Ask(Value, oneshot::Sender<Answer>),
}

pub type Events = mpsc::Sender<FromServer>;

/// The client that the gateway speaks for.
#[derive(Clone, Debug, PartialEq)]
pub struct Client {
    pub info: Value,
    pub capabilities: Value,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            info: json!({"name":"relayorb","version":env!("CARGO_PKG_VERSION")}),
            capabilities: json!({}),
        }
    }
}

/// What a server says about itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct About {
    pub info: Value,
    pub capabilities: Value,
    pub instructions: Option<String>,
    pub version: String,
}

pub struct Link {
    pub about: About,
    modern: bool,
    client: Client,
    silence: Duration,
    line: Line,
}

enum Line {
    Http(Http),
    Duplex(Arc<Duplex>),
    Rest(Rest),
    Search(Desk),
}

/// A REST API that an OpenAPI file describes. It has no connection to keep.
struct Rest {
    http: Http,
    library: Arc<Library>,
    source: Source,
    /// What goes along when the file is read.
    headers: HeaderMap,
}

struct Http {
    client: reqwest::Client,
    url: reqwest::Url,
    headers: HeaderMap,
    account: Option<Arc<Account>>,
    session: Option<HeaderValue>,
    ids: AtomicU64,
    /// Set once the server has forgotten the session.
    gone: AtomicBool,
}

/// What a connection needs, besides who it is for.
pub struct Target<'a> {
    pub name: &'a str,
    pub server: &'a Server,
    pub http: &'a reqwest::Client,
    pub library: &'a Arc<Library>,
    pub forwarded: &'a HeaderMap,
    pub account: Option<Arc<Account>>,
    /// Told when a server says that its lists have changed.
    pub changed: Arc<watch::Sender<u64>>,
}

fn unreachable(err: impl std::fmt::Display) -> Failure {
    Failure::Unreachable(err.to_string())
}

pub fn send_failure(err: reqwest::Error) -> Failure {
    let mut text = if err.is_connect() {
        "could not connect to it".to_owned()
    } else if err.is_timeout() {
        "it took too long".to_owned()
    } else {
        "the connection to it broke".to_owned()
    };
    // The innermost reason is the useful one. The address could hold a secret, so it's left out.
    let err = err.without_url();
    let mut source = std::error::Error::source(&err);
    while let Some(inner) = source {
        source = inner.source();
        if source.is_none() {
            text += &format!(": {inner}");
        }
    }
    Failure::Unreachable(text)
}

impl Link {
    pub async fn open(target: Target<'_>, client: Client) -> Result<Self, Failure> {
        let silence = target
            .server
            .timeout_seconds
            .map_or(DEFAULT_SILENCE, |seconds| {
                Duration::from_secs(seconds.into())
            });
        let opening = async {
            match target.server.transport() {
                Transport::Stdio => {
                    let duplex = Duplex::start(&target)?;
                    Self::greet(duplex, client, silence).await
                }
                Transport::Sse => {
                    let duplex = Duplex::subscribe(&target).await?;
                    Self::greet(duplex, client, silence).await
                }
                Transport::Http if target.server.search.is_some() => {
                    Self::ready(&target, client, silence)
                }
                Transport::Http if target.server.openapi.is_some() => {
                    Self::describe(&target, client, silence).await
                }
                Transport::Http => Self::knock(&target, client, silence).await,
            }
        };
        tokio::time::timeout(OPENING, opening)
            .await
            .unwrap_or(Err(Failure::TimedOut(OPENING.as_secs())))
    }

    /// Opens a connection over which both sides send when they like. A server of the newer
    /// generation refuses `initialize` at once, while an older one may never answer anything else.
    async fn greet(
        duplex: Arc<Duplex>,
        client: Client,
        silence: Duration,
    ) -> Result<Self, Failure> {
        let (events, _none) = mpsc::channel(1);
        let hello = initialize(&client);
        let answer = duplex.ask("initialize", hello, &events, OPENING).await?;
        let (about, modern) = match answer {
            Ok(result) => {
                let about = greeted(&result)?;
                duplex
                    .send(wire::note("notifications/initialized", json!({})))
                    .await?;
                (about, false)
            }
            Err(_) => {
                let params = stamped(json!({}), &client);
                let answer = duplex
                    .ask("server/discover", params, &events, OPENING)
                    .await?;
                (discovered(&answer.map_err(refused)?)?, true)
            }
        };
        Ok(Self {
            about,
            modern,
            client,
            silence,
            line: Line::Duplex(duplex),
        })
    }

    /// A search service says nothing about itself, and needs no greeting.
    fn ready(target: &Target<'_>, client: Client, silence: Duration) -> Result<Self, Failure> {
        let Http {
            client: http,
            url,
            headers,
            ..
        } = Http::new(target)?;
        let Some(engine) = target.server.search else {
            return Err(unreachable("it isn't a search service"));
        };
        let key_env = target.server.key_env.clone();
        // Without a key, nobody should see the tool.
        Desk::sign(engine, key_env.as_deref(), &mut headers.clone())
            .map_err(|err| Failure::SignIn(format!("{err:#}")))?;
        Ok(Self {
            about: About {
                info: json!({"name":engine.title(),"version":env!("CARGO_PKG_VERSION")}),
                capabilities: json!({"tools":{}}),
                instructions: None,
                version: "Search".to_owned(),
            },
            modern: false,
            client,
            silence,
            line: Line::Search(Desk {
                engine,
                http,
                url,
                headers,
                key_env,
            }),
        })
    }

    /// Reads what an API can do, instead of asking it.
    async fn describe(
        target: &Target<'_>,
        client: Client,
        silence: Duration,
    ) -> Result<Self, Failure> {
        let http = Http::new(target)?;
        let server = target.server;
        let own = server.headers.keys().chain(&server.forward_headers);
        let own = own.chain(server.user_token.as_ref().map(|token| &token.header));
        let source = Source {
            place: server.openapi.clone().unwrap_or_default(),
            api: http.url.clone(),
            own: own.map(|name| name.to_ascii_lowercase()).collect(),
        };
        // Everyone gets the same file, so nobody's own headers go along.
        let rest = Rest {
            headers: set_headers(server)?,
            library: target.library.clone(),
            source,
            http,
        };
        let document = rest.document().await?;
        Ok(Self {
            about: About {
                info: json!({"name":document.title,"version":document.version}),
                capabilities: json!({"tools":{}}),
                instructions: document.description.clone(),
                version: "OpenAPI".to_owned(),
            },
            modern: false,
            client,
            silence,
            line: Line::Rest(rest),
        })
    }

    /// Finds out which generation a server at an address belongs to.
    async fn knock(
        target: &Target<'_>,
        client: Client,
        silence: Duration,
    ) -> Result<Self, Failure> {
        let mut http = Http::new(target)?;
        let (events, _none) = mpsc::channel(1);
        let params = stamped(json!({}), &client);
        let headers = modern_headers("server/discover", &params, Vec::new());
        let first = http
            .ask("server/discover", params, headers, &events, OPENING, true)
            .await;
        match first {
            Ok(Reply::Answer(Ok(result))) if result["supportedVersions"].is_array() => {
                return Ok(Self {
                    about: discovered(&result)?,
                    modern: true,
                    client,
                    silence,
                    line: Line::Http(http),
                });
            }
            // It understood, and refused.
            Ok(Reply::Answer(Err(err)))
                if err.is_modern()
                    && !err.data.as_ref().is_some_and(|data| {
                        let known = data["supported"].as_array().into_iter().flatten();
                        known
                            .filter_map(Value::as_str)
                            .any(|version| wire::LEGACY.contains(&version))
                    }) =>
            {
                return Err(refused(err));
            }
            Err(failure @ Failure::SignIn(_)) => return Err(failure),
            _ => {}
        }
        let hello = initialize(&client);
        let reply = http
            .ask(
                "initialize",
                hello,
                HeaderMap::new(),
                &events,
                OPENING,
                false,
            )
            .await?;
        let (answer, session) = match reply {
            Reply::Answer(answer) => (answer, None),
            Reply::Opened(answer, session) => (answer, session),
            Reply::Status(status) if matches!(status.as_u16(), 400 | 404 | 405) => {
                // Perhaps it only knows the first version, where a stream carries all answers.
                let duplex = Duplex::subscribe(target)
                    .await
                    .map_err(|_| status_failure(status))?;
                return Self::greet(duplex, client, silence).await;
            }
            Reply::Status(status) => return Err(status_failure(status)),
        };
        let about = greeted(&answer.map_err(refused)?)?;
        http.session = session;
        if let Ok(version) = HeaderValue::from_str(&about.version) {
            http.headers.insert("mcp-protocol-version", version);
        }
        http.tell(wire::note("notifications/initialized", json!({})))
            .await?;
        Ok(Self {
            about,
            modern: false,
            client,
            silence,
            line: Line::Http(http),
        })
    }

    /// Whether another request can use this connection.
    pub fn is_open(&self) -> bool {
        match &self.line {
            Line::Http(http) => !http.gone.load(Ordering::Relaxed),
            Line::Rest(_) | Line::Search(_) => true,
            Line::Duplex(duplex) => {
                !duplex.stopped.load(Ordering::SeqCst) && !duplex.outgoing.is_closed()
            }
        }
    }

    /// Whether the server no longer knows the session, so that it did nothing.
    pub fn forgot(&self) -> bool {
        matches!(&self.line, Line::Http(http) if http.gone.load(Ordering::Relaxed))
    }

    pub fn is_modern(&self) -> bool {
        self.modern
    }

    pub fn offers(&self, capability: &str) -> bool {
        self.about.capabilities.get(capability).is_some()
    }

    /// Sends a request and waits for its answer. Dropping this cancels the request. `mirrored`
    /// are the headers that a tool wants for its parameters. `relays` says that the client itself
    /// understands an answer that is a question.
    pub async fn ask(
        &self,
        method: &str,
        mut params: Value,
        mirrored: Vec<(HeaderName, HeaderValue)>,
        events: &Events,
        relays: bool,
    ) -> Result<Answer, Failure> {
        wire::strip_meta(&mut params);
        if !self.modern {
            return self
                .ask_once(method, params, HeaderMap::new(), events)
                .await;
        }
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            let stamped = stamped(params.clone(), &self.client);
            let headers = modern_headers(method, &stamped, mirrored.clone());
            let answer = self.ask_once(method, stamped, headers, events).await?;
            let Ok(result) = &answer else {
                return Ok(answer);
            };
            if result["resultType"] != "input_required"
                || relays
                || tokio::time::Instant::now() > deadline
                || events.is_closed()
            {
                return Ok(answer);
            }
            // The server wants to know something first. Whoever listens asks the client.
            let mut answers = serde_json::Map::new();
            for (key, wanted) in result["inputRequests"].as_object().into_iter().flatten() {
                let (reply, answered) = oneshot::channel();
                let asked = events.send(FromServer::Ask(wanted.clone(), reply)).await;
                let answer = match asked {
                    Ok(()) => answered.await.ok(),
                    Err(_) => None,
                };
                match answer {
                    Some(Ok(value)) => {
                        answers.insert(key.clone(), value);
                    }
                    Some(Err(err)) => return Ok(Err(err)),
                    None => return Err(unreachable("the client left before it had answered")),
                }
            }
            if let Some(fields) = params.as_object_mut() {
                fields.insert("inputResponses".into(), Value::Object(answers));
                match result.get("requestState") {
                    Some(state) => fields.insert("requestState".into(), state.clone()),
                    None => fields.remove("requestState"),
                };
            }
        }
    }

    async fn ask_once(
        &self,
        method: &str,
        params: Value,
        headers: HeaderMap,
        events: &Events,
    ) -> Result<Answer, Failure> {
        match &self.line {
            Line::Duplex(duplex) => duplex.ask(method, params, events, self.silence).await,
            Line::Search(desk) => {
                let answer = async {
                    match method {
                        "tools/list" => Ok(Ok(json!({"tools":[Desk::tool(desk.engine)]}))),
                        "tools/call" => desk.search(&params["arguments"]).await,
                        _ => Ok(Err(RpcError::new(
                            wire::METHOD_NOT_FOUND,
                            format!("A search service has no {method}."),
                        ))),
                    }
                };
                tokio::time::timeout(self.silence, answer)
                    .await
                    .unwrap_or(Err(Failure::TimedOut(self.silence.as_secs())))
            }
            Line::Rest(rest) => tokio::time::timeout(self.silence, rest.ask(method, &params))
                .await
                .unwrap_or(Err(Failure::TimedOut(self.silence.as_secs()))),
            Line::Http(http) => {
                let reply = http
                    .ask(method, params, headers, events, self.silence, self.modern)
                    .await?;
                match reply {
                    Reply::Answer(answer) | Reply::Opened(answer, _) => Ok(answer),
                    Reply::Status(status) => {
                        if status == StatusCode::NOT_FOUND && http.session.is_some() {
                            http.gone.store(true, Ordering::Relaxed);
                        }
                        Err(status_failure(status))
                    }
                }
            }
        }
    }

    /// Says goodbye, so that the server can forget the session.
    pub async fn close(&self) {
        if let Line::Http(http) = &self.line {
            if let (Some(session), false) = (&http.session, http.gone.swap(true, Ordering::Relaxed))
            {
                let Ok(headers) = http.signed(None).await else {
                    return;
                };
                let _ = http
                    .client
                    .delete(http.url.clone())
                    .headers(headers)
                    .header("mcp-session-id", session)
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await;
            }
        }
    }
}

fn status_failure(status: StatusCode) -> Failure {
    Failure::Unreachable(format!("it answered with HTTP status {}", status.as_u16()))
}

fn refused(err: RpcError) -> Failure {
    Failure::Unreachable(format!("it refused the connection: {}", err.message))
}

fn initialize(client: &Client) -> Value {
    json!({
        "protocolVersion": wire::LEGACY[0],
        "capabilities": client.capabilities,
        "clientInfo": client.info,
    })
}

fn greeted(result: &Value) -> Result<About, Failure> {
    let version = result["protocolVersion"].as_str().unwrap_or_default();
    if !wire::LEGACY.contains(&version) {
        return Err(unreachable(format!(
            "it wants protocol version {version:?}, which RelayOrb doesn't know"
        )));
    }
    Ok(About {
        info: result["serverInfo"].clone(),
        capabilities: result["capabilities"].clone(),
        instructions: result["instructions"].as_str().map(str::to_owned),
        version: version.to_owned(),
    })
}

fn discovered(result: &Value) -> Result<About, Failure> {
    let versions = result["supportedVersions"].as_array();
    if !versions.is_some_and(|versions| versions.iter().any(|version| version == wire::MODERN)) {
        return Err(unreachable(
            "it knows no protocol version that RelayOrb does",
        ));
    }
    Ok(About {
        info: result["_meta"][wire::META_SERVER].clone(),
        capabilities: result["capabilities"].clone(),
        instructions: result["instructions"].as_str().map(str::to_owned),
        version: wire::MODERN.to_owned(),
    })
}

/// Adds what every request of the newer generation carries.
fn stamped(mut params: Value, client: &Client) -> Value {
    if let Some(meta) = wire::meta(&mut params) {
        meta.insert(wire::META_VERSION.into(), wire::MODERN.into());
        meta.insert(wire::META_CLIENT.into(), client.info.clone());
        meta.insert(wire::META_CAPABILITIES.into(), client.capabilities.clone());
    }
    params
}

fn modern_headers(
    method: &str,
    params: &Value,
    mirrored: Vec<(HeaderName, HeaderValue)>,
) -> HeaderMap {
    let mut headers = HeaderMap::from_iter(mirrored);
    headers.insert(
        "mcp-protocol-version",
        HeaderValue::from_static(wire::MODERN),
    );
    headers
        .extend(wire::encode_header(method).map(|it| (HeaderName::from_static("mcp-method"), it)));
    let name = wire::named(method, params).and_then(wire::encode_header);
    headers.extend(name.map(|it| (HeaderName::from_static("mcp-name"), it)));
    headers
}

/// The headers that the config sets for a server.
pub fn set_headers(server: &Server) -> Result<HeaderMap, Failure> {
    let mut headers = HeaderMap::new();
    for (name, value) in &server.headers {
        let value = settings::fill(value).map_err(|err| Failure::SignIn(format!("{err:#}")))?;
        let (Ok(name), Ok(mut value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) else {
            return Err(unreachable(format!(
                "what the config puts in the header {name} can't be sent"
            )));
        };
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

enum Reply {
    Answer(Answer),
    /// The answer to `initialize`, with the session it opened.
    Opened(Answer, Option<HeaderValue>),
    /// An HTTP error without a message in it.
    Status(StatusCode),
}

impl Rest {
    async fn document(&self) -> Result<Arc<Document>, Failure> {
        self.library
            .read(&self.http.client, &self.source, &self.headers)
            .await
            .map_err(|err| unreachable(format!("{err:#}")))
    }

    async fn ask(&self, method: &str, params: &Value) -> Result<Answer, Failure> {
        match method {
            "tools/list" => Ok(Ok(json!({"tools":self.document().await?.tools()}))),
            "tools/call" => self.call(params).await.map(Ok),
            _ => Ok(Err(RpcError::new(
                wire::METHOD_NOT_FOUND,
                format!("A REST API has no {method}."),
            ))),
        }
    }

    async fn call(&self, params: &Value) -> Result<Value, Failure> {
        let tool = params["name"].as_str().unwrap_or_default();
        let document = self.document().await?;
        let request = match document.request(&self.http.url, tool, &params["arguments"]) {
            Ok(request) => request,
            Err(why) => {
                return Ok(json!({"content":[{"type":"text","text":why}],"isError":true}));
            }
        };
        let mut refused = None;
        loop {
            let signed = self.http.signed(refused.as_ref()).await?;
            let call = request.send(&self.http.client, &signed);
            let answer = call.send().await.map_err(send_failure)?;
            // Without an account, only the admin could do something, so the model is told.
            if answer.status() != StatusCode::UNAUTHORIZED || self.http.account.is_none() {
                return openapi::result(answer).await.map_err(send_failure);
            }
            if refused.is_some() {
                return Err(self.http.kept_out());
            }
            refused = self.http.secret_in(&signed);
        }
    }
}

impl Http {
    fn new(target: &Target<'_>) -> Result<Self, Failure> {
        let url = target.server.place();
        let mut headers = set_headers(target.server)?;
        headers.extend(target.forwarded.clone());
        Ok(Self {
            client: target.http.clone(),
            url: reqwest::Url::parse(url).map_err(unreachable)?,
            headers,
            account: target.account.clone(),
            session: None,
            ids: AtomicU64::new(1),
            gone: AtomicBool::new(false),
        })
    }

    /// The headers to send. `refused` is the Authorization header that the server didn't accept.
    async fn signed(&self, refused: Option<&HeaderValue>) -> Result<HeaderMap, Failure> {
        let mut headers = self.headers.clone();
        if let Some(account) = &self.account {
            headers.insert(account.header(), account.secret(refused).await?);
        }
        Ok(headers)
    }

    async fn post(&self, message: &Value, extra: &HeaderMap) -> Result<reqwest::Response, Failure> {
        self.send(|| {
            self.client
                .post(self.url.clone())
                .headers(extra.clone())
                .header(header::ACCEPT, "application/json, text/event-stream")
                .json(message)
        })
        .await
    }

    /// Opens a stream of the server's messages.
    async fn listen(&self, last: Option<&str>) -> Result<reqwest::Response, Failure> {
        self.send(|| {
            let call = self
                .client
                .get(self.url.clone())
                .header(header::ACCEPT, "text/event-stream");
            match last {
                Some(last) => call.header("last-event-id", last),
                None => call,
            }
        })
        .await
    }

    /// Signs a request and sends it, twice if the server doesn't accept the token any more.
    async fn send(
        &self,
        request: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, Failure> {
        let mut refused = None;
        loop {
            let signed = self.signed(refused.as_ref()).await?;
            let sent = self.secret_in(&signed);
            let mut call = request().headers(signed);
            if let Some(session) = &self.session {
                call = call.header("mcp-session-id", session);
            }
            let response = call.send().await.map_err(send_failure)?;
            if response.status() != StatusCode::UNAUTHORIZED {
                return Ok(response);
            }
            // A token can stop working before its time.
            if self.account.is_none() || refused.is_some() {
                return Err(self.kept_out());
            }
            refused = sent;
        }
    }

    fn secret_in(&self, headers: &HeaderMap) -> Option<HeaderValue> {
        headers.get(self.account.as_ref()?.header()).cloned()
    }

    fn kept_out(&self) -> Failure {
        Failure::SignIn(match &self.account {
            Some(_) => "it doesn't accept the sign-in any more".to_owned(),
            None => "it wants a sign-in. Give it a key in headers, or set oauth".to_owned(),
        })
    }

    async fn tell(&self, message: Value) -> Result<(), Failure> {
        let response = self.post(&message, &HeaderMap::new()).await?;
        // Servers that can't use a message say so, and go on.
        drop(response);
        Ok(())
    }

    async fn ask(
        &self,
        method: &str,
        params: Value,
        headers: HeaderMap,
        events: &Events,
        silence: Duration,
        modern: bool,
    ) -> Result<Reply, Failure> {
        let id = Value::from(self.ids.fetch_add(1, Ordering::Relaxed));
        let message = wire::request(&id, method, params);
        let quiet = || Failure::TimedOut(silence.as_secs());
        let response = tokio::time::timeout(silence, self.post(&message, &headers))
            .await
            .map_err(|_| quiet())??;
        let (status, headers) = (response.status(), response.headers().clone());
        if status == StatusCode::NOT_FOUND && self.session.is_some() {
            // Whatever it says about that, it doesn't know the session any more.
            return Ok(Reply::Status(status));
        }
        let kind = headers
            .get(header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .unwrap_or_default();
        let session = headers.get("mcp-session-id").cloned();
        let done = |answer| match method {
            "initialize" => Reply::Opened(answer, session.clone()),
            _ => Reply::Answer(answer),
        };
        if !kind.starts_with("text/event-stream") {
            let body = tokio::time::timeout(silence, read_all(response))
                .await
                .map_err(|_| quiet())??;
            let message: Option<Value> = serde_json::from_slice(&body).ok();
            let message = message.filter(|message| {
                message.get("error").is_some_and(Value::is_object)
                    || (status.is_success() && message.get("result").is_some())
            });
            return Ok(match message {
                Some(message) => done(wire::answer(&message)),
                None if status.is_success() => {
                    return Err(unreachable("its answer isn't a message of the protocol"))
                }
                None => Reply::Status(status),
            });
        }
        if !status.is_success() {
            return Ok(Reply::Status(status));
        }
        // An older server goes on working when a stream breaks, so it's told when nobody waits.
        let mut cancel = Cancel {
            http: self,
            id: (!modern && method != "initialize").then(|| id.clone()),
        };
        let mut stream = response.bytes_stream().eventsource().boxed();
        let (mut last, mut pause) = (None::<String>, Duration::from_secs(1));
        let mut resumes = 0;
        let (asked, mut answers) = mpsc::channel::<Value>(8);
        let mut open_questions = 0_u32;
        loop {
            let limit = if open_questions > 0 {
                PATIENCE
            } else {
                silence
            };
            let event = tokio::select! {
                event = tokio::time::timeout(limit, stream.next()) => event.map_err(|_| quiet())?,
                Some(answer) = answers.recv() => {
                    open_questions = open_questions.saturating_sub(1);
                    self.tell(answer).await?;
                    continue;
                }
            };
            let event = match event {
                Some(Ok(event)) => event,
                broken => {
                    // Servers of the older generation can hang up on purpose, to be asked again.
                    let place = last.clone().filter(|_| !modern && resumes < RESUMES);
                    let Some(place) = place else {
                        return Err(unreachable(match broken {
                            Some(Err(_)) => "the connection broke before its answer was complete",
                            _ => "it hung up without an answer",
                        }));
                    };
                    resumes += 1;
                    tokio::time::sleep(pause).await;
                    stream = self.resume(&place).await?.boxed();
                    continue;
                }
            };
            if !event.id.is_empty() {
                last = Some(event.id);
            }
            if let Some(wanted) = event.retry {
                pause = wanted.min(Duration::from_secs(30));
            }
            if event.data.trim().is_empty() {
                continue;
            }
            if event.data.len() > LONGEST {
                return Err(unreachable("its answer is too long"));
            }
            let Ok(message) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            match wire::kind(&message) {
                Kind::Response(answered) if *answered == id => {
                    cancel.id = None;
                    return Ok(done(wire::answer(&message)));
                }
                Kind::Request(wanted, question) => {
                    let question = question.clone();
                    if wanted == "ping" {
                        self.tell(wire::response(&question, &Ok(json!({})))).await?;
                        continue;
                    }
                    open_questions += 1;
                    let (reply, answered) = oneshot::channel();
                    let ask =
                        FromServer::Ask(json!({"method":wanted,"params":message["params"]}), reply);
                    let _ = events.send(ask).await;
                    let asked = asked.clone();
                    tokio::spawn(async move {
                        let answer = answered.await.unwrap_or_else(|_| Err(nobody_answers()));
                        let _ = asked.send(wire::response(&question, &answer)).await;
                    });
                }
                Kind::Note(_) => {
                    let _ = events.send(FromServer::Note(message)).await;
                }
                Kind::Response(_) | Kind::Nonsense => {}
            }
        }
    }

    async fn resume(
        &self,
        last: &str,
    ) -> Result<impl Stream<Item = EventResult> + Send + use<>, Failure> {
        let response = self.listen(Some(last)).await?;
        if !response.status().is_success() {
            return Err(unreachable("it hung up without an answer"));
        }
        Ok(response.bytes_stream().eventsource())
    }
}

type EventResult =
    Result<eventsource_stream::Event, eventsource_stream::EventStreamError<reqwest::Error>>;

fn nobody_answers() -> RpcError {
    RpcError::new(
        wire::METHOD_NOT_FOUND,
        "The client behind this gateway doesn't answer such requests.",
    )
}

/// Tells an older server that nobody waits for a request any more.
struct Cancel<'a> {
    http: &'a Http,
    id: Option<Value>,
}

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        let message = wire::note("notifications/cancelled", json!({"requestId":id}));
        let http = self.http;
        let mut call = http
            .client
            .post(http.url.clone())
            .headers(http.headers.clone())
            .header(header::ACCEPT, "application/json, text/event-stream")
            .timeout(Duration::from_secs(5))
            .json(&message);
        if let Some(session) = &http.session {
            call = call.header("mcp-session-id", session);
        }
        let account = http.account.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(account) = account {
                    let Ok(secret) = account.secret(None).await else {
                        return;
                    };
                    call = call.header(account.header(), secret);
                }
                let _ = call.send().await;
            });
        }
    }
}

async fn read_all(response: reqwest::Response) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(part) = stream.next().await {
        let part = part.map_err(send_failure)?;
        if body.len() + part.len() > LONGEST {
            return Err(unreachable("its answer is too long"));
        }
        body.extend_from_slice(&part);
    }
    Ok(body)
}

/// A connection where answers come back in any order: a program, or the oldest kind of server.
struct Duplex {
    outgoing: mpsc::Sender<Value>,
    stopped: AtomicBool,
    calls: Mutex<HashMap<u64, Call>>,
    ids: AtomicU64,
    /// Whether several keys use it. Then what isn't about one call isn't passed on.
    shared: bool,
    /// The last words of a program that ended.
    epitaph: Mutex<String>,
    changed: Arc<watch::Sender<u64>>,
}

struct Call {
    answer: oneshot::Sender<Result<Answer, Failure>>,
    events: Events,
    /// The client's own name for this call's progress.
    progress: Option<Value>,
    heard: watch::Sender<()>,
}

/// Takes a call off the list when nobody waits for it any more.
struct Listed<'a> {
    duplex: &'a Duplex,
    id: u64,
    answered: bool,
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        self.duplex.calls().remove(&self.id);
        if !self.answered {
            let note = wire::note("notifications/cancelled", json!({"requestId":self.id}));
            let _ = self.duplex.outgoing.try_send(note);
        }
    }
}

impl Duplex {
    fn new(outgoing: mpsc::Sender<Value>, target: &Target<'_>) -> Arc<Self> {
        Arc::new(Self {
            outgoing,
            stopped: AtomicBool::new(false),
            calls: Mutex::default(),
            ids: AtomicU64::new(1),
            shared: target.server.shared,
            epitaph: Mutex::default(),
            changed: target.changed.clone(),
        })
    }

    fn calls(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Call>> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn send(&self, message: Value) -> Result<(), Failure> {
        self.outgoing.send(message).await.map_err(|_| self.ended())
    }

    fn ended(&self) -> Failure {
        let epitaph = self.epitaph.lock().unwrap_or_else(PoisonError::into_inner);
        if epitaph.is_empty() {
            unreachable("it stopped")
        } else {
            unreachable(format!("it stopped: {epitaph}"))
        }
    }

    async fn ask(
        &self,
        method: &str,
        mut params: Value,
        events: &Events,
        silence: Duration,
    ) -> Result<Answer, Failure> {
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        // Two clients may choose the same name for their progress.
        let progress = params
            .get_mut("_meta")
            .and_then(|meta| meta.get_mut("progressToken"))
            .map(|token| std::mem::replace(token, id.into()));
        let (answer, mut answered) = oneshot::channel();
        let (heard, mut news) = watch::channel(());
        let call = Call {
            answer,
            events: events.clone(),
            progress,
            heard,
        };
        self.calls().insert(id, call);
        let mut listed = Listed {
            duplex: self,
            id,
            answered: false,
        };
        if self.stopped.load(Ordering::SeqCst) {
            return Err(self.ended());
        }
        self.send(wire::request(&id.into(), method, params)).await?;
        loop {
            tokio::select! {
                answer = &mut answered => {
                    listed.answered = true;
                    return answer.unwrap_or_else(|_| Err(self.ended()));
                }
                heard = tokio::time::timeout(silence, news.changed()) => {
                    if heard.is_err() {
                        return Err(Failure::TimedOut(silence.as_secs()));
                    }
                    if matches!(heard, Ok(Err(_))) {
                        listed.answered = true;
                        return (&mut answered).await.unwrap_or_else(|_| Err(self.ended()));
                    }
                }
            }
        }
    }

    /// Passes on a message from the server.
    fn receive(self: &Arc<Self>, mut message: Value) {
        match wire::kind(&message) {
            Kind::Response(id) => {
                let call = id.as_u64().and_then(|id| self.calls().remove(&id));
                if let Some(call) = call {
                    let _ = call.answer.send(Ok(wire::answer(&message)));
                }
            }
            Kind::Request(method, id) => {
                let id = id.clone();
                if method == "ping" {
                    // Whoever empties this queue may be waiting for this very function.
                    let _ = self.outgoing.try_send(wire::response(&id, &Ok(json!({}))));
                    return;
                }
                // The latest call is the likeliest reason for a question.
                let events = (!self.shared)
                    .then(|| {
                        let calls = self.calls();
                        let latest = calls.iter().max_by_key(|(id, _)| **id);
                        latest.map(|(_, call)| call.events.clone())
                    })
                    .flatten();
                let ask = json!({"method":method,"params":message["params"]});
                let duplex = self.clone();
                tokio::spawn(async move {
                    let (reply, answered) = oneshot::channel();
                    if let Some(events) = events {
                        let _ = events.send(FromServer::Ask(ask, reply)).await;
                    }
                    let answer = tokio::time::timeout(PATIENCE, answered).await;
                    let answer = match answer {
                        Ok(Ok(answer)) => answer,
                        _ => Err(nobody_answers()),
                    };
                    let _ = duplex.outgoing.send(wire::response(&id, &answer)).await;
                });
            }
            Kind::Note(method) => {
                if method.ends_with("/list_changed") {
                    self.changed.send_modify(|count| *count += 1);
                    return;
                }
                let token = message["params"]["progressToken"].as_u64();
                let events: Vec<Events> = {
                    let calls = self.calls();
                    match token.and_then(|token| calls.get(&token)) {
                        Some(call) => {
                            let _ = call.heard.send(());
                            if let Some(name) = &call.progress {
                                message["params"]["progressToken"] = name.clone();
                            }
                            vec![call.events.clone()]
                        }
                        None if self.shared => Vec::new(),
                        None => calls
                            .values()
                            .map(|call| {
                                let _ = call.heard.send(());
                                call.events.clone()
                            })
                            .collect(),
                    }
                };
                for events in events {
                    // One that doesn't listen must not hold up the others.
                    let _ = events.try_send(FromServer::Note(message.clone()));
                }
            }
            Kind::Nonsense => {}
        }
    }

    fn end(&self, reason: Option<String>) {
        if let Some(reason) = reason {
            *self.epitaph.lock().unwrap_or_else(PoisonError::into_inner) = reason;
        }
        // Set first, so that a call added later sees it.
        self.stopped.store(true, Ordering::SeqCst);
        let calls = std::mem::take(&mut *self.calls());
        for call in calls.into_values() {
            let _ = call.answer.send(Err(self.ended()));
        }
    }

    /// Starts a program that is a server.
    fn start(target: &Target<'_>) -> Result<Arc<Self>, Failure> {
        let mut child = spawn(target).map_err(|err| unreachable(format!("{err:#}")))?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(unreachable("the program has no input or output"));
        };
        let (outgoing, mut messages) = mpsc::channel::<Value>(64);
        let duplex = Self::new(outgoing, target);
        let last_words = Arc::new(Mutex::new(String::new()));
        let words = last_words.clone();
        let name = target.name.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr.take(u64::MAX)).split(b'\n');
            while let Ok(Some(line)) = lines.next_segment().await {
                let line = String::from_utf8_lossy(&line);
                let line: String = line.trim().chars().take(500).collect();
                if !line.is_empty() {
                    eprintln!("mcp {name}: {line}");
                    *words.lock().unwrap_or_else(PoisonError::into_inner) = line;
                }
            }
        });
        // A program may stop reading until someone has read what it wrote, so neither direction
        // waits for the other.
        let (closed, unused) = oneshot::channel::<()>();
        tokio::spawn(async move {
            // Without a sender, nobody holds the connection any more.
            while let Some(message) = messages.recv().await {
                let mut text = message.to_string();
                text.push('\n');
                if stdin.write_all(text.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
            // Closed input is how a program learns that it's no longer needed.
            drop(stdin);
            drop(closed);
        });
        let reading = Arc::downgrade(&duplex);
        tokio::spawn(async move {
            let group = child.id();
            let mut lines = BufReader::new(stdout);
            let mut line = Vec::new();
            let mut unused = std::pin::pin!(unused);
            loop {
                tokio::select! {
                    // What was read before the other branch won stays in `line`.
                    read = lines.read_until(b'\n', &mut line) => {
                        if !matches!(read, Ok(length) if length > 0) || line.len() > LONGEST {
                            break;
                        }
                        let message = serde_json::from_slice::<Value>(&line);
                        line.clear();
                        let Some(duplex) = reading.upgrade() else { break };
                        if let Ok(message) = message {
                            duplex.receive(message);
                        }
                    }
                    _ = &mut unused => break,
                }
            }
            let ended = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            stop(&mut child, group).await;
            if let Some(duplex) = reading.upgrade() {
                let words = last_words
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let status = match ended {
                    Ok(Ok(status)) => status.to_string(),
                    _ => "it closed its output".to_owned(),
                };
                duplex.end(Some(if words.is_empty() {
                    status
                } else {
                    format!("{status}, after it said: {words}")
                }));
            }
        });
        Ok(duplex)
    }

    /// Connects to a server of the first version, whose stream carries all answers.
    async fn subscribe(target: &Target<'_>) -> Result<Arc<Self>, Failure> {
        let http = Http::new(target)?;
        let response = http.listen(None).await?;
        if !response.status().is_success() {
            return Err(status_failure(response.status()));
        }
        let mut stream = response.bytes_stream().eventsource();
        let endpoint = loop {
            match stream.next().await {
                Some(Ok(event)) if event.event == "endpoint" => break event.data,
                Some(Ok(_)) => {}
                _ => return Err(unreachable("it named no address for messages")),
            }
        };
        let url = http.url.join(endpoint.trim()).map_err(unreachable)?;
        if url.origin() != http.url.origin() {
            return Err(unreachable("it wants messages sent to another server"));
        }
        let (outgoing, mut messages) = mpsc::channel::<Value>(64);
        let duplex = Self::new(outgoing, target);
        let reading = Arc::downgrade(&duplex);
        tokio::spawn(async move {
            let http = Arc::new(Http { url, ..http });
            loop {
                tokio::select! {
                    event = stream.next() => {
                        let Some(Ok(event)) = event else { break };
                        let Some(duplex) = reading.upgrade() else { break };
                        if let Ok(message) = serde_json::from_str(&event.data) {
                            duplex.receive(message);
                        }
                    }
                    message = messages.recv() => {
                        let Some(message) = message else { break };
                        let (http, reading) = (http.clone(), reading.clone());
                        // The answer can come over the stream before this one ends.
                        tokio::spawn(async move {
                            let sent = http.post(&message, &HeaderMap::new()).await;
                            let failure = match sent {
                                Ok(sent) if sent.status().is_success() => return,
                                Ok(sent) => status_failure(sent.status()),
                                Err(failure) => failure,
                            };
                            let id = message["id"].as_u64().filter(|_| message["method"].is_string());
                            if let Some((id, duplex)) = id.zip(reading.upgrade()) {
                                let call = duplex.calls().remove(&id);
                                if let Some(call) = call {
                                    let _ = call.answer.send(Err(failure));
                                }
                            }
                        });
                    }
                }
            }
            messages.close();
            if let Some(duplex) = reading.upgrade() {
                duplex.end(None);
            }
        });
        Ok(duplex)
    }
}

/// Variables that programs need to run at all. Everything else has to be in `env`, so that a
/// server doesn't get the gateway's keys.
const PASSED_ON: [&str; 26] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "TERM",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMDATA",
];

fn spawn(target: &Target<'_>) -> anyhow::Result<Child> {
    let server = target.server;
    let program = settings::fill(server.command.as_deref().unwrap_or_default())?;
    let mut command = Command::new(find_program(&program));
    for argument in &server.args {
        command.arg(settings::fill(argument)?);
    }
    command.env_clear();
    for name in PASSED_ON {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for (name, value) in &server.env {
        command.env(name, settings::fill(value)?);
    }
    if let Some(folder) = &server.cwd {
        command.current_dir(settings::fill(folder)?);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // A group of its own, so that what the program starts can be stopped with it.
    #[cfg(unix)]
    command.process_group(0);
    command
        .spawn()
        .with_context(|| format!("could not start {program}"))
}

/// Windows starts only .exe files by their bare name, but `npx` and the like are scripts.
fn find_program(program: &str) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let bare = std::path::Path::new(program);
        if bare.extension().is_none() && bare.components().count() == 1 {
            let folders = std::env::var_os("PATH").unwrap_or_default();
            for folder in std::env::split_paths(&folders) {
                for end in ["exe", "cmd", "bat"] {
                    let path = folder.join(format!("{program}.{end}"));
                    if path.is_file() {
                        return path;
                    }
                }
            }
        }
    }
    program.into()
}

/// Stops a program and whatever it started.
async fn stop(child: &mut Child, group: Option<u32>) {
    #[cfg(unix)]
    if let Some(group) = group.and_then(|group| i32::try_from(group).ok()) {
        // SAFETY: this only sends a signal to the group that `spawn` made.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = group;
    let _ = child.kill().await;
}

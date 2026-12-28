//! The side that clients see.

use std::{borrow::Cow, collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use super::{
    calls::{self, Out, Work},
    engines,
    hub::{lock, Catalog, Parked, Question, Visitor},
    pages,
    rounds::native,
    search,
    settings::{Server, SEPARATOR},
    upstream::{Client, Failure},
    wire::{self, Answer, Kind, RpcError},
};
use crate::gateway::{
    config::Api,
    http::{database, error, Gateway},
    ledger::{Caller, Served, TOOLS},
};

/// How long a list waits for a server that has never answered before.
const PATIENCE: Duration = Duration::from_secs(8);
/// The same if it's the only one asked for. A program may have to be downloaded first.
const LONG_PATIENCE: Duration = Duration::from_secs(55);
/// How long an answer may take before the client gets a stream, which proxies don't cut off.
const SOON: Duration = Duration::from_secs(5);
const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// The tool that stands for a server until someone has signed in to it.
const SIGN_IN: &str = "sign_in";
/// The tools that stand for all others when there are many.
pub(super) const SEARCH: &str = "search_tools";
const USE: &str = "call_tool";
/// The start of the address of a resource whose own address several servers have.
const ELSEWHERE: &str = "relayorb://";
/// Marks what `requestState` a client got from the gateway rather than a server.
const PARKED: &str = "relayorb:";
/// The most text of servers' instructions that is passed on for all of them together.
const INSTRUCTIONS: usize = 8_000;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/mcp", post(all).get(listen).delete(leave))
        .route("/mcp/{servers}", post(some).get(listen).delete(leave))
        // As LiteLLM has it.
        .route("/{servers}/mcp", post(some).get(listen).delete(leave))
        .route(
            "/admin/mcp/connect/{secret}",
            get(pages::ask).post(pages::go),
        )
        // For programs that want a tool without the protocol. LiteLLM has the same addresses.
        .route("/mcp-rest/tools/list", get(rest_list))
        .route("/mcp-rest/tools/call", post(rest_call))
        .route("/v1/search", post(rest_search))
        .route("/v1/search/{name}", post(rest_search))
        .route("/admin/mcp/callback", get(pages::callback))
        .route(super::oauth::DOCUMENT, get(pages::document))
}

/// The headers with a client's key where the rest of the gateway looks first. `Authorization` may
/// be meant for something else.
pub fn with_own_key(headers: &HeaderMap) -> Cow<'_, HeaderMap> {
    match headers.get("x-relayorb-key") {
        None => Cow::Borrowed(headers),
        Some(key) => {
            let mut headers = headers.clone();
            headers.insert("x-litellm-api-key", key.clone());
            Cow::Owned(headers)
        }
    }
}

/// Whether a page on another site sent this through its visitor's browser.
pub fn is_from_elsewhere(state: &Gateway, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return false;
    };
    let origin = origin
        .to_str()
        .ok()
        .and_then(|it| reqwest::Url::parse(it).ok());
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok());
    let same = origin.is_some_and(|origin| {
        let named =
            |url: &str| reqwest::Url::parse(url).is_ok_and(|url| url.origin() == origin.origin());
        host.is_some_and(|host| {
            named(&format!("http://{host}")) || named(&format!("https://{host}"))
        }) || state.config().address().is_some_and(|url| named(&url))
    });
    !same
}

fn failed(status: StatusCode, id: &Value, code: i64, message: &str) -> Response {
    let answer = Err(RpcError::new(code, message));
    (status, Json(wire::response(id, &answer))).into_response()
}

async fn caller(state: &Gateway, headers: &HeaderMap) -> Result<Caller, Response> {
    if is_from_elsewhere(state, headers) {
        return Err(failed(
            StatusCode::FORBIDDEN,
            &Value::Null,
            wire::INVALID_REQUEST,
            "Requests from web pages of other sites aren't accepted.",
        ));
    }
    match state.app(&with_own_key(headers)).await {
        Ok(Some(caller)) => Ok(caller),
        Ok(None) => {
            let mut response = failed(
                StatusCode::UNAUTHORIZED,
                &Value::Null,
                wire::REFUSED,
                "Send a RelayOrb key in the Authorization header: Bearer rk-…",
            );
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            Err(response)
        }
        Err(_) => Err(failed(
            StatusCode::INTERNAL_SERVER_ERROR,
            &Value::Null,
            wire::INTERNAL,
            "RelayOrb could not read its ledger.",
        )),
    }
}

/// What the gateway needs to know again with every request of a session. The session's ID holds
/// it, so any gateway that shares the ledger can go on with it.
fn session_id(client: &Client) -> String {
    let mut about = json!({"c":client.capabilities,"i":client.info});
    if about.to_string().len() > 2_000 {
        about["i"] = json!({"name":client.info["name"].as_str().map(|name| {
            name.chars().take(100).collect::<String>()
        })});
    }
    format!(
        "{}.{}",
        Uuid::new_v4().simple(),
        URL_SAFE_NO_PAD.encode(about.to_string())
    )
}

fn read_session(id: &str) -> Option<Client> {
    let (_, about) = id.split_once('.')?;
    let about: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(about).ok()?).ok()?;
    Some(Client {
        info: about["i"].clone(),
        capabilities: about["c"].clone(),
    })
}

async fn all(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    let named = headers
        .get("x-mcp-servers")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    answer(state, headers, body, named.as_deref(), false).await
}

async fn some(
    State(state): State<Arc<Gateway>>,
    Path(servers): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let single = !servers.contains(',');
    answer(state, headers, body, Some(&servers), single).await
}

#[derive(Deserialize)]
struct Wanted {
    #[serde(alias = "server")]
    server_id: Option<String>,
}

#[derive(Deserialize)]
struct Wish {
    #[serde(alias = "server")]
    server_id: Option<String>,
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn rest_error(status: StatusCode, code: &str, message: &str) -> Response {
    error(Api::Tool, status, code, message)
}

/// Who asks without the protocol, and for which servers.
async fn rest_visitor(
    state: Arc<Gateway>,
    headers: HeaderMap,
    named: Option<&str>,
) -> Result<Call, Response> {
    let caller = caller(&state, &headers).await.map_err(|refused| {
        let status = refused.status();
        let message = match status {
            StatusCode::UNAUTHORIZED => {
                "Send a RelayOrb key in the Authorization header: Bearer rk-…"
            }
            StatusCode::FORBIDDEN => "Requests from web pages of other sites aren't accepted.",
            _ => "RelayOrb could not read its ledger.",
        };
        rest_error(status, "not_allowed", message)
    })?;
    let servers = reachable(&state, &caller, named)
        .map_err(|message| rest_error(StatusCode::NOT_FOUND, "unknown_server", &message))?;
    Ok(Call {
        visitor: Visitor {
            spent: Arc::default(),
            caller,
            client: Client::default(),
            session: String::new(),
            headers,
        },
        servers,
        single: named.is_some_and(|named| !named.contains(',')),
        modern: false,
        state,
    })
}

async fn rest_list(
    State(state): State<Arc<Gateway>>,
    Query(wanted): Query<Wanted>,
    headers: HeaderMap,
) -> Response {
    let mut call = match rest_visitor(state, headers, wanted.server_id.as_deref()).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    call.single = false;
    let all = call.all_tools().await.unwrap_or_default();
    let mut tools = Vec::new();
    for tool in all["tools"].as_array().into_iter().flatten() {
        let name = tool["name"].as_str().unwrap_or_default();
        let Some((server, own)) = split(name, &call.servers) else {
            continue;
        };
        let mut tool = tool.clone();
        tool["name"] = own.into();
        tool["full_name"] = name.into();
        tool["mcp_info"] = json!({"server_name":server,
            "description":call.servers[server].description});
        tools.push(tool);
    }
    let missing = &all["_meta"]["relayorb.com/unavailable"];
    Json(json!({"tools":tools,"unavailable":missing,"error":null,"message":"ok"})).into_response()
}

async fn rest_call(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    let wish: Wish = match serde_json::from_slice(&body) {
        Ok(wish) => wish,
        Err(err) => {
            let why = format!("Expected {{\"server_id\", \"name\", \"arguments\"}}: {err}");
            return rest_error(StatusCode::BAD_REQUEST, "invalid_request", &why);
        }
    };
    let mut call = match rest_visitor(state, headers, wish.server_id.as_deref()).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    call.single = call.single && call.is_own_name(&wish.name).await;
    let arguments = match wish.arguments {
        Value::Null => json!({}),
        arguments => arguments,
    };
    match call.use_tool(&wish.name, arguments).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => rest_failure(&error),
    }
}

/// An error of a call, for clients that don't speak the protocol.
fn rest_failure(error: &RpcError) -> Response {
    let sign_in = |error: &RpcError| {
        let link = error
            .data
            .as_ref()
            .map(|data| data["sign_in_url"].is_string());
        link == Some(true)
    };
    let is_limit = error
        .data
        .as_ref()
        .is_some_and(|data| data["reason"] == "rate_limited");
    if is_limit {
        let status = StatusCode::TOO_MANY_REQUESTS;
        let mut response = rest_error(status, "rate_limited", &error.message);
        let wait = HeaderValue::from_static("60");
        response.headers_mut().insert(header::RETRY_AFTER, wait);
        return response;
    }
    let (status, code) = match error.code {
        _ if sign_in(error) => (StatusCode::UNAUTHORIZED, "sign_in_required"),
        wire::INVALID_PARAMS => (StatusCode::NOT_FOUND, "unknown_tool"),
        wire::REFUSED => (StatusCode::FORBIDDEN, "refused"),
        _ => (StatusCode::BAD_GATEWAY, "server_failed"),
    };
    rest_error(status, code, &error.message)
}

/// A web search without the protocol. The answer has the form of Perplexity's, which other
/// gateways use as well.
async fn rest_search(
    State(state): State<Arc<Gateway>>,
    named: Option<Path<String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let bad = |why: &str| rest_error(StatusCode::BAD_REQUEST, "invalid_request", why);
    let Ok(asked @ Value::Object(_)) = serde_json::from_slice::<Value>(&body) else {
        return bad("Expected a JSON object with a query.");
    };
    if asked["query"]
        .as_str()
        .is_none_or(|query| query.trim().is_empty())
    {
        return bad("query has to be a text that says what to search for.");
    }
    let named = named.map(|Path(name)| name);
    let named = named.or(asked["search_tool_name"].as_str().map(str::to_owned));
    let mut call = match rest_visitor(state, headers, named.as_deref()).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let caller = call.visitor.caller.clone();
    call.servers
        .retain(|name, server| native::finds(&caller, name, server));
    let Some(first) = call.servers.keys().next().cloned() else {
        let why =
            "This key can't use a search service. Add one to mcp_servers, and give it to the \
                   key with allowed_mcp.";
        return rest_error(StatusCode::NOT_FOUND, "unknown_server", why);
    };
    call.servers.retain(|name, _| *name == first);
    call.single = false;
    let mut arguments = json!({});
    for name in [
        "query",
        "max_results",
        "country",
        "allowed_domains",
        "blocked_domains",
    ] {
        if !asked[name].is_null() {
            arguments[name] = asked[name].clone();
        }
    }
    // Perplexity has one list for both, with a dash in front of those to leave out.
    let filter = asked["search_domain_filter"].as_array();
    for domain in filter.into_iter().flatten().filter_map(Value::as_str) {
        let (list, domain) = match domain.strip_prefix('-') {
            Some(domain) => ("blocked_domains", domain),
            None => ("allowed_domains", domain),
        };
        match arguments[list].as_array_mut() {
            Some(list) => list.push(domain.into()),
            None => arguments[list] = json!([domain]),
        }
    }
    let name = format!("{first}{SEPARATOR}{}", engines::TOOL);
    let result = match call.use_tool(&name, arguments).await {
        Ok(result) if result["isError"] != true => result,
        Ok(result) => {
            let why = result["content"][0]["text"].as_str().unwrap_or_default();
            return rest_error(StatusCode::BAD_GATEWAY, "server_failed", why);
        }
        Err(error) => return rest_failure(&error),
    };
    let found = result["structuredContent"]["results"].as_array();
    let found = found.into_iter().flatten().map(|page| {
        json!({"title":page["title"],"url":page["url"],"snippet":page["text"],"date":page["date"]})
    });
    Json(json!({"object":"search","results":found.collect::<Vec<_>>()})).into_response()
}

/// Finds the server that a tool's name begins with. Both can have the separator in them.
pub(super) fn split<'a>(
    name: &'a str,
    servers: &'a BTreeMap<String, Server>,
) -> Option<(&'a str, &'a str)> {
    servers
        .keys()
        .filter_map(|server| {
            let own = name
                .strip_prefix(server.as_str())?
                .strip_prefix(SEPARATOR)?;
            Some((server.as_str(), own))
        })
        .max_by_key(|(server, _)| server.len())
}

/// One request with everything that decides about it.
#[derive(Clone)]
pub(super) struct Call {
    pub state: Arc<Gateway>,
    pub visitor: Visitor,
    /// The servers it can reach.
    pub servers: BTreeMap<String, Server>,
    /// Whether the address names one server, whose tools then keep their own names.
    pub single: bool,
    pub modern: bool,
}

async fn answer(
    state: Arc<Gateway>,
    headers: HeaderMap,
    body: Bytes,
    named: Option<&str>,
    single: bool,
) -> Response {
    let caller = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return failed(
            StatusCode::BAD_REQUEST,
            &Value::Null,
            wire::PARSE_ERROR,
            "Expected a JSON-RPC message.",
        );
    };
    // One version of the protocol allowed several messages in one request.
    if let Value::Array(messages) = message {
        return batch(state, headers, caller, messages, named, single).await;
    }
    one(state, headers, caller, message, named, single).await
}

async fn batch(
    state: Arc<Gateway>,
    headers: HeaderMap,
    caller: Caller,
    messages: Vec<Value>,
    named: Option<&str>,
    single: bool,
) -> Response {
    if messages.is_empty() || messages.len() > 50 {
        return failed(
            StatusCode::BAD_REQUEST,
            &Value::Null,
            wire::INVALID_REQUEST,
            "Send 1 to 50 messages at once.",
        );
    }
    // Without a stream, each answer is one JSON object, which fits a list.
    let mut headers = headers;
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let answers = messages.into_iter().map(|message| {
        let (state, headers, caller) = (state.clone(), headers.clone(), caller.clone());
        async move {
            let response = one(state, headers, caller, message, named, single).await;
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
            serde_json::from_slice::<Value>(&body.unwrap_or_default()).ok()
        }
    });
    let answers: Vec<Value> = futures_util::future::join_all(answers)
        .await
        .into_iter()
        .flatten()
        .collect();
    if answers.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }
    Json(answers).into_response()
}

async fn one(
    state: Arc<Gateway>,
    headers: HeaderMap,
    caller: Caller,
    mut message: Value,
    named: Option<&str>,
    single: bool,
) -> Response {
    let (method, id) = match wire::kind(&message) {
        Kind::Request(method, id) => (method.to_owned(), id.clone()),
        Kind::Note(method) => {
            if method == "notifications/cancelled" {
                let id = message["params"]["requestId"].to_string();
                let session = session_of(&headers);
                let stop = lock(&state.mcp.running).remove(&(running(&caller, session), id));
                if let Some(stop) = stop {
                    let _ = stop.send(());
                }
            }
            return StatusCode::ACCEPTED.into_response();
        }
        Kind::Response(id) => {
            let question = id.as_str().and_then(|id| {
                let mut questions = lock(&state.mcp.questions);
                let own = questions.get(id).is_some_and(|it| it.key == caller.name);
                own.then(|| questions.remove(id)).flatten()
            });
            if let Some(question) = question {
                let _ = question.reply.send(wire::answer(&message));
            }
            return StatusCode::ACCEPTED.into_response();
        }
        Kind::Nonsense => {
            return failed(
                StatusCode::BAD_REQUEST,
                &Value::Null,
                wire::INVALID_REQUEST,
                "This isn't a JSON-RPC message.",
            )
        }
    };
    let params = message["params"].take();
    let version = params["_meta"][wire::META_VERSION].as_str();
    let modern = version.is_some();
    let session = session_of(&headers).to_owned();
    let client = if let Some(version) = version {
        if version != wire::MODERN {
            let mut supported = vec![wire::MODERN];
            supported.extend(wire::LEGACY);
            let mut error =
                RpcError::new(wire::UNSUPPORTED_VERSION, "Unsupported protocol version");
            error.data = Some(json!({"supported":supported,"requested":version}));
            return (
                StatusCode::BAD_REQUEST,
                Json(wire::response(&id, &Err(error))),
            )
                .into_response();
        }
        if let Err(error) = wire::check_headers(&headers, &method, &params) {
            return (
                StatusCode::BAD_REQUEST,
                Json(wire::response(&id, &Err(error))),
            )
                .into_response();
        }
        let meta = &params["_meta"];
        Client {
            info: match &meta[wire::META_CLIENT] {
                Value::Null => Client::default().info,
                info => info.clone(),
            },
            capabilities: match &meta[wire::META_CAPABILITIES] {
                Value::Null => json!({}),
                capabilities => capabilities.clone(),
            },
        }
    } else if method == "initialize" {
        Client {
            info: params["clientInfo"].clone(),
            capabilities: match &params["capabilities"] {
                Value::Null => json!({}),
                capabilities => capabilities.clone(),
            },
        }
    } else if session.is_empty() {
        Client::default()
    } else {
        match read_session(&session) {
            Some(client) => client,
            // The client starts a new session when it sees this.
            None => {
                return failed(
                    StatusCode::NOT_FOUND,
                    &id,
                    wire::REFUSED,
                    "RelayOrb doesn't know this session. Initialize again.",
                )
            }
        }
    };
    let servers = match reachable(&state, &caller, named) {
        Ok(servers) => servers,
        Err(message) => return failed(StatusCode::NOT_FOUND, &id, wire::REFUSED, &message),
    };
    let call = Call {
        visitor: Visitor {
            spent: Arc::default(),
            caller,
            client,
            session: if modern { String::new() } else { session },
            headers,
        },
        servers,
        single,
        modern,
        state,
    };
    call.serve(&method, id, params).await
}

fn session_of(headers: &HeaderMap) -> &str {
    headers
        .get("mcp-session-id")
        .and_then(|id| id.to_str().ok())
        .unwrap_or_default()
}

fn running(caller: &Caller, session: &str) -> String {
    format!("{} {session}", caller.name)
}

/// The servers that a caller may use, or the ones among them that the address names.
pub(super) fn reachable(
    state: &Gateway,
    caller: &Caller,
    named: Option<&str>,
) -> Result<BTreeMap<String, Server>, String> {
    let config = state.config();
    let mut servers: BTreeMap<String, Server> = config
        .mcp_servers
        .iter()
        .filter(|(name, server)| caller.tools.sees(name, server))
        .map(|(name, server)| (name.clone(), server.clone()))
        .collect();
    let Some(named) = named else {
        return Ok(servers);
    };
    let wanted: Vec<&str> = named.split(',').map(str::trim).collect();
    if let Some(missing) = wanted.iter().find(|name| !servers.contains_key(**name)) {
        let names: Vec<&str> = servers.keys().map(String::as_str).collect();
        return Err(format!(
            "This key can't use an MCP server named {missing}. {}",
            if names.is_empty() {
                "It can't use any. Give it some with allowed_mcp.".to_owned()
            } else {
                format!("It can use: {}.", names.join(", "))
            }
        ));
    }
    servers.retain(|name, _| wanted.contains(&name.as_str()));
    Ok(servers)
}

/// Headers, and the place of the parameter that each repeats.
type Mirrored = Vec<(HeaderName, Vec<String>)>;

/// Every server's lists, or why there are none.
type Catalogs = BTreeMap<String, Result<Arc<Catalog>, Failure>>;

impl Call {
    async fn catalogs(&self) -> Catalogs {
        let patience = if self.single { LONG_PATIENCE } else { PATIENCE };
        let read = self.servers.iter().map(|(name, server)| async move {
            let hub = &self.state.mcp;
            let ledger = &self.state.ledger;
            let catalog = hub.catalog(ledger, name, server, &self.visitor, patience);
            (name.clone(), catalog.await)
        });
        futures_util::future::join_all(read)
            .await
            .into_iter()
            .collect()
    }

    fn exposed(&self, server: &str, name: &str) -> String {
        if self.single {
            name.to_owned()
        } else {
            format!("{server}{SEPARATOR}{name}")
        }
    }

    /// Finds whose this name is. Both servers and tools can have the separator in their names.
    async fn resolve(&self, name: &str, prompts: bool) -> Option<(String, String)> {
        if self.single {
            let (server, _) = self.servers.first_key_value()?;
            return Some((server.clone(), name.to_owned()));
        }
        let mut found: Vec<(&String, &str)> = self
            .servers
            .keys()
            .filter_map(|server| {
                let rest = name.strip_prefix(server.as_str())?;
                Some((server, rest.strip_prefix(SEPARATOR)?))
            })
            .collect();
        found.sort_by_key(|(server, _)| std::cmp::Reverse(server.len()));
        if found.len() > 1 {
            for (server, rest) in &found {
                let settings = &self.servers[*server];
                let catalog = self
                    .state
                    .mcp
                    .catalog(
                        &self.state.ledger,
                        server,
                        settings,
                        &self.visitor,
                        PATIENCE,
                    )
                    .await;
                let has = catalog.is_ok_and(|catalog| {
                    if prompts {
                        catalog.prompts.iter().any(|prompt| prompt["name"] == *rest)
                    } else {
                        catalog.tool(rest).is_some()
                    }
                });
                if has {
                    return Some(((*server).clone(), (*rest).to_owned()));
                }
            }
        }
        let (server, rest) = found.first()?;
        Some(((*server).clone(), (*rest).to_owned()))
    }

    /// Whether a name at a single server's address is the server's own. It can have the server in
    /// front even though the server is named already, but some servers name their tools like that.
    async fn is_own_name(&self, name: &str) -> bool {
        let Some((server, _)) = split(name, &self.servers) else {
            return true;
        };
        let (hub, ledger) = (&self.state.mcp, &self.state.ledger);
        let settings = &self.servers[server];
        let catalog = hub.catalog(ledger, server, settings, &self.visitor, PATIENCE);
        catalog
            .await
            .is_ok_and(|catalog| catalog.tool(name).is_some())
    }

    /// Whether prompts and resources of this server may be used, too.
    fn whole(&self, name: &str) -> bool {
        self.servers
            .get(name)
            .is_some_and(|server| self.visitor.caller.tools.allows_all(name, server))
    }

    async fn serve(self, method: &str, id: Value, params: Value) -> Response {
        let answer = match method {
            "initialize" => return self.initialize(&id, &params).await,
            "server/discover" => Ok(json!({
                "supportedVersions": [wire::MODERN],
                "capabilities": capabilities(),
                "instructions": self.instructions().await,
            })),
            "ping" | "logging/setLevel" => Ok(json!({})),
            "tools/list" => self.tools().await,
            "prompts/list" => self.prompts().await,
            "resources/list" => self.resources("resources").await,
            "resources/templates/list" => self.resources("resourceTemplates").await,
            "tools/call" => return self.call(id, params).await,
            "prompts/get" => return self.prompt(id, params).await,
            "resources/read" => return self.at(method, id, params, "/uri").await,
            "completion/complete" => return self.complete(id, params).await,
            "subscriptions/listen" if self.modern => return self.subscribe(&id, &params),
            _ => Err(RpcError::new(
                wire::METHOD_NOT_FOUND,
                format!("RelayOrb doesn't know the method {method}."),
            )),
        };
        self.respond(&id, answer)
    }

    fn respond(&self, id: &Value, answer: Answer) -> Response {
        let status = match &answer {
            Err(error) if self.modern && error.code == wire::METHOD_NOT_FOUND => {
                StatusCode::NOT_FOUND
            }
            _ => StatusCode::OK,
        };
        let answer = answer.map(|result| self.dressed(result));
        (status, Json(wire::response(id, &answer))).into_response()
    }

    /// Adds or removes what only one generation has in its results.
    fn dressed(&self, result: Value) -> Value {
        dress(result, self.modern)
    }

    async fn initialize(self, id: &Value, params: &Value) -> Response {
        let wanted = params["protocolVersion"].as_str().unwrap_or_default();
        let version = wire::LEGACY
            .into_iter()
            .find(|version| *version == wanted)
            .unwrap_or(wire::LEGACY[0]);
        let result = json!({
            "protocolVersion": version,
            "capabilities": capabilities(),
            "serverInfo": server_info(),
            "instructions": self.instructions().await,
        });
        let mut response = Json(wire::response(id, &Ok(result))).into_response();
        if let Ok(session) = HeaderValue::from_str(&session_id(&self.visitor.client)) {
            response.headers_mut().insert("mcp-session-id", session);
        }
        response
    }

    /// What the servers say about how to use them.
    async fn instructions(&self) -> String {
        let catalogs = self.catalogs().await;
        let mut text = String::new();
        for (name, server) in &self.servers {
            let own = match catalogs.get(name) {
                Some(Ok(catalog)) => catalog.about.instructions.clone(),
                _ => None,
            };
            let parts: Vec<String> = server.description.clone().into_iter().chain(own).collect();
            if parts.is_empty() {
                continue;
            }
            let part = parts.join("\n");
            if self.single {
                return part;
            }
            let part = format!("## {name}\nIts tools start with `{name}{SEPARATOR}`.\n{part}\n\n");
            let room = INSTRUCTIONS.saturating_sub(text.len());
            text.extend(part.chars().take(room));
        }
        text.trim_end().to_owned()
    }

    /// Calls a tool for something in the gateway that isn't an MCP client. Dropping this cancels
    /// the call.
    pub(super) async fn use_tool(mut self, name: &str, arguments: Value) -> Answer {
        // Without a stream, the answer is one JSON object.
        let accept = HeaderValue::from_static("application/json");
        self.visitor.headers.insert(header::ACCEPT, accept);
        let params = json!({"name":name,"arguments":arguments});
        let response = self.call(json!(1), params).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        match serde_json::from_slice(&body.unwrap_or_default()) {
            Ok(message) => wire::answer(&message),
            Err(_) => Err(RpcError::new(wire::INTERNAL, "The call broke off.")),
        }
    }

    async fn tools(&self) -> Answer {
        let mut all = self.all_tools().await?;
        let tools = all["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let listed = tools.len();
        if self.searches(tools).is_some() {
            all["tools"] = json!([
                {
                    "name": SEARCH,
                    "title": "Search tools",
                    "description": format!(
                        "Finds tools by what they do. There are {listed} tools, too many to list. \
                         Search with a few words, such as \"create issue\", and then call the \
                         tool you need with {USE}."
                    ),
                    "inputSchema": search_schema(),
                    "annotations": {"readOnlyHint":true,"openWorldHint":false},
                },
                {
                    "name": USE,
                    "title": "Call a tool",
                    "description": format!(
                        "Calls a tool that {SEARCH} has found. The arguments must fit the tool's \
                         input schema."
                    ),
                    "inputSchema": {
                        "type":"object",
                        "properties":{
                            "name":{"type":"string","description":"The tool's name"},
                            "arguments":{"type":"object","description":"The tool's arguments"},
                        },
                        "required":["name"],
                    },
                    "annotations": {"destructiveHint":true,"openWorldHint":true},
                },
            ]);
        }
        Ok(all)
    }

    /// How many tools a search shows, if there are so many that the client searches them. A
    /// server's own tools with the same names win.
    fn searches(&self, tools: &[Value]) -> Option<usize> {
        let most = self.state.config().mcp.as_ref()?.searches(tools.len())?;
        let taken = |tool: &Value| tool["name"] == SEARCH || tool["name"] == USE;
        (!tools.iter().any(taken)).then_some(most)
    }

    /// Answers a call of one of the two tools that stand for all others.
    async fn search(&self, params: &Value) -> Answer {
        let all = self.all_tools().await?;
        let tools = all["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let question = params["arguments"]["query"].as_str().unwrap_or_default();
        let most = self.searches(tools).unwrap_or(8);
        Ok(found(&search::search(tools, question, most)))
    }

    /// Every tool that the caller may use, under the names that they have here.
    pub(super) async fn all_tools(&self) -> Answer {
        let catalogs = self.catalogs().await;
        if let (true, Some(Err(failure))) = (self.single, catalogs.values().next()) {
            let name = self.servers.keys().next().cloned().unwrap_or_default();
            if !(matches!(failure, Failure::SignIn(_)) && self.servers[&name].has_user_sign_in()) {
                return Err(RpcError::new(
                    wire::INTERNAL,
                    format!("The MCP server {name} can't be used: {failure}."),
                ));
            }
        }
        let mut tools = Vec::new();
        let mut missing = serde_json::Map::new();
        for (name, server) in &self.servers {
            match &catalogs[name] {
                Ok(catalog) => {
                    for tool in &catalog.tools {
                        let own = tool["name"].as_str().unwrap_or_default();
                        if self.visitor.caller.tools.allows(name, server, own) {
                            let mut tool = tool.clone();
                            if let Some(Value::String(uri)) =
                                tool.pointer_mut("/_meta/ui/resourceUri")
                            {
                                *uri = self.address(&catalogs, name, uri);
                            }
                            tool["name"] = self.exposed(name, own).into();
                            tools.push(tool);
                        }
                    }
                }
                Err(Failure::SignIn(_)) if server.has_user_sign_in() => tools.push(json!({
                    "name": self.exposed(name, SIGN_IN),
                    "title": format!("Sign in to {name}"),
                    "description": format!(
                        "The user hasn't signed in to {name} yet, so its other tools are missing. \
                         Call this to get a link for the user to open."
                    ),
                    "inputSchema": {"type":"object","properties":{},"additionalProperties":false},
                    "annotations": {"readOnlyHint":true,"openWorldHint":false},
                })),
                Err(failure) => {
                    missing.insert(name.clone(), failure.to_string().into());
                }
            }
        }
        let mut result = json!({"tools":tools});
        if !missing.is_empty() {
            result["_meta"] = json!({"relayorb.com/unavailable":missing});
        }
        Ok(result)
    }

    async fn prompts(&self) -> Answer {
        let mut prompts = Vec::new();
        for (name, catalog) in self.catalogs().await {
            for prompt in catalog.iter().flat_map(|catalog| &catalog.prompts) {
                if self.whole(&name) {
                    let mut prompt = prompt.clone();
                    let own = prompt["name"].as_str().unwrap_or_default();
                    prompt["name"] = self.exposed(&name, own).into();
                    prompts.push(prompt);
                }
            }
        }
        Ok(json!({"prompts":prompts}))
    }

    async fn resources(&self, field: &str) -> Answer {
        let mut all = Vec::new();
        let catalogs = self.catalogs().await;
        for (name, catalog) in self.whole_ones(&catalogs) {
            let (items, place) = match field {
                "resources" => (&catalog.resources, "uri"),
                _ => (&catalog.templates, "uriTemplate"),
            };
            for item in items {
                let mut item = item.clone();
                if let Some(Value::String(uri)) = item.get_mut(place) {
                    *uri = self.address(&catalogs, name, uri);
                }
                all.push(item);
            }
        }
        Ok(json!({field:all}))
    }

    /// The servers whose resources the caller may use, with their lists.
    fn whole_ones<'a>(
        &self,
        catalogs: &'a Catalogs,
    ) -> impl Iterator<Item = (&'a str, &'a Catalog)> + use<'a, '_> {
        catalogs
            .iter()
            .filter(|(name, _)| self.whole(name))
            .filter_map(|(name, catalog)| Some((name.as_str(), catalog.as_deref().ok()?)))
    }

    /// The address of a server's resource, or of its template, for clients. If another server
    /// comes first with the same one, this server's gets the server in front.
    fn address(&self, catalogs: &Catalogs, server: &str, uri: &str) -> String {
        let first = self.whole_ones(catalogs).find(|(_, catalog)| {
            lists_resource(catalog, uri)
                || catalog.templates.iter().any(|it| it["uriTemplate"] == uri)
        });
        match first {
            Some((first, _)) if first != server && !self.single && self.whole(server) => {
                format!("{ELSEWHERE}{server}/{uri}")
            }
            _ => uri.to_owned(),
        }
    }

    /// The server that a resource's address belongs to, and the address there.
    async fn holder(&self, uri: &str) -> Option<(String, String)> {
        if self.single {
            let server = self.servers.keys().next().cloned()?;
            return self.whole(&server).then(|| (server, uri.to_owned()));
        }
        if let Some((server, own)) = uri
            .strip_prefix(ELSEWHERE)
            .and_then(|rest| rest.split_once('/'))
        {
            return self
                .whole(server)
                .then(|| (server.to_owned(), own.to_owned()));
        }
        let catalogs = self.catalogs().await;
        let usable = || self.whole_ones(&catalogs);
        let listed = usable().find(|(_, catalog)| lists_resource(catalog, uri));
        let fitting = || {
            usable().find(|(_, catalog)| {
                catalog
                    .templates
                    .iter()
                    .filter_map(|template| template["uriTemplate"].as_str())
                    .any(|template| fits(template, uri))
            })
        };
        let (server, _) = listed.or_else(fitting)?;
        Some((server.to_owned(), uri.to_owned()))
    }

    async fn call(self, id: Value, mut params: Value) -> Response {
        let mut asked = params["name"].as_str().unwrap_or_default().to_owned();
        let mut through_search = false;
        if (asked == SEARCH || asked == USE) && self.stands_for_all().await {
            if asked == SEARCH {
                let answer = self.search(&params).await;
                return self.respond(&id, answer);
            }
            let mut inner = params["arguments"].take();
            asked = inner["name"].as_str().unwrap_or_default().to_owned();
            params["name"] = asked.clone().into();
            params["arguments"] = match inner["arguments"].take() {
                Value::Null => json!({}),
                // Some models write objects as text.
                Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
                arguments => arguments,
            };
            through_search = true;
        }
        let found = self.resolve(&asked, false).await;
        let allowed = found.as_ref().is_some_and(|(server, tool)| {
            let settings = &self.servers[server];
            self.visitor.caller.tools.allows(server, settings, tool)
        });
        if let Some((server, tool)) = &found {
            if tool == SIGN_IN && self.servers[server].has_user_sign_in() {
                return self.sign_in(&id, server).await;
            }
        }
        // The log has one name for a tool, whether it was refused or not.
        let known = found
            .as_ref()
            .map(|(server, tool)| format!("{server}/{tool}"));
        let Some((server, tool)) = found.filter(|_| allowed) else {
            let (state, caller) = (self.state.clone(), self.visitor.caller.clone());
            let model: String = known
                .as_deref()
                .unwrap_or(&asked)
                .chars()
                .take(200)
                .collect();
            let _ = database(move || {
                let served = Served {
                    advice: "",
                    provider: TOOLS,
                    model,
                };
                state
                    .ledger
                    .reject(&caller, "tool_denied", Some((TOOLS, Some(served))))
            })
            .await;
            let error = RpcError::new(
                wire::INVALID_PARAMS,
                format!("Unknown tool: {asked}. It doesn't exist, or this key can't use it."),
            );
            return self.respond(&id, Err(error));
        };
        // A client of the newer generation comes back with an answer to a server's question.
        let state = params["requestState"].as_str();
        if let Some(token) = state.and_then(|state| state.strip_prefix(PARKED)) {
            let parked = {
                let mut parked = lock(&self.state.mcp.parked);
                let own = parked
                    .get(token)
                    .is_some_and(|it| it.key == self.visitor.caller.name);
                own.then(|| parked.remove(token)).flatten()
            };
            let Some(parked) = parked else {
                let error = RpcError::new(
                    wire::INVALID_PARAMS,
                    "This question isn't open any more. Call the tool again.",
                );
                return self.respond(&id, Err(error));
            };
            let _ = parked.reply.send(Ok(params["inputResponses"]["1"].take()));
            return self.relay(id, parked.rest).await;
        }
        params["name"] = tool.clone().into();
        let settings = self.servers[&server].clone();
        let mirror = self.mirror(&server, &settings, &tool, &params, !through_search);
        let mirrored = match mirror.await {
            Ok(mirrored) => mirrored,
            Err(error) => {
                let answer = wire::response(&id, &Err(error));
                return (StatusCode::BAD_REQUEST, Json(answer)).into_response();
            }
        };
        self.forward(id, server, settings, "tools/call", params, mirrored)
            .await
    }

    /// The parameters that a tool wants to see in headers. Those that the client sent are checked
    /// here. The server gets its own, made from what guardrails leave of the parameters.
    async fn mirror(
        &self,
        name: &str,
        server: &Server,
        tool: &str,
        params: &Value,
        checks: bool,
    ) -> Result<Mirrored, RpcError> {
        let hub = &self.state.mcp;
        // Only what is known already: a call must not wait for lists.
        let catalog = hub
            .catalog(
                &self.state.ledger,
                name,
                server,
                &self.visitor,
                Duration::ZERO,
            )
            .await;
        let Some(wanted) = catalog
            .ok()
            .and_then(|catalog| wire::mirrored(catalog.tool(tool)?))
        else {
            return Ok(Vec::new());
        };
        for (header, path) in &wanted {
            let value = wire::mirrored_value(&params["arguments"], path);
            let sent = self.visitor.headers.get(header);
            if self.modern && checks && sent.and_then(wire::decode_header) != value {
                return Err(RpcError::new(
                    wire::HEADER_MISMATCH,
                    format!("Header mismatch: {header} and the parameter in the body differ"),
                ));
            }
        }
        Ok(wanted)
    }

    async fn stands_for_all(&self) -> bool {
        let all = self.all_tools().await.unwrap_or_default();
        let tools = all["tools"].as_array().map_or(&[][..], Vec::as_slice);
        self.searches(tools).is_some()
    }

    async fn sign_in(self, id: &Value, server: &str) -> Response {
        let owner = self.visitor.owner();
        let link = pages::invite(&self.state, &self.visitor.headers, server, &owner).await;
        let result = match link {
            Ok(link) => json!({"content":[{"type":"text","text":format!(
                "Ask the user to open this link and sign in to {server}: {link}\nIt works for 15 \
                 minutes. After that, the tools of {server} are there."
            )}],"isError":false}),
            Err(err) => json!({"content":[{"type":"text","text":format!(
                "Signing in to {server} isn't possible: {err:#}"
            )}],"isError":true}),
        };
        self.respond(id, Ok(result))
    }

    async fn prompt(self, id: Value, mut params: Value) -> Response {
        let asked = params["name"].as_str().unwrap_or_default().to_owned();
        match self.resolve(&asked, true).await {
            Some((server, name)) if self.whole(&server) => {
                params["name"] = name.into();
                let settings = self.servers[&server].clone();
                self.forward(id, server, settings, "prompts/get", params, Vec::new())
                    .await
            }
            _ => self.respond(
                &id,
                Err(RpcError::new(
                    wire::INVALID_PARAMS,
                    format!("Unknown prompt: {asked}"),
                )),
            ),
        }
    }

    /// Sends on a request about the resource whose address is at `place`.
    async fn at(self, method: &str, id: Value, mut params: Value, place: &str) -> Response {
        let uri = params.pointer(place).and_then(Value::as_str);
        let uri = uri.unwrap_or_default().to_owned();
        match self.holder(&uri).await {
            Some((server, own)) => {
                if let Some(uri) = params.pointer_mut(place) {
                    *uri = own.into();
                }
                let settings = self.servers[&server].clone();
                self.forward(id, server, settings, method, params, Vec::new())
                    .await
            }
            None => {
                let mut error =
                    RpcError::new(wire::INVALID_PARAMS, format!("Resource not found: {uri}"));
                error.data = Some(json!({"uri":uri}));
                self.respond(&id, Err(error))
            }
        }
    }

    async fn complete(self, id: Value, mut params: Value) -> Response {
        if params["ref"]["uri"].is_string() {
            return self.at("completion/complete", id, params, "/ref/uri").await;
        }
        let asked = params["ref"]["name"].as_str().unwrap_or_default();
        match self.resolve(asked, true).await {
            Some((server, name)) if self.whole(&server) => {
                params["ref"]["name"] = name.into();
                let settings = self.servers[&server].clone();
                self.forward(
                    id,
                    server,
                    settings,
                    "completion/complete",
                    params,
                    Vec::new(),
                )
                .await
            }
            _ => self.respond(
                &id,
                Err(RpcError::new(wire::INVALID_PARAMS, "Unknown reference")),
            ),
        }
    }

    async fn forward(
        self,
        id: Value,
        name: String,
        server: Server,
        method: &str,
        params: Value,
        mirrored: Mirrored,
    ) -> Response {
        let work = Work {
            name,
            server,
            method: method.to_owned(),
            params,
            mirrored,
        };
        let key = (
            running(&self.visitor.caller, &self.visitor.session),
            id.to_string(),
        );
        let stop = (!self.modern && !self.visitor.session.is_empty()).then(|| {
            let (stop, stopped) = oneshot::channel();
            lock(&self.state.mcp.running).insert(key.clone(), stop);
            stopped
        });
        let listed = stop.is_some();
        let events = calls::run(
            self.state.clone(),
            self.visitor.clone(),
            work,
            self.modern,
            stop,
        );
        if !listed {
            return self.relay(id, events).await;
        }
        // The list forgets the call when its last event is out.
        let (out, relayed) = mpsc::channel(1);
        let state = self.state.clone();
        tokio::spawn(async move {
            let mut events = events;
            while let Some(event) = events.recv().await {
                let last = matches!(event, Out::Done(_));
                // An older client that hangs up hasn't cancelled anything, so the call goes on.
                let _ = out.send(event).await;
                if last {
                    break;
                }
            }
            lock(&state.mcp.running).remove(&key);
        });
        self.relay(id, relayed).await
    }

    /// Turns what happens during a call into a response: one object if it's quick, or a stream.
    async fn relay(self, id: Value, mut events: mpsc::Receiver<Out>) -> Response {
        let streams = self
            .visitor
            .headers
            .get(header::ACCEPT)
            .and_then(|accept| accept.to_str().ok())
            .is_some_and(|accept| accept.contains("text/event-stream") || accept.contains("*/*"));
        let mut first = None;
        let wait = if streams { SOON } else { Duration::MAX };
        let deadline = tokio::time::Instant::now().checked_add(wait);
        loop {
            let next = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, events.recv()).await,
                None => Ok(events.recv().await),
            };
            match next {
                Err(_) => break,
                Ok(None) => return self.respond(&id, Err(cancelled())),
                Ok(Some(Out::Done(answer))) => return self.respond(&id, answer),
                Ok(Some(Out::Ask(question, reply))) if self.modern => {
                    let answer = self.park(question, reply, events);
                    return self.respond(&id, answer);
                }
                // Without a stream there is no way to pass these on.
                Ok(Some(Out::Note(_) | Out::Ask(..))) if !streams => {}
                Ok(Some(event)) => {
                    first = Some(event);
                    break;
                }
            }
        }
        let (send, stream) = mpsc::channel::<Value>(32);
        tokio::spawn(self.stream(id, first, events, send));
        let stream = ReceiverStream::new(stream);
        let events = futures_util::StreamExt::map(stream, |message| {
            Ok::<_, std::convert::Infallible>(
                Event::default().event("message").data(message.to_string()),
            )
        });
        let keep_alive = KeepAlive::new().interval(KEEP_ALIVE);
        let mut response = Sse::new(events).keep_alive(keep_alive).into_response();
        response
            .headers_mut()
            .insert("x-accel-buffering", HeaderValue::from_static("no"));
        response
    }

    async fn stream(
        self,
        id: Value,
        first: Option<Out>,
        mut events: mpsc::Receiver<Out>,
        send: mpsc::Sender<Value>,
    ) {
        let mut next = first;
        loop {
            let event = match next.take() {
                Some(event) => Some(event),
                // For newer clients, hanging up is how they cancel. Dropping `events` does it.
                None if self.modern => tokio::select! {
                    event = events.recv() => event,
                    () = send.closed() => return,
                },
                None => events.recv().await,
            };
            match event {
                Some(Out::Note(note)) => {
                    let _ = send.send(note).await;
                }
                Some(Out::Ask(question, reply)) if self.modern => {
                    let answer = self.park(question, reply, events);
                    let answer = answer.map(|result| self.dressed(result));
                    let _ = send.send(wire::response(&id, &answer)).await;
                    return;
                }
                Some(Out::Ask(question, reply)) => self.question(question, reply, &send).await,
                Some(Out::Done(answer)) => {
                    let answer = answer.map(|result| self.dressed(result));
                    let _ = send.send(wire::response(&id, &answer)).await;
                    return;
                }
                None => {
                    let _ = send.send(wire::response(&id, &Err(cancelled()))).await;
                    return;
                }
            }
        }
    }

    /// Asks an older client over the stream. It answers with a request of its own.
    async fn question(
        &self,
        question: Value,
        reply: oneshot::Sender<Answer>,
        send: &mpsc::Sender<Value>,
    ) {
        let method = question["method"].as_str().unwrap_or_default();
        let known = match method {
            "elicitation/create" => "elicitation",
            "sampling/createMessage" => "sampling",
            "roots/list" => "roots",
            _ => "",
        };
        if self.visitor.client.capabilities.get(known).is_none() {
            let _ = reply.send(Err(RpcError::new(
                wire::METHOD_NOT_FOUND,
                "The client can't answer such questions.",
            )));
            return;
        }
        let id = format!("relayorb-{}", Uuid::new_v4().simple());
        lock(&self.state.mcp.questions).insert(
            id.clone(),
            Question {
                key: self.visitor.caller.name.clone(),
                reply,
            },
        );
        let message = wire::request(&id.clone().into(), method, question["params"].clone());
        if send.send(message).await.is_err() {
            // Nobody is there to answer, which the server hears at once.
            lock(&self.state.mcp.questions).remove(&id);
        }
    }

    /// Lets a call wait until a newer client has come back with an answer.
    fn park(
        &self,
        question: Value,
        reply: oneshot::Sender<Answer>,
        rest: mpsc::Receiver<Out>,
    ) -> Answer {
        let token = Uuid::new_v4().simple().to_string();
        lock(&self.state.mcp.parked).insert(
            token.clone(),
            Parked {
                key: self.visitor.caller.name.clone(),
                since: std::time::Instant::now(),
                reply,
                rest,
            },
        );
        // As in a request, no parameters are better than null.
        let mut question = question;
        if question["params"].is_null() {
            question.as_object_mut().and_then(|it| it.remove("params"));
        }
        Ok(json!({
            "resultType": "input_required",
            "inputRequests": {"1": question},
            "requestState": format!("{PARKED}{token}"),
        }))
    }

    /// Opens a stream that says when lists have changed.
    fn subscribe(&self, id: &Value, params: &Value) -> Response {
        let kinds = [
            ("toolsListChanged", "tools"),
            ("promptsListChanged", "prompts"),
            ("resourcesListChanged", "resources"),
        ];
        let wanted: Vec<(&str, &str)> = kinds
            .into_iter()
            .filter(|(name, _)| params["notifications"][name] == true)
            .collect();
        let mark = json!({wire::META_SUBSCRIPTION:id});
        let honored: serde_json::Map<String, Value> = wanted
            .iter()
            .map(|(name, _)| ((*name).to_owned(), true.into()))
            .collect();
        let first = wire::note(
            "notifications/subscriptions/acknowledged",
            json!({"_meta":mark,"notifications":honored}),
        );
        let news = wanted
            .iter()
            .map(|(_, list)| {
                wire::note(
                    &format!("notifications/{list}/list_changed"),
                    json!({"_meta":mark}),
                )
            })
            .collect();
        changes(&self.state, Some(first), news)
    }
}

/// Whether a server has this resource in its lists, if only as a tool's page.
fn lists_resource(catalog: &Catalog, uri: &str) -> bool {
    let is_page = |tool: &Value| tool["_meta"]["ui"]["resourceUri"] == uri;
    catalog.resources.iter().any(|it| it["uri"] == uri) || catalog.tools.iter().any(is_page)
}

fn cancelled() -> RpcError {
    RpcError::new(wire::INTERNAL, "The call was cancelled.")
}

fn server_info() -> Value {
    json!({"name":"relayorb","title":"RelayOrb","version":env!("CARGO_PKG_VERSION")})
}

pub(super) fn search_schema() -> Value {
    json!({
        "type":"object",
        "properties":{"query":{"type":"string","description":"Words for what the tool should do"}},
        "required":["query"],
    })
}

/// What a search answers.
pub(super) fn found(tools: &[&Value]) -> Value {
    let text = if tools.is_empty() {
        "No tool fits. Try other words.".to_owned()
    } else {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({"name":tool["name"],"description":tool["description"],
                    "inputSchema":tool["inputSchema"]})
            })
            .collect();
        serde_json::to_string(&tools).unwrap_or_default()
    };
    json!({"content":[{"type":"text","text":text}],"isError":false})
}

fn capabilities() -> Value {
    json!({
        "tools": {"listChanged":true},
        "prompts": {"listChanged":true},
        "resources": {"listChanged":true},
        "completions": {},
    })
}

fn dress(mut result: Value, modern: bool) -> Value {
    let Some(fields) = result.as_object_mut() else {
        return result;
    };
    if !modern {
        for name in ["resultType", "ttlMs", "cacheScope"] {
            fields.remove(name);
        }
        return result;
    }
    let cacheable = [
        "tools",
        "prompts",
        "resources",
        "resourceTemplates",
        "contents",
        "supportedVersions",
    ];
    if cacheable.iter().any(|name| fields.contains_key(*name)) {
        fields.entry("ttlMs").or_insert_with(|| 0.into());
        // Another key may see something else.
        fields.insert("cacheScope".into(), "private".into());
    }
    fields
        .entry("resultType")
        .or_insert_with(|| "complete".into());
    if let Some(meta) = wire::meta(&mut result) {
        meta.insert(wire::META_SERVER.into(), server_info());
    }
    result
}

/// Whether an address could come from a template such as `file:///{path}`.
fn fits(template: &str, uri: &str) -> bool {
    let mut pattern = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        pattern += before;
        pattern.push('*');
        rest = after.split_once('}').map_or("", |(_, after)| after);
    }
    pattern += rest;
    super::settings::glob(&pattern, uri)
}

/// A stream that stays open and says when lists have changed.
fn changes(state: &Arc<Gateway>, first: Option<Value>, news: Vec<Value>) -> Response {
    let (send, stream) = mpsc::channel::<Value>(8);
    let mut lists = state.mcp.lists.subscribe();
    tokio::spawn(async move {
        if let Some(first) = first {
            let _ = send.send(first).await;
        }
        loop {
            tokio::select! {
                changed = lists.changed() => if changed.is_err() { return },
                () = send.closed() => return,
            }
            for note in &news {
                if send.send(note.clone()).await.is_err() {
                    return;
                }
            }
            // Several servers often change together.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
    let events = futures_util::StreamExt::map(ReceiverStream::new(stream), |message| {
        Ok::<_, std::convert::Infallible>(
            Event::default().event("message").data(message.to_string()),
        )
    });
    let keep_alive = KeepAlive::new().interval(KEEP_ALIVE);
    let mut response = Sse::new(events).keep_alive(keep_alive).into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// The stream on which older clients hear about changes.
async fn listen(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if let Err(response) = caller(&state, &headers).await {
        return response;
    }
    let accepts = headers
        .get(header::ACCEPT)
        .and_then(|accept| accept.to_str().ok())
        .is_some_and(|accept| accept.contains("text/event-stream"));
    if !accepts || read_session(session_of(&headers)).is_none() {
        // Newer clients never ask this, and browsers land here by mistake.
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST, DELETE")],
            "This is the address of an MCP server. Add it to an MCP client.",
        )
            .into_response();
    }
    let news = ["tools", "prompts", "resources"]
        .map(|list| wire::note(&format!("notifications/{list}/list_changed"), json!({})))
        .to_vec();
    changes(&state, None, news)
}

async fn leave(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let caller = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    state
        .mcp
        .end_session(&caller.name, session_of(&headers))
        .await;
    StatusCode::OK.into_response()
}

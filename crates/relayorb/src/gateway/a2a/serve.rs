//! The side that clients of agents see: JSON-RPC in both versions of the protocol, and plain HTTP.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, Method as Verb, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{any, get},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use tokio_stream::wrappers::ReceiverStream;

use super::{
    calls::{Flow, Visit},
    card, push,
    settings::{find, Agent},
    store,
    wire::{self, Answer, Method, Problem, Version},
};
use crate::gateway::{
    cloud::parse_time,
    config::digest,
    http::{complain, with_request_id, Gateway},
    ledger::{Caller, Served, AGENTS, AGENT_PREFIX},
    mcp::{is_from_elsewhere, with_own_key},
    observe::timestamp,
};

const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// How long a list waits for an agent.
const PATIENCE: Duration = Duration::from_secs(10);
const USUAL_PAGE: u32 = 50;
const LARGEST_PAGE: u32 = 100;
const CARD: &str = ".well-known/agent-card.json";
/// The card's name before version 0.3.
const OLD_CARD: &str = ".well-known/agent.json";

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/a2a", get(directory))
        .route("/v1/agents", get(agents))
        .route("/a2a/{agent}", get(root).post(root).delete(root))
        .route("/a2a/{agent}/", any(root))
        .route("/a2a/{agent}/{*rest}", any(rest))
}

/// How a client talks.
#[derive(Clone)]
enum Way {
    Rpc(Value, Version),
    Rest,
}

impl Way {
    fn answer(&self, method: Method, answer: Answer) -> Value {
        match (self, answer) {
            (Self::Rpc(id, version), Ok(mut result)) => {
                if *version == Version::Old {
                    result = wire::result_down(method, result);
                }
                json!({"jsonrpc":"2.0","id":id,"result":result})
            }
            (Self::Rpc(id, _), Err(problem)) => {
                json!({"jsonrpc":"2.0","id":id,"error":problem.rpc()})
            }
            (Self::Rest, Ok(result)) => result,
            (Self::Rest, Err(problem)) => problem.rest(),
        }
    }

    fn event(&self, answer: Answer) -> Value {
        match (self, answer) {
            (Self::Rpc(id, Version::Old), Ok(event)) => {
                json!({"jsonrpc":"2.0","id":id,"result":wire::event_down(event)})
            }
            (_, answer) => self.answer(Method::Stream, answer),
        }
    }

    /// One answer. Over JSON-RPC a refusal is an answer like any other, because the libraries for
    /// clients don't show what comes with another status.
    fn respond(&self, method: Method, answer: Answer) -> Response {
        let status = match (&answer, self) {
            (Err(problem), Self::Rest) => problem.status(),
            _ => StatusCode::OK,
        };
        let limited = status == StatusCode::TOO_MANY_REQUESTS;
        if let (Err(_), Self::Rpc(..), true) = (&answer, self, method.streams()) {
            // These clients can only read a stream here.
            let event = Event::default().data(self.event(answer).to_string());
            let events = futures_util::stream::iter([Ok::<_, std::convert::Infallible>(event)]);
            return Sse::new(events).into_response();
        }
        let kind = match self {
            Self::Rest => "application/a2a+json",
            Self::Rpc(..) => "application/json",
        };
        let body = self.answer(method, answer).to_string();
        let mut response = (status, [(header::CONTENT_TYPE, kind)], body).into_response();
        if limited {
            let wait = HeaderValue::from_static("60");
            response.headers_mut().insert(header::RETRY_AFTER, wait);
        }
        response
    }

    fn stream(self, flow: Flow) -> Response {
        let events = ReceiverStream::new(flow.events).map(move |answer| {
            let event = Event::default().data(self.event(answer).to_string());
            Ok::<_, std::convert::Infallible>(event)
        });
        let alive = KeepAlive::new().interval(KEEP_ALIVE);
        let mut response = Sse::new(events).keep_alive(alive).into_response();
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        // Otherwise nginx collects events before it sends them on.
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
        match flow.id {
            Some(id) => with_request_id(response, &id),
            None => response,
        }
    }
}

/// Whoever sent a request, or why it isn't accepted.
async fn caller(state: &Gateway, headers: &HeaderMap) -> Result<Caller, Problem> {
    if is_from_elsewhere(state, headers) {
        let message = "Requests from web pages of other sites aren't accepted.";
        let status = StatusCode::FORBIDDEN;
        return Err(Problem::refused("other_site", status, message));
    }
    match state.app(&with_own_key(headers)).await {
        Ok(Some(caller)) => Ok(caller),
        Ok(None) => Err(Problem::refused(
            "invalid_api_key",
            StatusCode::UNAUTHORIZED,
            "Send a RelayOrb key in the Authorization header: Bearer rk-… This one is missing, \
             unknown or blocked, it's the pass of an agent whose call is over, or it only works \
             along with such a pass.",
        )),
        Err(err) => {
            complain(&format!("{err:#}"));
            Err(Problem::refused(
                "ledger_error",
                StatusCode::SERVICE_UNAVAILABLE,
                "RelayOrb can't reach its ledger now, so nothing can be sent. Try again soon.",
            ))
        }
    }
}

/// A refusal before it's clear what was asked.
fn refused(problem: &Problem, is_rest: bool) -> Response {
    let body = match is_rest {
        true => problem.rest(),
        false => json!({"jsonrpc":"2.0","id":null,"error":problem.rpc()}),
    };
    refusal(problem, body)
}

fn refusal(problem: &Problem, body: Value) -> Response {
    let mut response = (problem.status(), Json(body)).into_response();
    if problem.status() == StatusCode::UNAUTHORIZED {
        let how = HeaderValue::from_static("Bearer");
        response.headers_mut().insert(header::WWW_AUTHENTICATE, how);
    }
    response
}

fn unknown(name: &str) -> Problem {
    let name: String = name.chars().take(64).collect();
    Problem::refused(
        "unknown_agent",
        StatusCode::NOT_FOUND,
        format!("This key can't use an agent named {name}. GET /a2a lists the agents that it can."),
    )
}

/// Writes down that a caller asked for an agent that it may not use.
pub fn denied(state: &Gateway, caller: &Caller, name: &str) {
    if let Some((name, _)) = find(&state.config().agents, name) {
        let alias = format!("{AGENT_PREFIX}{name}");
        let served = Served {
            advice: "",
            provider: AGENTS,
            model: name,
        };
        let _ = (state.ledger).reject(caller, "agent_denied", Some((&alias, Some(served))));
    }
}

/// The agent, if this caller may use it.
fn granted(state: &Gateway, caller: &Caller, name: &str) -> Result<(String, Agent), Problem> {
    find(&state.config().agents, name)
        .filter(|(name, agent)| agent.is_open_to(name, &caller.agents))
        .ok_or_else(|| unknown(name))
}

async fn visit(state: Arc<Gateway>, headers: HeaderMap, name: String) -> Result<Visit, Problem> {
    let caller = caller(&state, &headers).await?;
    let (name, agent) =
        granted(&state, &caller, &name).inspect_err(|_| denied(&state, &caller, &name))?;
    Ok(Visit::new(state, caller, headers, name, agent))
}

/// Where clients reach this gateway.
fn address(state: &Gateway, headers: &HeaderMap) -> String {
    if let Some(address) = state.config().address() {
        return address;
    }
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let scheme = match text("x-forwarded-proto") {
        Some("https") => "https",
        _ => "http",
    };
    let host = text("host").unwrap_or("localhost");
    format!("{scheme}://{host}")
}

impl Visit {
    async fn published(&self) -> Result<Value, Problem> {
        let contact = self.contact(HeaderMap::new());
        let found = match contact.card().await {
            Ok(found) => found,
            Err(failure) => return Err(self.explain(&failure).await),
        };
        let address = address(&self.state, &self.headers);
        let address = format!("{address}/a2a/{}", self.name);
        Ok(card::publish(&self.name, &found, &address))
    }

    async fn show_card(&self) -> Response {
        let card = match self.published().await {
            Ok(card) => card.to_string(),
            Err(problem) => return refused(&problem, true),
        };
        let tag = format!("\"{}\"", hex::encode(&digest(&card)[..12]));
        let reach = match self.agent.public_card {
            true => "public, max-age=60",
            false => "private, max-age=60",
        };
        let headers = [
            (header::CONTENT_TYPE, "application/json".to_owned()),
            (header::CACHE_CONTROL, reach.to_owned()),
            (header::ETAG, tag.clone()),
            (header::VARY, "Host, Authorization".to_owned()),
        ];
        let known = self.headers.get(header::IF_NONE_MATCH);
        match known.and_then(|known| known.to_str().ok()) {
            Some(known) if known == tag => (StatusCode::NOT_MODIFIED, headers).into_response(),
            _ => (headers, card).into_response(),
        }
    }

    /// Does what a client asks for, and answers in its way.
    async fn answer(self, way: Way, method: Method, mut params: Value) -> Response {
        if params.is_null() {
            params = json!({});
        }
        if let Some(fields) = params.as_object_mut() {
            // Agents here have no tenants. If the real one has, the gateway knows.
            fields.shift_remove("tenant");
        } else {
            let problem = Problem::new(wire::INVALID_PARAMS, "params must be an object.");
            return way.respond(method, Err(problem));
        }
        if self.agent.blocked && !matches!(method, Method::Send | Method::Stream) {
            let message = format!("An admin has blocked the agent {}.", self.name);
            let problem = Problem::refused("agent_blocked", StatusCode::FORBIDDEN, message);
            return way.respond(method, Err(problem));
        }
        match method {
            Method::Send | Method::Stream => {
                let config = params.pointer_mut("/configuration/taskPushNotificationConfig");
                if let (Some(config), Way::Rpc(_, Version::Old)) = (config, &way) {
                    if config.is_object() {
                        config["version"] = Version::Old.as_str().into();
                    }
                }
                let streams = method == Method::Stream;
                let mut flow = match self.send(params, streams).await {
                    Ok(flow) => flow,
                    Err(problem) => return way.respond(method, Err(problem)),
                };
                if streams {
                    return way.stream(flow);
                }
                let mut last = None;
                while let Some(answer) = flow.events.recv().await {
                    let is_problem = answer.is_err();
                    last = Some(answer);
                    if is_problem {
                        break;
                    }
                }
                let last = last.unwrap_or_else(|| {
                    Err(Problem::new(wire::INTERNAL, "The gateway is stopping."))
                });
                let response = way.respond(method, last);
                match flow.id {
                    Some(id) => with_request_id(response, &id),
                    None => response,
                }
            }
            Method::Subscribe => {
                let task = match self.task(&text(&params["id"])).await {
                    Ok(task) => task,
                    Err(problem) => return way.respond(method, Err(problem)),
                };
                match self.subscribe(task).await {
                    Ok(flow) => way.stream(flow),
                    Err(problem) => way.respond(method, Err(problem)),
                }
            }
            _ => {
                let answer = self.look(&way, method, params).await;
                way.respond(method, answer)
            }
        }
    }

    /// All that sends no message.
    async fn look(&self, way: &Way, method: Method, params: Value) -> Answer {
        match method {
            Method::Get => {
                let task = self.task(&text(&params["id"])).await?;
                let mut more = json!({});
                if !params["historyLength"].is_null() {
                    more["historyLength"] = history_length(&params)?.into();
                }
                self.read(&task, more).await
            }
            Method::Cancel => {
                let task = self.task(&text(&params["id"])).await?;
                let mut more = json!({});
                if params["metadata"].is_object() {
                    more["metadata"] = params["metadata"].clone();
                }
                self.cancel(&task, more).await
            }
            Method::List => self.list(&params).await,
            Method::Card => {
                let contact = self.contact(HeaderMap::new());
                let own = match contact.card().await {
                    Ok(own) => own,
                    Err(failure) => return Err(self.explain(&failure).await),
                };
                if !own.extended {
                    return Err(Problem::new(
                        wire::NO_EXTENDED_CARD,
                        format!("The agent {} has no extended card.", self.name),
                    ));
                }
                let raw = self.ask(Method::Card, json!({})).await?;
                let whole = super::upstream::Card {
                    raw,
                    interface: own.interface.clone(),
                    streams: own.streams,
                    extended: true,
                };
                let address = address(&self.state, &self.headers);
                let address = format!("{address}/a2a/{}", self.name);
                Ok(card::publish(&self.name, &whole, &address))
            }
            Method::AddWebhook => {
                let task = self.task(&text(&params["taskId"])).await?;
                let mut config = params;
                if let Way::Rpc(_, Version::Old) = way {
                    config["version"] = Version::Old.as_str().into();
                }
                push::check(self, &config).await?;
                push::add(self, &task.id, config).await
            }
            Method::GetWebhook => {
                let task = self.task(&text(&params["taskId"])).await?;
                let all = push::list(self, &task.id).await?;
                let id = params["id"].as_str().filter(|id| !id.is_empty());
                let mut all = all.into_iter();
                let found = all.find(|it| id.is_none_or(|id| it["id"] == id));
                found.ok_or_else(|| {
                    Problem::new(
                        wire::TASK_NOT_FOUND,
                        "This task has no such push notification settings.",
                    )
                })
            }
            Method::ListWebhooks => {
                let task = self.task(&text(&params["taskId"])).await?;
                let all = push::list(self, &task.id).await?;
                Ok(json!({"configs":all,"nextPageToken":""}))
            }
            Method::DeleteWebhook => {
                let task = self.task(&text(&params["taskId"])).await?;
                push::remove(self, &task.id, &text(&params["id"])).await?;
                Ok(json!({}))
            }
            Method::Send | Method::Stream | Method::Subscribe => Err(Problem::new(
                wire::INTERNAL,
                "This request can't be answered here.",
            )),
        }
    }

    /// The caller's own tasks. The gateway knows whose they are, and the agent how they are.
    async fn list(&self, params: &Value) -> Answer {
        let wrong = |what: &str| Problem::new(wire::INVALID_PARAMS, what);
        let size = match &params["pageSize"] {
            Value::Null => USUAL_PAGE,
            size => match size.as_i64() {
                Some(size) if (1..=i64::from(LARGEST_PAGE)).contains(&size) => size as u32,
                _ => return Err(wrong("pageSize goes from 1 to 100.")),
            },
        };
        let after = match text(&params["pageToken"]) {
            token if token.is_empty() => None,
            token => Some(read_token(&token).ok_or_else(|| wrong("This pageToken isn't valid."))?),
        };
        let since = match text(&params["statusTimestampAfter"]) {
            time if time.is_empty() => None,
            time => {
                let time = parse_time(&time);
                let time = time.ok_or_else(|| wrong("statusTimestampAfter isn't a time."))?;
                Some(time * 1_000)
            }
        };
        let named = |name: &str| Some(text(&params[name])).filter(|it| !it.is_empty());
        let history = history_length(params)?;
        let wanted = store::Wanted {
            agent: self.name.clone(),
            owner: self.owner(),
            context: named("contextId"),
            states: named("status"),
            since_ms: since,
            after,
            limit: size + 1,
        };
        let state = wanted.states.clone();
        let found = self.state.ledger.peek(move |db| store::list(db, &wanted));
        let (mut tasks, count) = found.await.map_err(|err| {
            complain(&format!("{err:#}"));
            Problem::new(wire::INTERNAL, "RelayOrb could not read its ledger.")
        })?;
        let has_more = tasks.len() > size as usize;
        tasks.truncate(size as usize);
        let next = match tasks.last().filter(|_| has_more) {
            Some(last) => URL_SAFE_NO_PAD.encode(format!("{}:{}", last.updated_ms, last.id)),
            None => String::new(),
        };
        let asked = tasks.into_iter().map(|task| async move {
            let read = self.read(&task, json!({"historyLength":history}));
            let now = tokio::time::timeout(PATIENCE, read).await;
            now.ok().and_then(Result::ok).unwrap_or_else(|| {
                // What the gateway last heard.
                let nanos = u64::try_from(task.updated_ms).unwrap_or(0) * 1_000_000;
                json!({"id":task.id,"contextId":task.context,
                    "status":{"state":task.state,"timestamp":timestamp(nanos)}})
            })
        });
        let mut all: Vec<Value> = futures_util::stream::iter(asked)
            .buffered(8)
            .collect()
            .await;
        if let Some(state) = state {
            // Some have gone on since.
            all.retain(|task| task["status"]["state"] == state.as_str());
        }
        for task in all.iter_mut().filter_map(Value::as_object_mut) {
            if params["includeArtifacts"] != true {
                task.shift_remove("artifacts");
            }
            if history == 0 {
                task.shift_remove("history");
            }
        }
        Ok(json!({"tasks":all,"nextPageToken":next,"pageSize":size,"totalSize":count}))
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn history_length(params: &Value) -> Result<u64, Problem> {
    match &params["historyLength"] {
        Value::Null => Ok(0),
        length => length.as_u64().ok_or_else(|| {
            Problem::new(
                wire::INVALID_PARAMS,
                "historyLength must be a number that isn't below zero.",
            )
        }),
    }
}

fn read_token(token: &str) -> Option<(i64, String)> {
    let text = String::from_utf8(URL_SAFE_NO_PAD.decode(token).ok()?).ok()?;
    let (time, id) = text.split_once(':')?;
    Some((time.parse().ok()?, id.to_owned()))
}

/// The cards of all agents that a caller may use, by name. An agent whose card can't be read is
/// there with the reason.
async fn all(
    state: Arc<Gateway>,
    headers: &HeaderMap,
) -> Result<Vec<(String, Agent, Answer)>, Problem> {
    let caller = caller(&state, headers).await?;
    let agents = state.config().agents.clone();
    let mine = agents
        .into_iter()
        .filter(|(name, agent)| !agent.blocked && agent.is_open_to(name, &caller.agents));
    let asked = mine.map(|(name, agent)| {
        let visit = Visit::new(
            state.clone(),
            caller.clone(),
            headers.clone(),
            name.clone(),
            agent.clone(),
        );
        async move {
            let card = tokio::time::timeout(PATIENCE, visit.published()).await;
            let card = card.unwrap_or_else(|_| {
                Err(Problem::refused(
                    "agent_timeout",
                    StatusCode::GATEWAY_TIMEOUT,
                    format!("The agent {name} doesn't answer."),
                ))
            });
            (name, agent, card)
        }
    });
    Ok(futures_util::future::join_all(asked).await)
}

/// The agents that a key can use, with their cards.
async fn directory(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    match all(state, &headers).await {
        Ok(all) => {
            let (mut agents, mut missing) = (Vec::new(), Vec::new());
            for (name, _, card) in all {
                match card {
                    Ok(card) => agents.push(card),
                    Err(problem) => {
                        missing.push(json!({"name":name,"reason":problem.message}));
                    }
                }
            }
            Json(json!({"agents":agents,"unavailable":missing})).into_response()
        }
        Err(problem) => refused(&problem, true),
    }
}

/// The same as a list like that of models.
async fn agents(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let address = address(&state, &headers);
    match all(state, &headers).await {
        Ok(all) => {
            let all = all.into_iter().map(|(name, agent, card)| {
                let mut entry = json!({"id":name,"object":"agent",
                    "url":format!("{address}/a2a/{name}"),"model":format!("a2a/{name}"),
                    "price_micros_per_message":agent.call_price_micros.unwrap_or(0)});
                match card {
                    Ok(card) => entry["card"] = card,
                    Err(problem) => entry["unavailable"] = problem.message.into(),
                }
                entry
            });
            let all: Vec<Value> = all.collect();
            Json(json!({"object":"list","data":all})).into_response()
        }
        Err(problem) => refused(&problem, true),
    }
}

async fn root(
    State(state): State<Arc<Gateway>>,
    Path(name): Path<String>,
    verb: Verb,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match verb {
        Verb::GET => show(state, headers, name).await,
        Verb::POST => rpc(state, headers, name, &body).await,
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn show(state: Arc<Gateway>, headers: HeaderMap, name: String) -> Response {
    let open = find(&state.config().agents, &name);
    if let Some((name, mut agent)) = open.filter(|(_, it)| it.public_card && !it.blocked) {
        // Nobody's own sign-in can be used for this, and nobody is asked for one.
        if agent.has_user_sign_in() {
            agent.oauth = None;
            agent.user_token = None;
        }
        let nobody = Caller::default();
        let visit = Visit::new(state, nobody, headers, name, agent);
        return visit.show_card().await;
    }
    match visit(state, headers, name).await {
        Ok(visit) => visit.show_card().await,
        Err(problem) => refused(&problem, true),
    }
}

/// The ID of a request, which its answer repeats.
fn id_of(request: &Value) -> Value {
    match &request["id"] {
        id @ (Value::String(_) | Value::Number(_)) => id.clone(),
        _ => Value::Null,
    }
}

async fn rpc(state: Arc<Gateway>, headers: HeaderMap, name: String, body: &[u8]) -> Response {
    let said = headers.get("a2a-version").map(HeaderValue::to_str);
    let said = said.map(|said| said.unwrap_or("?").to_owned());
    let visit = match visit(state, headers, name).await {
        Ok(visit) => visit,
        Err(problem) => {
            let asked = serde_json::from_slice::<Value>(body).unwrap_or_default();
            let body = json!({"jsonrpc":"2.0","id":id_of(&asked),"error":problem.rpc()});
            return refusal(&problem, body);
        }
    };
    let fail = |id: Value, code: i64, message: &str| {
        let way = Way::Rpc(id, Version::New);
        way.respond(Method::Send, Err(Problem::new(code, message)))
    };
    let Ok(mut request) = serde_json::from_slice::<Value>(body) else {
        return fail(Value::Null, wire::PARSE_ERROR, "The request isn't JSON.");
    };
    let id = id_of(&request);
    if !request.is_object() || request["jsonrpc"] != "2.0" {
        let message = "Send one JSON-RPC 2.0 request.";
        return fail(id, wire::INVALID_REQUEST, message);
    }
    let Some(name) = request["method"].as_str() else {
        return fail(id, wire::INVALID_REQUEST, "The request has no method.");
    };
    let Some((method, version)) = Method::read(name) else {
        let name: String = name.chars().take(100).collect();
        let message = format!("The A2A protocol has no method {name}.");
        return fail(id, wire::METHOD_NOT_FOUND, &message);
    };
    if let Some(said) = said.filter(|said| Version::read(said).is_none()) {
        let said: String = said.chars().take(20).collect();
        let message = format!("RelayOrb speaks A2A 1.0 and 0.3, not {said}.");
        return fail(id, wire::VERSION_UNKNOWN, &message);
    }
    let mut params = request["params"].take();
    if version == Version::Old {
        params = wire::params_up(method, params);
    }
    visit.answer(Way::Rpc(id, version), method, params).await
}

/// Reads the values of a query as the types that JSON would have.
fn typed(query: BTreeMap<String, String>) -> Value {
    let fields = query.into_iter().map(|(name, text)| {
        let value = match name.as_str() {
            "pageSize" | "historyLength" => match text.parse::<i64>() {
                Ok(number) => number.into(),
                Err(_) => text.into(),
            },
            "includeArtifacts" => (text == "true").into(),
            _ => text.into(),
        };
        (name, value)
    });
    Value::Object(fields.collect::<Map<_, _>>())
}

/// What a path under an agent's address asks for.
fn route(verb: &Verb, path: &str) -> Option<(Method, Value)> {
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    let get = *verb == Verb::GET;
    let post = *verb == Verb::POST;
    Some(match parts[..] {
        ["message:send"] if post => (Method::Send, json!({})),
        ["message:stream"] if post => (Method::Stream, json!({})),
        ["extendedAgentCard"] if get => (Method::Card, json!({})),
        ["tasks"] if get => (Method::List, json!({})),
        ["tasks", task] => match task.rsplit_once(':') {
            Some((id, "cancel")) if post => (Method::Cancel, json!({"id":id})),
            Some((id, "subscribe")) if get || post => (Method::Subscribe, json!({"id":id})),
            _ if get => (Method::Get, json!({"id":task})),
            _ => return None,
        },
        ["tasks", task, "pushNotificationConfigs"] if post => {
            (Method::AddWebhook, json!({"taskId":task}))
        }
        ["tasks", task, "pushNotificationConfigs"] if get => {
            (Method::ListWebhooks, json!({"taskId":task}))
        }
        ["tasks", task, "pushNotificationConfigs", id] if get => {
            (Method::GetWebhook, json!({"taskId":task,"id":id}))
        }
        ["tasks", task, "pushNotificationConfigs", id] if *verb == Verb::DELETE => {
            (Method::DeleteWebhook, json!({"taskId":task,"id":id}))
        }
        _ => return None,
    })
}

async fn rest(
    State(state): State<Arc<Gateway>>,
    Path((name, path)): Path<(String, String)>,
    verb: Verb,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if verb == Verb::GET && (path == CARD || path == OLD_CARD) {
        return show(state, headers, name).await;
    }
    if verb == Verb::POST && matches!(path.as_str(), "message/send" | "message/stream") {
        // Some clients add the method to the address, and send it as JSON-RPC all the same.
        return rpc(state, headers, name, &body).await;
    }
    let said = headers.get("a2a-version").and_then(|it| it.to_str().ok());
    let said = said.map(str::to_owned);
    let visit = match visit(state, headers, name).await {
        Ok(visit) => visit,
        Err(problem) => return refused(&problem, true),
    };
    let Some((method, named)) = route(&verb, &path) else {
        return refused(
            &Problem::refused(
                "unknown_path",
                StatusCode::NOT_FOUND,
                "The A2A protocol has nothing at this path. Over plain HTTP, RelayOrb speaks \
                 version 1.0.",
            ),
            true,
        );
    };
    if said.is_some_and(|said| Version::read(&said) != Some(Version::New) && !said.is_empty()) {
        let message = "Over plain HTTP, RelayOrb speaks A2A 1.0. Version 0.3 works over JSON-RPC.";
        return Way::Rest.respond(method, Err(Problem::new(wire::VERSION_UNKNOWN, message)));
    }
    let mut params = if body.is_empty() || verb != Verb::POST {
        typed(query)
    } else {
        match serde_json::from_slice(&body) {
            Ok(params @ Value::Object(_)) => params,
            _ => {
                let problem = Problem::new(wire::PARSE_ERROR, "The request isn't a JSON object.");
                return Way::Rest.respond(method, Err(problem));
            }
        }
    };
    if let (Some(fields), Value::Object(named)) = (params.as_object_mut(), named) {
        fields.extend(named);
    }
    visit.answer(Way::Rest, method, params).await
}

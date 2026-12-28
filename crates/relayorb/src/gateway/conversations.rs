//! Responses that the gateway keeps for models whose provider keeps none, so that a client can go
//! on from one by its ID. This is off unless the config turns it on, because it saves what people
//! write.

use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Result};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::{
    config::{digest, Api},
    db::{args, Db},
    http::{database, error, internal, serve, unauthorized, with_header, Gateway},
    prompts,
};
use crate::store::now_ms;

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_conversations (
        digest BLOB PRIMARY KEY,
        previous BLOB,
        input TEXT NOT NULL,
        response TEXT NOT NULL,
        alive_ms INTEGER,
        beyond TEXT,
        expires_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS gateway_conversations_end ON gateway_conversations(expires_ms);";

/// How often a gateway says that it still works on a response in the background, and looks whether
/// that is still wanted.
const PULSE: Duration = Duration::from_secs(1);
/// After this long without a word, the gateway that worked on a response is gone.
const LOST_MS: i64 = 60_000;
/// How long to wait for a refusal before the client hears that the work has begun.
const REFUSAL: Duration = Duration::from_secs(1);
const DAY_MS: i64 = 24 * 60 * 60_000;
/// A conversation with more than this can't go on by its ID.
const MOST_ANSWERS: usize = 1_000;
const MOST_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// How long a response is kept.
    pub days: u32,
}

impl Settings {
    pub fn check(&self) -> Result<()> {
        ensure!(
            (1..=365).contains(&self.days),
            "stored_responses.days must be from 1 to 365"
        );
        Ok(())
    }
}

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/responses/{id}", get(retrieve).delete(remove))
        .route("/responses/{id}/input_items", get(input_items))
        .route("/responses/{id}/cancel", post(cancel))
}

/// The key under which a response is kept. Another key that knows the ID doesn't find it.
pub(super) fn mark(app: &str, id: &str) -> Vec<u8> {
    digest(&format!("{app}\n{id}")).to_vec()
}

pub(super) struct Kept {
    previous: Option<Vec<u8>>,
    /// The provider's ID for it, if only the provider knows what was said before.
    beyond: Option<String>,
    input: Vec<Value>,
    response: Value,
    bytes: usize,
}

pub(super) fn find(db: &mut Db, mark: &[u8]) -> Result<Option<Kept>> {
    let rows = db.query(
        "SELECT previous, input, response, alive_ms, beyond FROM gateway_conversations
         WHERE digest=?1 AND expires_ms > ?2",
        args![mark.to_vec(), now_ms()],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let (input, response): (String, String) = (row.get(1)?, row.get(2)?);
    let bytes = input.len() + response.len();
    let mut response: Value = serde_json::from_str(&response)?;
    let alive: Option<i64> = row.get(3)?;
    if is_running(&response) && alive.is_none_or(|alive| alive < now_ms() - LOST_MS) {
        let message = "The gateway stopped before this response was done. Send the request again.";
        fail(&mut response, "server_error", message);
    }
    Ok(Some(Kept {
        previous: row.get(0)?,
        beyond: row.get(4)?,
        input: serde_json::from_str(&input)?,
        response,
        bytes,
    }))
}

fn is_running(response: &Value) -> bool {
    response["status"] == "in_progress"
}

fn fail(response: &mut Value, code: &str, message: &str) {
    response["status"] = json!("failed");
    response["error"] = json!({"code":code,"message":message});
}

/// What a request goes on from.
enum Before {
    /// Everything that was said, oldest first.
    Items(Vec<Value>),
    /// A response with this ID at the provider, which has the rest.
    Beyond(String),
}

/// What was said up to a response. None if it isn't kept here.
fn history(db: &mut Db, last: &[u8]) -> Result<Option<Result<Before, &'static str>>> {
    let (mut turns, mut bytes) = (Vec::new(), 0);
    let mut next = Some(last.to_vec());
    while let Some(mark) = next {
        let Some(kept) = find(db, &mark)? else {
            if turns.is_empty() {
                return Ok(None);
            }
            return Ok(Some(Err(
                "An earlier response of this conversation was deleted or is too old. Send the \
                 whole conversation in input.",
            )));
        };
        if is_running(&kept.response) {
            return Ok(Some(Err(
                "This response isn't done yet. Wait until its status is completed.",
            )));
        }
        if let Some(beyond) = kept.beyond {
            // Whatever goes on from such a response has one too, so it's the first one here.
            return Ok(Some(Ok(Before::Beyond(beyond))));
        }
        bytes += kept.bytes;
        if turns.len() == MOST_ANSWERS || bytes > MOST_BYTES {
            return Ok(Some(Err(
                "This conversation is too long to go on from its last response. Send the part \
                 that matters in input.",
            )));
        }
        next = kept.previous;
        turns.push((kept.input, kept.response));
    }
    let mut items = Vec::new();
    for (input, mut response) in turns.into_iter().rev() {
        items.extend(input);
        if let Value::Array(output) = response["output"].take() {
            items.extend(output);
        }
    }
    Ok(Some(Ok(Before::Items(items))))
}

/// Gives an answer from the cache an ID of its own, so that two conversations don't become one. An
/// answer that its provider keeps has to keep the ID.
pub fn with_new_id(body: Bytes) -> Bytes {
    let Ok(text) = std::str::from_utf8(&body) else {
        return body;
    };
    // A stream begins with an event that has the response in it.
    let first = text.lines().find_map(|line| line.strip_prefix("data:"));
    let Ok(first) = serde_json::from_str::<Value>(first.unwrap_or(text)) else {
        return body;
    };
    let response = match first["response"].is_object() {
        true => &first["response"],
        false => &first,
    };
    let id = response["id"].as_str().filter(|id| id.len() > 8);
    match id.filter(|_| response["store"] == false) {
        Some(id) => {
            let new = format!("resp_{}", uuid::Uuid::new_v4().simple());
            text.replace(id, &new).into()
        }
        None => body,
    }
}

/// What is needed to keep an answer.
#[derive(Clone)]
struct Keeper {
    state: Arc<Gateway>,
    app: String,
    previous: Option<Vec<u8>>,
    previous_id: Value,
    input: Vec<Value>,
    /// Whether the request goes on from something that only the provider has.
    is_beyond: bool,
    days: u32,
}

impl Keeper {
    /// Keeps an answer, unless its provider does. Says whether it is kept.
    async fn keep(&self, response: &Value) -> bool {
        let Some(id) = response["id"].as_str() else {
            return false;
        };
        let is_done = matches!(
            response["status"].as_str(),
            Some("completed" | "incomplete")
        );
        if response["store"] != false || !is_done || self.is_beyond {
            return false;
        }
        self.save(id, response.clone(), None).await
    }

    async fn save(&self, id: &str, mut response: Value, alive: Option<i64>) -> bool {
        response["store"] = json!(true);
        response["previous_response_id"] = self.previous_id.clone();
        let (mark, previous) = (mark(&self.app, id), self.previous.clone());
        let (input, response) = (json!(self.input).to_string(), response.to_string());
        let expires = now_ms() + i64::from(self.days) * DAY_MS;
        let ledger = self.state.ledger.clone();
        // If this fails, which is logged, the client still gets its answer.
        database(move || {
            ledger.write(move |db| {
                db.execute(
                    "INSERT INTO gateway_conversations
                         (digest, previous, input, response, alive_ms, expires_ms)
                     VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT (digest) DO UPDATE
                     SET previous=excluded.previous, input=excluded.input,
                         response=excluded.response, alive_ms=excluded.alive_ms,
                         expires_ms=excluded.expires_ms",
                    args![mark.clone(), previous, input, response, alive, expires],
                )?;
                // An answer lasts as long as those that go on from it.
                db.execute(
                    "WITH RECURSIVE before(digest) AS (
                         SELECT previous FROM gateway_conversations WHERE digest=?1
                         UNION SELECT kept.previous FROM gateway_conversations kept
                         JOIN before ON kept.digest=before.digest)
                     UPDATE gateway_conversations SET expires_ms=?2
                     WHERE expires_ms < ?2 AND digest IN
                         (SELECT digest FROM before WHERE digest IS NOT NULL)",
                    args![mark, expires],
                )?;
                Ok(())
            })
        })
        .await
        .is_ok()
    }
}

impl Keeper {
    /// Says that this response is still being worked on. False if nobody wants it any more.
    async fn pulse(&self, id: &str) -> bool {
        let (ledger, mark) = (self.state.ledger.clone(), mark(&self.app, id));
        let wanted = database(move || {
            ledger.write(move |db| {
                db.execute(
                    "UPDATE gateway_conversations SET alive_ms=?2
                     WHERE digest=?1 AND alive_ms IS NOT NULL",
                    args![mark, now_ms()],
                )
            })
        });
        // A ledger that is busy for a moment is no reason to stop.
        wanted.await.map_or(true, |rows| rows > 0)
    }

    /// Keeps how a response in the background ended, unless it was cancelled or deleted.
    async fn end(&self, id: &str, mut response: Value) {
        let is_theirs = self.is_beyond && response["store"] == true;
        let beyond = response["id"].as_str().filter(|_| is_theirs);
        let beyond = beyond.map(str::to_owned);
        response["id"] = json!(id);
        response["background"] = json!(true);
        response["store"] = json!(true);
        response["previous_response_id"] = self.previous_id.clone();
        let (ledger, mark) = (self.state.ledger.clone(), mark(&self.app, id));
        let text = response.to_string();
        // If this fails, which is logged, the response soon counts as failed.
        let _ = database(move || {
            ledger.write(move |db| {
                db.execute(
                    "UPDATE gateway_conversations SET response=?2, beyond=?3, alive_ms=NULL
                     WHERE digest=?1 AND alive_ms IS NOT NULL",
                    args![mark, text, beyond],
                )
            })
        })
        .await;
    }

    async fn forget(&self, id: &str) {
        let (ledger, mark) = (self.state.ledger.clone(), mark(&self.app, id));
        let _ = database(move || ledger.write(move |db| delete(db, mark))).await;
    }

    /// Works on a request while the client is gone. It's refused at once if it can't start.
    async fn work(self, headers: HeaderMap, mut request: Value) -> Response {
        if request["stream"] == true {
            let message = "Choose either background or stream.";
            let status = StatusCode::BAD_REQUEST;
            return error(Api::Responses, status, "unsupported_request", message);
        }
        let id = format!("resp_{}", uuid::Uuid::new_v4().simple());
        let begun = json!({"id":id,"object":"response","created_at":now_ms() / 1000,
            "status":"in_progress","background":true,"error":null,"incomplete_details":null,
            "instructions":request["instructions"],"max_output_tokens":request["max_output_tokens"],
            "metadata":if request["metadata"].is_object() { request["metadata"].clone() } else { json!({}) },
            "model":request["model"],"output":[],"parallel_tool_calls":true,
            "previous_response_id":self.previous_id,"store":true,"tool_choice":"auto","tools":[],
            "usage":null});
        if !self.save(&id, begun.clone(), Some(now_ms())).await {
            return internal(Api::Responses);
        }
        if let Some(fields) = request.as_object_mut() {
            fields.shift_remove("background");
            // Leaving a stream stops the provider, so a cancelled response costs no more.
            fields.insert("stream".into(), json!(true));
        }
        let (refused, refusal) = oneshot::channel();
        let (name, first) = (id.clone(), begun.clone());
        tokio::spawn(async move {
            let run = self.run(headers, request, refused, &name, first);
            let gone = async {
                loop {
                    tokio::time::sleep(PULSE).await;
                    if !self.pulse(&name).await {
                        break;
                    }
                }
            };
            tokio::select! {
                () = run => {}
                () = gone => {}
            }
        });
        match tokio::time::timeout(REFUSAL, refusal).await {
            Ok(Ok(response)) => response,
            _ => Json(begun).into_response(),
        }
    }

    async fn run(
        &self,
        headers: HeaderMap,
        request: Value,
        refused: oneshot::Sender<Response>,
        id: &str,
        mut begun: Value,
    ) {
        let body = Bytes::from(request.to_string());
        let response = serve(self.state.clone(), headers, body, Api::Responses).await;
        if !response.status().is_success() {
            let (parts, body) = response.into_parts();
            let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
            let said: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let text = |field: &str, usual: &str| {
                let said = said["error"][field].as_str();
                said.unwrap_or(usual).to_owned()
            };
            let message = text("message", "The provider couldn't answer.");
            fail(&mut begun, &text("code", "server_error"), &message);
            if refused.is_closed() {
                self.end(id, begun).await;
            } else {
                self.forget(id).await;
                if refused
                    .send(Response::from_parts(parts, Body::from(bytes)))
                    .is_err()
                {
                    // The client was just told that the work has begun.
                    self.save(id, begun, None).await;
                }
            }
            return;
        }
        let (mut from, mut line) = (response.into_body().into_data_stream(), Vec::new());
        while let Some(Ok(chunk)) = from.next().await {
            for byte in chunk {
                if byte != b'\n' {
                    line.push(byte);
                    continue;
                }
                if let Some(response) = finished(&line) {
                    return self.end(id, response).await;
                }
                line.clear();
            }
        }
        let message = "The answer broke off before its end.";
        fail(&mut begun, "server_error", message);
        self.end(id, begun).await;
    }
}

fn delete(db: &mut Db, mark: Vec<u8>) -> Result<()> {
    let sql = "DELETE FROM gateway_conversations WHERE digest=?1";
    db.execute(sql, args![mark])?;
    Ok(())
}

/// Deletes what is too old.
pub fn tidy(db: &mut Db) -> Result<()> {
    db.execute(
        "DELETE FROM gateway_conversations WHERE expires_ms < ?1",
        args![now_ms()],
    )?;
    Ok(())
}

fn items(input: Value) -> Vec<Value> {
    match input {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        text => vec![json!({"type":"message","role":"user","content":text})],
    }
}

/// Answers a request, with what was said before if it goes on from a response that is kept here.
pub async fn create(state: Arc<Gateway>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(days) = state.config().stored_responses.as_ref().map(|it| it.days) else {
        return serve(state, headers, body, Api::Responses).await;
    };
    // What a prompt says is part of the conversation.
    let prompts = state.live().prompts.clone();
    match prompts::expand(&prompts, Api::Responses, &body) {
        Ok(Some(ready)) => {
            let response = go_on(state, headers, ready.body, days).await;
            with_header(response, "x-relayorb-prompt", &ready.used)
        }
        // The usual way says what is wrong with a prompt.
        _ => go_on(state, headers, body, days).await,
    }
}

async fn go_on(state: Arc<Gateway>, headers: HeaderMap, body: Bytes, days: u32) -> Response {
    let Ok(mut request) = serde_json::from_slice::<Value>(&body) else {
        return serve(state, headers, body, Api::Responses).await;
    };
    let previous_id = request["previous_response_id"].clone();
    let keeps = request["store"] != false && request.is_object();
    if !keeps && !previous_id.is_string() {
        return serve(state, headers, body, Api::Responses).await;
    }
    let Ok(Some(caller)) = state.app(&headers).await else {
        // The usual way says what is wrong.
        return serve(state, headers, body, Api::Responses).await;
    };
    let mut keeper = Keeper {
        state: state.clone(),
        app: caller.name,
        previous: None,
        previous_id: Value::Null,
        input: items(request["input"].clone()),
        is_beyond: !request["conversation"].is_null(),
        days,
    };
    let mut body = body;
    if let Some(id) = previous_id.as_str() {
        let (last, ledger) = (mark(&keeper.app, id), state.ledger.clone());
        let wanted = last.clone();
        let found = database(move || ledger.read(move |db| history(db, &wanted))).await;
        match found {
            Err(_) => return internal(Api::Responses),
            Ok(Some(Err(message))) => return bad(message),
            Ok(Some(Ok(Before::Beyond(theirs)))) => {
                request["previous_response_id"] = theirs.into();
                keeper.is_beyond = true;
                keeper.previous = Some(last);
                keeper.previous_id = previous_id;
                body = request.to_string().into();
            }
            Ok(Some(Ok(Before::Items(mut all)))) => {
                all.extend(keeper.input.iter().cloned());
                request["input"] = json!(all);
                if let Some(fields) = request.as_object_mut() {
                    fields.shift_remove("previous_response_id");
                }
                keeper.previous = Some(last);
                keeper.previous_id = previous_id;
                body = request.to_string().into();
            }
            // Its provider may have it.
            Ok(None) => {
                keeper.is_beyond = true;
                keeper.previous_id = previous_id;
            }
        }
    }
    if keeps && request["background"] == true {
        return keeper.work(headers, request).await;
    }
    let response = serve(state, headers, body, Api::Responses).await;
    if !keeps || !response.status().is_success() {
        return response;
    }
    let streams = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    let (mut parts, body) = response.into_parts();
    if streams {
        return Response::from_parts(parts, watched(body, keeper));
    }
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return internal(Api::Responses);
    };
    let Ok(mut answer) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if !keeper.keep(&answer).await {
        return Response::from_parts(parts, Body::from(bytes));
    }
    answer["store"] = json!(true);
    answer["previous_response_id"] = keeper.previous_id;
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(answer.to_string()))
}

/// Passes a stream on, and keeps the whole answer before the client sees that it's over.
fn watched(body: Body, keeper: Keeper) -> Body {
    let start = (body.into_data_stream(), Vec::<u8>::new(), keeper);
    let stream = futures_util::stream::unfold(start, |(mut from, mut line, keeper)| async move {
        let chunk = from.next().await?;
        if let Ok(chunk) = &chunk {
            let mut rest: &[u8] = chunk;
            while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
                line.extend_from_slice(&rest[..end]);
                rest = &rest[end + 1..];
                if let Some(response) = finished(&line) {
                    keeper.keep(&response).await;
                }
                line.clear();
            }
            line.extend_from_slice(rest);
        }
        Some((chunk, (from, line, keeper)))
    });
    Body::from_stream(stream)
}

/// The whole answer, if this line of a stream has it.
fn finished(line: &[u8]) -> Option<Value> {
    let data = line.strip_prefix(b"data:")?;
    // Most lines are small pieces of text.
    let names = [
        &b"response.completed"[..],
        b"response.incomplete",
        b"response.failed",
    ];
    let has = |name: &[u8]| data.windows(name.len()).any(|part| part == name);
    if !names.into_iter().any(has) {
        return None;
    }
    let mut event: Value = serde_json::from_slice(data).ok()?;
    let is_last = matches!(
        event["type"].as_str(),
        Some("response.completed" | "response.incomplete" | "response.failed")
    );
    is_last.then(|| event["response"].take())
}

fn bad(message: &str) -> Response {
    let code = "invalid_previous_response_id";
    error(Api::Responses, StatusCode::BAD_REQUEST, code, message)
}

fn missing(state: &Gateway) -> Response {
    let message = if state.config().stored_responses.is_some() {
        "This key has no such response here. It's too old, was deleted, belongs to another key, \
         or is kept by the provider."
    } else {
        "This gateway keeps no responses. An admin can turn that on with stored_responses in the \
         config."
    };
    let status = StatusCode::NOT_FOUND;
    error(Api::Responses, status, "response_not_found", message)
}

async fn look_up(
    state: &Arc<Gateway>,
    headers: &HeaderMap,
    id: &str,
) -> Result<(Vec<u8>, Kept), Response> {
    let caller = match state.app(headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return Err(unauthorized(Api::Responses)),
        Err(_) => return Err(internal(Api::Responses)),
    };
    let (ledger, mark) = (state.ledger.clone(), mark(&caller.name, id));
    let wanted = mark.clone();
    match database(move || ledger.read(move |db| find(db, &wanted))).await {
        Ok(Some(kept)) => Ok((mark, kept)),
        Ok(None) => Err(missing(state)),
        Err(_) => Err(internal(Api::Responses)),
    }
}

async fn retrieve(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match look_up(&state, &headers, &id).await {
        Ok((_, kept)) => Json(kept.response).into_response(),
        Err(response) => response,
    }
}

async fn remove(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let mark = match look_up(&state, &headers, &id).await {
        Ok((mark, _)) => mark,
        Err(response) => return response,
    };
    let ledger = state.ledger.clone();
    let removed = database(move || ledger.write(move |db| delete(db, mark)));
    match removed.await {
        Ok(_) => Json(json!({"id":id,"object":"response","deleted":true})).into_response(),
        Err(_) => internal(Api::Responses),
    }
}

/// Stops a response in the background. Whoever works on it sees that soon.
async fn cancel(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (mark, kept) = match look_up(&state, &headers, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let mut response = kept.response;
    if response["background"] != true {
        let message = "Only a response in the background can be cancelled.";
        let status = StatusCode::BAD_REQUEST;
        return error(Api::Responses, status, "invalid_request", message);
    }
    if !is_running(&response) {
        return Json(response).into_response();
    }
    response["status"] = json!("cancelled");
    let (ledger, text) = (state.ledger.clone(), response.to_string());
    let stopped = database(move || {
        ledger.write(move |db| {
            db.execute(
                "UPDATE gateway_conversations SET response=?2, alive_ms=NULL
                 WHERE digest=?1 AND alive_ms IS NOT NULL",
                args![mark, text],
            )
        })
    });
    match stopped.await {
        Ok(0) => retrieve(State(state), headers, Path(id)).await,
        Ok(_) => Json(response).into_response(),
        Err(_) => internal(Api::Responses),
    }
}

#[derive(Deserialize)]
struct Paging {
    limit: Option<usize>,
    order: Option<String>,
    after: Option<String>,
}

async fn input_items(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(paging): Query<Paging>,
) -> Response {
    let (mark, _) = match look_up(&state, &headers, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let ledger = state.ledger.clone();
    let read = move |db: &mut Db| {
        let Some(kept) = find(db, &mark)? else {
            return Ok(None);
        };
        let before = match kept.previous {
            Some(previous) => history(db, &previous)?,
            None => None,
        };
        let before = before.map_or(Ok(Vec::new()), |found| {
            found.map(|before| match before {
                Before::Items(items) => items,
                // The provider has them.
                Before::Beyond(_) => Vec::new(),
            })
        });
        Ok(Some(before.map(|mut all| {
            all.extend(kept.input);
            all
        })))
    };
    let mut all = match database(move || ledger.read(read)).await {
        Ok(Some(Ok(all))) => all,
        Ok(Some(Err(message))) => return bad(message),
        Ok(None) => return missing(&state),
        Err(_) => return internal(Api::Responses),
    };
    for (index, item) in all.iter_mut().enumerate() {
        if let Some(fields) = item.as_object_mut() {
            fields.entry("id").or_insert(json!(format!("item_{index}")));
            fields.entry("type").or_insert(json!("message"));
        }
    }
    if paging.order.as_deref() != Some("asc") {
        all.reverse();
    }
    let from = paging.after.and_then(|after| {
        let place = all.iter().position(|item| item["id"] == *after)?;
        Some(place + 1)
    });
    let mut rest = all.split_off(from.unwrap_or(0));
    let limit = paging.limit.unwrap_or(20).clamp(1, 100);
    let has_more = rest.len() > limit;
    rest.truncate(limit);
    let id_of = |item: Option<&Value>| item.map_or(Value::Null, |item| item["id"].clone());
    let (first, last) = (id_of(rest.first()), id_of(rest.last()));
    Json(json!({"object":"list","data":rest,"first_id":first,"last_id":last,"has_more":has_more}))
        .into_response()
}

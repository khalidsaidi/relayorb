//! Responses that the gateway keeps for models whose provider keeps none, so that a client can go
//! on from one by its ID. This is off unless the config turns it on, because it saves what people
//! write.

use std::sync::Arc;

use anyhow::{ensure, Result};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    config::{digest, Api},
    db::{args, Db},
    http::{database, error, internal, serve, unauthorized, Gateway},
};
use crate::store::now_ms;

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_conversations (
        digest BLOB PRIMARY KEY,
        previous BLOB,
        input TEXT NOT NULL,
        response TEXT NOT NULL,
        expires_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS gateway_conversations_end ON gateway_conversations(expires_ms);";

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
}

/// The key under which a response is kept. Another key that knows the ID doesn't find it.
pub(super) fn mark(app: &str, id: &str) -> Vec<u8> {
    digest(&format!("{app}\n{id}")).to_vec()
}

pub(super) struct Kept {
    previous: Option<Vec<u8>>,
    input: Vec<Value>,
    response: Value,
    bytes: usize,
}

pub(super) fn find(db: &mut Db, mark: &[u8]) -> Result<Option<Kept>> {
    let rows = db.query(
        "SELECT previous, input, response FROM gateway_conversations
         WHERE digest=?1 AND expires_ms > ?2",
        args![mark.to_vec(), now_ms()],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let (input, response): (String, String) = (row.get(1)?, row.get(2)?);
    Ok(Some(Kept {
        previous: row.get(0)?,
        input: serde_json::from_str(&input)?,
        response: serde_json::from_str(&response)?,
        bytes: input.len() + response.len(),
    }))
}

/// Everything that was said up to a response, oldest first. None if it isn't kept here.
fn history(db: &mut Db, last: &[u8]) -> Result<Option<Result<Vec<Value>, &'static str>>> {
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
    Ok(Some(Ok(items)))
}

/// What is needed to keep an answer.
struct Keeper {
    state: Arc<Gateway>,
    app: String,
    previous: Option<Vec<u8>>,
    previous_id: Value,
    input: Vec<Value>,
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
        if response["store"] != false || !is_done {
            return false;
        }
        let mut response = response.clone();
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
                    "INSERT INTO gateway_conversations VALUES (?1,?2,?3,?4,?5)
                     ON CONFLICT (digest) DO UPDATE
                     SET previous=excluded.previous, input=excluded.input,
                         response=excluded.response, expires_ms=excluded.expires_ms",
                    args![mark.clone(), previous, input, response, expires],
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
            Ok(Some(Ok(mut all))) => {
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
            Ok(None) => return serve(state, headers, body, Api::Responses).await,
        }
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
    let names = [&b"response.completed"[..], b"response.incomplete"];
    let has = |name: &[u8]| data.windows(name.len()).any(|part| part == name);
    if !names.into_iter().any(has) {
        return None;
    }
    let mut event: Value = serde_json::from_slice(data).ok()?;
    let is_last = matches!(
        event["type"].as_str(),
        Some("response.completed" | "response.incomplete")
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
    let removed = database(move || {
        ledger.write(move |db| {
            let sql = "DELETE FROM gateway_conversations WHERE digest=?1";
            db.execute(sql, args![mark])
        })
    });
    match removed.await {
        Ok(_) => Json(json!({"id":id,"object":"response","deleted":true})).into_response(),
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
            Some(previous) => history(db, &previous)?.unwrap_or(Ok(Vec::new())),
            None => Ok(Vec::new()),
        };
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

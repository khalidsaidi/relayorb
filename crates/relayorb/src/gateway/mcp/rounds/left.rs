//! What providers that keep responses don't know about them.
//!
//! A client's next request can name the last response in place of repeating it. The provider then
//! wants a result for every call in it, also for those that the client never saw because the
//! gateway should have run them. And a stream begins with the ID of its first round, while the
//! provider goes on only from the last.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    gateway::{
        config::digest,
        db::args,
        http::{database, Gateway},
    },
    store::now_ms,
};

const KIND: &str = "mcp response";
/// As long as OpenAI keeps responses.
const KEPT_MS: i64 = 30 * 24 * 60 * 60_000;

#[derive(Serialize, Deserialize)]
struct Left {
    /// The response to go on from. Unset for a conversation, which goes on by itself.
    last: Option<String>,
    /// The calls without a result.
    calls: Vec<String>,
}

fn conversation(request: &Value) -> Option<&str> {
    let named = &request["conversation"];
    named.as_str().or(named["id"].as_str())
}

/// Whether a request goes on from something that the provider keeps.
pub fn goes_on(request: &Value) -> bool {
    request["previous_response_id"].is_string() || conversation(request).is_some()
}

/// Notes what the next request needs. `first` is the ID that a stream began with.
pub async fn keep(
    state: &Gateway,
    request: &Value,
    first: Option<&str>,
    last: &Value,
    calls: Vec<String>,
) {
    let Some(last) = last.as_str().filter(|_| request["store"] != false) else {
        return;
    };
    let first = first.filter(|first| *first != last);
    let mut rows = Vec::new();
    let mut add = |id: &str, last: Option<&str>| {
        let left = Left {
            last: last.map(str::to_owned),
            calls: calls.clone(),
        };
        rows.push((digest(id), json!(left).to_string()));
    };
    if let Some(first) = first {
        add(first, Some(last));
    }
    if !calls.is_empty() {
        match conversation(request) {
            Some(id) => add(id, None),
            None => add(last, Some(last)),
        }
    }
    if rows.is_empty() {
        return;
    }
    let ledger = state.ledger.clone();
    // If this fails, which is logged, the provider says what is wrong with the next request.
    let _ = database(move || {
        ledger.write(move |db| {
            let now = now_ms();
            db.execute(
                "DELETE FROM gateway_sessions WHERE kind=?1 AND expires_ms < ?2",
                args![KIND, now],
            )?;
            for (digest, left) in rows {
                db.execute(
                    "INSERT INTO gateway_sessions VALUES (?1,?2,?3,?4)
                     ON CONFLICT (digest) DO UPDATE
                     SET member=excluded.member, expires_ms=excluded.expires_ms",
                    args![&digest, KIND, left, now + KEPT_MS],
                )?;
            }
            Ok(())
        })
    })
    .await;
}

/// Adds to a request what the provider would miss. Says whether anything was.
pub async fn restore(state: &Gateway, request: &mut Value) -> bool {
    let previous = request["previous_response_id"].as_str();
    let Some(id) = previous.or(conversation(request)) else {
        return false;
    };
    let (ledger, digest) = (state.ledger.clone(), digest(id));
    let found: Option<String> = database(move || {
        ledger.read(move |db| {
            db.query(
                "SELECT member FROM gateway_sessions
                 WHERE digest=?1 AND kind=?2 AND expires_ms > ?3",
                args![&digest, KIND, now_ms()],
            )?
            .first()
            .map(|row| row.get(0))
            .transpose()
        })
    })
    .await
    .unwrap_or_default();
    let Some(left) = found.and_then(|left| serde_json::from_str::<Left>(&left).ok()) else {
        return false;
    };
    if let Some(last) = left.last {
        request["previous_response_id"] = last.into();
    }
    let mut input = match request["input"].take() {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        text => vec![json!({"role":"user","content":text})],
    };
    let missing: Vec<Value> = left
        .calls
        .iter()
        .filter(|call| !input.iter().any(|item| item["call_id"] == **call))
        .map(|call| {
            json!({"type":"function_call_output","call_id":call,
                "output":"This didn't run, because another tool was called at the same time. \
                          Call it again if you still need it."})
        })
        .collect();
    input.splice(0..0, missing);
    request["input"] = input.into();
    true
}

/// Forgets what a conversation waited for, once it has got it.
pub async fn settle(state: &Gateway, request: &Value) {
    let Some(id) = conversation(request) else {
        return;
    };
    let (ledger, digest) = (state.ledger.clone(), digest(id));
    let _ = database(move || {
        ledger.write(move |db| {
            db.execute(
                "DELETE FROM gateway_sessions WHERE digest=?1 AND kind=?2",
                args![&digest, KIND],
            )?;
            Ok(())
        })
    })
    .await;
}

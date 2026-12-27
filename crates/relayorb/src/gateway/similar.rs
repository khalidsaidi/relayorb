//! Finds earlier questions that mean the same, for keys whose cache may use them.

use std::{sync::Arc, time::Duration};

use axum::{body::Bytes, http::HeaderMap, response::Response};
use serde_json::{json, Value};

use super::{
    cache::{self, Near},
    config::Api,
    http::{admit, denial, Gateway},
    ledger::{Admission, Caller, Claim},
    live::Live,
    media_requests,
    observe::Watch,
    upstream::{self, Charge},
};

/// How long a request waits for this, which only makes it cheaper.
const LONGEST: Duration = Duration::from_secs(3);

pub enum Question {
    /// The request can only have the answer to exactly the same one.
    None,
    /// Neither, and this is the ID of the request that asked in vain.
    Failed(String),
    /// The question, how near another has to be, and the ID of the request that asked for this.
    Near(Near, f64, String),
    Denied(Box<Response>),
}

/// Asks the embeddings route about the last question in a request. That costs money like every
/// other request, so it goes through the key's budgets and appears in the ledger.
pub async fn question(
    state: &Arc<Gateway>,
    live: &Live,
    caller: &Caller,
    api: Api,
    value: &Value,
    watch: &Watch,
    // Only questions with the same mark can share an answer.
    mark: &str,
) -> Question {
    let settings = live.config.cache.as_ref();
    let route = settings.and_then(|cache| cache.semantic_route.as_ref());
    let (Some(alias), Some(least)) = (route, caller.app.cache_similarity) else {
        return Question::None;
    };
    let (Some((text, rest)), Some(Ok(route))) =
        (cache::question(api, value), live.priced.routes.get(alias))
    else {
        return Question::None;
    };
    let body = json!({"model":alias,"input":text,"encoding_format":"float"});
    let prepared = media_requests::prepare(Api::Embeddings, body, &[], route);
    let Ok(prepared) = prepared else {
        return Question::None;
    };
    let Ok(reserve) = route.prices.reserve(prepared.demand) else {
        return Question::None;
    };
    let claim = Claim {
        retry_of: None,
        alias: alias.clone(),
        served: route.settings().into(),
        reserve,
        record_shortfall: false,
        least: None,
    };
    let grant = match admit(&state.ledger, caller, claim).await {
        Ok(Admission::Accepted(grant)) => grant,
        // The request itself may still fit, or gets the answer that says why not.
        Ok(Admission::OverBudget(..) | Admission::Held(..)) | Err(_) => return Question::None,
        Ok(denied) => return Question::Denied(Box::new(denial(watch, api, alias, denied))),
    };
    let id = grant.id.clone();
    let charge = Charge::new(
        state.ledger.clone(),
        grant,
        route.clone(),
        reserve,
        prepared.demand,
        watch.attempt(&id, alias, route, reserve),
    );
    let state = state.clone();
    // It goes on by itself when it takes too long, so that its cost is still settled.
    let asking = tokio::spawn(async move {
        let (headers, api) = (HeaderMap::new(), Api::Embeddings);
        let attempt =
            upstream::attempt(&state, &headers, api, &prepared, &[], charge, None, None).await;
        if !attempt.response.status().is_success() {
            return None;
        }
        let body = axum::body::to_bytes(attempt.response.into_body(), 4 * 1024 * 1024).await;
        vector(&body.ok()?)
    });
    let vector = tokio::time::timeout(LONGEST, asking).await;
    let vector = vector.ok().and_then(Result::ok).flatten();
    // Everything but the question goes into the name of the bucket.
    let bucket = cache::with(&cache::key(&caller.name, api, alias, &rest), mark);
    match vector.and_then(|vector| Near::new(bucket, vector)) {
        Some(near) => Question::Near(near, least, id),
        None => Question::Failed(id),
    }
}

fn vector(body: &Bytes) -> Option<Vec<f32>> {
    let reply: Value = serde_json::from_slice(body).ok()?;
    let parts = reply["data"][0]["embedding"].as_array()?;
    parts
        .iter()
        .map(|part| Some(part.as_f64()? as f32))
        .collect()
}

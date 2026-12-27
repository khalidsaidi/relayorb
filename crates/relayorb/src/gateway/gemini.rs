//! Google's Gemini API, as Gemini CLI and Google's SDKs call it. Any route can answer.

use std::{convert::Infallible, sync::Arc};

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    batches::find_caller,
    config::Api,
    http::{error, serve, Gateway},
    translate,
};

pub fn router() -> Router<Arc<Gateway>> {
    // A model's name can have slashes in it.
    Router::new()
        .route("/v1beta/models", get(models))
        .route("/v1beta/models/{*call}", post(call).get(model))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Asked {
    key: Option<String>,
    alt: Option<String>,
}

impl Asked {
    /// Google's clients can also put the key into the address.
    fn sign(&mut self, headers: &mut HeaderMap) {
        let key = self.key.take().map(|key| HeaderValue::from_str(&key));
        if let Some(Ok(key)) = key {
            headers.entry("x-goog-api-key").or_insert(key);
        }
    }
}

/// What Google calls each kind of failure.
pub fn error_body(status: StatusCode, code: &str, message: &str) -> Value {
    let name = match status.as_u16() {
        400 | 413 | 422 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        // Clients give up on it, where they would try again on RESOURCE_EXHAUSTED.
        402 | 403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        502 | 503 | 529 => "UNAVAILABLE",
        504 => "DEADLINE_EXCEEDED",
        _ => "INTERNAL",
    };
    json!({"error":{"code":status.as_u16(),"message":message,"status":name,"details":[
        {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":code,
            "domain":"relayorb.com"}]}})
}

async fn call(
    State(state): State<Arc<Gateway>>,
    Path(call): Path<String>,
    Query(mut asked): Query<Asked>,
    mut headers: HeaderMap,
    body: Bytes,
) -> Response {
    asked.sign(&mut headers);
    let refuse = |status, code, message| error(Api::Gemini, status, code, message);
    let Some((model, action)) = call.rsplit_once(':') else {
        let message = "Name what to do after the model, such as :generateContent.";
        return refuse(StatusCode::NOT_FOUND, "not_found", message);
    };
    let is_stream = match action {
        "generateContent" | "countTokens" => false,
        "streamGenerateContent" => true,
        _ => {
            let message = "Only generateContent, streamGenerateContent and countTokens are here.";
            return refuse(StatusCode::NOT_FOUND, "not_found", message);
        }
    };
    let Ok(Value::Object(mut fields)) = serde_json::from_slice(&body) else {
        let message = "Expected a JSON request body.";
        return refuse(StatusCode::BAD_REQUEST, "invalid_json", message);
    };
    if action == "countTokens" {
        // It spends nothing, so the ledger doesn't record it.
        return match find_caller(&state, &headers, Api::Gemini).await {
            Ok(_) => {
                let tokens = translate::count_gemini_tokens(&Value::Object(fields));
                Json(json!({"totalTokens":tokens})).into_response()
            }
            Err(response) => response,
        };
    }
    fields.insert("model".into(), json!(model));
    fields.insert("stream".into(), json!(is_stream));
    let body = Bytes::from(Value::Object(fields).to_string());
    let response = serve(state, headers, body, Api::Gemini).await;
    if is_stream && response.status().is_success() && asked.alt.as_deref() != Some("sse") {
        return as_list(response);
    }
    response
}

/// Without `alt=sse`, Google streams one JSON list.
fn as_list(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // Each frame of the body is one event, or all of them when they come from the cache.
    let mut is_first = true;
    let items = body.into_data_stream().filter_map(move |frame| {
        let mut list = String::new();
        if let Ok(bytes) = frame {
            let text = String::from_utf8_lossy(&bytes);
            for data in text.lines().filter_map(|line| line.strip_prefix("data: ")) {
                let is_first = std::mem::take(&mut is_first);
                list += if is_first { "[" } else { ",\r\n" };
                list += data;
            }
        }
        std::future::ready((!list.is_empty()).then_some(list))
    });
    let end = stream::iter(["]".to_owned()]);
    let list = items.chain(end).map(Ok::<_, Infallible>);
    Response::from_parts(parts, Body::from_stream(list))
}

fn describe(name: &str) -> Value {
    json!({"name":format!("models/{name}"),"displayName":name,"version":"1",
        "supportedGenerationMethods":["generateContent","streamGenerateContent","countTokens"]})
}

async fn names(
    state: &Gateway,
    mut asked: Asked,
    mut headers: HeaderMap,
) -> Result<Vec<String>, Response> {
    asked.sign(&mut headers);
    let caller = find_caller(state, &headers, Api::Gemini).await?;
    let config = state.config();
    let granted = config.granted(&caller.app.allowed_routes);
    Ok(granted.cloned().collect())
}

async fn models(
    State(state): State<Arc<Gateway>>,
    Query(asked): Query<Asked>,
    headers: HeaderMap,
) -> Response {
    match names(&state, asked, headers).await {
        Ok(names) => {
            let all: Vec<Value> = names.iter().map(|name| describe(name)).collect();
            Json(json!({"models":all})).into_response()
        }
        Err(response) => response,
    }
}

async fn model(
    State(state): State<Arc<Gateway>>,
    Path(name): Path<String>,
    Query(asked): Query<Asked>,
    headers: HeaderMap,
) -> Response {
    match names(&state, asked, headers).await {
        Ok(names) if names.contains(&name) => Json(describe(&name)).into_response(),
        Ok(_) => error(
            Api::Gemini,
            StatusCode::NOT_FOUND,
            "not_found",
            "This key has no model of that name.",
        ),
        Err(response) => response,
    }
}

//! The fake provider and the load generator of the comparison with LiteLLM.
//!
//! The provider keeps its own bill, so overspending is what a real provider would have charged,
//! whatever a gateway has recorded.
use axum::{
    body::{Body, Bytes},
    extract::State,
    response::{IntoResponse, Response},
    routing::{get, post},
    serve::ListenerExt,
    Json, Router,
};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Dollars per million tokens, as in both gateways' configs.
const INPUT_PRICE: u64 = 1;
const OUTPUT_PRICE: u64 = 4;
const CHUNKS: u64 = 10;

#[derive(Default)]
struct Provider {
    /// How long an answer takes, in milliseconds.
    delay: AtomicU64,
    requests: AtomicU64,
    /// Millionths of a dollar.
    billed: AtomicU64,
}

fn usage(input: u64, output: u64) -> Value {
    json!({"prompt_tokens": input, "completion_tokens": output, "total_tokens": input + output})
}

/// Answers with every token the request allows. A real model can do that too.
async fn chat(State(state): State<Arc<Provider>>, Json(body): Json<Value>) -> Response {
    let text: usize = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|message| message["content"].as_str().map_or(0, str::len))
        .sum();
    let input = text as u64 / 4 + 8;
    let output = body["max_completion_tokens"]
        .as_u64()
        .or(body["max_tokens"].as_u64())
        .unwrap_or(1_000);
    state.requests.fetch_add(1, Relaxed);
    state.billed.fetch_add(input * INPUT_PRICE, Relaxed);
    let delay = state.delay.load(Relaxed);
    let model = body["model"].clone();
    if body["stream"] != true {
        state.billed.fetch_add(output * OUTPUT_PRICE, Relaxed);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        return Json(json!({
            "id": "chatcmpl-bench", "object": "chat.completion", "created": 1_760_000_000, "model": model,
            "choices": [{"index": 0, "finish_reason": "length",
                "message": {"role": "assistant", "content": "ok ".repeat(20)}}],
            "usage": usage(input, output),
        }))
        .into_response();
    }
    let events = stream::iter(0..=CHUNKS).then(move |index| {
        let (model, state) = (model.clone(), state.clone());
        async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay / CHUNKS)).await;
            }
            let last = index == CHUNKS;
            // A stream that is closed early costs only what was generated until then. The text is as
            // long as what it costs, because gateways estimate the cost from it.
            let part = match last {
                true => 0,
                false => output * (index + 1) / CHUNKS - output * index / CHUNKS,
            };
            if !last {
                state.billed.fetch_add(part * OUTPUT_PRICE, Relaxed);
            }
            let mut chunk = json!({
                "id": "chatcmpl-bench", "object": "chat.completion.chunk", "created": 1_760_000_000,
                "model": model,
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": "ok ".repeat(part as usize)},
                    "finish_reason": if last { json!("length") } else { Value::Null }}],
            });
            if !last {
                return Ok::<_, std::io::Error>(Bytes::from(format!("data: {chunk}\n\n")));
            }
            let first = chunk.to_string();
            chunk["choices"] = json!([]);
            chunk["usage"] = usage(input, output);
            Ok(Bytes::from(format!("data: {first}\n\ndata: {chunk}\n\ndata: [DONE]\n\n")))
        }
    });
    ([("content-type", "text/event-stream")], Body::from_stream(events)).into_response()
}

async fn provider() {
    let state = Arc::new(Provider::default());
    let stats = |state: Arc<Provider>| {
        json!({"requests": state.requests.load(Relaxed), "billed_micros": state.billed.load(Relaxed)})
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/stats", get(move |State(state)| async move { Json(stats(state)) }))
        .route(
            "/reset",
            post(|State(state): State<Arc<Provider>>, Json(body): Json<Value>| async move {
                state.delay.store(body["delay_ms"].as_u64().unwrap_or(0), Relaxed);
                state.requests.store(0, Relaxed);
                state.billed.store(0, Relaxed);
            }),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("0.0.0.0:9000").await.unwrap();
    let listener = listener.tap_io(|stream| stream.set_nodelay(true).unwrap());
    axum::serve(listener, app).await.unwrap();
}

#[derive(Default)]
struct Seen {
    statuses: BTreeMap<String, u64>,
    /// Microseconds until the first byte of the body and until its end, of successful requests.
    first: Vec<u64>,
    total: Vec<u64>,
}

fn percentile(sorted: &[u64], share: f64) -> Value {
    let index = ((sorted.len() as f64 * share).ceil() as usize).saturating_sub(1);
    sorted.get(index).map_or(Value::Null, |micros| json!(*micros as f64 / 1000.0))
}

/// Sends requests from a fixed number of clients and prints what happened as JSON.
///
/// With `until_refused`, each client goes on until it was refused `until_refused` times in a row.
async fn load(options: Value) {
    let number = |name: &str, default: u64| options[name].as_u64().unwrap_or(default);
    let (clients, refusals) = (number("clients", 1), number("until_refused", 0));
    let seconds = Duration::from_secs(number("seconds", 10));
    let warmup = Duration::from_secs(number("warmup", 0));
    let abandon = Duration::from_millis(number("abandon_after_ms", 0));
    let streaming = options["stream"] == true;
    let body = json!({
        "model": options["model"].as_str().unwrap_or("bench"),
        "max_tokens": number("max_tokens", 100),
        "stream": streaming,
        "messages": [{"role": "user", "content": "word ".repeat(number("words", 40) as usize)}],
    });
    let body = Bytes::from(body.to_string());
    // Clients take turns when there are several gateways.
    let urls: Vec<&str> = options["url"].as_str().unwrap().split(' ').collect();
    let key = format!("Bearer {}", options["key"].as_str().unwrap_or("none"));
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(clients as usize)
        .tcp_nodelay(true)
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let done = Arc::new(AtomicBool::new(false));
    let begun = Instant::now();
    let mut tasks = Vec::new();
    for client in 0..clients as usize {
        let url = urls[client % urls.len()].to_owned();
        let (http, key, body) = (http.clone(), key.clone(), body.clone());
        let (seen, done) = (seen.clone(), done.clone());
        tasks.push(tokio::spawn(async move {
            let mut refused = 0;
            while begun.elapsed() < seconds && !done.load(Relaxed) {
                let sent = Instant::now();
                let request = http
                    .post(&url)
                    .header("authorization", &key)
                    .header("content-type", "application/json")
                    .body(body.clone());
                let mut first = None;
                let mut status = match request.send().await {
                    Err(err) if err.is_timeout() => "timeout".to_owned(),
                    Err(_) => "no answer".to_owned(),
                    Ok(response) => {
                        let status = response.status().as_u16().to_string();
                        let mut parts = response.bytes_stream();
                        let mut result = status;
                        while let Some(part) = parts.next().await {
                            if part.is_err() {
                                result = "cut off".to_owned();
                                break;
                            }
                            first.get_or_insert_with(|| sent.elapsed());
                            if result == "200" && !abandon.is_zero() && sent.elapsed() >= abandon {
                                result = "abandoned".to_owned();
                                break;
                            }
                        }
                        result
                    }
                };
                let total = sent.elapsed();
                if status == "200" && first.is_none() {
                    status = "empty".to_owned();
                }
                let ok = status == "200" || status == "abandoned";
                if begun.elapsed() >= warmup {
                    let mut seen = seen.lock().unwrap();
                    if status == "200" {
                        seen.first.push(first.unwrap().as_micros() as u64);
                        seen.total.push(total.as_micros() as u64);
                    }
                    *seen.statuses.entry(status).or_default() += 1;
                }
                if ok {
                    refused = 0;
                    continue;
                }
                refused += 1;
                if refusals > 0 && refused >= refusals {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let elapsed = (begun.elapsed() - warmup.min(begun.elapsed())).as_secs_f64();
    let mut seen = seen.lock().unwrap();
    seen.first.sort_unstable();
    seen.total.sort_unstable();
    let summary = |sorted: &[u64]| {
        json!({"p50": percentile(sorted, 0.5), "p95": percentile(sorted, 0.95), "p99": percentile(sorted, 0.99)})
    };
    println!(
        "{}",
        json!({
            "seconds": elapsed,
            "requests_per_second": seen.total.len() as f64 / elapsed,
            "statuses": seen.statuses,
            "first_byte_ms": summary(&seen.first),
            "total_ms": summary(&seen.total),
        })
    );
}

#[tokio::main]
async fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("provider") => provider().await,
        Some(options) => load(serde_json::from_str(options).expect("options as JSON")).await,
        None => panic!("give `provider` or the options of a load test as JSON"),
    }
}

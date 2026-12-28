//! Provider selection, retries, fallbacks and the native Anthropic endpoint.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};

use super::{
    config::{digest, Api, App, CacheWrites, Config, Demand, Route, Usage},
    http::Gateway,
    ledger::{test_path, Admission, Caller, Claim, Finish, Grant, Ledger},
    prices::List,
    provider,
};

pub type Calls = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

/// Each path is a provider with fixed behavior.
async fn upstream(
    State(calls): State<Calls>,
    Path(path): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let server = path.split('/').next().unwrap().to_owned();
    let seen = {
        let mut calls = calls.lock().unwrap();
        calls.push((path.clone(), headers, body.clone()));
        calls.iter().filter(|(name, ..)| *name == path).count()
    };
    if let Some(reply) = super::translate_tests::upstream(&path, &body) {
        return reply;
    }
    if let Some(reply) = super::request_tests::upstream(&path, &body) {
        return reply;
    }
    let overloaded = (
        StatusCode::from_u16(529).unwrap(),
        Json(json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}})),
    );
    let chat = json!({"id":"1","model":"m","choices":[{"message":{"role":"assistant","content":"ok"}}],
        "usage":{"prompt_tokens":10,"completion_tokens":2}});
    let message = json!({"id":"m","type":"message","model":"claude-real","role":"assistant",
        "content":[{"type":"text","text":"native"}],"stop_reason":"end_turn",
        "usage":{"input_tokens":5,"cache_creation_input_tokens":7,"output_tokens":2,
            "cache_creation":{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":4}}});
    if server == "vectors" {
        // Questions about heights point one way, and all others another.
        let text = body["input"].as_str().unwrap();
        let tall = f64::from(text.contains("tall") || text.contains("height"));
        let vector = [tall, 1.0 - tall, text.len() as f64 / 1_000.0];
        return Json(json!({"data":[{"embedding":vector}],
            "usage":{"prompt_tokens":8,"total_tokens":8}}))
        .into_response();
    }
    if path.ends_with("/embeddings") {
        return Json(json!({"data":[],"usage":{"prompt_tokens":8,"total_tokens":8}}))
            .into_response();
    }
    if path.ends_with("/responses") {
        let usage = json!({"input_tokens":20,"input_tokens_details":{"cached_tokens":4,"cache_write_tokens":8},"output_tokens":3});
        if body["stream"] != true {
            return Json(json!({"id":"r","status":"completed","usage":usage})).into_response();
        }
        let last = if body["input"] == "fail" {
            "response.failed"
        } else {
            "response.completed"
        };
        let text = format!(
            "event: response.created\ndata: {}\n\nevent: {last}\ndata: {}\n\n",
            json!({"type":"response.created","response":{"usage":null}}),
            json!({"type":last,"response":{"usage":usage}})
        );
        return ([("content-type", "text/event-stream")], text).into_response();
    }
    if path.ends_with("count_tokens") {
        return Json(json!({"input_tokens":42})).into_response();
    }
    match server.as_str() {
        "bedrock" if path.ends_with("-stream") => {
            let events = [
                json!({"type":"message_start","message":{"id":"m","model":"c",
                    "usage":{"input_tokens":5,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"cloud"}}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
                json!({"type":"message_stop"}),
            ];
            let bytes: Vec<u8> = events.iter().flat_map(super::cloud::tests::chunk).collect();
            let kind = [("content-type", "application/vnd.amazon.eventstream")];
            (kind, bytes).into_response()
        }
        "bedrock" => Json(message).into_response(),
        "vertex" if path.ends_with("Predict") => Json(message).into_response(),
        "vertex" => Json(
            json!({"choices":[{"message":{"role":"assistant","content":"ok"}}],
            "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":42}}),
        )
        .into_response(),
        "search" => {
            let mut message = message;
            message["usage"]["server_tool_use"] = json!({"web_search_requests":2});
            Json(message).into_response()
        }
        "good" => Json(chat).into_response(),
        "brief" => {
            tokio::time::sleep(Duration::from_millis(40)).await;
            Json(chat).into_response()
        }
        "odd" => {
            Json(json!({"error":{"message":"no answer"},"usage":chat["usage"]})).into_response()
        }
        "empty" => Json(json!({"choices":[]})).into_response(),
        "quiet" => Json(json!({"choices":chat["choices"]})).into_response(),
        "busy" => overloaded.into_response(),
        "flaky" if seen == 1 => overloaded.into_response(),
        "flaky" => Json(chat).into_response(),
        "slow" => (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "3600")],
            Json(json!({"error":{"message":"later"}})),
        )
            .into_response(),
        "stuck" => {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Json(chat).into_response()
        }
        "late" => {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            Json(chat).into_response()
        }
        // Accepts the request, and hangs up in the middle of the answer.
        "severs" => {
            let kind = match body["stream"] == true {
                true => "text/event-stream",
                false => "application/json",
            };
            let start = json!({"choices":[{"delta":{"role":"assistant","content":""}}]});
            let parts = [
                Ok(format!("data: {start}\n\n")),
                Err(std::io::Error::other("gone")),
            ];
            let body = Body::from_stream(tokio_stream::iter(parts));
            ([("content-type", kind)], body).into_response()
        }
        // Claude can say that it's too busy after it has started a stream.
        "stumbles" => {
            let text = "event: error\ndata: {\"type\":\"error\",\"error\":\
                        {\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n";
            ([("content-type", "text/event-stream")], text).into_response()
        }
        "short" => {
            let text = "This model's maximum context length is 10 tokens.";
            let error = json!({"error":{"code":"context_length_exceeded","message":text}});
            (StatusCode::BAD_REQUEST, Json(error)).into_response()
        }
        "crash" => (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response(),
        "denied" => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":{"message":"bad key"}})),
        )
            .into_response(),
        "gemini" => {
            let text = "API key not valid. Please pass a valid API key.";
            let body = json!([{"error":{"code":400,"message":text}}]);
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        "xai" => {
            let body = json!({"code":"invalid-argument","error":"Incorrect API key provided."});
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        "mistral" => {
            let body = json!({"detail":"Invalid API Key"});
            (StatusCode::UNAUTHORIZED, Json(body)).into_response()
        }
        "cloudflare" => {
            let body =
                json!({"success":false,"errors":[{"code":10000,"message":"Authentication error"}]});
            (StatusCode::UNAUTHORIZED, Json(body)).into_response()
        }
        "claude" if body["stream"] == true => {
            let event = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
            let start = event(
                "message_start",
                json!({"type":"message_start","message":{"id":"m",
                "model":"claude-real","usage":{"input_tokens":5,"output_tokens":1}}}),
            );
            let open = |kind: &str| {
                event(
                    "content_block_start",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":kind}}),
                )
            };
            let hello = event(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,
                "delta":{"type":"text_delta","text":"hello"}}),
            );
            let prompt = body["messages"][0]["content"].as_str().unwrap_or_default();
            let (first, hang) = match prompt {
                "hang" => (format!("{start}{}{hello}", open("text")), true),
                "hang thinking" => (format!("{start}{}", open("thinking")), true),
                _ => {
                    let delta = event(
                        "message_delta",
                        json!({"type":"message_delta",
                        "delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
                    );
                    let stop = event("message_stop", json!({"type":"message_stop"}));
                    (
                        format!("{start}{}{hello}{delta}{stop}", open("text")),
                        false,
                    )
                }
            };
            let head = futures_util::stream::iter([Ok::<_, std::io::Error>(first)]);
            let body = if hang {
                Body::from_stream(head.chain(futures_util::stream::pending()))
            } else {
                Body::from_stream(head)
            };
            ([("content-type", "text/event-stream; charset=utf-8")], body).into_response()
        }
        "claude" => Json(message).into_response(),
        other => panic!("unexpected provider {other}"),
    }
}

pub struct Harness {
    pub url: String,
    upstream_url: String,
    pub calls: Calls,
    pub ledger: Ledger,
    pub client: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// Routes map an alias to (provider, upstream server, extra settings).
    pub async fn start(app: Value, routes: &[(&str, &str, &str, Value)]) -> Self {
        Self::start_with(json!({}), app, routes).await
    }

    pub async fn start_with(
        extra: Value,
        app: Value,
        routes: &[(&str, &str, &str, Value)],
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&test_path(dir.path())).unwrap();
        let calls = Calls::default();
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", socket.local_addr().unwrap());
        let mock = Router::new()
            .route("/{*path}", post(upstream))
            .with_state(calls.clone());
        tokio::spawn(async move { axum::serve(socket, mock).await });

        let mut settings = json!({"key_env":"APP","requests_per_minute":2,"budget_micros":1_000_000,
            "allowed_routes": routes.iter().map(|route| route.0).collect::<Vec<_>>()});
        merge(&mut settings, app);
        let mut config = json!({"apps":{"app":settings},"routes":{}});
        for (alias, provider, server, extra) in routes {
            let base = if *server == "offline" {
                // Port 1 on loopback refuses connections.
                "http://127.0.0.1:1".to_owned()
            } else {
                format!("{upstream_url}/{server}")
            };
            let mut route = json!({"provider":provider,"model":format!("{alias}-model"),
                "key_env":"PROVIDER","base_url":base,"context_tokens":100_000,"max_output_tokens":100,
                "prices":{"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000}});
            merge(&mut route, extra.clone());
            config["routes"][*alias] = route;
        }
        merge(&mut config, extra);
        let keeps = config["logging"]["keep_content_days"].is_number();
        let path = dir.path().join("relayorb.json");
        std::fs::write(&path, config.to_string()).unwrap();
        let gateway = Gateway::for_test(
            Config::read(&path).unwrap(),
            ledger.clone(),
            BTreeMap::from([("app".to_owned(), digest("app-key"))]),
            BTreeMap::from([(
                "PROVIDER".to_owned(),
                HeaderValue::from_static("provider-key"),
            )]),
        )
        .with_admin_key("admin-key");
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        if let Some(observer) = gateway.observer.clone().filter(|_| keeps) {
            tokio::spawn(super::observe::keep(observer, ledger.clone()));
        }
        tokio::spawn(async move { axum::serve(socket, gateway.router()).await });
        Self {
            url,
            upstream_url,
            calls,
            ledger,
            client: reqwest::Client::new(),
            _dir: dir,
        }
    }

    pub async fn chat(&self, model: &str) -> reqwest::Response {
        self.client
            .post(format!("{}/v1/chat/completions", self.url))
            .bearer_auth("app-key")
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap()
    }

    pub async fn message(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/v1/messages?beta=true", self.url))
            .header("x-api-key", "app-key")
            .header("anthropic-beta", "some-beta")
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    /// The address of one of the fake provider's servers.
    pub fn provider(&self, server: &str) -> String {
        format!("{}/{server}", self.upstream_url)
    }

    /// A second gateway with the same config and ledger.
    pub fn another(&self) -> Gateway {
        let config = Config::read(&self._dir.path().join("relayorb.json")).unwrap();
        let key = HeaderValue::from_static("provider-key");
        let keys = BTreeMap::from([("PROVIDER".to_owned(), key)]);
        Gateway::for_test(config, self.ledger.clone(), BTreeMap::new(), keys)
    }

    pub async fn admin(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let response = self
            .client
            .request(
                method.parse().unwrap(),
                format!("{}/admin/api/{path}", self.url),
            )
            .bearer_auth("admin-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        (response.status(), response.json().await.unwrap())
    }

    pub fn servers(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(path, ..)| path.split('/').next().unwrap().to_owned())
            .collect()
    }

    pub fn outcomes(&self) -> Vec<String> {
        let mut rows = self.ledger.report(None, 20).unwrap();
        rows.reverse();
        rows.into_iter().map(|row| row.outcome).collect()
    }
}

fn merge(target: &mut Value, extra: Value) {
    for (key, value) in extra.as_object().unwrap() {
        if value.is_null() {
            target.as_object_mut().unwrap().shift_remove(key);
        } else {
            target[key] = value.clone();
        }
    }
}

/// A stream without the comment that says what it cost, which an answer from memory hasn't.
pub fn without_cost(text: &str) -> String {
    let parts = text.split_inclusive("\n\n");
    parts
        .filter(|part| !part.starts_with(": x-relayorb-cost-micros"))
        .collect()
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> &'a str {
    response.headers()[name].to_str().unwrap()
}

#[tokio::test]
async fn retries_then_falls_back_and_counts_the_request_once() {
    let gateway = Harness::start(
        json!({}),
        &[
            (
                "main",
                "openai",
                "busy",
                json!({"fallbacks":["down","backup"]}),
            ),
            ("down", "openai", "offline", json!({"retries":0})),
            ("backup", "openai", "good", json!({})),
        ],
    )
    .await;
    let response = gateway.chat("main").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-relayorb-route"), "backup");
    assert_eq!(gateway.servers(), ["busy", "busy", "good"]);
    assert_eq!(
        gateway.outcomes(),
        [
            "provider_rejected",
            "provider_rejected",
            "upstream_error",
            "completed"
        ]
    );
    let rows = gateway.ledger.report(None, 10).unwrap();
    let first = &rows[3];
    assert_eq!(first.retry_of, None);
    assert!(rows[..3]
        .iter()
        .all(|row| row.retry_of.as_deref() == Some(&first.id)));
    let totals = gateway.ledger.totals("app").unwrap();
    assert_eq!((totals.spent_micros, totals.held_micros), (14, 0));

    // Four attempts used one of the two requests allowed per minute.
    assert_eq!(gateway.chat("backup").await.status(), StatusCode::OK);
    let limited = gateway.chat("backup").await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn retries_the_same_route_before_leaving_it() {
    let gateway = Harness::start(
        json!({}),
        &[
            ("main", "openai", "flaky", json!({"fallbacks":["backup"]})),
            ("backup", "openai", "good", json!({})),
        ],
    )
    .await;
    let response = gateway.chat("main").await;
    assert_eq!(header(&response, "x-relayorb-route"), "main");
    assert_eq!(gateway.servers(), ["flaky", "flaky"]);
}

#[tokio::test]
async fn a_prompt_that_is_too_long_moves_on_without_blaming_the_route() {
    let gateway = Harness::start(
        json!({"requests_per_minute":10}),
        &[
            ("main", "openai", "short", json!({"fallbacks":["large"]})),
            ("large", "openai", "good", json!({})),
            ("alone", "openai", "short", json!({})),
        ],
    )
    .await;
    for _ in 0..2 {
        let response = gateway.chat("main").await;
        assert_eq!(header(&response, "x-relayorb-route"), "large");
    }
    // The route is fine for other requests, so it's still tried first, and only once.
    assert_eq!(gateway.servers(), ["short", "good", "short", "good"]);
    let response = gateway.chat("alone").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "context_length_exceeded");
}

#[tokio::test]
async fn a_route_that_takes_too_long_costs_what_it_did_in_the_end() {
    let hurried = json!({"timeout_seconds":1,"fallbacks":["backup"]});
    let gateway = Harness::start(
        json!({"budget_micros":5_000}),
        &[
            ("main", "openai", "late", hurried),
            ("backup", "openai", "good", json!({})),
        ],
    )
    .await;
    let response = gateway.chat("main").await;
    assert_eq!(header(&response, "x-relayorb-route"), "backup");
    assert_eq!(gateway.servers(), ["late", "good"]);
    // The provider may still run it to the end, so its money stays held until that is known.
    let main = || {
        let rows = gateway.ledger.report(None, 10).unwrap();
        let mut rows = rows.into_iter();
        rows.find(|row| row.route.as_deref() == Some("main"))
            .unwrap()
    };
    assert_eq!(main().outcome, "pending");
    assert!(gateway.ledger.totals("app").unwrap().held_micros > 0);
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let row = main();
    assert_eq!(row.outcome, "interrupted");
    assert_eq!(row.usage.unwrap().output, 2);
    assert_eq!(gateway.ledger.totals("app").unwrap().held_micros, 0);
}

#[tokio::test]
async fn an_answer_that_breaks_off_is_asked_for_again() {
    let to = |provider| json!({"fallbacks":[provider],"retries":0,"cooldown_seconds":0});
    let gateway = Harness::start(
        json!({"requests_per_minute":30}),
        &[
            ("cut", "openai", "severs", to("good")),
            ("good", "openai", "good", json!({})),
            ("severed", "openai", "severs", to("claude")),
            ("stumbles", "anthropic", "stumbles", to("claude")),
            ("claude", "anthropic", "claude", json!({})),
        ],
    )
    .await;
    let response = gateway.chat("cut").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-relayorb-route"), "good");
    // A stream moves on too, as long as nothing of the answer has reached the client.
    for from in ["severed", "stumbles"] {
        let response = gateway
            .message(json!({"model":from,"max_tokens":50,"stream":true,
                "messages":[{"role":"user","content":"hi"}]}))
            .await;
        assert_eq!(header(&response, "x-relayorb-route"), "claude");
        assert!(response.text().await.unwrap().contains("message_stop"));
    }
    assert_eq!(gateway.ledger.totals("app").unwrap().held_micros, 0);
}

#[tokio::test]
async fn skips_waits_that_are_too_long_and_surfaces_permanent_errors() {
    let gateway = Harness::start(
        json!({"requests_per_minute":10}),
        &[
            ("slow", "openai", "slow", json!({"fallbacks":["backup"]})),
            ("alone", "openai", "slow", json!({})),
            (
                "denied",
                "openai",
                "denied",
                json!({"fallbacks":["backup"]}),
            ),
            ("backup", "openai", "good", json!({})),
        ],
    )
    .await;
    assert_eq!(gateway.chat("slow").await.status(), StatusCode::OK);
    assert_eq!(gateway.servers(), ["slow", "good"]);

    let response = gateway.chat("alone").await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&response, "retry-after"), "3600");

    // A provider key that was revoked says nothing about the other routes.
    let response = gateway.chat("denied").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(gateway.servers()[3..], ["denied", "good"]);
    assert_eq!(gateway.chat("denied").await.status(), StatusCode::OK);
    assert_eq!(gateway.servers()[5..], ["good"]);
}

#[tokio::test]
async fn an_attempt_with_unknown_cost_is_charged_and_limits_the_retry() {
    // Enough for one reservation but not two.
    let gateway = Harness::start(
        json!({"budget_micros":2_400}),
        &[
            ("main", "openai", "crash", json!({"fallbacks":["backup"]})),
            ("backup", "openai", "good", json!({})),
        ],
    )
    .await;
    let response = gateway.chat("main").await;
    // The other model can't be paid for, and trying again won't change that.
    assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
    assert_eq!(gateway.servers(), ["crash"]);
    assert_eq!(gateway.outcomes(), ["interrupted_estimate"]);
    let totals = gateway.ledger.totals("app").unwrap();
    assert_eq!(totals.held_micros, 0);
    assert!((250..=1_000).contains(&totals.spent_micros));
}

#[tokio::test]
async fn another_route_of_the_pool_takes_over_at_once() {
    let again = json!({"retries":2});
    let gateway = Harness::start_with(
        json!({"pools":{
            "both":{"routes":{"one":1,"two":1}},
            "half":{"routes":{"one":1000,"sound":1}},
            "open":{"routes":{"one":1},"fallbacks":["spare"]},
            "strict":{"routes":{"one":1},"fallbacks":["spare"],"fallbacks_need_access":true},
        }}),
        json!({"allowed_routes":["both","half"],"requests_per_minute":10}),
        &[
            ("one", "openai", "crash", again.clone()),
            ("two", "openai", "crash", again.clone()),
            ("sound", "openai", "good", again),
            ("spare", "openai", "good", json!({})),
        ],
    )
    .await;
    let began = std::time::Instant::now();
    assert_eq!(gateway.chat("half").await.status(), StatusCode::OK);
    assert!(began.elapsed() < Duration::from_millis(450));
    // Each still gets all of its tries.
    let before = gateway.servers().len();
    assert!(gateway.chat("both").await.status().is_server_error());
    assert_eq!(gateway.servers().len() - before, 6);
    let config = Config::read(&gateway._dir.path().join("relayorb.json")).unwrap();
    let app = |allowed: Value| -> App {
        serde_json::from_value(json!({"key_env":"K","allowed_routes":allowed})).unwrap()
    };
    for (pool, allowed, fallbacks) in [
        ("open", json!(["open"]), 1),
        ("strict", json!(["strict"]), 0),
        ("strict", json!(["strict", "spare"]), 1),
        ("strict", json!(["*"]), 1),
    ] {
        let app = app(allowed);
        assert_eq!(
            config.target(&app, pool).unwrap().fallbacks.len(),
            fallbacks
        );
    }
}

#[tokio::test]
async fn compatible_servers_work_without_a_key_or_price() {
    let free = json!({"key_env":null,"prices":{"input_micros_per_million":0,"output_micros_per_million":0}});
    let gateway = Harness::start(json!({}), &[("local", "openai", "good", free)]).await;
    assert_eq!(gateway.chat("local").await.status(), StatusCode::OK);
    let calls = gateway.calls.lock().unwrap();
    let (path, headers, body) = &calls[0];
    assert_eq!(path, "good/chat/completions");
    assert!(!headers.contains_key("authorization"));
    assert_eq!(body["max_tokens"], 100);
    assert!(body["service_tier"].is_null() && body["max_completion_tokens"].is_null());
}

#[tokio::test]
async fn a_wrong_key_is_a_401_with_the_providers_own_words() {
    let names = ["cloudflare", "gemini", "mistral", "xai"];
    let routes = names.map(|name| (name, name, name, json!({"retries":2})));
    let gateway = Harness::start(json!({"requests_per_minute":10}), &routes).await;
    for (name, words) in names.into_iter().zip([
        "Authentication error",
        "API key not valid. Please pass a valid API key.",
        "Invalid API Key",
        "Incorrect API key provided.",
    ]) {
        let response = gateway.chat(name).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{name}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["message"], words);
    }
    assert_eq!(gateway.servers(), names);
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, 0);
}

#[tokio::test]
async fn native_messages_pass_through_and_settle() {
    let gateway = Harness::start(
        json!({"requests_per_minute":20}),
        &[("claude", "anthropic", "claude", json!({}))],
    )
    .await;
    let ask = |prompt: &str, stream: bool| {
        json!({"model":"claude","max_tokens":50,"stream":stream,"thinking":{"type":"adaptive"},
            "messages":[{"role":"user","content":prompt}]})
    };
    let mut request = ask("hi", false);
    request["max_tokens"] = json!(64_000);
    let response = gateway.message(request).await;
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "native");
    {
        let calls = gateway.calls.lock().unwrap();
        let (path, headers, body) = &calls[0];
        assert_eq!(path, "claude/v1/messages");
        assert_eq!(headers["x-api-key"], "provider-key");
        assert_eq!(headers["anthropic-beta"], "some-beta");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(body["model"], "claude-model");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["max_tokens"], 100);
    }
    // 5 input, 3 five-minute writes at 1.25x, 4 one-hour writes at 2x and 2 output at $2.
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, 21);

    let response = gateway.message(ask("hi", true)).await;
    let text = response.text().await.unwrap();
    assert!(text.contains("event: message_start") && text.contains("event: message_stop"));
    assert!(!text.contains("[DONE]"));
    assert_eq!(gateway.outcomes().last().unwrap(), "completed");

    let count = gateway
        .client
        .post(format!("{}/v1/messages/count_tokens", gateway.url))
        .bearer_auth("app-key")
        .json(&ask("hi", false))
        .send()
        .await
        .unwrap();
    assert_eq!(count.json::<Value>().await.unwrap()["input_tokens"], 42);

    let before = gateway.servers().len();
    let mut rejected = vec![ask("hi", false); 3];
    rejected[0]["thinking"] = json!({"type":"enabled","budget_tokens":100});
    rejected[0]["max_tokens"] = json!(101);
    rejected[1]["speed"] = json!("fast");
    rejected[2]["tools"] = json!([{"type":"web_search_20260209","name":"web_search"}]);
    for body in rejected {
        let response = gateway.message(body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }
    assert_eq!(gateway.servers().len(), before);
}

#[tokio::test]
async fn cancelled_streams_settle_with_an_estimate() {
    let gateway = Harness::start(json!({}), &[("claude", "anthropic", "claude", json!({}))]).await;
    // Text is counted by every two bytes. Withheld thinking is counted by its duration, up to the limit.
    for (prompt, output) in [("hang", 3..=3), ("hang thinking", 40..=50)] {
        let response = gateway
            .message(json!({"model":"claude","max_tokens":50,"stream":true,
                "messages":[{"role":"user","content":prompt}]}))
            .await;
        let mut body = response.bytes_stream();
        body.next().await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(body);
        let mut row = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            row = gateway.ledger.report(None, 1).unwrap().pop();
            if row.as_ref().is_some_and(|row| row.outcome != "pending") {
                break;
            }
        }
        let row = row.unwrap();
        assert_eq!(row.outcome, "interrupted_estimate");
        assert!(output.contains(&row.usage.unwrap().output), "{prompt}");
    }
    assert_eq!(gateway.ledger.totals("app").unwrap().held_micros, 0);
}

#[tokio::test]
async fn cloud_platforms_get_their_own_urls_bodies_and_framing() {
    let gateway = Harness::start(
        json!({"requests_per_minute":30}),
        &[
            ("azure", "azure", "good", json!({})),
            (
                "bedrock",
                "bedrock",
                "bedrock",
                json!({"region":"us-east-1","model":"us.anthropic.c:0"}),
            ),
            (
                "claude",
                "vertex",
                "vertex",
                json!({"key_env":null,"project":"p","model":"claude-x"}),
            ),
            (
                "gemini",
                "vertex",
                "vertex",
                json!({"key_env":null,"project":"p","region":"us-east5","model":"google/gemini-x"}),
            ),
        ],
    )
    .await;
    let ask = |model: &str, stream: bool| {
        json!({"model":model,"max_tokens":50,"stream":stream,
        "messages":[{"role":"user","content":"hi"}]})
    };
    let call = |index: usize| gateway.calls.lock().unwrap()[index].clone();
    let last = || gateway.ledger.report(None, 1).unwrap().pop().unwrap();

    assert_eq!(gateway.chat("azure").await.status(), StatusCode::OK);
    let (path, headers, body) = call(0);
    assert_eq!(path, "good/openai/v1/chat/completions");
    assert_eq!(headers["api-key"], "provider-key");
    assert!(!headers.contains_key("authorization"));
    assert_eq!(body["model"], "azure-model");
    assert_eq!(body["max_completion_tokens"], 100);

    assert_eq!(
        gateway.message(ask("bedrock", false)).await.status(),
        StatusCode::OK
    );
    let (path, headers, body) = call(1);
    assert_eq!(path, "bedrock/model/us.anthropic.c:0/invoke");
    assert_eq!(headers["authorization"], "Bearer provider-key");
    assert_eq!(body["anthropic_version"], "bedrock-2023-05-31");
    assert_eq!(body["anthropic_beta"], json!(["some-beta"]));
    assert!(body["model"].is_null() && body["stream"].is_null() && body["service_tier"].is_null());
    assert_eq!(last().cost_micros, Some(21));

    // Bedrock's binary frames reach the client as ordinary server-sent events.
    let text = gateway
        .message(ask("bedrock", true))
        .await
        .text()
        .await
        .unwrap();
    assert!(text.contains("event: message_start") && text.contains("cloud"));
    assert_eq!(
        (last().outcome.as_str(), last().cost_micros),
        ("completed", Some(11))
    );

    assert_eq!(
        gateway.message(ask("claude", false)).await.status(),
        StatusCode::OK
    );
    let (path, headers, body) = call(3);
    assert_eq!(
        path,
        "vertex/v1/projects/p/locations/global/publishers/anthropic/models/claude-x:rawPredict"
    );
    assert_eq!(headers["anthropic-beta"], "some-beta");
    assert_eq!(body["anthropic_version"], "vertex-2023-10-16");
    assert!(body["model"].is_null());

    assert_eq!(gateway.chat("gemini").await.status(), StatusCode::OK);
    let (path, _, body) = call(4);
    assert_eq!(
        path,
        "vertex/v1/projects/p/locations/us-east5/endpoints/openapi/chat/completions"
    );
    assert_eq!(body["model"], "google/gemini-x");
    // Thinking appears only in the total, and is billed as output.
    assert_eq!(last().usage.unwrap().output, 32);
}

#[tokio::test]
async fn pools_avoid_failing_routes_until_they_recover() {
    let gateway = Harness::start_with(
        json!({"pools":{"team":{"routes":{"bad":1_000_000,"fine":1}}}}),
        json!({"allowed_routes":["team"],"requests_per_minute":100}),
        &[
            ("bad", "openai", "busy", json!({"retries":0})),
            ("fine", "openai", "good", json!({})),
        ],
    )
    .await;
    for _ in 0..5 {
        let response = gateway.chat("team").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, "x-relayorb-route"), "fine");
    }
    // The heavily weighted route fails once and then sits out its cooldown.
    assert_eq!(
        gateway
            .servers()
            .iter()
            .filter(|name| *name == "busy")
            .count(),
        1
    );
    // Members answer only through the pool.
    assert_eq!(gateway.chat("fine").await.status(), StatusCode::FORBIDDEN);
    let models: Value = gateway
        .client
        .get(format!("{}/v1/models", gateway.url))
        .bearer_auth("app-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<_> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["id"])
        .collect();
    assert_eq!(ids, ["bad-model", "fine-model", "team"]);
}

#[tokio::test]
async fn a_pool_lets_a_route_fail_as_often_as_allowed() {
    let gateway = Harness::start_with(
        json!({"pools":{"team":{"routes":{"bad":1_000_000,"fine":1}}}}),
        json!({"allowed_routes":["team"],"requests_per_minute":100}),
        &[
            (
                "bad",
                "openai",
                "busy",
                json!({"retries":1,"allowed_failures":4}),
            ),
            ("fine", "openai", "good", json!({})),
        ],
    )
    .await;
    for _ in 0..8 {
        assert_eq!(gateway.chat("team").await.status(), StatusCode::OK);
    }
    let servers = gateway.servers();
    let failed = servers.iter().filter(|name| *name == "busy").count();
    // The one after those that are allowed ends it.
    assert_eq!(failed, 5);
}

#[tokio::test]
async fn a_route_without_another_gets_all_its_retries() {
    let gateway = Harness::start(
        json!({"requests_per_minute":100}),
        &[(
            "only",
            "openai",
            "busy",
            json!({"retries":1,"allowed_failures":1}),
        )],
    )
    .await;
    for asked in 1..4 {
        assert!(!gateway.chat("only").await.status().is_success());
        assert_eq!(gateway.servers().len(), 2 * asked);
    }
}

#[tokio::test]
async fn only_a_budget_makes_a_failure_final() {
    let dear = json!({"prices":{"input_micros_per_million":900_000_000,
        "output_micros_per_million":900_000_000}});
    let start = async |app: Value| {
        let down = json!({"retries":0,"cooldown_seconds":0,"fallbacks":["dear","small"]});
        let short = json!({"retries":0,"cooldown_seconds":0,"fallbacks":["spare"]});
        Harness::start(
            app,
            &[
                ("main", "openai", "busy", down),
                ("dear", "openai", "good", dear.clone()),
                ("small", "openai", "offline", json!({"retries":0})),
                ("other", "openai", "busy", short),
                ("spare", "openai", "good", json!({})),
            ],
        )
        .await
    };
    // One that the budget covers was tried as well, so trying again can help.
    let gateway = start(json!({"requests_per_minute":50})).await;
    let status = gateway.chat("main").await.status();
    assert!(status.is_server_error(), "{status}");

    // The same when a fallback has only had its requests of this minute.
    let limits = json!({"requests_per_minute":50,
        "per_model":{"spare":{"requests_per_minute":1}}});
    let gateway = start(limits).await;
    assert_eq!(gateway.chat("other").await.status(), StatusCode::OK);
    let status = gateway.chat("other").await.status();
    assert!(status.is_server_error(), "{status}");
}

#[tokio::test]
async fn cached_answers_cost_nothing_and_stay_with_their_app() {
    let gateway = Harness::start(
        json!({"requests_per_minute":4,"cache_ttl_seconds":60}),
        &[("claude", "anthropic", "claude", json!({}))],
    )
    .await;
    let ask = json!({"model":"claude","max_tokens":50,"stream":true,
        "messages":[{"role":"user","content":"hi"}]});
    let first = gateway.message(ask.clone()).await;
    assert!(!first.headers().contains_key("x-relayorb-cache"));
    let first = first.text().await.unwrap();
    let spent = gateway.ledger.totals("app").unwrap().spent_micros;
    let again = gateway.message(ask.clone()).await;
    assert_eq!(header(&again, "x-relayorb-cache"), "hit");
    assert_eq!(header(&again, "content-type"), "text/event-stream");
    assert_eq!(again.text().await.unwrap(), without_cost(&first));
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, spent);
    assert_eq!(gateway.outcomes(), ["completed", "cached"]);

    let fresh = gateway
        .client
        .post(format!("{}/v1/messages", gateway.url))
        .bearer_auth("app-key")
        .header("anthropic-beta", "some-beta")
        .header("cache-control", "no-cache")
        .json(&ask)
        .send()
        .await
        .unwrap();
    assert!(!fresh.headers().contains_key("x-relayorb-cache"));
    fresh.text().await.unwrap();
    assert_eq!(gateway.servers().len(), 2);
    // Cached answers still count toward the rate limit.
    assert_eq!(gateway.message(ask.clone()).await.status(), StatusCode::OK);
    assert_eq!(
        gateway.message(ask).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn web_search_is_capped_reserved_and_charged() {
    let priced = json!({"prices":{"input_micros_per_million":1_000_000,
        "output_micros_per_million":2_000_000,"web_search_micros_per_call":10_000}});
    let gateway = Harness::start(json!({}), &[("claude", "anthropic", "search", priced)]).await;
    let response = gateway
        .message(json!({"model":"claude","max_tokens":50,
            "tools":[{"type":"web_search_20260209","name":"web_search","max_uses":8}],
            "messages":[{"role":"user","content":"hi"}]}))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        gateway.calls.lock().unwrap()[0].2["tools"][0]["max_uses"],
        3
    );
    let row = gateway.ledger.report(None, 1).unwrap().pop().unwrap();
    assert_eq!(row.usage.unwrap().web_searches, 2);
    assert_eq!(row.cost_micros, Some(20_021));
    // Three searches, their results, and four readings of the prompt.
    assert!(row.reserved_micros.unwrap() > 30_000 + 120_000);
}

#[tokio::test]
async fn keys_can_be_managed_without_a_restart() {
    let gateway = Harness::start(json!({}), &[("main", "openai", "good", json!({}))]).await;
    let ask = |key: &str| {
        gateway
            .client
            .post(format!("{}/v1/chat/completions", gateway.url))
            .bearer_auth(key)
            .json(&json!({"model":"main","messages":[{"role":"user","content":"hi"}]}))
            .send()
    };
    let limits =
        json!({"allowed_routes":["main"],"requests_per_minute":10,"daily_budget_micros":100_000});

    // App keys and missing keys can't reach the admin API.
    for key in ["app-key", "", "wrong"] {
        let status = gateway
            .client
            .get(format!("{}/admin/api/overview", gateway.url))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        ask("admin-key").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    for (name, settings) in [
        ("app", limits.clone()),
        ("bad name", limits.clone()),
        (
            "x",
            json!({"allowed_routes":["nope"],"requests_per_minute":1,"budget_micros":1}),
        ),
        (
            "x",
            json!({"allowed_routes":["main"],"requests_per_minute":1}),
        ),
    ] {
        let body = json!({"name":name,"settings":settings});
        assert_eq!(
            gateway.admin("POST", "keys", body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let body = json!({"name":"alice","settings":limits});
    let (status, created) = gateway.admin("POST", "keys", body.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    let key = created["key"].as_str().unwrap().to_owned();
    assert_eq!(ask(&key).await.unwrap().status(), StatusCode::OK);

    let mut tighter = limits.clone();
    tighter["daily_budget_micros"] = json!(20);
    assert_eq!(
        gateway.admin("PATCH", "keys/alice", tighter).await.0,
        StatusCode::OK
    );
    let denied = ask(&key).await.unwrap();
    assert_eq!(denied.status(), StatusCode::PAYMENT_REQUIRED);
    let denied: Value = denied.json().await.unwrap();
    assert!(denied["error"]["message"]
        .as_str()
        .unwrap()
        .contains("daily budget"));

    let (_, overview) = gateway.admin("GET", "overview", json!({})).await;
    let alice = &overview["apps"][1];
    assert_eq!(
        (&alice["app"], &alice["spent_today_micros"]),
        (&json!("alice"), &json!(14))
    );
    assert_eq!(overview["daily"][0]["spent_micros"], 14);
    let listed = overview.to_string();
    assert!(!listed.contains(&key) && !listed.contains("digest"));

    assert_eq!(
        gateway.admin("DELETE", "keys/alice", json!({})).await.0,
        StatusCode::OK
    );
    assert_eq!(ask(&key).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    // The name can't be reused, so its spending history stays unambiguous.
    assert_eq!(
        gateway.admin("POST", "keys", body).await.0,
        StatusCode::BAD_REQUEST
    );

    let expired = json!({"name":"bob","expires_ms":1,"settings":limits});
    assert_eq!(
        gateway.admin("POST", "keys", expired).await.0,
        StatusCode::BAD_REQUEST
    );
    let page = gateway
        .client
        .get(format!("{}/admin", gateway.url))
        .send()
        .await
        .unwrap();
    assert!(header(&page, "content-security-policy").contains("default-src 'none'"));
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_never_exceed_the_budget() {
    // Each request reserves about 2,300 and costs 14, so the budget admits a few at a time.
    let gateway = Arc::new(
        Harness::start(
            json!({"requests_per_minute":10_000,"daily_budget_micros":10_000}),
            &[
                (
                    "main",
                    "openai",
                    "busy",
                    json!({"retries":1,"cooldown_seconds":0,"fallbacks":["backup"]}),
                ),
                ("backup", "openai", "good", json!({})),
            ],
        )
        .await,
    );
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..100 {
        let gateway = gateway.clone();
        tasks.spawn(async move { gateway.chat("main").await.status() });
    }
    let mut most = 0;
    let mut finished = 0;
    while finished < 100 {
        tokio::select! {
            Some(status) = tasks.join_next() => {
                finished += 1;
                let status = status.unwrap();
                assert!([200, 402, 529].contains(&status.as_u16()), "{status}");
            }
            _ = tokio::time::sleep(Duration::from_millis(1)) => {}
        }
        let totals = gateway.ledger.totals("app").unwrap();
        most = most.max(totals.spent_micros + totals.held_micros);
    }
    assert!(most <= 10_000, "{most}");
    assert_eq!(gateway.ledger.totals("app").unwrap().held_micros, 0);
}

#[test]
fn hosted_search_is_bounded_wherever_it_appears() {
    let config = config(|_| {}).unwrap();
    let prepare = |api, body: Value| provider::prepare_for(api, body, &priced(&config, "one"));
    let tool = json!({"type":"web_search"});
    for body in [
        json!({"input":"hi","tools":[tool]}),
        json!({"input":[{"type":"additional_tools","tools":[tool]}]}),
        json!({"input":[{"type":"tool_search_output","tools":[{"type":"namespace","tools":[tool]}]}]}),
    ] {
        let prepared = prepare(Api::Responses, body).unwrap();
        assert_eq!(prepared.demand.web_searches, 3);
        assert_eq!(prepared.body["max_tool_calls"], 3);
    }
    let unlimited = json!({"type":"web_search","return_token_budget":"unlimited"});
    assert!(prepare(Api::Responses, json!({"input":"hi","tools":[unlimited]})).is_err());

    let search = |commands: Value| prepare(Api::Search, json!({"commands":commands}));
    let prepared = search(json!({"search_query":[{"q":"a"},{"q":"b"}]})).unwrap();
    let prices = priced(&config, "one").prices;
    assert_eq!(prices.reserve(prepared.demand).unwrap(), 20_000);
    let open = search(json!({"open":[{"ref_id":"x"}]})).unwrap();
    assert_eq!(prices.reserve(open.demand).unwrap(), 0);
}

#[test]
fn budgets_reset_with_the_calendar_and_restarts_release_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.db");
    let ledger = Ledger::open(&path).unwrap();
    let config = config(|_| {}).unwrap();
    let route = &priced(&config, "one");
    let app = App {
        requests_per_minute: Some(100),
        daily_budget_micros: Some(100),
        monthly_budget_micros: Some(150),
        ..App::default()
    };
    let admit = |reserve| admit(&ledger, "a", &app, claim(route, reserve));
    let Admission::Accepted(grant) = admit(100) else {
        panic!("a fresh budget should admit")
    };
    assert!(matches!(admit(1), Admission::OverBudget(_, whose, _) if whose.contains("daily")));
    ledger.finish(completed(&grant, 90)).unwrap();
    assert_eq!(ledger.totals("a").unwrap().spent_micros, 90);

    // Move that spending to an earlier month.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("UPDATE gateway_spend SET day = day - 40", [])
        .unwrap();
    let totals = ledger.totals("a").unwrap();
    assert_eq!(
        (totals.spent_micros, totals.spent_this_month_micros),
        (90, 0)
    );
    assert!(matches!(admit(100), Admission::Accepted(_)));

    // A crash loses the usage, so the whole reservation is charged and nothing stays held.
    ledger.recover().unwrap();
    let totals = ledger.totals("a").unwrap();
    assert_eq!((totals.spent_today_micros, totals.held_micros), (100, 0));
}

#[test]
fn long_context_rates_cover_the_whole_request() {
    let config = config(|c| {
        c["routes"]["one"]["prices"]["long_context"] = json!({"above_input_tokens":1000,
            "input_micros_per_million":4_000_000,"output_micros_per_million":20_000_000});
    })
    .unwrap();
    let prices = priced(&config, "one").prices;
    let usage = |input| Usage {
        input,
        output: 100,
        ..Usage::default()
    };
    assert_eq!(prices.cost(usage(1000)).unwrap(), 3000);
    assert_eq!(prices.cost(usage(1001)).unwrap(), 6004);
    let demand = Demand {
        input_tokens: 1001,
        output_tokens: 100,
        cache: CacheWrites::Unspecified,
        web_searches: 0,
        media: Default::default(),
    };
    assert_eq!(prices.reserve(demand).unwrap(), 6004);
}

#[test]
fn a_summary_before_claudes_answer_is_held_too() {
    let route = priced(&config(|_| {}).unwrap(), "two");
    let held = |more: Value| {
        let mut body = json!({"max_tokens":100,"messages":[{"role":"user","content":"hi"}]});
        merge(&mut body, more);
        let prepared = provider::prepare_for(Api::Messages, body, &route);
        prepared.unwrap().demand
    };
    let edits = json!({"context_management":{"edits":[{"type":"compact_20260112"}]}});
    let with_summary = held(edits);
    assert_eq!(held(json!({})).output_tokens, 100);
    assert_eq!(with_summary.output_tokens, 200);
    assert_eq!(with_summary.media.tool_rounds, 1);
    // What a thread holds at Anthropic isn't visible here.
    let thread = held(json!({"thread":{"type":"continue"}}));
    assert_eq!(thread.input_tokens, 1_000_000);
}

#[test]
fn remote_listening_must_be_chosen() {
    assert!(config(|c| c["listen"] = json!("0.0.0.0:8787")).is_err());
    assert!(config(|c| {
        c["listen"] = json!("0.0.0.0:8787");
        c["allow_remote"] = json!(true);
    })
    .is_ok());
    // v0.4.0 accepted a config only with a lifetime budget; any one budget is enough now.
    assert!(config(|c| c["apps"]["app"]["budget_micros"] = Value::Null).is_err());
}

#[tokio::test]
async fn responses_and_embeddings_settle_and_refuse_unpriced_work() {
    let gateway = Harness::start(
        json!({"requests_per_minute":30}),
        &[
            ("main", "openai", "busy-elsewhere", json!({})),
            ("claude", "anthropic", "claude", json!({})),
        ],
    )
    .await;
    let send = |path: &str, body: Value| {
        gateway
            .client
            .post(format!("{}/v1/{path}", gateway.url))
            .bearer_auth("app-key")
            .json(&body)
            .send()
    };
    let last = || gateway.ledger.report(None, 1).unwrap().pop().unwrap();

    let body = json!({"model":"main","input":"hi","max_output_tokens":9_999,
        "tools":[{"type":"custom","name":"x"},{"type":"namespace","tools":[{"type":"function"}]}]});
    assert_eq!(
        send("responses", body).await.unwrap().status(),
        StatusCode::OK
    );
    // 8 input, 4 cached at the input rate, 8 writes at 1.25x and 3 output at $2.
    assert_eq!(last().cost_micros, Some(28));
    assert_eq!(gateway.calls.lock().unwrap()[0].2["max_output_tokens"], 100);

    for (input, event, outcome) in [
        ("hi", "event: response.completed", "completed"),
        ("fail", "event: response.failed", "provider_error"),
    ] {
        let response = send(
            "responses",
            json!({"model":"main","input":input,"stream":true}),
        )
        .await
        .unwrap();
        assert!(response.text().await.unwrap().contains(event));
        assert_eq!(
            (last().outcome.as_str(), last().cost_micros),
            (outcome, Some(28))
        );
    }

    let response = send("embeddings", json!({"model":"main","input":["a","b"]}))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(last().cost_micros, Some(8));

    let before = gateway.servers().len();
    for extra in [
        json!({"background":true}),
        json!({"tools":[{"type":"web_search"}]}),
        json!({"tools":[{"type":"shell"}]}),
        json!({"input":[{"type":"additional_tools","tools":[{"type":"code_interpreter"}]}]}),
        json!({"tools":[{"type":"namespace","tools":[{"type":"mcp"}]}]}),
        json!({"prompt_cache_options":{"ttl":"12h"}}),
        json!({"model":"claude","previous_response_id":"r"}),
    ] {
        let mut body = json!({"model":"main","input":"hi"});
        merge(&mut body, extra.clone());
        let status = send("responses", body).await.unwrap().status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
    }
    assert_eq!(gateway.servers().len(), before);

    // Stored context isn't visible here, so the whole window is reserved.
    let route = priced(&config(|_| {}).unwrap(), "one");
    let body = json!({"input":"hi","previous_response_id":"r"});
    let prepared = provider::prepare_for(Api::Responses, body, &route).unwrap();
    assert_eq!(prepared.demand.input_tokens, 1_000_000);
}

/// Asks for a reservation from outside an async runtime.
fn admit(ledger: &Ledger, name: &str, app: &App, claim: Claim) -> Admission {
    let caller = Caller {
        name: name.to_owned(),
        app: app.clone(),
        stored: false,
        tools: Default::default(),
        ..Caller::default()
    };
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(ledger.admit(&caller, claim))
        .unwrap()
}

fn completed(grant: &Grant, cost: i64) -> Finish {
    Finish {
        id: grant.id.clone(),
        outcome: "completed",
        usage: None,
        tokens: 0,
        cost,
        counts_for: grant.counts_for.clone(),
    }
}

fn claim(route: &Route, reserve: i64) -> Claim {
    Claim {
        retry_of: None,
        alias: "one".into(),
        served: route.settings().into(),
        reserve,
        record_shortfall: true,
        least: None,
    }
}

fn priced(config: &Config, name: &str) -> Route {
    List::shipped().resolve(&config.routes[name], 0).unwrap()
}

fn config(edit: impl FnOnce(&mut Value)) -> anyhow::Result<Config> {
    let route = |provider: &str| {
        json!({"provider":provider,"model":"m","key_env":"K","context_tokens":1_000_000,
            "max_output_tokens":1000,"prices":{"input_micros_per_million":2_000_000,"output_micros_per_million":10_000_000}})
    };
    let mut value = json!({"apps":{"app":{"key_env":"A","allowed_routes":["one","two"],
        "requests_per_minute":1,"budget_micros":1}},
        "routes":{"one":route("openai"),"two":route("anthropic")}});
    edit(&mut value);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), value.to_string()).unwrap();
    Config::read_with(file.path(), None, false)
}

#[test]
fn config_rejects_unsafe_or_dangling_routes() {
    // The same model may be served by two routes; the first listed answers to its name.
    let shared = config(|_| {}).unwrap();
    assert_eq!(
        shared.target(&shared.apps["app"], "m").unwrap().primary[0].0,
        "one"
    );
    assert!(config(|c| c["routes"]["one"]["base_url"] = json!("https://example.com/v1")).is_ok());
    assert!(config(|c| c["routes"]["one"]["base_url"] = json!("http://[::1]:9/v1")).is_ok());
    for url in [
        "http://example.com/v1",
        "https://user:pw@example.com",
        "file:///x",
        "nope",
    ] {
        assert!(
            config(|c| c["routes"]["one"]["base_url"] = json!(url)).is_err(),
            "{url}"
        );
    }
    // OpenAI's own API then gets OPENAI_API_KEY.
    assert!(config(|c| c["routes"]["one"]["key_env"] = Value::Null).is_ok());
    for fallbacks in [json!(["one"]), json!(["missing"]), json!(["two", "two"])] {
        assert!(config(|c| c["routes"]["one"]["fallbacks"] = fallbacks).is_err());
    }
    assert!(config(|c| {
        c["routes"]["one"]["fallbacks"] = json!(["two"]);
        c["apps"]["app"]["allowed_routes"] = json!(["one"]);
    })
    .is_err());
    assert!(
        config(|c| c["routes"]["one"]["prices"]["input_micros_per_million"] = json!(0)).is_err()
    );
}

#[test]
fn reservations_follow_the_prompt_size() {
    let config = config(|_| {}).unwrap();
    let (openai, claude) = (&priced(&config, "one"), &priced(&config, "two"));
    let chat = |content: Value, route| {
        provider::prepare(
            json!({"messages":[{"role":"user","content":content}]}),
            route,
        )
        .unwrap()
    };
    let short = chat(json!("hi"), claude);
    assert!(short.demand.input_tokens < 2_500);
    let long = "é".repeat(10_000);
    assert!(chat(json!(long), openai).demand.input_tokens > 20_000);

    let image = json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}},
        {"type":"text","text":"what is this?"}]);
    assert!((50_000..53_000).contains(&chat(image.clone(), openai).demand.input_tokens));
    let prepared = chat(image, claude);
    assert!((4_784..8_000).contains(&prepared.demand.input_tokens));
    assert_eq!(
        prepared.body["messages"][0]["content"][0],
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}})
    );

    let native = |body: Value| provider::prepare_messages(body, claude).unwrap();
    let pdf = native(
        json!({"max_tokens":10,"messages":[{"role":"user","content":[
        {"type":"document","source":{"type":"url","url":"https://example.com/a.pdf"}}]}]}),
    );
    assert_eq!(pdf.demand.input_tokens, 1_000_000);
    let cached = native(
        json!({"max_tokens":10,"messages":[{"role":"user","content":"hi"}],
        "system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}},
            {"type":"text","text":"b","cache_control":{"type":"ephemeral","ttl":"1h"}}]}),
    );
    assert_eq!(cached.demand.cache, CacheWrites::OneHour);
    assert_eq!(
        claude
            .prices
            .reserve(Demand {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cache: cached.demand.cache,
                web_searches: 0,
                media: Default::default(),
            })
            .unwrap(),
        4_000_000
    );
    let usage = Usage {
        cache_write_1h: 1_000_000,
        ..Usage::default()
    };
    assert_eq!(claude.prices.cost(usage).unwrap(), 4_000_000);
}

#[test]
fn chat_options_translate_to_claude() {
    let config = config(|_| {}).unwrap();
    let prepare = |extra: Value| {
        let mut body = json!({"messages":[{"role":"user","content":"hi"},
            {"role":"assistant","content":"yes","refusal":null,"annotations":[]},
            {"role":"user","content":"go on"}]});
        merge(&mut body, extra);
        provider::prepare(body, &priced(&config, "two"))
    };
    let body = prepare(json!({"reasoning_effort":"low","user":"u1","presence_penalty":0,
        "response_format":{"type":"json_schema","json_schema":{"name":"x","schema":{"type":"object"}}}}))
    .unwrap()
    .body;
    assert_eq!(
        body["output_config"],
        json!({"effort":"low","format":{"type":"json_schema","schema":{"type":"object"}}})
    );
    assert_eq!(body["metadata"]["user_id"], "u1");
    assert!(prepare(json!({"seed":1})).is_ok());
    let json = prepare(json!({"response_format":{"type":"json_object"}})).unwrap();
    assert!(super::provider::wants_only_json(&json.body));
}

#[test]
fn sampling_goes_only_to_claude_models_that_take_it() {
    for model in [
        "claude-haiku-4-5-20251001",
        "claude-sonnet-4-6",
        "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
        "claude-3-5-sonnet@20241022",
        "claude-opus-4-20250514",
        "anthropic/claude-opus-4.6",
        "MiniMax-M3",
    ] {
        assert!(provider::claude_takes_sampling(model), "{model}");
    }
    for model in [
        "claude-opus-4-7",
        "claude-haiku-5-5",
        "anthropic.claude-opus-4-8-v1:0",
        "anthropic/claude-opus-4.7",
        "claude-fable-5",
        "claude-sonnet-5@20260630",
        "claude-mythos-preview",
    ] {
        assert!(!provider::claude_takes_sampling(model), "{model}");
    }
}

#[test]
fn ledgers_from_v0_4_0_gain_the_new_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE gateway_requests (id TEXT PRIMARY KEY, started_ms INTEGER NOT NULL, app TEXT NOT NULL,
            route TEXT, provider TEXT, model TEXT, outcome TEXT NOT NULL, provider_status INTEGER,
            provider_request_id TEXT, reserved_micros INTEGER, cost_micros INTEGER, input_tokens INTEGER,
            cache_read_tokens INTEGER, cache_write_tokens INTEGER, output_tokens INTEGER);
         INSERT INTO gateway_requests VALUES ('a',1,'app','r','openai','m','completed',200,NULL,9,5,1,0,0,2);",
    )
    .unwrap();
    drop(conn);
    // Diagnosis is read-only and must work before the upgrade.
    assert_eq!(Ledger::diagnose(&path, None).unwrap().0.unwrap().id, "a");
    let ledger = Ledger::open(&path).unwrap();
    Ledger::open(&path).unwrap();
    let row = ledger.report(None, 1).unwrap().pop().unwrap();
    assert_eq!((row.usage.unwrap().output, row.retry_of), (2, None));
    assert_eq!(ledger.totals("app").unwrap().spent_micros, 5);
    // What was spent before counts for the kinds of limits that came later, too.
    let provider = vec![super::ledger::Scope::Provider("openai".to_owned())];
    assert_eq!(ledger.all_totals(provider).unwrap()[0].spent_micros, 5);
}

#[tokio::test]
async fn a_lost_request_is_charged_for_the_searches_it_was_allowed() {
    let priced = json!({"retries":0,"prices":{"input_micros_per_million":1_000_000,
        "output_micros_per_million":2_000_000,"web_search_micros_per_call":10_000}});
    let gateway = Harness::start(json!({}), &[("claude", "anthropic", "crash", priced)]).await;
    gateway
        .message(json!({"model":"claude","max_tokens":50,
            "tools":[{"type":"web_search_20260209","name":"web_search","max_uses":2}],
            "messages":[{"role":"user","content":"hi"}]}))
        .await;
    let row = gateway.ledger.report(None, 1).unwrap().pop().unwrap();
    assert_eq!(row.outcome, "interrupted_estimate");
    assert!(row.cost_micros.unwrap() > 20_000 + 60_000);
    assert!(row.cost_micros <= row.reserved_micros);
}

#[tokio::test]
async fn messages_are_required_and_stored_prompts_refused() {
    let gateway = Harness::start(
        json!({"requests_per_minute":9}),
        &[
            ("claude", "anthropic", "claude", json!({})),
            ("gpt", "openai", "good", json!({})),
        ],
    )
    .await;
    let post = |path: &'static str, body: Value| {
        gateway
            .client
            .post(format!("{}/v1/{path}", gateway.url))
            .bearer_auth("app-key")
            .json(&body)
            .send()
    };
    for (path, body) in [
        ("messages", json!({"model":"claude","max_tokens":10})),
        (
            "messages",
            json!({"model":"claude","max_tokens":10,"messages":[]}),
        ),
        ("chat/completions", json!({"model":"gpt"})),
        ("chat/completions", json!({"model":"claude"})),
        (
            "responses",
            json!({"model":"gpt","input":"hi","prompt":{"id":"p"}}),
        ),
        ("embeddings", json!({"model":"gpt"})),
    ] {
        let status = post(path, body.clone()).await.unwrap().status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body}");
    }
    assert!(gateway.servers().is_empty());
}

#[tokio::test]
async fn a_short_budget_moves_a_request_to_a_cheaper_route_in_its_pool() {
    let dear = json!({"prices":{"input_micros_per_million":900_000_000,
        "output_micros_per_million":900_000_000}});
    let gateway = Harness::start_with(
        json!({"pools":{"pool":{"routes":{"dear":1_000_000,"cheap":1}},
            "only":{"routes":{"dear":1},"fallbacks":["cheap"]}}}),
        json!({"requests_per_minute":9,"allowed_routes":["pool","only"]}),
        &[
            ("dear", "openai", "good", dear),
            ("cheap", "openai", "good", json!({})),
        ],
    )
    .await;
    let response = gateway.chat("pool").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-relayorb-route"), "cheap");
    // A fallback replaces a failing provider, not a short budget.
    let denied = gateway.chat("only").await;
    assert_eq!(denied.status(), StatusCode::PAYMENT_REQUIRED);
    assert_eq!(gateway.servers(), ["good"]);
    // Trying the expensive route first isn't recorded as a denial.
    assert_eq!(gateway.outcomes(), ["completed", "over_budget"]);
}

#[tokio::test]
async fn fallbacks_wait_for_a_failure_when_a_budget_is_short() {
    let dear = json!({"prices":{"input_micros_per_million":900_000_000,
        "output_micros_per_million":900_000_000}});
    let gateway = Harness::start_with(
        json!({"pools":{"pool":{"routes":{"dear":1,"down":1},"fallbacks":["spare"]}}}),
        json!({"requests_per_minute":9,"allowed_routes":["pool"]}),
        &[
            ("dear", "openai", "good", dear),
            ("down", "openai", "offline", json!({"retries":0})),
            ("spare", "openai", "good", json!({})),
        ],
    )
    .await;
    // The second request finds `down` cooling, so it is ordered after the fallback.
    for _ in 0..2 {
        let response = gateway.chat("pool").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, "x-relayorb-route"), "spare");
    }
    assert!(!gateway.outcomes().contains(&"over_budget".to_owned()));
}

#[tokio::test]
async fn a_cooling_route_is_tried_when_its_fallback_costs_too_much() {
    let dear = json!({"prices":{"input_micros_per_million":900_000_000,
        "output_micros_per_million":900_000_000}});
    let gateway = Harness::start(
        json!({"requests_per_minute":9}),
        &[
            (
                "main",
                "openai",
                "flaky",
                json!({"retries":0,"fallbacks":["dear"]}),
            ),
            ("dear", "openai", "good", dear),
        ],
    )
    .await;
    assert!(!gateway.chat("main").await.status().is_success());
    let response = gateway.chat("main").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-relayorb-route"), "main");
}

#[tokio::test]
async fn concurrent_pool_requests_share_what_is_left() {
    // Room for one expensive reservation and several cheap ones.
    let dear = json!({"prices":{"input_micros_per_million":300_000_000,
        "output_micros_per_million":2_000_000}});
    let gateway = Harness::start_with(
        json!({"pools":{"pool":{"routes":{"dear":1_000_000,"cheap":1}}}}),
        json!({"requests_per_minute":99,"allowed_routes":["pool"]}),
        &[
            ("dear", "openai", "good", dear),
            ("cheap", "openai", "good", json!({})),
        ],
    )
    .await;
    let replies = futures_util::future::join_all((0..20).map(|_| gateway.chat("pool"))).await;
    assert!(replies.iter().all(|reply| reply.status() == StatusCode::OK));
}

#[tokio::test]
async fn answers_without_usage_are_still_cached() {
    let gateway = Harness::start(
        json!({"requests_per_minute":9,"cache_ttl_seconds":60}),
        &[("quiet", "openai", "quiet", json!({}))],
    )
    .await;
    gateway.chat("quiet").await;
    let again = gateway.chat("quiet").await;
    assert_eq!(header(&again, "x-relayorb-cache"), "hit");
}

#[tokio::test]
async fn unusable_answers_are_not_cached() {
    let gateway = Harness::start(
        json!({"requests_per_minute":9,"cache_ttl_seconds":60}),
        &[
            ("odd", "openai", "odd", json!({})),
            ("empty", "openai", "empty", json!({})),
        ],
    )
    .await;
    for model in ["odd", "odd", "empty", "empty"] {
        let response = gateway.chat(model).await;
        assert!(!response.headers().contains_key("x-relayorb-cache"));
    }
    assert_eq!(gateway.servers().len(), 4);
}

#[test]
fn free_requests_fit_an_overdrawn_budget_and_denials_list_every_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = test_path(dir.path());
    let ledger = Ledger::open(&path).unwrap();
    let config = config(|_| {}).unwrap();
    let route = &priced(&config, "one");
    let app = |daily: i64| -> App {
        serde_json::from_value(json!({"allowed_routes":["r"],"requests_per_minute":9,
            "daily_budget_micros":daily,"monthly_budget_micros":500}))
        .unwrap()
    };
    let admit = |daily, reserve| admit(&ledger, "app", &app(daily), claim(route, reserve));
    let Admission::Accepted(grant) = admit(400, 100) else {
        panic!("fits")
    };
    ledger.finish(completed(&grant, 100)).unwrap();
    // The daily budget is now below what was spent.
    assert!(matches!(admit(50, 0), Admission::Accepted(_)));
    let Admission::OverBudget(id, whose, _) = admit(50, 1) else {
        panic!("over the daily budget")
    };
    assert!(
        whose.starts_with("This key's remaining daily budget"),
        "{whose}"
    );
    assert!(
        whose.contains("up to $0.000001, and $0.00 of $0.00005 is left."),
        "{whose}"
    );
    let receipt = Ledger::admission_receipt(&path, None, Some(&id)).unwrap();
    let receipt: Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["period"], "daily");
    assert_eq!(
        receipt["other_budgets"],
        json!([{"period":"monthly","budget_micros":"500","spent_micros":"100"}])
    );
}

#[test]
fn a_key_never_reaches_a_fallback_it_is_not_allowed() {
    let config = config(|value| {
        value["routes"]["one"]["fallbacks"] = json!(["two"]);
    })
    .unwrap();
    let fallbacks = |allowed: Value| {
        let app: App = serde_json::from_value(json!({"allowed_routes":allowed,
            "requests_per_minute":1,"budget_micros":1}))
        .unwrap();
        config.target(&app, "one").unwrap().fallbacks.len()
    };
    assert_eq!(fallbacks(json!(["one"])), 0);
    assert_eq!(fallbacks(json!(["one", "two"])), 1);
}

#[test]
fn a_pool_grants_its_routes_and_fallbacks_only_through_the_pool() {
    let config = config(|value| {
        value["pools"] = json!({"fast":{"routes":{"one":1},"fallbacks":["two"]}});
    })
    .unwrap();
    let app: App = serde_json::from_value(json!({"allowed_routes":["fast"],
        "requests_per_minute":1,"budget_micros":1}))
    .unwrap();
    assert_eq!(config.target(&app, "fast").unwrap().fallbacks, ["two"]);
    assert!(config.target(&app, "one").is_none());
    assert!(config.target(&app, "two").is_none());
}

#[tokio::test]
async fn requests_wait_for_budget_that_others_hold() {
    // The server is slow enough that all ask at once, and each hold needs the whole budget.
    let gateway = Harness::start(
        json!({"budget_micros":3_000,"requests_per_minute":100}),
        &[("main", "openai", "brief", json!({}))],
    )
    .await;
    let all = futures_util::future::join_all((0..5).map(|_| gateway.chat("main"))).await;
    for response in all {
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(gateway.outcomes(), ["completed"; 5]);
    // What was really spent doesn't come back, so nobody waits for it.
    let spend = |db: &mut super::db::Db| {
        let day = "UPDATE gateway_usage SET cost_micros=2900";
        db.execute(day, Default::default())
    };
    if gateway.ledger.write(spend).is_ok() {
        let began = std::time::Instant::now();
        assert_eq!(gateway.chat("main").await.status(), 402);
        assert!(began.elapsed() < Duration::from_millis(400));
    }
}

#[tokio::test]
async fn clients_can_see_only_the_names_in_the_config() {
    let gateway = Harness::start_with(
        json!({"own_model_names":true,"pools":{"chat":{"routes":{"chat-1":1}}}}),
        json!({"allowed_routes":["*"],"requests_per_minute":9}),
        &[
            ("chat-1", "openai", "good", json!({"model":"real-name"})),
            (
                "claude",
                "anthropic",
                "claude",
                json!({"model":"claude-real"}),
            ),
        ],
    )
    .await;
    let url = format!("{}/v1/models", gateway.url);
    let list = gateway.client.get(url).bearer_auth("app-key");
    let list: Value = list.send().await.unwrap().json().await.unwrap();
    let names = list["data"].as_array().unwrap().iter();
    let names: Vec<&str> = names.map(|model| model["id"].as_str().unwrap()).collect();
    assert_eq!(names, ["chat", "claude"]);
    for name in names {
        let answer: Value = gateway.chat(name).await.json().await.unwrap();
        assert_eq!(answer["model"], name);
    }
    let body = json!({"model":"claude","stream":true,"messages":[{"role":"user","content":"x"}]});
    let request = |path: &str, body: &Value| {
        let url = format!("{}/v1/{path}", gateway.url);
        gateway
            .client
            .post(url)
            .bearer_auth("app-key")
            .json(body)
            .send()
    };
    let text = request("chat/completions", &body)
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains(r#""model":"claude""#) && !text.contains("claude-real"),
        "{text}"
    );
    let mut body = body;
    body["max_tokens"] = json!(9);
    let text = request("messages", &body)
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains(r#""model":"claude""#) && !text.contains("claude-real"),
        "{text}"
    );
}

#[test]
fn a_pool_that_a_key_may_not_use_is_not_replaced_by_a_model_of_that_name() {
    let config = config(|c| {
        c["pools"] = json!({"m":{"routes":{"two":1}}});
    })
    .unwrap();
    assert!(config.target(&config.apps["app"], "m").is_none());
}

#[test]
fn older_claude_models_think_within_a_budget() {
    let config = config(|c| {
        c["routes"]["two"]["model"] = json!("claude-haiku-4-5");
        c["routes"]["two"]["max_output_tokens"] = json!(8_000);
    })
    .unwrap();
    let route = priced(&config, "two");
    let prepare = |extra: Value| {
        let mut body = json!({"messages":[{"role":"user","content":"hi"}],"temperature":0.2});
        merge(&mut body, extra);
        provider::prepare(body, &route).unwrap().body
    };
    let body = prepare(json!({"reasoning_effort":"medium"}));
    assert_eq!(
        body["thinking"],
        json!({"type":"enabled","budget_tokens":2_048})
    );
    assert!(body["output_config"].is_null() && body["temperature"].is_null());
    // The answer keeps a part of a small limit, and a very small one leaves no room to think.
    let body = prepare(json!({"reasoning_effort":"high","max_tokens":3_000}));
    assert_eq!(body["thinking"]["budget_tokens"], 1_976);
    let body = prepare(json!({"reasoning_effort":"high","max_tokens":500}));
    assert!(body["thinking"].is_null() && body["temperature"] == 0.2);
    let own = json!({"type":"enabled","budget_tokens":1_500});
    assert_eq!(prepare(json!({"thinking":own}))["thinking"], own);
    let after_a_tool = json!([{"role":"user","content":"hi"},
        {"role":"assistant","tool_calls":[{"id":"t","type":"function",
            "function":{"name":"now","arguments":""}}]},
        {"role":"tool","tool_call_id":"t","content":"noon"}]);
    let body = prepare(json!({"reasoning_effort":"low","messages":after_a_tool}));
    assert!(body["thinking"].is_null());
    // A call without arguments can come as an empty text.
    assert_eq!(body["messages"][1]["content"][0]["input"], json!({}));
    assert!(prepare(json!({"reasoning_effort":"none"}))["thinking"].is_null());
}

#[test]
fn claude_answers_in_json_and_thinks_in_its_own_place() {
    let message = json!({"id":"m","model":"c","stop_reason":"end_turn","content":[
        {"type":"thinking","thinking":"hm"},
        {"type":"text","text":"Here:\n```json\n{\"a\": \"}\\\"{\", \"b\": [1]}\n```\nDone."}]});
    let answer = provider::claude_completion(&message, None, true).unwrap();
    let said = &answer["choices"][0]["message"];
    assert_eq!(said["content"], "{\"a\": \"}\\\"{\", \"b\": [1]}");
    assert_eq!(said["reasoning_content"], "hm");

    let read = |parts: &[&str]| {
        let (wire, now) = (super::config::Wire::Anthropic, std::time::Instant::now());
        let mut stream = provider::Stream::new(wire, Api::Chat, false, now, true).only_json(true);
        let deltas = parts.iter().map(|text| {
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}})
        });
        let end = json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
            "usage":{"output_tokens":1}});
        let mut out = String::new();
        for event in deltas.chain([end]) {
            let Ok(provider::Step::Data(events)) = stream.read(event.to_string()) else {
                panic!("unexpected end")
            };
            for event in events {
                let event: Value = serde_json::from_str(&event).unwrap();
                out += event["choices"][0]["delta"]["content"]
                    .as_str()
                    .unwrap_or_default();
            }
        }
        out
    };
    assert_eq!(
        read(&["```js", "on\n{\"a\":", " \"x\\", "\"}\"}", "\n```"]),
        "{\"a\": \"x\\\"}\"}"
    );
    // A refusal isn't swallowed.
    assert_eq!(read(&["I can't ", "do that."]), "I can't do that.");
}

#[test]
fn metadata_goes_along_only_with_answers_that_are_kept() {
    let config = config(|c| {
        c["routes"]["one"]
            .as_object_mut()
            .unwrap()
            .remove("base_url");
    })
    .unwrap();
    let prepare = |store: Value| {
        let body = json!({"messages":[{"role":"user","content":"hi"}],
            "metadata":{"trace_id":"abc"},"store":store,"max_tokens":5_000});
        provider::prepare(body, &priced(&config, "one"))
            .unwrap()
            .body
    };
    assert!(prepare(json!(false))["metadata"].is_null());
    let kept = prepare(json!(true));
    assert_eq!(kept["metadata"]["trace_id"], "abc");
    // More than the route gives ends with a cut-off answer, not with a refusal.
    assert_eq!(kept["max_completion_tokens"], 1_000);
}

#[tokio::test]
async fn a_short_budget_gives_a_shorter_answer_when_nobody_asked_for_a_long_one() {
    // The most that the route allows would cost ten times the budget.
    let gateway = Harness::start(
        json!({"budget_micros":20_000,"requests_per_minute":100}),
        &[(
            "main",
            "openai",
            "good",
            json!({"max_output_tokens":100_000}),
        )],
    )
    .await;
    assert_eq!(gateway.chat("main").await.status(), StatusCode::OK);
    let body = json!({"model":"main","max_completion_tokens":100_000,
        "messages":[{"role":"user","content":"hi"}]});
    let url = format!("{}/v1/chat/completions", gateway.url);
    let sent = gateway.client.post(url).bearer_auth("app-key").json(&body);
    assert_eq!(
        sent.send().await.unwrap().status(),
        StatusCode::PAYMENT_REQUIRED
    );
    let request = || gateway.ledger.report(None, 5).unwrap().pop().unwrap();
    assert!(request().reserved_micros.unwrap() <= 20_000);
}

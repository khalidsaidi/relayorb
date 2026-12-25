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
    config::{digest, Api, CacheWrites, Config, Usage},
    http::Gateway,
    ledger::Ledger,
    provider,
};

type Calls = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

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
        "good" => Json(chat).into_response(),
        "busy" => overloaded.into_response(),
        "flaky" if seen == 1 => overloaded.into_response(),
        "flaky" => Json(chat).into_response(),
        "slow" => (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "3600")],
            Json(json!({"error":{"message":"later"}})),
        )
            .into_response(),
        "crash" => (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response(),
        "denied" => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":{"message":"bad key"}})),
        )
            .into_response(),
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
            let prompt = body["messages"][0]["content"].as_str().unwrap();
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

struct Harness {
    url: String,
    calls: Calls,
    ledger: Ledger,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// Routes map an alias to (provider, upstream server, extra settings).
    async fn start(app: Value, routes: &[(&str, &str, &str, Value)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("gateway.db")).unwrap();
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
        );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, gateway.router()).await });
        Self {
            url,
            calls,
            ledger,
            client: reqwest::Client::new(),
            _dir: dir,
        }
    }

    async fn chat(&self, model: &str) -> reqwest::Response {
        self.client
            .post(format!("{}/v1/chat/completions", self.url))
            .bearer_auth("app-key")
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap()
    }

    async fn message(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/v1/messages?beta=true", self.url))
            .header("x-api-key", "app-key")
            .header("anthropic-beta", "some-beta")
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    fn servers(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(path, ..)| path.split('/').next().unwrap().to_owned())
            .collect()
    }

    fn outcomes(&self) -> Vec<String> {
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

    // A bad provider key is a configuration problem. Falling back would hide it.
    let response = gateway.chat("denied").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(gateway.servers().last().unwrap(), "denied");
}

#[tokio::test]
async fn an_attempt_with_unknown_cost_keeps_its_hold_and_limits_the_retry() {
    // Enough for one reservation but not two.
    let gateway = Harness::start(
        json!({"budget_micros":3_000}),
        &[
            ("main", "openai", "crash", json!({"fallbacks":["backup"]})),
            ("backup", "openai", "good", json!({})),
        ],
    )
    .await;
    let response = gateway.chat("main").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(gateway.servers(), ["crash"]);
    assert_eq!(
        gateway.outcomes(),
        ["unresolved", "over_budget", "over_budget"]
    );
    assert!(gateway.ledger.totals("app").unwrap().held_micros <= 3_000);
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
async fn native_messages_pass_through_and_settle() {
    let gateway = Harness::start(
        json!({"requests_per_minute":20}),
        &[
            ("claude", "anthropic", "claude", json!({})),
            ("other", "openai", "good", json!({})),
        ],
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
    let mut rejected = vec![ask("hi", false); 4];
    rejected[0]["model"] = json!("other");
    rejected[1]["thinking"] = json!({"type":"enabled","budget_tokens":100});
    rejected[1]["max_tokens"] = json!(101);
    rejected[2]["speed"] = json!("fast");
    rejected[3]["tools"] = json!([{"type":"web_search_20260209","name":"web_search"}]);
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
async fn cancelling_a_claude_stream_settles_only_what_can_be_estimated() {
    let gateway = Harness::start(json!({}), &[("claude", "anthropic", "claude", json!({}))]).await;
    for (prompt, wanted, output) in [
        ("hang", "interrupted_estimate", Some(5)),
        ("hang thinking", "unresolved", None),
    ] {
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
        assert_eq!(row.outcome, wanted);
        assert_eq!(row.usage.map(|usage| usage.output), output);
    }
}

#[tokio::test]
async fn responses_and_embeddings_settle_and_refuse_unpriced_work() {
    let gateway = Harness::start(
        json!({"requests_per_minute":30}),
        &[
            (
                "main",
                "openai",
                "busy-elsewhere",
                json!({"fallbacks":["claude"]}),
            ),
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
        json!({"tools":[{"type":"namespace","tools":[{"type":"mcp"}]}]}),
        json!({"prompt_cache_options":{"ttl":"12h"}}),
        json!({"model":"claude"}),
    ] {
        let mut body = json!({"model":"main","input":"hi"});
        merge(&mut body, extra.clone());
        let status = send("responses", body).await.unwrap().status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
    }
    assert_eq!(gateway.servers().len(), before);

    // Stored context isn't visible here, so the whole window is reserved.
    let route = config(|_| {}).unwrap().routes["one"].clone();
    let body = json!({"input":"hi","previous_response_id":"r"});
    let prepared = provider::prepare_for(Api::Responses, body, &route).unwrap();
    assert_eq!(prepared.input_ceiling, 1_000_000);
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
    Config::read(file.path())
}

#[test]
fn config_rejects_unsafe_or_dangling_routes() {
    // The same model may be served by two routes; the first listed answers to its name.
    let shared = config(|_| {}).unwrap();
    assert_eq!(shared.route(&shared.apps["app"], "m").unwrap().0, "one");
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
    assert!(config(|c| c["routes"]["one"]["key_env"] = Value::Null).is_err());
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
    let (openai, claude) = (&config.routes["one"], &config.routes["two"]);
    let chat = |content: Value, route| {
        provider::prepare(
            json!({"messages":[{"role":"user","content":content}]}),
            route,
        )
        .unwrap()
    };
    let short = chat(json!("hi"), claude);
    assert!(short.input_ceiling < 2_500);
    let long = "é".repeat(10_000);
    assert!(chat(json!(long), openai).input_ceiling > 20_000);

    let image = json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}},
        {"type":"text","text":"what is this?"}]);
    assert_eq!(chat(image.clone(), openai).input_ceiling, 1_000_000);
    let prepared = chat(image, claude);
    assert!((4_784..8_000).contains(&prepared.input_ceiling));
    assert_eq!(
        prepared.body["messages"][0]["content"][0],
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}})
    );

    let native = |body: Value| provider::prepare_messages(body, claude).unwrap();
    let pdf = native(
        json!({"max_tokens":10,"messages":[{"role":"user","content":[
        {"type":"document","source":{"type":"url","url":"https://example.com/a.pdf"}}]}]}),
    );
    assert_eq!(pdf.input_ceiling, 1_000_000);
    let cached = native(
        json!({"max_tokens":10,"messages":[{"role":"user","content":"hi"}],
        "system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}},
            {"type":"text","text":"b","cache_control":{"type":"ephemeral","ttl":"1h"}}]}),
    );
    assert_eq!(cached.cache, CacheWrites::OneHour);
    assert_eq!(
        claude.prices.reserve(1_000_000, 0, cached.cache).unwrap(),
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
        provider::prepare(body, &config.routes["two"])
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
    assert!(prepare(json!({"seed":1})).is_err());
    assert!(prepare(json!({"response_format":{"type":"json_object"}})).is_err());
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
}

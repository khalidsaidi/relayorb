//! Health addresses and checks of models.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::routing_tests::Harness;

async fn start(extra: Value) -> Harness {
    Harness::start_with(
        extra,
        json!({}),
        &[
            ("main", "openai", "good", json!({})),
            ("claude", "anthropic", "claude", json!({})),
            ("broken", "openai", "denied", json!({})),
            ("down", "openai", "offline", json!({})),
            (
                "vectors",
                "openai",
                "good",
                json!({"max_output_tokens":null,"prices":{"input_micros_per_million":1_000_000}}),
            ),
        ],
    )
    .await
}

async fn get(gateway: &Harness, path: &str, key: Option<&str>) -> (StatusCode, String) {
    let mut request = gateway.client.get(format!("{}{path}", gateway.url));
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

fn named<'a>(report: &'a Value, list: &str, name: &str) -> &'a Value {
    let all = report[list].as_array().unwrap();
    all.iter().find(|row| row["name"] == name).unwrap()
}

#[tokio::test]
async fn probes_need_no_key_and_look_at_the_ledger() {
    let gateway = start(json!({})).await;
    for path in ["", "/live", "/liveliness", "/liveness"] {
        let answer = get(&gateway, &format!("/health{path}"), None).await;
        assert_eq!(answer, (StatusCode::OK, "ok".to_owned()));
    }
    for path in ["ready", "readiness"] {
        let (status, text) = get(&gateway, &format!("/health/{path}"), None).await;
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (&body["status"], &body["db"]),
            (&json!("ready"), &json!("connected"))
        );
    }
}

#[tokio::test]
async fn checks_find_what_works_and_pay_from_their_own_budget() {
    let gateway = start(json!({})).await;
    let (status, report) = gateway.admin("POST", "health", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    for name in ["main", "claude", "vectors"] {
        let route = named(&report, "routes", name);
        assert_eq!(route["working"], true, "{route}");
        assert_eq!(route["cooling"], false);
    }
    let broken = named(&report, "routes", "broken");
    assert_eq!(broken["working"], false);
    assert_eq!(broken["message"], "401: bad key");
    let down = named(&report, "routes", "down");
    assert_eq!(
        (&down["working"], &down["cooling"]),
        (&json!(false), &json!(true))
    );

    // One token is enough to know.
    let calls = gateway.calls.lock().unwrap().clone();
    let claude = calls.iter().find(|(path, ..)| path.contains("claude"));
    assert_eq!(claude.unwrap().2["max_tokens"], 1);

    // The app that uses the gateway pays nothing.
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, 0);
    assert!(
        gateway
            .ledger
            .totals(super::health::KEY)
            .unwrap()
            .spent_micros
            > 0
    );

    let (status, text) = get(&gateway, "/health/models", Some("app-key")).await;
    assert_eq!(status, StatusCode::OK);
    let seen: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(named(&seen, "models", "broken")["working"], false);
    assert!(!text.contains("bad key"));
    let stranger = get(&gateway, "/health/models", None).await;
    assert_eq!(stranger.0, StatusCode::UNAUTHORIZED);

    let unknown = gateway
        .admin("POST", "health", json!({"routes":["nope"]}))
        .await;
    assert_eq!(unknown.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn checks_stop_at_their_budget() {
    let gateway = start(json!({"health_checks":{"daily_budget_micros":1,"routes":["main"]}})).await;
    let (_, report) = gateway.admin("POST", "health", json!({})).await;
    assert_eq!(report["routes"].as_array().unwrap().len(), 1);
    let main = named(&report, "routes", "main");
    assert_eq!(main["working"], Value::Null);
    assert!(main["message"].as_str().unwrap().contains("budget"));
    assert!(gateway.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_check_sends_requests_elsewhere_first() {
    let extra = json!({"pools":{"both":{"routes":{"broken":1000},"fallbacks":["main"]}}});
    let gateway = Harness::start_with(
        extra,
        json!({"allowed_routes":["both"]}),
        &[
            ("main", "openai", "good", json!({})),
            ("broken", "openai", "denied", json!({})),
        ],
    )
    .await;
    gateway.admin("POST", "health", json!({})).await;
    let answer = gateway.chat("both").await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.headers()["x-relayorb-route"], "main");
}

#[tokio::test]
async fn each_kind_of_model_gets_a_request_that_it_can_answer() {
    // This one also takes files.
    let calls = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
    let seen = calls.clone();
    let answer = move |request: axum::extract::Request| async move {
        let path = request.uri().path().to_owned();
        let body = axum::body::to_bytes(request.into_body(), 1_000_000).await;
        seen.lock()
            .unwrap()
            .push((path.clone(), body.unwrap().to_vec()));
        let message = json!({"role":"assistant","content":"ok"});
        axum::Json(
            json!({"text":"","data":[],"results":[],"choices":[{"message":message}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
        )
    };
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", socket.local_addr().unwrap());
    let provider = axum::Router::new().fallback(answer);
    tokio::spawn(async move { axum::serve(socket, provider).await });

    let media = |media: Value| json!({"max_output_tokens":null,"prices":{"media":media}});
    let text = |media: Value| {
        json!({"max_output_tokens":2000,"prices":{"input_micros_per_million":1_000_000,
            "output_micros_per_million":1_000_000,"media":media}})
    };
    let mut hears = text(json!({"audio_input_micros_per_million":3_000_000}));
    hears["model"] = json!("gpt-4o-mini-transcribe");
    let mut live = text(json!({"audio_input_micros_per_million":3_000_000,
        "audio_output_micros_per_million":3_000_000}));
    live["model"] = json!("gpt-realtime-2");
    let mut embeds = text(Value::Null);
    embeds["model"] = json!("text-embedding-3-small");
    embeds["max_output_tokens"] = json!(1);
    let hour = media(json!({"audio_micros_per_hour":360_000}));
    let letters = media(json!({"characters_micros_per_million":15_000_000}));
    let image = media(json!({"micros_per_image":{"any":40_000}}));
    let rerank = media(json!({"rerank_micros_per_search":2_000}));
    let sees = text(json!({"audio_input_micros_per_million":3_000_000}));
    let mut routes = [
        ("hears", "openai", "good", hears),
        ("live", "openai", "good", live),
        ("embeds", "openai", "good", embeds),
        ("hour", "openai", "good", hour),
        ("letters", "openai", "good", letters),
        ("image", "openai", "good", image),
        ("rerank", "openai", "good", rerank),
        ("sees", "openai", "good", sees),
    ];
    for route in &mut routes {
        route.3["base_url"] = json!(base);
    }
    let gateway = Harness::start_with(json!({}), json!({}), &routes).await;
    let (status, report) = gateway.admin("POST", "health", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    for name in ["hears", "embeds", "hour", "letters", "rerank", "sees"] {
        let route = named(&report, "routes", name);
        assert_eq!(route["working"], true, "{route}");
    }
    for (name, why) in [("live", "realtime"), ("image", "image")] {
        let route = named(&report, "routes", name);
        assert_eq!(route["working"], Value::Null, "{route}");
        assert!(route["message"].as_str().unwrap().contains(why), "{route}");
    }
    let asked = json!({"routes":["image"]});
    let (_, report) = gateway.admin("POST", "health", asked).await;
    assert_eq!(
        named(&report, "routes", "image")["working"],
        true,
        "{report}"
    );
    let calls = calls.lock().unwrap().clone();
    let count = |end: &str| {
        calls
            .iter()
            .filter(|(path, ..)| path.ends_with(end))
            .count()
    };
    assert_eq!(count("audio/transcriptions"), 2);
    assert_eq!(count("audio/speech"), 1);
    assert_eq!(count("embeddings"), 1);
    assert_eq!(count("rerank"), 1);
    assert_eq!(count("chat/completions"), 1);
    assert_eq!(count("images/generations"), 1);
    assert_eq!(calls.len(), 7);
    let heard = calls
        .iter()
        .find(|(path, _)| path.ends_with("transcriptions"));
    assert!(heard.unwrap().1.len() > 32_000);
}

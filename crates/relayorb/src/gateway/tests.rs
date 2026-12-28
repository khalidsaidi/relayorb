use axum::{
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{sse::Event, IntoResponse, Response, Sse},
    routing::post,
    Json, Router,
};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::IntoFuture,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{mpsc, Notify};
use tokio_stream::wrappers::ReceiverStream;

use super::{
    config::{digest, App, Config, Usage},
    http::Gateway,
    ledger::{test_path, Ledger},
};

#[derive(Default)]
struct Upstream {
    calls: AtomicUsize,
    release: Notify,
}

async fn mock(
    State(mock): State<Arc<Upstream>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    mock.calls.fetch_add(1, Ordering::Relaxed);
    let claude = provider == "anthropic";
    if claude {
        assert_eq!(headers["x-api-key"], "claude-test-key");
        assert_eq!(body["model"], "claude-test-model");
        assert_eq!(body["max_tokens"], 10);
    } else {
        assert_eq!(headers["authorization"], "Bearer openai-test-key");
        assert_eq!(body["model"], "openai-test-model");
        assert_eq!(body["max_completion_tokens"], 10);
    }
    let prompt = if claude {
        body["messages"][0]["content"][0]["text"].as_str()
    } else {
        body["messages"][0]["content"].as_str()
    };
    if prompt == Some("reject") {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":{"message":"provider rejected the request"}})),
        )
            .into_response();
    }

    let openai_usage = json!({"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":4}});
    if body["stream"] != true {
        if claude {
            return Json(json!({"id":"claude-native","model":"claude-test-model",
                "content":[{"type":"text","text":"Hello from Claude"}],"stop_reason":"end_turn",
                "usage":{"input_tokens":5,"cache_read_input_tokens":4,"cache_creation_input_tokens":3,"output_tokens":8}
            })).into_response();
        }
        return Json(json!({"id":"openai-native","model":"openai-test-model","usage":openai_usage,"choices":[{"message":{"role":"assistant","content":"Hello from OpenAI"}}]})).into_response();
    }

    let (send, receive) = mpsc::channel::<Result<Event, std::convert::Infallible>>(4);
    let hold = prompt == Some("hold");
    let interrupt = prompt == Some("interrupt");
    let omit_stop = prompt == Some("omit stop");
    tokio::spawn(async move {
        if claude {
            for event in [
                json!({"type":"message_start","message":{"id":"claude-native","model":"claude-test-model",
                    "usage":{"input_tokens":5,"cache_read_input_tokens":4,"cache_creation_input_tokens":3,"output_tokens":1}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello from Claude"}}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}),
            ] {
                send.send(Ok(Event::default().data(event.to_string())))
                    .await
                    .unwrap();
            }
            if !omit_stop {
                send.send(Ok(
                    Event::default().data(json!({"type":"message_stop"}).to_string())
                ))
                .await
                .unwrap();
            }
        } else {
            assert_eq!(body["stream_options"]["include_usage"], true);
            send.send(Ok(Event::default().data(
                json!({"choices":[{"delta":{"content":"First token"}}]}).to_string(),
            )))
            .await
            .unwrap();
            if interrupt {
                return;
            }
            if hold {
                mock.release.notified().await;
            }
            send.send(Ok(
                Event::default().data(json!({"choices":[],"usage":openai_usage}).to_string())
            ))
            .await
            .unwrap();
            send.send(Ok(Event::default().data("[DONE]")))
                .await
                .unwrap();
        }
    });
    Sse::new(ReceiverStream::new(receive)).into_response()
}

fn route(provider: &str, model: &str) -> Value {
    json!({"provider":provider,"model":model,"key_env":provider,"retries":0,
        "context_tokens":100,"max_output_tokens":10,
        "prices":{"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000,
            "cache_read_micros_per_million":500_000,"cache_write_micros_per_million":2_000_000}})
}

async fn listener() -> (tokio::net::TcpListener, String) {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    (socket, url)
}

#[tokio::test]
async fn gateway_routes_streams_and_accounts_for_spend_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let path = test_path(dir.path());
    let ledger = Ledger::open(&path).unwrap();
    let mock_state = Arc::new(Upstream::default());
    let (mock_socket, mock_url) = listener().await;
    let mock_server = tokio::spawn(
        axum::serve(
            mock_socket,
            Router::new()
                .route("/{provider}", post(mock))
                .with_state(mock_state.clone()),
        )
        .into_future(),
    );
    let apps: BTreeMap<_, _> = [
        ("burst", vec!["fast"], 10, 250),
        ("limited", vec!["fast"], 1, 1000),
        ("client", vec!["fast", "claude"], 20, 1000),
    ]
    .into_iter()
    .map(|(name, aliases, rate, budget)| {
        (
            name.to_owned(),
            App {
                key_env: Some(name.to_owned()),
                allowed_routes: aliases.into_iter().map(str::to_owned).collect(),
                requests_per_minute: Some(rate),
                budget_micros: Some(budget),
                ..App::default()
            },
        )
    })
    .collect();
    let keys = apps
        .keys()
        .map(|name| (name.clone(), digest(name)))
        .collect();
    let (gateway_socket, url) = listener().await;
    let mut gateway = Gateway::for_test(
        Config {
            apps,
            ..serde_json::from_value(json!({"routes":{
                "fast":route("openai", "openai-test-model"),
                "claude":route("anthropic", "claude-test-model"),
            }}))
            .unwrap()
        },
        ledger.clone(),
        keys,
        [
            ("openai".into(), HeaderValue::from_static("openai-test-key")),
            (
                "anthropic".into(),
                HeaderValue::from_static("claude-test-key"),
            ),
        ]
        .into_iter()
        .collect(),
    );
    gateway.endpoints = Some(
        [
            ("openai", format!("{mock_url}/openai")),
            ("anthropic", format!("{mock_url}/anthropic")),
        ]
        .into_iter()
        .collect(),
    );
    let gateway_server = tokio::spawn(axum::serve(gateway_socket, gateway.router()).into_future());
    let client = reqwest::Client::new();
    let request = |key: &str, model: &str, prompt: &str, stream: bool| {
        client.post(format!("{url}/v1/chat/completions")).bearer_auth(key).json(
            &json!({"model":model,"messages":[{"role":"user","content":prompt}],"stream":stream}),
        )
    };

    assert_eq!(
        client
            .post(format!("{url}/v1/chat/completions"))
            .json(&json!({"model":"fast","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request("wrong", "fast", "hi", false)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request("burst", "claude", "hi", false)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let rejected = client
        .post(format!("{url}/v1/chat/completions"))
        .bearer_auth("client")
        .json(&json!({"model":"claude","messages":[{"role":"user","content":"private test prompt"}],"max_tokens":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        rejected.json::<Value>().await.unwrap()["error"]["code"],
        "unsupported_request"
    );
    let rejection = ledger.report(Some("client"), 1).unwrap().pop().unwrap();
    assert_eq!(rejection.outcome, "unsupported_request");
    assert_eq!(rejection.route.as_deref(), Some("claude"));
    assert_eq!(rejection.model.as_deref(), Some("claude-test-model"));
    assert_eq!(rejection.reserved_micros, None);
    assert!(!serde_json::to_string(&rejection)
        .unwrap()
        .contains("private test prompt"));
    assert_eq!(mock_state.calls.load(Ordering::Relaxed), 0);
    let response = request("burst", "fast", "hold", true).send().await.unwrap();
    let mut events = response.bytes_stream().eventsource();
    let first = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(first.data.contains("First token"));
    assert_eq!(ledger.totals("burst").unwrap().held_micros, 220);
    let denial = request("burst", "fast", "hi", false).send().await.unwrap();
    assert_eq!(denial.status(), StatusCode::PAYMENT_REQUIRED);
    let denial_id = denial.headers()["x-relayorb-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let receipt = Ledger::admission_receipt(&path, Some("burst"), Some(&denial_id)).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&receipt).unwrap(),
        json!({
            "schema":"relayorb.admission.v1", "outcome":"over_budget",
            "requests_per_minute":10, "requests_in_window":1,
            "budget_micros":"250", "spent_micros":"0", "held_micros":"220", "required_micros":"220",
        })
    );
    assert!(Ledger::admission_receipt(&path, Some("limited"), Some(&denial_id)).is_err());
    assert_eq!(mock_state.calls.load(Ordering::Relaxed), 1);
    let (latest, holds) = Ledger::diagnose(&path, Some("burst")).unwrap();
    let latest = latest.unwrap();
    assert_eq!(latest.outcome, "over_budget");
    assert_eq!(latest.provider_status, None);
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].outcome, "pending");
    assert_eq!(holds[0].reserved_micros, Some(220));
    mock_state.release.notify_one();
    assert_eq!(events.next().await.unwrap().unwrap().data, "[DONE]");
    let totals = ledger.totals("burst").unwrap();
    assert_eq!((totals.spent_micros, totals.held_micros), (12, 0));
    assert_eq!(
        Ledger::admission_receipt(&path, None, Some(&denial_id)).unwrap(),
        receipt
    );
    assert!(request("burst", "openai-test-model", "hi", false)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());

    assert!(request("limited", "fast", "hi", false)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    let before = mock_state.calls.load(Ordering::Relaxed);
    let denied = request("limited", "fast", "hi", false)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    let receipt = Ledger::admission_receipt(&path, Some("limited"), None).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&receipt).unwrap(),
        json!({
            "schema":"relayorb.admission.v1", "outcome":"rate_limited",
            "requests_per_minute":1, "requests_in_window":1,
            "budget_micros":"1000", "spent_micros":"12", "held_micros":"0", "required_micros":"220",
        })
    );
    assert_eq!(mock_state.calls.load(Ordering::Relaxed), before);

    let response = request("client", "claude", "hi", false)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        response["choices"][0]["message"]["content"],
        "Hello from Claude"
    );
    let response = request("client", "claude", "hi", true)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains("Hello from Claude") && response.contains("[DONE]"));
    let usage = ledger.report(Some("client"), 1).unwrap()[0].usage.unwrap();
    assert_eq!(
        usage,
        Usage {
            input: 5,
            cache_read: 4,
            cache_write: 3,
            cache_write_1h: 0,
            output: 8,
            web_searches: 0,
            media: Default::default(),
        }
    );
    assert_eq!(ledger.totals("client").unwrap().spent_micros, 58);

    let response = request("client", "claude", "omit stop", true)
        .send()
        .await
        .unwrap();
    let id = response.headers()["x-relayorb-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let text = response.text().await.unwrap();
    assert!(
        text.contains("was cut off") && !text.contains("[DONE]"),
        "{text}"
    );
    let row = ledger.report(Some("client"), 1).unwrap().pop().unwrap();
    assert_eq!(row.id, id);
    assert_eq!(row.outcome, "interrupted");
    assert_eq!(row.usage, Some(usage));
    assert_eq!(row.cost_micros, Some(29));
    assert_eq!(ledger.totals("client").unwrap().held_micros, 0);

    let rejection = request("client", "fast", "reject", false)
        .send()
        .await
        .unwrap();
    assert_eq!(rejection.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(rejection
        .text()
        .await
        .unwrap()
        .contains("provider rejected"));
    // Diagnosis reads the file, which gets the settlement a moment after the client's answer.
    ledger.flush(Duration::from_secs(5)).unwrap();
    let (latest, holds) = Ledger::diagnose(&path, Some("client")).unwrap();
    let latest = latest.unwrap();
    assert_eq!(latest.outcome, "provider_rejected");
    assert_eq!(latest.provider_status, Some(429));
    assert!(holds.is_empty());
    let broken = request("client", "fast", "interrupt", true)
        .send()
        .await
        .unwrap();
    let id = broken.headers()["x-relayorb-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let text = broken.text().await.unwrap();
    assert!(
        text.contains("was cut off") && !text.contains("[DONE]"),
        "{text}"
    );
    gateway_server.abort();
    mock_server.abort();
    let reopened = Ledger::open(&path).unwrap();
    reopened.recover().unwrap();
    let lost = reopened
        .report(Some("client"), 10)
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    // The provider reported no usage, so the request is charged an estimate and holds nothing. The
    // text is 6 tokens, and the time that it took can add up to the limit of 10.
    assert_eq!(lost.outcome, "interrupted_estimate");
    let cost = lost.cost_micros.unwrap();
    assert!((212..=220).contains(&cost), "{cost}");
    assert_eq!(reopened.totals("client").unwrap().held_micros, 0);
    let (latest, holds) = Ledger::diagnose(&path, Some("client")).unwrap();
    assert_eq!(latest.unwrap().id, id);
    assert!(holds.is_empty());
    reopened
        .reconcile(&super::manage::TERMINAL, &id, 15)
        .unwrap();
    let totals = reopened.totals("client").unwrap();
    assert_eq!((totals.spent_micros, totals.held_micros), (102, 0));
}

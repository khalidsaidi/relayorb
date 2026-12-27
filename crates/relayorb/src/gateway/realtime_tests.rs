//! Conversations over a WebSocket, between real sockets.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{net::TcpStream, sync::Mutex};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, client::IntoClientRequest},
    MaybeTlsStream, WebSocketStream,
};

use super::routing_tests::Harness;

type Seen = Arc<Mutex<Vec<Value>>>;

/// A model that answers when it's asked to, and when what the user says is committed.
async fn model(
    State(seen): State<Seen>,
    Query(query): Query<Value>,
    headers: HeaderMap,
    socket: WebSocketUpgrade,
) -> Response {
    if headers["authorization"] != "Bearer provider-key" {
        let error = json!({"error":{"message":"Wrong key."}});
        return (StatusCode::UNAUTHORIZED, Json(error)).into_response();
    }
    seen.lock().await.push(query);
    socket.on_upgrade(move |socket| converse(socket, seen))
}

async fn converse(mut socket: WebSocket, seen: Seen) {
    let mut answers = 0;
    while let Some(Ok(Message::Text(text))) = socket.recv().await {
        let event: Value = serde_json::from_str(&text).unwrap();
        seen.lock().await.push(event.clone());
        let usage = json!({"input_tokens":1_000,"output_tokens":100,
            "input_token_details":{"text_tokens":400,"audio_tokens":600,
                "cached_tokens_details":{"text_tokens":0,"audio_tokens":100}},
            "output_token_details":{"text_tokens":20,"audio_tokens":80}});
        let id = format!("r{answers}");
        let created = json!({"type":"response.created","response":{"id":id}});
        let done = |id: &Value, status: &str| json!({"type":"response.done","response":{"id":id,"status":status,"usage":usage}});
        let replies = match event["type"].as_str().unwrap() {
            "response.create" if event["response"]["instructions"] == "slow" => vec![created],
            "response.create" | "input_audio_buffer.commit" => {
                vec![created, done(&json!(id), "completed")]
            }
            "response.cancel" => vec![done(&event["response_id"], "cancelled")],
            _ => vec![],
        };
        answers += usize::from(replies.len() == 2);
        for reply in replies {
            let _ = socket.send(Message::Text(reply.to_string().into())).await;
        }
    }
}

struct Talk {
    gateway: Harness,
    seen: Seen,
}

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The most that an answer can cost with these prices is 10,000 + 4,000 micros.
async fn talk(app: Value) -> Talk {
    let seen = Seen::default();
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", socket.local_addr().unwrap());
    let router = Router::new()
        .route("/v1/realtime", get(model))
        .with_state(seen.clone());
    tokio::spawn(async move { axum::serve(socket, router).await });
    Talk {
        seen,
        ..talk_to(app, url).await
    }
}

async fn talk_to(app: Value, url: String) -> Talk {
    let route = json!({"base_url":url,"context_tokens":1_000,"max_output_tokens":100,
        "prices":{"input_micros_per_million":1_000_000,"output_micros_per_million":4_000_000,
            "cache_read_micros_per_million":1_000_000,
            "media":{"audio_input_micros_per_million":10_000_000,
                "audio_output_micros_per_million":40_000_000}}});
    let routes = [
        ("voice", "openai", "good", route),
        ("text", "openai", "good", json!({})),
    ];
    Talk {
        gateway: Harness::start(app, &routes).await,
        seen: Seen::default(),
    }
}

/// 400 text, 100 cached and 500 audio in; 20 text and 80 audio out.
const ANSWER: i64 = 400 + 100 + 5_000 + 80 + 3_200;
const MOST: i64 = 14_000;

impl Talk {
    async fn dial(&self, model: &str, protocols: Option<&str>) -> Result<Client, StatusCode> {
        let url = self.gateway.url.replace("http", "ws");
        let mut request = format!("{url}/v1/realtime?model={model}")
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        match protocols {
            Some(names) => headers.insert("sec-websocket-protocol", names.parse().unwrap()),
            None => headers.insert("authorization", "Bearer app-key".parse().unwrap()),
        };
        match connect_async(request).await {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(response)) => Err(response.status()),
            Err(err) => panic!("{err}"),
        }
    }

    fn totals(&self) -> (i64, i64) {
        let totals = self.gateway.ledger.totals("app").unwrap();
        (totals.spent_micros, totals.held_micros)
    }

    async fn settles_to(&self, spent: i64) {
        for _ in 0..400 {
            if self.totals() == (spent, 0) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{:?} instead of {spent}", self.totals());
    }
}

async fn say(client: &mut Client, event: Value) {
    let text = tungstenite::Message::text(event.to_string());
    client.send(text).await.unwrap();
}

/// The next event, or null when the connection closes.
async fn hear(client: &mut Client) -> Value {
    let next = tokio::time::timeout(Duration::from_secs(5), client.next());
    match next.await.expect("an event in time") {
        Some(Ok(tungstenite::Message::Text(text))) => serde_json::from_str(&text).unwrap(),
        _ => Value::Null,
    }
}

#[tokio::test]
async fn every_answer_is_reserved_and_settled() {
    let talk = talk(json!({})).await;
    let mut client = talk.dial("voice", None).await.unwrap();
    assert_eq!(talk.totals(), (0, MOST));
    // One that the client asks for, and one that the model begins by itself.
    for (count, kind) in [(1, "response.create"), (2, "input_audio_buffer.commit")] {
        say(&mut client, json!({"type":kind})).await;
        assert_eq!(hear(&mut client).await["type"], "response.created");
        assert_eq!(hear(&mut client).await["type"], "response.done");
        let (spent, held) = talk.totals();
        assert_eq!(spent, count * ANSWER);
        assert!([MOST, 2 * MOST].contains(&held), "{held}");
    }
    client.close(None).await.unwrap();
    talk.settles_to(2 * ANSWER).await;
    assert_eq!(talk.seen.lock().await[0], json!({"model":"voice-model"}));
}

#[tokio::test]
async fn a_conversation_ends_with_the_budget() {
    // Enough to hold two answers, and so for two.
    let talk = talk(json!({"budget_micros":2 * MOST})).await;
    let mut client = talk.dial("voice", None).await.unwrap();
    let mut answers = 0;
    let error = loop {
        say(&mut client, json!({"type":"response.create"})).await;
        let event = loop {
            let event = hear(&mut client).await;
            if event["type"] != "response.created" {
                break event;
            }
        };
        if event["type"] == "error" {
            break event;
        }
        answers += 1;
        assert!(answers < 5);
    };
    assert_eq!(error["error"]["code"], "over_budget");
    assert_eq!(hear(&mut client).await, Value::Null);
    talk.settles_to(answers * ANSWER).await;
    assert!(answers >= 1);
    // The next conversation can't even begin.
    let used = talk.totals().0;
    if 2 * MOST - used < MOST {
        let refused = talk.dial("voice", None).await.unwrap_err();
        assert_eq!(refused, StatusCode::PAYMENT_REQUIRED);
    }
}

#[tokio::test]
async fn what_runs_when_the_client_leaves_is_stopped_and_counted() {
    let talk = talk(json!({})).await;
    let mut client = talk.dial("voice", None).await.unwrap();
    let slow = json!({"type":"response.create","response":{"instructions":"slow"}});
    say(&mut client, slow).await;
    assert_eq!(hear(&mut client).await["type"], "response.created");
    drop(client);
    talk.settles_to(ANSWER).await;
    let seen = talk.seen.lock().await;
    assert_eq!(seen.last().unwrap()["type"], "response.cancel");
}

#[tokio::test]
async fn settings_that_cost_more_are_kept_out() {
    let talk = talk(json!({})).await;
    let mut client = talk.dial("voice", None).await.unwrap();
    let whisper = json!({"type":"session.update","event_id":"e1","session":{"audio":{"input":{
        "transcription":{"model":"whisper-1"}}}}});
    say(&mut client, whisper).await;
    let refused = hear(&mut client).await;
    assert_eq!(refused["error"]["code"], "unsupported_request");
    assert_eq!(refused["error"]["event_id"], "e1");
    let dear = json!({"type":"response.create","response":{"max_output_tokens":"inf"}});
    say(&mut client, dear).await;
    hear(&mut client).await;
    let seen = talk.seen.lock().await;
    // The query, the route's own limit, and the answer that was asked for.
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[1]["session"]["max_output_tokens"], 100);
    let kept = &seen[1]["session"]["truncation"]["token_limits"];
    assert_eq!(kept["post_instructions"], 750);
    assert_eq!(seen[2]["response"]["max_output_tokens"], 100);
}

#[tokio::test]
async fn conversations_need_a_key_and_a_model_that_can() {
    let talk = talk(json!({"allowed_routes":["voice","text"],"requests_per_minute":10})).await;
    let browser = "realtime, openai-insecure-api-key.app-key";
    assert!(talk.dial("voice", Some(browser)).await.is_ok());
    let wrong = "realtime, openai-insecure-api-key.other";
    let refused = talk.dial("voice", Some(wrong)).await.unwrap_err();
    assert_eq!(refused, StatusCode::UNAUTHORIZED);
    // Without prices for audio nothing bounds an answer.
    let refused = talk.dial("text", None).await.unwrap_err();
    assert_eq!(refused, StatusCode::BAD_REQUEST);
    let refused = talk.dial("other", None).await.unwrap_err();
    assert_eq!(refused, StatusCode::FORBIDDEN);
    talk.settles_to(0).await;
}

#[tokio::test]
async fn events_without_settings_stay_without_them() {
    let talk = talk(json!({})).await;
    let mut client = talk.dial("voice", None).await.unwrap();
    say(&mut client, json!({"type":"response.create"})).await;
    hear(&mut client).await;
    let seen = talk.seen.lock().await;
    assert_eq!(seen.last().unwrap(), &json!({"type":"response.create"}));
}

#[tokio::test]
async fn a_client_that_leaves_early_holds_nothing() {
    // The provider takes the connection and never answers.
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let talk = talk_to(json!({}), format!("http://{address}/v1")).await;
    let arrived = tokio::spawn(async move { socket.accept().await.unwrap() });
    let url = talk.gateway.url.replace("http://", "");
    let mut client = TcpStream::connect(url).await.unwrap();
    let hello = "GET /v1/realtime?model=voice HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\n\
        upgrade: websocket\r\nsec-websocket-version: 13\r\n\
        sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nauthorization: Bearer app-key\r\n\r\n";
    tokio::io::AsyncWriteExt::write_all(&mut client, hello.as_bytes())
        .await
        .unwrap();
    let provided = arrived.await.unwrap();
    assert_eq!(talk.totals(), (0, MOST));
    drop(client);
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(provided);
    talk.settles_to(0).await;
}

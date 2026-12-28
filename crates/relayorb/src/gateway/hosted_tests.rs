//! Pages that Claude fetches, and code that models run on their provider's machines.

use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use serde_json::{json, Value};

use super::routing_tests::Harness;

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// Enough of both providers to run code. The input says on which machine.
async fn provider(seen: Seen, method: Method, uri: Uri, body: Bytes) -> Response {
    let sent: Value = serde_json::from_slice(&body).unwrap_or_default();
    let path = uri.path().to_owned();
    let mut seen = seen.lock().unwrap();
    seen.push((format!("{method} {path}"), sent.clone()));
    if path.ends_with("/content") {
        return "made by code".into_response();
    }
    let usage = json!({"input_tokens":100,"output_tokens":10});
    let code = json!({"type":"bash_code_execution_tool_result","tool_use_id":"s","content":{
        "type":"bash_code_execution_result","content":[{"file_id":"file_made"}]}});
    let used = json!({"type":"server_tool_use","id":"s","name":"bash_code_execution","input":{}});
    let text = json!({"type":"text","text":"done"});
    if sent["stream"] == true {
        let events = [
            json!({"type":"message_start","message":{"id":"m","usage":usage}}),
            json!({"type":"content_block_start","index":0,"content_block":used}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":code}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":text}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_delta","usage":usage,
                "delta":{"stop_reason":"end_turn","container":{"id":"container_s"}}}),
            json!({"type":"message_stop"}),
        ];
        let events = events.map(|event| {
            let kind = event["type"].as_str().unwrap().to_owned();
            format!("event: {kind}\ndata: {event}\n\n")
        });
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            events.concat(),
        )
            .into_response();
    }
    Json(match path.as_str() {
        "/v1/responses" if sent["input"] == "no code" => json!({"id":"r","status":"completed",
            "output":[{"type":"message"}],"usage":usage}),
        "/v1/responses" => json!({"id":"r","status":"completed","usage":usage,"output":[
            {"type":"code_interpreter_call","container_id":sent["input"]},{"type":"message"}]}),
        "/v1/messages" if sent["tools"][0]["name"] == "code_execution" => json!({"id":"m",
            "content":[used, code, text],"container":{"id":"container_1"},"usage":usage}),
        "/v1/responses/compact" => json!({"id":"c","object":"response.compaction","usage":usage,
            "output":[{"type":"compaction","encrypted_content":"x"}]}),
        "/v1/messages" if !sent["compaction"].is_null() => json!({"id":"m",
            "content":[{"type":"compaction","content":"short","signature":"s"}],
            "usage":{"input_tokens":0,"output_tokens":0,"iterations":[
                {"type":"compaction","input_tokens":100,"output_tokens":10}]}}),
        "/v1/messages" => json!({"id":"m","content":[text],"usage":usage}),
        _ => json!({"path":path,"query":uri.query()}),
    })
    .into_response()
}

struct Shop {
    gateway: Harness,
    seen: Seen,
}

impl Shop {
    async fn open(extra: Value) -> Self {
        let seen = Seen::default();
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let server = Router::new().fallback({
            let seen = seen.clone();
            move |method, uri, body| provider(seen.clone(), method, uri, body)
        });
        tokio::spawn(async move { axum::serve(socket, server).await });
        let routes = [
            (
                "gpt",
                "openai",
                "good",
                json!({"base_url":format!("{url}/v1"),"run_code":true}),
            ),
            (
                "claude",
                "anthropic",
                "claude",
                json!({"base_url":url,"run_code":true,"max_web_fetches":3}),
            ),
            ("plain", "openai", "good", json!({})),
            ("calm", "anthropic", "claude", json!({})),
        ];
        let app = json!({"requests_per_minute":100,"budget_micros":100_000_000});
        let gateway = Harness::start_with(extra, app, &routes).await;
        Self { gateway, seen }
    }

    async fn ask(&self, key: &str, method: Method, path: &str, body: Value) -> Reply {
        let url = format!("{}/v1{path}", self.gateway.url);
        let mut request = self.gateway.client.request(method, url).bearer_auth(key);
        if !body.is_null() {
            request = request.json(&body);
        }
        let reply = request.send().await.unwrap();
        Reply {
            status: reply.status(),
            headers: reply.headers().clone(),
            text: reply.text().await.unwrap(),
        }
    }

    async fn post(&self, path: &str, body: Value) -> Reply {
        self.ask("app-key", Method::POST, path, body).await
    }

    async fn get(&self, key: &str, path: &str) -> Reply {
        self.ask(key, Method::GET, path, Value::Null).await
    }

    fn sent(&self) -> Value {
        self.seen.lock().unwrap().last().unwrap().1.clone()
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn cost(&self) -> i64 {
        assert_eq!(self.status, StatusCode::OK, "{}", self.text);
        let cost = &self.headers["x-relayorb-cost-micros"];
        cost.to_str().unwrap().parse().unwrap()
    }
}

fn gpt(input: &str, container: Value) -> Value {
    json!({"model":"gpt","input":input,"tools":[{"type":"code_interpreter","container":container}]})
}

fn claude(tools: Value) -> Value {
    json!({"model":"claude","max_tokens":50,"messages":[{"role":"user","content":"go"}],
        "tools":tools})
}

fn code() -> Value {
    json!({"type":"code_execution_20250825","name":"code_execution"})
}

/// What the tokens of every answer cost here.
const TOKENS: i64 = 120;

#[tokio::test]
async fn a_machine_is_paid_once_for_as_long_as_it_lasts() {
    let shop = Shop::open(json!({})).await;
    let auto = json!({"type":"auto"});
    let ask = async |input, container: &Value| {
        shop.post("/responses", gpt(input, container.clone()))
            .await
            .cost()
    };
    assert_eq!(ask("no code", &auto).await, TOKENS);
    assert_eq!(ask("cntr_1", &auto).await, TOKENS + 30_000);
    assert_eq!(shop.sent()["max_tool_calls"], 10);
    assert_eq!(ask("cntr_1", &auto).await, TOKENS);
    let large = json!({"type":"auto","memory_limit":"4g"});
    assert_eq!(ask("cntr_2", &large).await, TOKENS + 120_000);

    let ask = async |tools| shop.post("/messages", claude(tools)).await.cost();
    assert_eq!(ask(json!([code()])).await, TOKENS + 4_167);
    assert_eq!(ask(json!([code()])).await, TOKENS);
    // Newer web tools include the machine.
    let fetch = json!({"type":"web_fetch_20260318","name":"web_fetch"});
    assert_eq!(ask(json!([fetch])).await, TOKENS);
}

#[tokio::test]
async fn streams_pay_for_machines_too() {
    let shop = Shop::open(json!({})).await;
    let mut body = claude(json!([code()]));
    body["stream"] = json!(true);
    let reply = shop.post("/messages", body).await;
    assert!(reply.text.contains("message_stop"), "{}", reply.text);
    let paid = shop.gateway.ledger.totals("app").unwrap().spent_micros;
    assert_eq!(paid, TOKENS + 4_167);
    let reply = shop.get("app-key", "/files/file_made/content").await;
    assert_eq!(reply.text, "made by code");
}

#[tokio::test]
async fn only_the_key_whose_code_it_was_gets_its_files_and_machine() {
    let shop = Shop::open(json!({})).await;
    let key = json!({"name":"other","settings":{"allowed_routes":["*"],"budget_micros":1_000_000}});
    let (_, made) = shop.gateway.admin("POST", "keys", key).await;
    let other = made["key"].as_str().unwrap();
    shop.post("/responses", gpt("cntr_1", json!({"type":"auto"})))
        .await
        .cost();
    shop.post("/messages", claude(json!([code()]))).await.cost();
    for path in [
        "/containers/cntr_1/files",
        "/containers/cntr_1/files/cfile_1",
        "/containers/cntr_1/files/cfile_1/content",
        "/files/file_made/content",
    ] {
        let reply = shop.get("app-key", path).await;
        assert_eq!(reply.status, StatusCode::OK, "{path} {}", reply.text);
        assert_ne!(shop.get(other, path).await.status, StatusCode::OK, "{path}");
    }
    for path in [
        "/containers/cntr_2/files",
        "/containers/container_1/files",
        "/containers/cntr_1/files/..%2F..%2Fmodels",
        "/files/cntr_1",
        "/files/container_1/content",
    ] {
        let reply = shop.get("app-key", path).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }
    // Machines aren't files.
    let files = shop.get("app-key", "/files").await.text;
    assert!(files.contains("file_made") && !files.contains("cntr_"));

    let mut body = claude(json!([code()]));
    body["container"] = json!("container_1");
    assert_eq!(shop.post("/messages", body.clone()).await.cost(), TOKENS);
    let reply = shop
        .ask(other, Method::POST, "/messages", body.clone())
        .await;
    assert_ne!(reply.status, StatusCode::OK);
    body["container"] = json!("container_of_nobody");
    let reply = shop.post("/messages", body.clone()).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.text);
    // Skills can do more than run code.
    body["container"] = json!({"skills":[{"type":"anthropic","skill_id":"xlsx"}]});
    let reply = shop.post("/messages", body).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn fetches_and_code_stay_within_what_the_owner_allows() {
    let shop = Shop::open(json!({})).await;
    let fetch = |more: Value| {
        let mut tool = json!({"type":"web_fetch_20250910","name":"web_fetch"});
        for (name, value) in more.as_object().unwrap() {
            tool[name] = value.clone();
        }
        claude(json!([tool]))
    };
    shop.post("/messages", fetch(json!({}))).await.cost();
    let tool = shop.sent()["tools"][0].clone();
    assert_eq!(
        (&tool["max_uses"], &tool["max_content_tokens"]),
        (&json!(3), &json!(20_000))
    );
    let asked = json!({"max_uses":50,"max_content_tokens":30_000});
    shop.post("/messages", fetch(asked)).await.cost();
    let tool = shop.sent()["tools"][0].clone();
    assert_eq!(
        (&tool["max_uses"], &tool["max_content_tokens"]),
        (&json!(3), &json!(30_000))
    );
    // A number that is too large for the sum doesn't make it small, or go to the provider.
    let asked = json!({"max_uses":1,"max_content_tokens":1_u64 << 63});
    let reply = shop.post("/messages", fetch(asked)).await;
    if reply.status == StatusCode::OK {
        let most = shop.sent()["tools"][0]["max_content_tokens"].clone();
        assert!(most.as_u64().unwrap() < 10_000_000, "{most}");
    } else {
        assert_eq!(reply.status, StatusCode::PAYMENT_REQUIRED, "{}", reply.text);
    }

    let off = |mut body: Value, model: &str| {
        body["model"] = json!(model);
        body
    };
    for (path, body, says) in [
        (
            "/messages",
            off(fetch(json!({})), "calm"),
            "max_web_fetches",
        ),
        (
            "/messages",
            off(claude(json!([code()])), "calm"),
            "run_code",
        ),
        (
            "/responses",
            off(gpt("cntr_1", json!({"type":"auto"})), "plain"),
            "run_code",
        ),
        ("/responses", gpt("cntr_1", json!("cntr_1")), "type auto"),
        (
            "/responses",
            gpt("cntr_1", json!({"type":"auto","memory_limit":"2g"})),
            "memory_limit",
        ),
    ] {
        let reply = shop.post(path, body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{says}");
        assert!(reply.text.contains(says), "{says}: {}", reply.text);
    }
}

#[tokio::test]
async fn shortening_a_conversation_costs_its_tokens() {
    let shop = Shop::open(json!({})).await;
    let body = json!({"model":"gpt","input":"long","stream":true,"max_output_tokens":50});
    let reply = shop.post("/responses/compact", body.clone()).await;
    assert_eq!(reply.cost(), TOKENS);
    let (path, sent) = shop.seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(path, "POST /v1/responses/compact");
    assert_eq!(sent["input"], "long");
    // The endpoint refuses these.
    assert!(sent["max_output_tokens"].is_null() && sent["stream"].is_null());

    // Claude's totals leave out what the summary took.
    let mut claude = claude(json!([]));
    claude["compaction"] = json!({"type":"summarize"});
    assert_eq!(shop.post("/messages", claude.clone()).await.cost(), TOKENS);

    let mut other = body.clone();
    other["model"] = json!("claude");
    let mut earlier = body.clone();
    earlier["previous_response_id"] = json!("resp_1");
    claude["model"] = json!("plain");
    let mut within = body;
    within["context_management"] = json!([{"type":"compaction","compact_threshold":1_000}]);
    for (path, body) in [
        ("/responses/compact", other),
        ("/responses/compact", earlier),
        ("/messages", claude),
        ("/responses", within),
    ] {
        let reply = shop.post(path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{path} {}",
            reply.text
        );
    }
}

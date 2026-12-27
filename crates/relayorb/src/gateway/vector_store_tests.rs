//! Vector stores, their owners and limits, and searches by a model.

use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};

use super::routing_tests::Harness;

type Seen = Arc<Mutex<Vec<(String, Value)>>>;
type Raw = Arc<Mutex<String>>;

/// Enough of OpenAI to keep stores. A file named `big` has 200 MB, and others 1 KB.
async fn openai(seen: Seen, raw: Raw, method: Method, uri: Uri, body: Bytes) -> Response {
    raw.lock()
        .unwrap()
        .push_str(&String::from_utf8_lossy(&body));
    let path = uri.path().strip_prefix("/v1").unwrap().to_owned();
    let sent: Value = serde_json::from_slice(&body).unwrap_or_default();
    let mut seen = seen.lock().unwrap();
    seen.push((format!("{method} {path}"), sent.clone()));
    let count = seen.len();
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    let store = |id: &str| {
        json!({"id":id,"object":"vector_store","usage_bytes":5_000,"status":"completed",
            "file_counts":{"in_progress":0,"total":1}})
    };
    let answer = match (method.as_str(), parts.as_slice()) {
        ("POST", ["files"]) => {
            let is_big = String::from_utf8_lossy(&body).contains("filename=\"big\"");
            let bytes = if is_big { 200_000_000 } else { 1_000 };
            json!({"id":format!("file-{count}"),"object":"file","bytes":bytes})
        }
        ("POST", ["vector_stores"]) => store(&format!("vs_{count}")),
        ("DELETE", ["vector_stores", _]) if seen.iter().any(|(_, sent)| sent["name"] == "gone") => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error":{"message":"No such store."}})),
            )
                .into_response();
        }
        ("DELETE", ["vector_stores", id]) => json!({"id":id,"deleted":true}),
        (_, ["vector_stores", id]) => store(id),
        ("POST", ["responses"]) => json!({"id":"resp","status":"completed","output":[
            {"type":"file_search_call"},{"type":"file_search_call"},{"type":"message"}],
            "usage":{"input_tokens":100,"output_tokens":10}}),
        _ => json!({"ok":path,"query":uri.query()}),
    };
    Json(answer).into_response()
}

struct Shop {
    gateway: Harness,
    seen: Seen,
    /// All that was sent, as it was.
    raw: Raw,
}

impl Shop {
    async fn open(route: Value) -> Self {
        Self::open_with(route, json!({})).await
    }

    async fn open_with(route: Value, extra: Value) -> Self {
        let (seen, raw) = (Seen::default(), Raw::default());
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", socket.local_addr().unwrap());
        let server = Router::new().fallback({
            let (seen, raw) = (seen.clone(), raw.clone());
            move |method, uri, body| openai(seen.clone(), raw.clone(), method, uri, body)
        });
        tokio::spawn(async move { axum::serve(socket, server).await });
        let mut settings = json!({"base_url":url,"context_tokens":10_000});
        for (name, value) in route.as_object().unwrap() {
            settings[name] = value.clone();
        }
        let routes = [
            ("search", "openai", "good", settings),
            (
                "elsewhere",
                "openai",
                "good",
                json!({"max_file_searches":3}),
            ),
        ];
        let app = json!({"requests_per_minute":100});
        Self {
            gateway: Harness::start_with(extra, app, &routes).await,
            seen,
            raw,
        }
    }

    async fn ask(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        self.ask_as("app-key", method, path, body).await
    }

    async fn ask_as(
        &self,
        key: &str,
        method: Method,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let url = format!("{}/v1{path}", self.gateway.url);
        let mut request = self.gateway.client.request(method, url).bearer_auth(key);
        if !body.is_null() {
            request = request.json(&body);
        }
        let reply = request.send().await.unwrap();
        (reply.status(), reply.json().await.unwrap())
    }

    async fn upload(&self, name: &str) -> String {
        let part = Part::text("What a text.").file_name(name.to_owned());
        let form = Form::new().text("purpose", "assistants").part("file", part);
        let url = format!("{}/v1/files", self.gateway.url);
        let request = self.gateway.client.post(url).bearer_auth("app-key");
        let reply = request.multipart(form).send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let file: Value = reply.json().await.unwrap();
        file["id"].as_str().unwrap().to_owned()
    }

    async fn store(&self, body: Value) -> String {
        let (status, store) = self.ask(Method::POST, "/vector_stores", body).await;
        assert_eq!(status, StatusCode::OK, "{store}");
        store["id"].as_str().unwrap().to_owned()
    }
}

fn question(store: &str) -> Value {
    json!({"model":"search","input":"What does it say?","tools":[
        {"type":"file_search","vector_store_ids":[store],"max_num_results":50}]})
}

#[tokio::test]
async fn a_model_searches_the_stores_of_its_key() {
    let shop = Shop::open(json!({"max_file_searches":3})).await;
    let file = shop.upload("small").await;
    let store = shop.store(json!({"name":"docs","file_ids":[file]})).await;
    let made = shop.seen.lock().unwrap().clone();
    // The store gets its files once it has an owner.
    assert_eq!(
        made[1],
        ("POST /vector_stores".into(), json!({"name":"docs"}))
    );
    assert_eq!(made[2].1, json!({"file_ids":[file]}));

    let (status, _) = shop.ask(Method::POST, "/responses", question(&store)).await;
    assert_eq!(status, StatusCode::OK);
    let sent = shop.seen.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(sent["max_tool_calls"], 3);
    assert_eq!(sent["tools"][0]["max_num_results"], 20);
    // 100 tokens in, 10 out and two searches.
    let spent = || shop.gateway.ledger.totals("app").unwrap().spent_micros;
    assert_eq!(spent(), 100 + 20 + 2 * 2_500);

    let path = format!("/vector_stores/{store}/search");
    let (status, _) = shop.ask(Method::POST, &path, json!({"query":"text"})).await;
    assert_eq!((status, spent()), (StatusCode::OK, 5_120));

    // Another account doesn't have the store, and neither does another key.
    let mut elsewhere = question(&store);
    elsewhere["model"] = json!("elsewhere");
    let (status, reply) = shop.ask(Method::POST, "/responses", elsewhere).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    let (status, _) = shop
        .ask(Method::POST, "/responses", question("vs_other"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let key =
        json!({"name":"second","settings":{"allowed_routes":["*"],"budget_micros":1_000_000}});
    let (_, made) = shop.gateway.admin("POST", "keys", key).await;
    let second = made["key"].as_str().unwrap();
    for (method, path, body) in [
        (Method::POST, "/responses".to_owned(), question(&store)),
        (Method::GET, format!("/vector_stores/{store}"), Value::Null),
        (
            Method::DELETE,
            format!("/vector_stores/{store}"),
            Value::Null,
        ),
        (
            Method::GET,
            format!("/vector_stores/{store}/files"),
            Value::Null,
        ),
        (
            Method::POST,
            format!("/vector_stores/{store}/search"),
            json!({"query":"a"}),
        ),
    ] {
        let (status, _) = shop.ask_as(second, method, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn stores_can_be_read_changed_and_deleted() {
    let shop = Shop::open(json!({"max_file_searches":3})).await;
    let file = shop.upload("small").await;
    let store = shop.store(json!({"name":"docs"})).await;
    let at = format!("/vector_stores/{store}");
    let files = format!("{at}/files");
    let added = shop.ask(Method::POST, &files, json!({"file_id":file}));
    assert_eq!(added.await.0, StatusCode::OK);
    for (method, path, body) in [
        (Method::GET, at.clone(), Value::Null),
        (Method::POST, at.clone(), json!({"name":"new"})),
        (Method::GET, format!("{at}/files?limit=5"), Value::Null),
        (Method::GET, format!("{at}/files/{file}"), Value::Null),
        (
            Method::GET,
            format!("{at}/files/{file}/content"),
            Value::Null,
        ),
        (
            Method::POST,
            format!("{at}/file_batches"),
            json!({"file_ids":[file]}),
        ),
        (
            Method::GET,
            format!("{at}/file_batches/vsfb_1/files"),
            Value::Null,
        ),
        (
            Method::POST,
            format!("{at}/file_batches/vsfb_1/cancel"),
            Value::Null,
        ),
        (Method::DELETE, format!("{at}/files/{file}"), Value::Null),
    ] {
        let (status, reply) = shop.ask(method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {reply}");
    }
    let (_, all) = shop.ask(Method::GET, "/vector_stores", Value::Null).await;
    assert_eq!(all["data"][0]["id"], json!(store));
    assert_eq!(
        shop.ask(Method::DELETE, &at, Value::Null).await.0,
        StatusCode::OK
    );
    assert_eq!(
        shop.ask(Method::GET, &at, Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn stores_stay_within_the_limit() {
    let shop = Shop::open(json!({"max_file_searches":3})).await;
    let (big, small) = (shop.upload("big").await, shop.upload("small").await);
    // 200 MB could grow to 1.6 GB, and the whole account may hold 1 GB.
    let body = json!({"name":"docs","file_ids":[big]});
    let (status, reply) = shop.ask(Method::POST, "/vector_stores", body).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{reply}");
    let last = shop.seen.lock().unwrap().last().unwrap().0.clone();
    assert!(last.starts_with("DELETE /vector_stores/"), "{last}");
    let store = shop.store(json!({"name":"docs","file_ids":[small]})).await;
    let path = format!("/vector_stores/{store}/files");
    let large = json!({"file_id":small,"chunking_strategy":{"type":"static",
        "static":{"max_chunk_size_tokens":4_096,"chunk_overlap_tokens":0}}});
    assert_eq!(
        shop.ask(Method::POST, &path, large).await.0,
        StatusCode::BAD_REQUEST
    );

    let shop = Shop::open(json!({"max_file_searches":3,"vector_store_gb":2})).await;
    let big = shop.upload("big").await;
    shop.store(json!({"name":"docs","file_ids":[big]})).await;
}

#[tokio::test]
async fn file_search_is_off_until_the_owner_turns_it_on() {
    let gateway = Harness::start(
        json!({"requests_per_minute":10}),
        &[("main", "openai", "good", json!({}))],
    )
    .await;
    let post = |path: &str, body: Value| {
        let request = gateway.client.post(format!("{}/v1{path}", gateway.url));
        request.bearer_auth("app-key").json(&body).send()
    };
    let reply = post("/vector_stores", json!({"name":"docs"}))
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    let body = json!({"model":"main","input":"hi","tools":[{"type":"file_search"}]});
    let reply = post("/responses", body).await.unwrap();
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_file_belongs_to_the_key_that_uploaded_it() {
    let shop = Shop::open(json!({"max_file_searches":3})).await;
    let file = shop.upload("small").await;
    let read = |file: &str, model: &str| {
        json!({"model":model,"input":[{"role":"user","content":[
            {"type":"input_file","file_id":file},{"type":"input_text","text":"What is it?"}]}]})
    };
    let key =
        json!({"name":"second","settings":{"allowed_routes":["*"],"budget_micros":1_000_000}});
    let (_, made) = shop.gateway.admin("POST", "keys", key).await;
    let second = made["key"].as_str().unwrap();
    let ask =
        async |key: &str, body: Value| shop.ask_as(key, Method::POST, "/responses", body).await.0;
    assert_eq!(ask("app-key", read(&file, "search")).await, StatusCode::OK);
    assert_eq!(
        ask(second, read(&file, "search")).await,
        StatusCode::NOT_FOUND
    );
    // The route is in another account, which doesn't have the file.
    let elsewhere = read(&file, "elsewhere");
    assert_eq!(ask("app-key", elsewhere).await, StatusCode::NOT_FOUND);
    // The gateway knows nothing about this one.
    assert_eq!(
        ask(second, read("file-own", "search")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_store_that_is_gone_can_be_forgotten() {
    let shop = Shop::open(json!({"max_file_searches":3})).await;
    let store = shop.store(json!({"name":"gone"})).await;
    let path = format!("/vector_stores/{store}");
    let (status, reply) = shop.ask(Method::DELETE, &path, Value::Null).await;
    assert_eq!(
        (status, &reply["deleted"]),
        (StatusCode::OK, &json!(true)),
        "{reply}"
    );
    let (status, _) = shop.ask(Method::GET, &path, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn files_for_search_go_through_the_guardrails() {
    // Rules about tools have nothing to look for in files.
    let tools = json!({"guardrails":{"tools":{"type":"tools","blocked_tools":["rm"]}}});
    let shop = Shop::open_with(json!({"max_file_searches":3}), tools).await;
    let part = Part::bytes(vec![0xff, 0xfe, 0]).file_name("a.pdf");
    let form = Form::new().text("purpose", "assistants").part("file", part);
    let url = format!("{}/v1/files", shop.gateway.url);
    let request = shop.gateway.client.post(url).bearer_auth("app-key");
    assert_eq!(
        request.multipart(form).send().await.unwrap().status(),
        StatusCode::OK
    );
    for (settings, expected) in [
        (json!({"type":"personal_data"}), 200),
        (json!({"type":"personal_data","action":"block"}), 400),
    ] {
        let shop = Shop::open_with(
            json!({"max_file_searches":3}),
            json!({"guardrails":{"privacy":settings}}),
        )
        .await;
        let send = async |bytes: Vec<u8>| {
            let part = Part::bytes(bytes).file_name("a.txt");
            let form = Form::new().text("purpose", "assistants").part("file", part);
            let url = format!("{}/v1/files", shop.gateway.url);
            let request = shop.gateway.client.post(url).bearer_auth("app-key");
            request
                .multipart(form)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        };
        assert_eq!(send(b"Card 4111 1111 1111 1111".to_vec()).await, expected);
        // Nobody can look into it.
        assert_eq!(send(vec![0xff, 0xfe, 0]).await, 400);
        let sent = shop.raw.lock().unwrap().clone();
        assert!(!sent.contains("4111"), "{sent}");
        assert_eq!(sent.contains("[CARD_"), expected == 200);
    }
}

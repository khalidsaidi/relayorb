use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};

use super::{
    batches,
    config::{digest, Config},
    http::Gateway,
    ledger::{test_path, Ledger, RequestRow, Scope},
    manage::TERMINAL,
    people::{Customer, Whole},
};

/// A provider whose batches run until a test ends them.
#[derive(Default)]
struct Provider {
    calls: Vec<(String, HeaderMap, Bytes)>,
    /// The batch file it was sent.
    file: Bytes,
    status: &'static str,
    results: String,
}

type Shared = Arc<Mutex<Provider>>;

fn events(events: &[Value]) -> Response {
    let text: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    ([("content-type", "text/event-stream")], text).into_response()
}

async fn provider(
    State(state): State<Shared>,
    Path(path): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut state = state.lock().unwrap();
    state
        .calls
        .push((format!("{method} {path}"), headers, body.clone()));
    let text = String::from_utf8_lossy(&body).into_owned();
    let sent: Value = serde_json::from_slice(&body).unwrap_or_default();
    if text.contains("make it fail") {
        let error = json!({"error":{"message":"refused","type":"invalid_request_error"}});
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    let image_usage = json!({"input_tokens":30,"output_tokens":200,
        "input_tokens_details":{"text_tokens":10,"image_tokens":20}});
    let batch = |state: &Provider, id: &str| {
        let ended = state.status != "in_progress";
        json!({"id":id,"object":"batch","status":state.status,"input_file_id":"file-in",
            "output_file_id": ended.then_some("file-out"),"error_file_id":null,
            "request_counts":{"total":2,"completed":state.results.matches("\"status_code\":200").count()}})
    };
    let messages = |state: &Provider| {
        let ended = state.status != "in_progress";
        json!({"id":"msgbatch_1","type":"message_batch",
            "processing_status": if ended { "ended" } else { "in_progress" },
            "request_counts":{"succeeded":state.results.matches("succeeded").count()},
            "results_url": ended.then_some("https://provider.example/results")})
    };
    let path = path.trim_start_matches("v1/");
    match (method.as_str(), path) {
        ("POST", "images/generations") if sent["stream"] == true => events(&[
            json!({"type":"image_generation.partial_image","b64_json":"AA=="}),
            json!({"type":"image_generation.completed","b64_json":"AA==","usage":image_usage}),
        ]),
        ("POST", "images/generations" | "images/edits") => {
            Json(json!({"created":1,"data":[{"b64_json":"AA=="}],"usage":image_usage}))
                .into_response()
        }
        ("POST", "audio/speech") if sent["stream_format"] == "sse" => events(&[
            json!({"type":"speech.audio.delta","audio":"c291"}),
            json!({"type":"speech.audio.delta","audio":"bmQ="}),
            json!({"type":"speech.audio.done","usage":{"input_tokens":8,"output_tokens":64}}),
        ]),
        ("POST", "audio/speech") => ([("content-type", "audio/mpeg")], "sound").into_response(),
        ("POST", "audio/transcriptions") if text.contains("name=\"stream\"") => events(&[
            json!({"type":"transcript.text.delta","delta":"hi"}),
            json!({"type":"transcript.text.done","text":"hi","usage":{"type":"tokens",
                "input_tokens":24,"input_token_details":{"text_tokens":1,"audio_tokens":23},
                "output_tokens":10}}),
        ]),
        ("POST", "audio/transcriptions" | "audio/translations") => {
            if text.contains("srt") {
                return ([("content-type", "text/plain")], "1\nhi\n").into_response();
            }
            Json(json!({"text":"hi","usage":{"type":"duration","seconds":3}})).into_response()
        }
        ("POST", "rerank") => {
            let unit = if sent["model"] == "tokens-model" {
                json!({"input_tokens":18})
            } else {
                json!({"search_units":1})
            };
            Json(json!({"results":[{"index":0,"relevance_score":0.9}],
                "meta":{"billed_units":unit}}))
            .into_response()
        }
        ("POST", "files") => {
            state.file = body;
            let bytes = state.file.len();
            Json(
                json!({"id":"file-in","object":"file","bytes":bytes,"purpose":"batch",
                "filename":"in.jsonl","created_at":1}),
            )
            .into_response()
        }
        ("GET", "files/file-out/content" | "messages/batches/msgbatch_1/results") => {
            state.results.clone().into_response()
        }
        ("DELETE", _) => {
            Json(json!({"id":"file-in","object":"file","deleted":true})).into_response()
        }
        ("POST", "batches") => {
            state.status = "in_progress";
            Json(batch(&state, "batch_1")).into_response()
        }
        ("GET", "batches/batch_1") => Json(batch(&state, "batch_1")).into_response(),
        ("POST", "batches/batch_1/cancel") => {
            state.status = "cancelled";
            Json(json!({"id":"batch_1","object":"batch","status":"cancelling"})).into_response()
        }
        ("POST", "messages/batches") => {
            state.status = "in_progress";
            Json(messages(&state)).into_response()
        }
        ("GET", "messages/batches/msgbatch_1") => Json(messages(&state)).into_response(),
        other => panic!("unexpected call {other:?}"),
    }
}

struct Harness {
    url: String,
    provider: Shared,
    ledger: Ledger,
    gateway: Arc<Gateway>,
    config: PathBuf,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

fn routes(base: &str) -> Value {
    let route = |model: &str, prices: Value| {
        json!({"provider":"openai","model":model,"key_env":"PROVIDER","base_url":base,"retries":0,
            "prices":prices})
    };
    let mut speaker = route(
        "speaker-model",
        json!({"input_micros_per_million":600_000,
            "media":{"audio_output_micros_per_million":12_000_000}}),
    );
    speaker["context_tokens"] = json!(2_000);
    let mut listener = route(
        "listener-model",
        json!({"input_micros_per_million":2_500_000,"output_micros_per_million":10_000_000,
            "media":{"audio_input_micros_per_million":6_000_000}}),
    );
    listener["context_tokens"] = json!(16_000);
    listener["max_output_tokens"] = json!(2_000);
    let mut text = route(
        "text-model",
        json!({"input_micros_per_million":1_000_000,"output_micros_per_million":4_000_000,
            "batch":{"input_micros_per_million":500_000,"output_micros_per_million":2_000_000}}),
    );
    text["context_tokens"] = json!(100_000);
    text["max_output_tokens"] = json!(1_000);
    let mut claude = text.clone();
    claude["provider"] = json!("anthropic");
    claude["model"] = json!("claude-model");
    claude["base_url"] = json!(base.trim_end_matches("/v1"));
    let mut tokens = route("tokens-model", json!({"input_micros_per_million":50_000}));
    tokens["context_tokens"] = json!(32_768);
    json!({
        "image": route("image-model", json!({"input_micros_per_million":5_000_000,"media":{
            "image_input_micros_per_million":8_000_000,"image_output_micros_per_million":30_000_000,
            "image_output_tokens":{"low":196,"high":7_024}}})),
        "whole": route("whole-model", json!({"media":{"micros_per_image":{"any":40_000}}})),
        "reader": route("reader-model", json!({"media":{"characters_micros_per_million":15_000_000}})),
        "speaker": speaker,
        "hours": route("hours-model", json!({"media":{"audio_micros_per_hour":360_000,
            "minimum_audio_seconds":10}})),
        "listener": listener,
        "search": route("search-model", json!({"media":{"rerank_micros_per_search":2_000}})),
        "tokens": tokens,
        "text": text,
        "claude": claude,
    })
}

const METRICS_TOKEN: &str = "METRICS_TOKEN_WITH_32_CHARACTERS!";

impl Harness {
    async fn start(budget: i64) -> Self {
        Self::guarded(budget, json!({})).await
    }

    async fn guarded(budget: i64, guardrails: Value) -> Self {
        Self::with(budget, json!({"guardrails":guardrails}), json!({})).await
    }

    /// `extra` goes into the config, and `changes` into its routes.
    async fn with(budget: i64, extra: Value, changes: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&test_path(dir.path())).unwrap();
        let provider_state = Shared::default();
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", socket.local_addr().unwrap());
        let mock = Router::new()
            .route("/{*path}", any(provider))
            .with_state(provider_state.clone());
        tokio::spawn(async move { axum::serve(socket, mock).await });
        let mut routes = routes(&base);
        for (name, settings) in changes.as_object().unwrap() {
            let mut route = routes["text"].clone();
            for (field, value) in settings.as_object().unwrap() {
                route[field] = value.clone();
            }
            routes[name] = route;
        }
        let mut names: Vec<&String> = routes.as_object().unwrap().keys().collect();
        names.extend(
            extra["pools"]
                .as_object()
                .into_iter()
                .flat_map(|all| all.keys()),
        );
        let app = |key: &str, budget: i64| {
            json!({"key_env":key,"requests_per_minute":100,"budget_micros":budget,
                "allowed_routes":names})
        };
        let config = dir.path().join("relayorb.json");
        let mut settings = json!({"apps":{"app":app("APP", budget),"other":app("OTHER", 1_000_000)},"routes":routes,
            "logging":{"prometheus":{"token_env":METRICS_TOKEN}}});
        for (field, value) in extra.as_object().unwrap() {
            settings[field] = value.clone();
        }
        std::fs::write(&config, settings.to_string()).unwrap();
        let (url, gateway) = serve(&config, &ledger).await;
        Self {
            url,
            provider: provider_state,
            ledger,
            gateway,
            config,
            client: reqwest::Client::new(),
            _dir: dir,
        }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        key: &str,
        body: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> (StatusCode, Bytes) {
        let request = self.client.request(method, format!("{}{path}", self.url));
        let response = body(request.bearer_auth(key)).send().await.unwrap();
        (response.status(), response.bytes().await.unwrap())
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Bytes) {
        self.call(Method::POST, path, "app-key", |request| request.json(&body))
            .await
    }

    async fn get(&self, path: &str, key: &str) -> (StatusCode, Value) {
        let (status, body) = self.call(Method::GET, path, key, |request| request).await;
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn form(&self, path: &str, form: Form) -> (StatusCode, Bytes) {
        self.call(Method::POST, path, "app-key", |request| {
            request.multipart(form)
        })
        .await
    }

    async fn upload(&self, lines: &[Value]) -> (StatusCode, Value) {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let file = Part::text(text).file_name("in.jsonl");
        let form = Form::new().text("purpose", "batch").part("file", file);
        let (status, body) = self.form("/v1/files", form).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn submit(&self) -> (StatusCode, Value) {
        let (status, body) = self
            .post(
                "/v1/batches",
                json!({"input_file_id":"file-in","endpoint":"/v1/chat/completions",
                    "completion_window":"24h","metadata":{"job":"nightly"}}),
            )
            .await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn end(&self, status: &'static str, results: &[Value]) {
        let mut provider = self.provider.lock().unwrap();
        provider.status = status;
        provider.results = results.iter().map(|line| format!("{line}\n")).collect();
    }

    fn calls(&self) -> Vec<String> {
        let provider = self.provider.lock().unwrap();
        provider
            .calls
            .iter()
            .map(|(path, ..)| path.clone())
            .collect()
    }

    fn last_call(&self) -> String {
        let provider = self.provider.lock().unwrap();
        String::from_utf8_lossy(&provider.calls.last().unwrap().2).into_owned()
    }

    fn last(&self) -> RequestRow {
        self.ledger.report(None, 1).unwrap().remove(0)
    }

    /// Checks that the last request was held at no less than it cost.
    fn settled(&self, cost: i64) -> RequestRow {
        let row = self.last();
        assert_eq!(row.outcome, "completed");
        assert_eq!(row.cost_micros, Some(cost));
        assert!(
            row.reserved_micros.unwrap() >= cost,
            "{:?}",
            row.reserved_micros
        );
        row
    }
}

pub async fn serve(config: &std::path::Path, ledger: &Ledger) -> (String, Arc<Gateway>) {
    let gateway = Arc::new(Gateway::for_test(
        Config::read(config).unwrap(),
        ledger.clone(),
        BTreeMap::from([
            ("app".to_owned(), digest("app-key")),
            ("other".to_owned(), digest("other-key")),
        ]),
        BTreeMap::from([("PROVIDER".to_owned(), HeaderValue::from_static("secret"))]),
    ));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let router = Gateway::shared_router(gateway.clone());
    tokio::spawn(async move { axum::serve(socket, router).await });
    (url, gateway)
}

pub fn sound() -> Part {
    let file = include_bytes!("../../tests/fixtures/audio/tone.mp3");
    Part::bytes(file.as_slice())
        .file_name("tone.mp3")
        .mime_str("audio/mpeg")
        .unwrap()
}

fn chat_line(id: &str, words: &str) -> Value {
    json!({"custom_id":id,"method":"POST","url":"/v1/chat/completions","body":{"model":"text",
        "max_completion_tokens":50,"messages":[{"role":"user","content":words}]}})
}

fn chat_result(id: &str, status: u16) -> Value {
    let body = if status == 200 {
        json!({"choices":[],"usage":{"prompt_tokens":1_000,"completion_tokens":10}})
    } else {
        json!({"error":{"message":"no"}})
    };
    json!({"id":"r","custom_id":id,"response":{"status_code":status,"body":body},"error":null})
}

#[tokio::test]
async fn images_settle_to_their_tokens() {
    let gateway = Harness::start(1_000_000).await;
    // 10 text, 20 image input and 200 output tokens.
    let cost = 50 + 160 + 6_000;
    let image = json!({"model":"image","prompt":"dot","quality":"low","size":"1024x1024"});
    let (status, _) = gateway.post("/v1/images/generations", image.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let media = gateway.settled(cost).usage.unwrap().media;
    assert_eq!((media.images, media.image_output_tokens), (1, 200));
    assert_eq!(media.image_input_tokens, 20);

    let mut streamed = image.clone();
    streamed["stream"] = json!(true);
    streamed["partial_images"] = json!(1);
    let (_, body) = gateway.post("/v1/images/generations", streamed).await;
    assert!(String::from_utf8_lossy(&body).contains("image_generation.completed"));
    gateway.settled(cost);

    let form = Form::new()
        .text("model", "image")
        .text("prompt", "blue")
        .text("quality", "low")
        .text("size", "1024x1024")
        .part("image[]", Part::bytes(vec![1; 40]).file_name("a.png"))
        .part("image[]", Part::bytes(vec![2; 40]).file_name("b.png"));
    let (status, _) = gateway.form("/v1/images/edits", form).await;
    assert_eq!(status, StatusCode::OK);
    gateway.settled(cost);
    let sent = gateway.last_call();
    assert_eq!(sent.matches("name=\"image[]\"").count(), 2);
    assert!(sent.contains("image-model") && sent.contains("b.png"));

    // Whole images have one price, whatever the reply says.
    let whole = json!({"model":"whole","prompt":"dot"});
    gateway.post("/v1/images/generations", whole).await;
    assert_eq!(gateway.settled(40_000).usage.unwrap().media.images, 1);
}

#[tokio::test]
async fn requests_without_a_bound_are_refused_before_the_provider_sees_them() {
    let gateway = Harness::start(1_000_000).await;
    let image = |field: &str, value: Value| {
        let mut body = json!({"model":"image","prompt":"dot","quality":"low","size":"1024x1024"});
        body[field] = value;
        ("/v1/images/generations", body)
    };
    for (path, body) in [
        image("output_format", json!("svg")),
        image("quality", json!("ultra")),
        image("size", json!("100000x100000")),
        image("n", json!(11)),
        image("n[]", json!(2)),
        (
            "/v1/images/generations",
            json!({"model":"image","prompt":"x","n":2,"stream":true}),
        ),
        (
            "/v1/images/edits",
            json!({"model":"image","prompt":"x","images":[{"file_id":"file-1"}]}),
        ),
        (
            "/v1/images/generations",
            json!({"model":"text","prompt":"x"}),
        ),
        (
            "/v1/audio/speech",
            json!({"model":"text","input":"x","voice":"a"}),
        ),
        (
            "/v1/rerank",
            json!({"model":"claude","query":"q","documents":["a"]}),
        ),
        (
            "/v1/rerank",
            json!({"model":"search","query":"q","documents":[{"image":{"url":"x"}}]}),
        ),
        (
            "/v1/chat/completions",
            json!({"model":"image","messages":[{"role":"user","content":"x"}]}),
        ),
        ("/v1/embeddings", json!({"model":"image","input":"x"})),
    ] {
        let (status, answer) = gateway.post(path, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body} {answer:?}");
    }
    let form = Form::new()
        .text("model", "hours")
        .part("file", Part::bytes(vec![7; 5_000]).file_name("a.mp3"));
    let (status, body) = gateway.form("/v1/audio/transcriptions", form).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("audio format"));
    let form = Form::new()
        .text("model", "image")
        .text("prompt", "x")
        .text("images[0][file_id]", "file-1")
        .part("image", Part::bytes(vec![1; 40]).file_name("a.png"));
    let (status, _) = gateway.form("/v1/images/edits", form).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(gateway.calls().is_empty());
}

#[tokio::test]
async fn speech_and_transcription_settle_to_their_units() {
    let gateway = Harness::start(1_000_000).await;
    let speech = |model: &str, more: Value| {
        let mut body = json!({"model":model,"input":"Hello","voice":"a","response_format":"wav"});
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        body
    };
    let (_, body) = gateway
        .post("/v1/audio/speech", speech("reader", json!({})))
        .await;
    assert_eq!(body, "sound");
    assert_eq!(gateway.settled(75).usage.unwrap().media.characters, 5);

    // The gateway asks for events to learn the usage, and turns them back into the file.
    let (_, body) = gateway
        .post("/v1/audio/speech", speech("speaker", json!({})))
        .await;
    assert_eq!(body, "sound");
    let usage = gateway.settled(773).usage.unwrap();
    assert_eq!((usage.input, usage.media.audio_output_tokens), (8, 64));
    let events = speech("speaker", json!({"stream_format":"sse"}));
    let (_, body) = gateway.post("/v1/audio/speech", events).await;
    assert!(String::from_utf8_lossy(&body).contains("speech.audio.done"));
    gateway.settled(773);

    let transcribe = |model: &str| {
        Form::new()
            .text("model", model.to_owned())
            .part("file", sound())
    };
    // Three seconds are billed as ten.
    let (status, _) = gateway
        .form("/v1/audio/transcriptions", transcribe("hours"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gateway.settled(1_000).usage.unwrap().media.audio_seconds, 3);
    let subtitles = transcribe("hours").text("response_format", "srt");
    let (_, body) = gateway.form("/v1/audio/translations", subtitles).await;
    assert_eq!(body, "1\nhi\n");
    assert_eq!(gateway.settled(1_000).usage.unwrap().media.audio_seconds, 3);
    let streamed = transcribe("listener").text("stream", "true");
    let (_, body) = gateway.form("/v1/audio/transcriptions", streamed).await;
    assert!(String::from_utf8_lossy(&body).contains("transcript.text.done"));
    // 1 text, 23 audio and 10 output tokens.
    let usage = gateway.settled(241).usage.unwrap();
    assert_eq!((usage.media.audio_input_tokens, usage.output), (23, 10));
}

#[tokio::test]
async fn reranking_settles_to_searches_or_tokens() {
    let gateway = Harness::start(1_000_000).await;
    let body = |model: &str| json!({"model":model,"query":"capital","documents":["Paris",{"text":"Rome"}]});
    let (status, _) = gateway.post("/v2/rerank", body("search")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gateway.settled(2_000).usage.unwrap().media.reranks, 1);
    gateway.post("/v1/rerank", body("tokens")).await;
    assert_eq!(gateway.settled(1).usage.unwrap().input, 18);
    // 101 documents are two searches, and so is one that is long enough.
    for documents in [vec!["a".to_owned(); 101], vec!["word ".repeat(12_000)]] {
        let body = json!({"model":"search","query":"q","documents":documents});
        gateway.post("/v1/rerank", body).await;
        assert!(gateway.last().reserved_micros.unwrap() >= 4_000);
    }
}

#[tokio::test]
async fn errors_are_free_and_budgets_hold_before_any_upload() {
    let gateway = Harness::start(100).await;
    let image = json!({"model":"image","prompt":"dot","quality":"low","size":"1024x1024"});
    let (status, _) = gateway.post("/v1/images/generations", image).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    let form = Form::new().text("model", "hours").part("file", sound());
    let (status, _) = gateway.form("/v1/audio/transcriptions", form).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    let (status, body) = gateway
        .upload(&[chat_line("1", "hi"), chat_line("2", "hi")])
        .await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["error"]["code"], "over_budget");
    assert!(gateway.calls().is_empty());

    let speech = json!({"model":"reader","input":"make it fail","voice":"a"});
    let gateway = Harness::start(1_000_000).await;
    let (status, _) = gateway.post("/v1/audio/speech", speech).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let row = gateway.last();
    assert_eq!(
        (row.outcome.as_str(), row.cost_micros),
        ("provider_rejected", Some(0))
    );
}

#[tokio::test]
async fn a_batch_file_is_checked_line_by_line() {
    let gateway = Harness::start(1_000_000).await;
    let mut other_model = chat_line("2", "hi");
    other_model["body"]["model"] = json!("search");
    let mut streaming = chat_line("2", "hi");
    streaming["body"]["stream"] = json!(true);
    let mut other_url = chat_line("2", "hi");
    other_url["url"] = json!("/v1/embeddings");
    let mut unknown = chat_line("2", "hi");
    unknown["body"]["model"] = json!("nothing");
    for (line, expected) in [
        (other_model, "same model"),
        (streaming, "can't stream"),
        (other_url, "same url"),
        (json!({"custom_id":"2"}), "custom_id, method, url and body"),
    ] {
        let (status, body) = gateway.upload(&[chat_line("1", "hi"), line]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("line 2") && message.contains(expected),
            "{message}"
        );
    }
    assert_eq!(gateway.upload(&[unknown]).await.0, StatusCode::BAD_REQUEST);
    let other = Form::new()
        .text("purpose", "vision")
        .part("file", Part::text("x").file_name("x"));
    let (status, body) = gateway.form("/v1/files", other).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("purpose must be batch"));
    assert!(gateway.calls().is_empty());
}

#[tokio::test]
async fn a_batch_is_held_in_full_and_settles_after_a_restart() {
    let gateway = Harness::start(1_000_000).await;
    let (status, file) = gateway
        .upload(&[chat_line("1", "hi"), chat_line("2", "hi")])
        .await;
    assert_eq!((status, &file["id"]), (StatusCode::OK, &json!("file-in")));
    // The provider gets its own model name and the output limit.
    let sent = String::from_utf8_lossy(&gateway.provider.lock().unwrap().file).into_owned();
    assert_eq!(sent.matches("\"text-model\"").count(), 2);
    let (status, batch) = gateway.submit().await;
    assert_eq!(
        (status, &batch["status"]),
        (StatusCode::OK, &json!("in_progress"))
    );

    let row = gateway.last();
    let held = row.reserved_micros.unwrap();
    // Two answers of 50 tokens at the batch price, plus the prompts.
    assert!(
        held > 200 && row.outcome == "unresolved",
        "{held} {}",
        row.outcome
    );
    assert_eq!(row.batch.as_deref(), Some("batch_1"));
    let totals = gateway.ledger.totals("app").unwrap();
    assert_eq!((totals.held_micros, totals.open_requests), (held, 0));
    // Its real cost is still to come, so nobody can replace it yet.
    let operator = super::manage::TERMINAL;
    assert!(gateway.ledger.reconcile(&operator, &row.id, 0).is_err());

    // Starting again charges requests that were cut off, and not a running batch.
    gateway.ledger.recover().unwrap();
    // It needs its key, also when its route is gone.
    let running = batches::still_needed(&gateway.ledger).unwrap();
    assert_eq!(running[0].key_variable(), Some("PROVIDER"));
    let (url, again) = serve(&gateway.config, &gateway.ledger).await;
    let again = Harness {
        url,
        gateway: again,
        ..gateway
    };
    assert_eq!(again.ledger.totals("app").unwrap().held_micros, held);

    // Another key can't see the batch or its files.
    let input = "/v1/files/file-in";
    for path in ["/v1/batches/batch_1", input, "/v1/files/file-in/content"] {
        assert_eq!(again.get(path, "other-key").await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        again.get("/v1/batches", "other-key").await.1["data"],
        json!([])
    );
    assert_eq!(
        again.get("/v1/files", "other-key").await.1["data"],
        json!([])
    );
    assert_eq!(
        again.get("/v1/files", "app-key").await.1["data"][0]["id"],
        "file-in"
    );
    let delete = |key: &'static str| again.call(Method::DELETE, input, key, |request| request);
    assert_eq!(delete("other-key").await.0, StatusCode::NOT_FOUND);
    assert_eq!(delete("app-key").await.0, StatusCode::CONFLICT);

    // One request worked. The other failed and is free. Nobody asks, and it settles anyway.
    again.end("completed", &[chat_result("1", 200), chat_result("2", 400)]);
    let gateway_two = again.gateway.clone();
    again
        .ledger
        .write(|db| db.execute("UPDATE gateway_batches SET checked_ms=0", Vec::new()))
        .unwrap();
    let following = tokio::spawn(batches::follow(gateway_two));
    for _ in 0..100 {
        if again.last().outcome != "unresolved" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    following.abort();
    let usage = again.settled(520).usage.unwrap();
    assert_eq!((usage.input, usage.output), (1_000, 10));
    assert_eq!(again.ledger.totals("app").unwrap().held_micros, 0);
    // Its files are still at the provider, which needs the same key.
    assert_eq!(batches::still_needed(&again.ledger).unwrap().len(), 1);

    // Its results belong to the same key.
    let (_, batch) = again.get("/v1/batches/batch_1", "app-key").await;
    assert_eq!(batch["output_file_id"], "file-out");
    let results = "/v1/files/file-out/content";
    let (status, _) = again.call(Method::GET, results, "app-key", |get| get).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        again.get(results, "other-key").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(delete("app-key").await.0, StatusCode::OK);
    assert_eq!(again.get(input, "app-key").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_cancelled_batch_pays_for_what_ran() {
    let gateway = Harness::start(1_000_000).await;
    gateway
        .upload(&[chat_line("1", "hi"), chat_line("2", "hi")])
        .await;
    gateway.submit().await;
    let (status, _) = gateway
        .call(
            Method::POST,
            "/v1/batches/batch_1/cancel",
            "other-key",
            |post| post,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = gateway
        .call(
            Method::POST,
            "/v1/batches/batch_1/cancel",
            "app-key",
            |post| post,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    gateway.end("cancelled", &[chat_result("1", 200)]);
    gateway.get("/v1/batches/batch_1", "app-key").await;
    let row = gateway.last();
    assert_eq!(
        (row.outcome.as_str(), row.cost_micros),
        ("batch_cancelled", Some(520))
    );
}

#[tokio::test]
async fn a_batch_with_unreadable_results_costs_its_reservation() {
    let gateway = Harness::start(1_000_000).await;
    gateway.upload(&[chat_line("1", "hi")]).await;
    gateway.submit().await;
    let mut result = chat_result("1", 200);
    result["response"]["body"]["usage"] = Value::Null;
    gateway.end("completed", &[result]);
    gateway.get("/v1/batches/batch_1", "app-key").await;
    let row = gateway.last();
    assert_eq!(row.outcome, "completed_estimate");
    assert_eq!(row.cost_micros, row.reserved_micros);
    // Logs say the same as the ledger.
    let page = gateway.call(Method::GET, "/metrics", METRICS_TOKEN, |get| get);
    let page = String::from_utf8_lossy(&page.await.1).into_owned();
    let spent = row.cost_micros.unwrap() as f64 / 1e6;
    let line = format!(
        "relayorb_spend_usd_total{{key=\"app\",team=\"\",user=\"\",route=\"text\"}} {spent}\n"
    );
    assert!(page.contains(&line), "{line}{page}");
}

#[tokio::test]
async fn message_batches_settle_to_their_results() {
    let gateway = Harness::start(1_000_000).await;
    let request = |id: &str| {
        json!({"custom_id":id,"params":{"model":"claude","max_tokens":20,
            "messages":[{"role":"user","content":"hi"}]}})
    };
    let batch = json!({"requests":[request("a"), request("b"), request("c")]});
    let (status, body) = gateway.post("/v1/messages/batches", batch).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(gateway.last_call().matches("claude-model").count(), 3);
    assert_eq!(gateway.last().outcome, "unresolved");
    let path = "/v1/messages/batches/msgbatch_1";
    assert_eq!(
        gateway.get(path, "other-key").await.0,
        StatusCode::NOT_FOUND
    );
    let results = format!("{path}/results");
    assert_eq!(
        gateway.get(&results, "app-key").await.0,
        StatusCode::NOT_FOUND
    );

    let message = json!({"usage":{"input_tokens":1_001,"output_tokens":10}});
    gateway.end(
        "ended",
        &[
            json!({"custom_id":"a","result":{"type":"succeeded","message":message}}),
            json!({"custom_id":"c","result":{"type":"succeeded","message":message}}),
            json!({"custom_id":"b","result":{"type":"expired"}}),
        ],
    );
    let (_, batch) = gateway.get(path, "app-key").await;
    assert_eq!(batch["results_url"], results);
    // 520.5 for each. Only the sum is rounded.
    gateway.settled(1_041);
    assert_eq!(gateway.get(&results, "app-key").await.0, StatusCode::OK);
    let (_, list) = gateway.get("/v1/messages/batches", "app-key").await;
    assert_eq!(list["data"][0]["id"], "msgbatch_1");
    assert_eq!(
        gateway.get("/v1/batches", "app-key").await.1["data"],
        json!([])
    );
}

#[tokio::test]
async fn guardrails_check_batches_and_their_results() {
    let rails = json!({"privacy":{"type":"personal_data"},
        "words":{"type":"words","check":["answers"],"words":["classified"]}});
    let gateway = Harness::guarded(1_000_000, rails).await;
    let (status, _) = gateway
        .upload(&[
            chat_line("1", "I am jane@example.com"),
            chat_line("2", "hi"),
        ])
        .await;
    assert_eq!(status, StatusCode::OK);
    let sent = String::from_utf8_lossy(&gateway.provider.lock().unwrap().file).into_owned();
    assert!(
        sent.contains("[EMAIL_") && !sent.contains("jane@"),
        "{sent}"
    );
    gateway.submit().await;
    let result = |id: &str, text: &str| {
        let mut line = chat_result(id, 200);
        line["response"]["body"]["choices"] =
            json!([{"index":0,"message":{"role":"assistant","content":text}}]);
        line
    };
    gateway.end(
        "completed",
        &[result("1", "It is classified."), result("2", "It is fine.")],
    );
    gateway.get("/v1/batches/batch_1", "app-key").await;
    let (status, body) = gateway
        .call(
            Method::GET,
            "/v1/files/file-out/content",
            "app-key",
            |get| get,
        )
        .await;
    let body = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.lines().count(), 2, "{body}");
    assert!(body.contains("guardrail_blocked") && !body.contains("classified."));
    assert!(body.contains("It is fine."));

    let rails = json!({"privacy":{"type":"personal_data","action":"block"}});
    let gateway = Harness::guarded(1_000_000, rails).await;
    let (status, body) = gateway
        .upload(&[
            chat_line("1", "hi"),
            chat_line("2", "I am jane@example.com"),
            chat_line("3", "and joe@example.com"),
        ])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "guardrail_blocked");
    assert!(body.to_string().contains("line 3"), "{body}");
    let body = body.to_string();
    assert!(
        body.contains("line 2") && body.contains("privacy") && !body.contains("jane"),
        "{body}"
    );
}

/// A line for a customer, with a tag.
fn line_for(id: &str, model: &str, user: &str, tag: &str) -> Value {
    let mut line = chat_line(id, "hi");
    line["body"]["model"] = json!(model);
    line["body"]["user"] = json!(user);
    if !tag.is_empty() {
        line["body"]["metadata"] = json!({"tags":[tag]});
    }
    line
}

#[tokio::test]
async fn a_batch_counts_for_the_customer_and_the_tags_of_its_requests() {
    let gateway = Harness::start(1_000_000).await;
    let spent = |scope: Scope| gateway.ledger.all_totals(vec![scope]).unwrap()[0].spent_micros;
    let lines = [
        line_for("1", "text", "ada", "web"),
        line_for("2", "text", "ada", "app"),
    ];
    assert_eq!(gateway.upload(&lines).await.0, StatusCode::OK);
    // Tags are RelayOrb's, so the provider doesn't get them.
    let sent = String::from_utf8_lossy(&gateway.provider.lock().unwrap().file).into_owned();
    assert!(sent.contains("ada") && !sent.contains("tags"), "{sent}");
    assert_eq!(gateway.submit().await.0, StatusCode::OK);
    gateway.end("completed", &[chat_result("1", 200), chat_result("2", 200)]);
    gateway.get("/v1/batches/batch_1", "app-key").await;
    let whole = gateway.ledger.totals("app").unwrap().spent_micros;
    assert!(whole > 0);
    for scope in [
        Scope::Customer("ada".to_owned()),
        Scope::Tag("web".to_owned()),
        Scope::Tag("app".to_owned()),
    ] {
        assert_eq!(spent(scope), whole);
    }

    // Someone who is blocked can't come in with a batch.
    let config = Config::read(&gateway.config).unwrap();
    let blocked: Customer = serde_json::from_value(json!({"blocked":true})).unwrap();
    gateway
        .ledger
        .save_group(&TERMINAL, &config, "eve", move |_| Ok(blocked))
        .unwrap();
    let eve = line_for("1", "text", "eve", "");
    assert_eq!(gateway.upload(&[eve]).await.0, StatusCode::FORBIDDEN);
    let message = |user: &str| {
        json!({"custom_id":user,"params":{"model":"claude","max_tokens":50,
            "metadata":{"user_id":user},"messages":[{"role":"user","content":"hi"}]}})
    };
    let one = json!({"requests":[message("eve")]});
    let (status, _) = gateway.post("/v1/messages/batches", one).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_batch_for_several_customers_works_until_customers_have_limits() {
    let gateway = Harness::start(1_000_000).await;
    let lines = [
        line_for("1", "text", "ada", ""),
        line_for("2", "text", "bob", ""),
    ];
    assert_eq!(gateway.upload(&lines).await.0, StatusCode::OK);
    let config = Config::read(&gateway.config).unwrap();
    let whole: Whole =
        serde_json::from_value(json!({"per_customer":{"budget_micros":500_000}})).unwrap();
    gateway
        .ledger
        .save_group(&TERMINAL, &config, "", move |_| Ok(whole))
        .unwrap();
    // The limits came after the file.
    let (status, body) = gateway.submit().await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("several customers"), "{body}");
    let (status, body) = gateway.upload(&lines).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(gateway.upload(&lines[..1]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn batches_go_where_their_tags_say() {
    let gateway = Harness::with(
        1_000_000,
        json!({"pools":{"any":{"routes":{"free":1,"paid":1}}}}),
        json!({"free":{"model":"free-model"},
            "paid":{"model":"paid-model","tags":["paid"]}}),
    )
    .await;
    for (tag, model) in [("paid", "paid-model"), ("", "free-model")] {
        let (status, body) = gateway.upload(&[line_for("1", "any", "ada", tag)]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sent = String::from_utf8_lossy(&gateway.provider.lock().unwrap().file).into_owned();
        assert!(sent.contains(model), "{sent}");
    }
    let both = [
        line_for("1", "any", "ada", "paid"),
        line_for("2", "any", "ada", ""),
    ];
    let (status, body) = gateway.upload(&both).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("different routes"), "{body}");
}

#[tokio::test]
async fn a_batch_reads_whom_it_is_for_before_guardrails_hide_it() {
    let rails = json!({"privacy":{"type":"personal_data"}});
    let gateway = Harness::guarded(1_000_000, rails).await;
    let config = Config::read(&gateway.config).unwrap();
    let blocked: Customer = serde_json::from_value(json!({"blocked":true})).unwrap();
    let name = "mallory@example.com";
    gateway
        .ledger
        .save_group(&TERMINAL, &config, name, move |_| Ok(blocked))
        .unwrap();
    let line = line_for("1", "text", name, "");
    assert_eq!(gateway.upload(&[line]).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        gateway.upload(&[line_for("1", "text", "ada", "")]).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_batch_cannot_read_the_files_of_another_key() {
    let gateway = Harness::start(1_000_000).await;
    let settings = serde_json::to_string(&Config::read(&gateway.config).unwrap().routes["text"]);
    let settings = settings.unwrap();
    gateway
        .ledger
        .write(move |db| {
            for (id, app) in [("file-theirs", "someone"), ("file-own", "app")] {
                db.execute(
                    "INSERT INTO gateway_files (id, app, created_ms, route, settings, object)
                     VALUES (?1, ?2, 1, 'text', ?3, '{}')",
                    crate::gateway::db::args![id, app, settings.clone()],
                )?;
            }
            Ok(())
        })
        .unwrap();
    let ask = |file: &str| {
        json!({"custom_id":"1","method":"POST","url":"/v1/responses","body":{"model":"text",
            "input":[{"role":"user","content":[{"type":"input_file","file_id":file}]}]}})
    };
    let (status, body) = gateway.upload(&[ask("file-theirs")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("no file"), "{body}");
    let (status, body) = gateway.upload(&[ask("file-own")]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

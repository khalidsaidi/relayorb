//! Providers with formats of their own, from the client's request to the ledger.

use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::super::{
    ledger::{test_path, Ledger},
    media_tests::{serve, sound},
};

type Call = (String, HeaderMap, Bytes);

struct Harness {
    url: String,
    calls: Arc<Mutex<Vec<Call>>>,
    ledger: Ledger,
    client: reqwest::Client,
    _dir: TempDir,
}

fn hears(words: &[(&str, f64, f64)]) -> Vec<Value> {
    let word = |(text, start, end): &(&str, f64, f64)| json!({"word":text.to_lowercase(),"punctuated_word":text,"start":start,"end":end});
    words.iter().map(word).collect()
}

async fn answers(
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    calls: Arc<Mutex<Vec<Call>>>,
) -> Response {
    let text = String::from_utf8_lossy(&body).into_owned();
    calls.lock().unwrap().push((uri.to_string(), headers, body));
    if text.contains("make it fail") {
        let detail = json!({"detail":{"status":"voice_not_found","message":"No such voice."}});
        return (StatusCode::BAD_REQUEST, Json(detail)).into_response();
    }
    match uri.path() {
        "/v1/speak" => ([("content-type", "audio/mpeg")], "deep").into_response(),
        path if path.starts_with("/v1/text-to-speech/") => {
            ([("content-type", "audio/mpeg")], "eleven").into_response()
        }
        "/v1/listen" => Json(json!({
            "metadata":{"duration":2.4,"channels":1},
            "results":{"channels":[{"detected_language":"en","alternatives":[{
                "transcript":"Hello there. It works.",
                "words":hears(&[("Hello", 0.0, 0.5), ("there.", 0.5, 1.0), ("It", 1.2, 1.4), ("works.", 1.4, 2.0)]),
            }]}]}
        }))
        .into_response(),
        "/v1/speech-to-text" => Json(json!({"language_code":"eng","text":"Hi you","audio_duration_secs":2.0,
            "words":[{"text":"Hi","type":"word","start":0.1,"end":0.2},{"text":" ","type":"spacing","start":0.2,"end":0.3},
                {"text":"you","type":"word","start":3661.5,"end":3662.0}]}))
        .into_response(),
        "/v1/transcribe" => Json(json!({"text":"Hi there. Bye","audio_duration_ms":2_400,"session_id":"s",
            "words":[{"text":"Hi","start":100,"end":200},{"text":"there.","confidence":0.9},
                {"text":"Bye","start":2_000,"end":2_300}]}))
        .into_response(),
        "/v1/ocr" => Json(json!({"model":"mistral-ocr-latest","pages":[{"index":0,"markdown":"# Hi"}],
            "usage_info":{"pages_processed":3,"doc_size_bytes":9}}))
        .into_response(),
        "/v1/images/generations" => Json(json!({"created":1,"credits":35,"data":[{"url":"https://img/1"}]}))
            .into_response(),
        "/v1/models/gemini-nano-banana-3:generateContent" => Json(json!({
            "candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[
                {"thought":true,"inlineData":{"mimeType":"image/png","data":"U0tFVENI"}},
                {"inlineData":{"mimeType":"image/png","data":"QUJD"}}]}}],
            "usageMetadata":{"promptTokenCount":1_000,"candidatesTokenCount":1_120,"thoughtsTokenCount":200,
                "candidatesTokensDetails":[{"modality":"IMAGE","tokenCount":1_120}]}}))
        .into_response(),
        "/v1/fal-ai/flux/dev" => {
            let url = match text.contains("sync_mode") {
                true => "data:image/png;base64,QUJD",
                false => "https://fal/1.png",
            };
            Json(json!({"images":[{"url":url,"width":1}],"seed":1})).into_response()
        }
        "/v1/embeddings" => Json(json!({"object":"list","model":"voyage-4","data":[{"object":"embedding",
            "index":0,"embedding":[0.5,1.0]}],"usage":{"total_tokens":4}}))
        .into_response(),
        "/v1/rerank" if text.contains("inlineDocumentSource") => Json(json!({"results":[
            {"index":1,"relevanceScore":0.9},{"index":0,"relevanceScore":0.1}]}))
        .into_response(),
        "/v1/inference/Qwen/Qwen3-Reranker-8B" => Json(json!({"scores":[0.1,0.9],"input_tokens":20,
            "request_id":"r"}))
        .into_response(),
        "/v1/v1/projects/p/locations/global/rankingConfigs/default_ranking_config:rank" => {
            Json(json!({"records":[{"id":"1","score":0.9},{"id":"0","score":0.1}]})).into_response()
        }
        "/v1/rerank" => Json(json!({"object":"list","model":"rerank-3","data":[{"index":1,
            "relevance_score":0.9,"document":"Rome"}],"usage":{"total_tokens":20}}))
        .into_response(),
        other => panic!("unexpected call {other}"),
    }
}

impl Harness {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&test_path(dir.path())).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let mock = Router::new().fallback(any(move |uri, headers, body| {
            answers(uri, headers, body, seen.clone())
        }));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, mock).await });
        let route = |provider: &str, model: &str, prices: Value| {
            json!({"provider":provider,"model":model,"key_env":"PROVIDER","base_url":base,
                "retries":0,"prices":prices})
        };
        let hour = json!({"media":{"audio_micros_per_hour":3_600_000}});
        let letters = json!({"media":{"characters_micros_per_million":30_000_000}});
        let tokens = json!({"input_micros_per_million":1_000_000,"output_micros_per_million":1});
        let mut embed = route("voyage", "voyage-4", tokens.clone());
        let mut rerank = route("voyage", "rerank-3", tokens.clone());
        for route in [&mut embed, &mut rerank] {
            route["context_tokens"] = json!(32_000);
            route["max_output_tokens"] = json!(1);
        }
        let search = json!({"media":{"rerank_micros_per_search":2_000}});
        let mut bedrock = route("bedrock", "cohere.rerank-v3-5:0", search.clone());
        bedrock["region"] = json!("us-east-1");
        let mut google = route("vertex", "semantic-ranker-default-005", search);
        google["project"] = json!("p");
        google.as_object_mut().unwrap().remove("key_env");
        let mut deepinfra = route("deepinfra", "Qwen/Qwen3-Reranker-8B", tokens.clone());
        deepinfra["context_tokens"] = json!(32_000);
        deepinfra["max_output_tokens"] = json!(1);
        let mut banana = route(
            "gemini",
            "gemini-nano-banana-3",
            json!({"input_micros_per_million":1_500_000,"output_micros_per_million":7_500_000,
                "media":{"image_input_micros_per_million":1_500_000,"image_output_micros_per_million":30_000_000,
                    "image_output_tokens":{"1K":1_142,"2K":1_714}}}),
        );
        banana["context_tokens"] = json!(131_072);
        banana["max_output_tokens"] = json!(65_536);
        let mut diarizes = route("deepgram", "nova-3:multilingual", hour.clone());
        diarizes["extra_fields"] = json!(["diarize"]);
        let routes = json!({
            "deep-voice": route("deepgram", "aura-2-thalia-en", letters.clone()),
            "deep-ear": route("deepgram", "nova-3", hour.clone()),
            "deep-ears": diarizes,
            "eleven-voice": route("elevenlabs", "eleven_v4", letters),
            "eleven-ear": route("elevenlabs", "scribe_v3", hour.clone()),
            "ocr": route("mistral", "mistral-ocr-latest", json!({"media":{"micros_per_page":4_000,"micros_per_annotated_page":5_000}})),
            "assembly-ear": route("assemblyai", "universal-3-6-pro", hour),
            "fal": route("fal", "fal-ai/flux/dev", json!({"media":{"micros_per_image":{"1024x1024":25_000,"1536x1024":50_000}}})),
            "banana": banana,
            "recraft": route("recraft", "recraftv4_1", json!({"media":{"micros_per_image":{"any":35_000}}})),
            "embed": embed,
            "rerank": rerank,
            "bedrock": bedrock,
            "google": google,
            "deepinfra": deepinfra,
        });
        let config = dir.path().join("relayorb.json");
        let settings = json!({"apps":{"app":{"key_env":"APP","budget_micros":100_000_000,
            "allowed_routes":["*"]}},"routes":routes});
        std::fs::write(&config, settings.to_string()).unwrap();
        let (url, _) = serve(&config, &ledger).await;
        Self {
            url,
            calls,
            ledger,
            client: reqwest::Client::new(),
            _dir: dir,
        }
    }

    async fn answer(&self, request: reqwest::RequestBuilder) -> (StatusCode, String, String) {
        let response = request.bearer_auth("app-key").send().await.unwrap();
        let kind = response.headers()["content-type"]
            .to_str()
            .unwrap()
            .to_owned();
        (response.status(), kind, response.text().await.unwrap())
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, String, String) {
        let request = self.client.post(format!("{}{path}", self.url)).json(&body);
        self.answer(request).await
    }

    async fn hear(&self, model: &str, fields: &[(&str, &str)]) -> (StatusCode, String, String) {
        let mut form = Form::new().text("model", model.to_owned());
        for (name, value) in fields {
            form = form.text((*name).to_owned(), (*value).to_owned());
        }
        let file: Part = sound();
        let url = format!("{}/v1/audio/transcriptions", self.url);
        let request = self.client.post(url).multipart(form.part("file", file));
        self.answer(request).await
    }

    fn sent(&self) -> Call {
        self.calls.lock().unwrap().last().unwrap().clone()
    }

    /// What the newest request cost. Refused ones are written later, so they don't count.
    fn cost(&self) -> i64 {
        let rows = self.ledger.report(None, 20).unwrap();
        rows.iter().find_map(|row| row.cost_micros).unwrap()
    }
}

fn read(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn speech_goes_out_in_each_format() {
    let gateway = Harness::start().await;
    let say = |model: &str, more: Value| {
        let mut body = json!({"model":model,"input":"Hello","voice":"alloy"});
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        body
    };
    let path = "/v1/audio/speech";
    let (status, kind, sound) = gateway.post(path, say("deep-voice", json!({}))).await;
    assert_eq!(
        (status, kind.as_str(), sound.as_str()),
        (StatusCode::OK, "audio/mpeg", "deep")
    );
    let (url, headers, body) = gateway.sent();
    assert_eq!(url, "/v1/speak?model=aura-2-thalia-en&encoding=mp3");
    assert_eq!(headers["authorization"], "Token secret");
    assert_eq!(read(&body), json!({"text":"Hello"}));
    assert_eq!(gateway.cost(), 150);

    let other = json!({"voice":"aura-2-zeus-en","response_format":"wav","speed":1.2});
    gateway.post(path, say("deep-voice", other)).await;
    let url = "/v1/speak?model=aura-2-zeus-en&encoding=linear16&container=wav&speed=1.2";
    assert_eq!(gateway.sent().0, url);

    let faster = json!({"speed":1.1,"response_format":"opus"});
    let (_, _, sound) = gateway.post(path, say("eleven-voice", faster)).await;
    assert_eq!(sound, "eleven");
    let (url, headers, body) = gateway.sent();
    assert_eq!(
        url,
        "/v1/text-to-speech/SAz9YHcvj6GT2YYXdXww?output_format=opus_48000_64"
    );
    assert_eq!(headers["xi-api-key"], "secret");
    assert!(!headers.contains_key("authorization"));
    let sent = json!({"text":"Hello","model_id":"eleven_v4","voice_settings":{"speed":1.1}});
    assert_eq!(read(&body), sent);

    // Nothing that costs more, or that the provider would leave out without a word.
    let before = gateway.calls.lock().unwrap().len();
    for (model, more) in [
        ("deep-voice", json!({"voice":"aura-zeus-en"})),
        ("deep-voice", json!({"voice":"flux-zeus-en"})),
        ("deep-voice", json!({"instructions":"Whisper"})),
        ("deep-voice", json!({"stream_format":"sse"})),
        ("eleven-voice", json!({"voice":"../../v1/history"})),
        ("eleven-voice", json!({"response_format":"aac"})),
        ("eleven-voice", json!({"audio_effects":{}})),
    ] {
        let (status, _, body) = gateway.post(path, say(model, more)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(gateway.calls.lock().unwrap().len(), before);

    let fails = say("eleven-voice", json!({"input":"make it fail"}));
    let (status, _, body) = gateway.post(path, fails).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(read(body.as_bytes())["error"]["message"], "No such voice.");
    assert_eq!(gateway.cost(), 0);
}

#[tokio::test]
async fn documents_are_paid_by_the_page_that_was_read() {
    let gateway = Harness::start().await;
    let ask = |more: Value| {
        let mut body = json!({"model":"ocr",
            "document":{"type":"document_url","document_url":"https://example.com/a.pdf"}});
        let fields = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(fields);
        body
    };
    let held = || {
        gateway.ledger.report(None, 1).unwrap()[0]
            .reserved_micros
            .unwrap()
    };
    for (more, reserved, cost) in [
        (json!({}), 4_000_000, 12_000),
        (json!({"pages":[0, 4]}), 8_000, 12_000),
        (json!({"pages":"0, 2-4"}), 16_000, 12_000),
        (
            json!({"pages":"7","document_annotation_format":{"type":"json_object"}}),
            5_000,
            15_000,
        ),
    ] {
        let (status, _, body) = gateway.post("/v1/ocr", ask(more)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(read(body.as_bytes())["pages"][0]["markdown"], "# Hi");
        assert_eq!((held(), gateway.cost()), (reserved, cost));
        let usage = gateway.ledger.report(None, 1).unwrap()[0].usage.unwrap();
        assert_eq!(usage.media.pages, 3);
    }
    let picture = json!({"document":{"type":"image_url","image_url":"https://example.com/a.png"}});
    assert_eq!(
        gateway.post("/v1/ocr", ask(picture)).await.0,
        StatusCode::OK
    );
    assert_eq!(held(), 4_000);
    // This may have any number of pages.
    let hidden =
        json!({"document":{"type":"image_url","image_url":"data:application/pdf;base64,JVBERg=="}});
    assert_eq!(gateway.post("/v1/ocr", ask(hidden)).await.0, StatusCode::OK);
    assert_eq!(held(), 4_000_000);

    let before = gateway.calls.lock().unwrap().len();
    for more in [
        json!({"pages":"4-2"}),
        json!({"pages":"all"}),
        json!({"pages":[-1]}),
        json!({"document":{"type":"file","file_id":"someone-elses"}}),
        json!({"document":{}}),
    ] {
        let (status, _, body) = gateway.post("/v1/ocr", ask(more)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let (status, ..) = gateway
        .post("/v1/ocr", {
            let mut body = ask(json!({}));
            body["model"] = json!("embed");
            body
        })
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(gateway.calls.lock().unwrap().len(), before);
}

#[tokio::test]
async fn assemblyai_gets_the_model_in_a_header_and_settings_next_to_the_sound() {
    let gateway = Harness::start().await;
    let (status, _, body) = gateway.hear("assembly-ear", &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let usage = json!({"type":"duration","seconds":3});
    assert_eq!(
        read(body.as_bytes()),
        json!({"text":"Hi there. Bye","usage":usage})
    );
    let (url, headers, sent) = gateway.sent();
    assert_eq!(url, "/v1/transcribe");
    assert_eq!(headers["authorization"], "secret");
    assert_eq!(headers["x-aai-model"], "universal-3-6-pro");
    let sent = String::from_utf8_lossy(&sent).to_lowercase();
    assert!(sent.contains("name=\"config\"\r\ncontent-type: application/json\r\n"));
    assert!(sent.contains("\r\n\r\n{}\r\n") && sent.contains("name=\"audio\"; filename="));
    assert!(sent.contains("content-type: audio/"));

    let fields = [("response_format", "srt"), ("language", "en")];
    let (_, _, body) = gateway.hear("assembly-ear", &fields).await;
    assert!(
        body.contains("00:00:02,000 --> 00:00:02,300\nBye"),
        "{body}"
    );
    // The provider had no times for this word.
    assert!(body.contains("\nHi there.\n"), "{body}");
    let (_, _, sent) = gateway.sent();
    let sent = String::from_utf8_lossy(&sent).into_owned();
    assert!(
        sent.contains(r#"{"language_codes":["en"],"timestamps":true}"#),
        "{sent}"
    );
    // It would cost more.
    let (status, ..) = gateway.hear("assembly-ear", &[("prompt", "A call")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn transcripts_come_back_in_openais_formats() {
    let gateway = Harness::start().await;
    let (status, kind, body) = gateway.hear("deep-ear", &[]).await;
    assert_eq!(
        (status, kind.as_str()),
        (StatusCode::OK, "application/json")
    );
    let usage = json!({"type":"duration","seconds":3});
    assert_eq!(
        read(body.as_bytes()),
        json!({"text":"Hello there. It works.","usage":usage})
    );
    let (url, headers, sent) = gateway.sent();
    assert_eq!(
        url,
        "/v1/listen?model=nova-3&smart_format=true&detect_language=true"
    );
    assert_eq!(headers["content-type"], "audio/mpeg");
    assert_eq!(
        sent,
        include_bytes!("../../tests/fixtures/audio/tone.mp3").as_slice()
    );
    assert_eq!(gateway.cost(), 3_000);

    let (_, _, body) = gateway
        .hear(
            "deep-ear",
            &[("language", "en"), ("response_format", "verbose_json")],
        )
        .await;
    assert!(gateway.sent().0.ends_with("&language=en"));
    let reply = read(body.as_bytes());
    assert_eq!(
        (&reply["language"], &reply["duration"]),
        (&json!("en"), &json!(2.4))
    );
    let piece = |id: u64, start: f64, end: f64, text: &str| json!({"id":id,"start":start,"end":end,"text":text});
    let pieces = [
        piece(0, 0.0, 1.0, "Hello there."),
        piece(1, 1.2, 2.0, "It works."),
    ];
    assert_eq!(reply["segments"], json!(pieces));
    assert!(reply["words"].is_null());

    let words = [
        ("response_format", "verbose_json"),
        ("timestamp_granularities[]", "word"),
    ];
    let (_, _, body) = gateway.hear("deep-ear", &words).await;
    let reply = read(body.as_bytes());
    assert_eq!(
        reply["words"][1],
        json!({"word":"there.","start":0.5,"end":1.0})
    );
    assert!(reply["segments"].is_null());

    let (_, kind, body) = gateway
        .hear(
            "eleven-ear",
            &[("response_format", "srt"), ("language", "en")],
        )
        .await;
    assert_eq!(kind, "text/plain; charset=utf-8");
    let subtitles =
        "1\n00:00:00,100 --> 00:00:00,200\nHi\n\n2\n01:01:01,500 --> 01:01:02,000\nyou\n\n";
    assert_eq!(body, subtitles);
    assert_eq!(gateway.cost(), 2_000);
    let (url, headers, sent) = gateway.sent();
    assert_eq!(url, "/v1/speech-to-text");
    assert_eq!(headers["xi-api-key"], "secret");
    let sent = String::from_utf8_lossy(&sent).into_owned();
    for part in [
        "name=\"model_id\"\r\n\r\nscribe_v3",
        "name=\"language_code\"\r\n\r\nen",
        "name=\"file\"; filename=",
    ] {
        assert!(sent.contains(part), "{part}");
    }
    let (_, _, body) = gateway
        .hear("eleven-ear", &[("response_format", "vtt")])
        .await;
    assert!(body.starts_with("WEBVTT\n\n00:00:00.100 --> 00:00:00.200\nHi\n\n"));
    let (_, _, body) = gateway
        .hear("eleven-ear", &[("response_format", "text")])
        .await;
    assert_eq!(body, "Hi you\n");

    gateway.hear("deep-ears", &[("diarize", "true")]).await;
    assert_eq!(
        gateway.sent().0,
        "/v1/listen?model=nova-3&smart_format=true&language=multi&diarize=true"
    );
    for field in [
        ("diarize", "true"),
        ("prompt", "Names"),
        ("response_format", "diarized_json"),
    ] {
        let (status, _, body) = gateway.hear("deep-ear", &[field]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

#[tokio::test]
async fn voyage_answers_openais_and_coheres_clients() {
    let gateway = Harness::start().await;
    let body = json!({"model":"embed","input":["a","b"],"dimensions":256,"encoding_format":"float",
        "user":"u","input_type":"query"});
    let (status, _, body) = gateway.post("/v1/embeddings", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply = read(body.as_bytes());
    assert_eq!(reply["usage"], json!({"total_tokens":4,"prompt_tokens":4}));
    assert_eq!(gateway.cost(), 4);
    let (_, headers, sent) = gateway.sent();
    assert_eq!(headers["authorization"], "Bearer secret");
    let asked =
        json!({"input_type":"query","model":"voyage-4","input":["a","b"],"output_dimension":256});
    assert_eq!(read(&sent), asked);

    let body = json!({"model":"rerank","query":"Italy","documents":["Paris",{"text":"Rome"}],
        "top_n":1,"return_documents":true});
    let (_, _, body) = gateway.post("/v2/rerank", body).await;
    let results = json!([{"index":1,"relevance_score":0.9,"document":{"text":"Rome"}}]);
    assert_eq!(read(body.as_bytes())["results"], results);
    assert_eq!(gateway.cost(), 20);
    let asked = json!({"model":"rerank-3","documents":["Paris","Rome"],"query":"Italy","top_k":1,
        "return_documents":true});
    assert_eq!(read(&gateway.sent().2), asked);

    // It has no chat, and says so before anything is sent.
    let before = gateway.calls.lock().unwrap().len();
    let chat = json!({"model":"embed","messages":[{"role":"user","content":"hi"}]});
    let (status, _, body) = gateway.post("/v1/chat/completions", chat).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.contains("Voyage AI is for embeddings and reranking"),
        "{body}"
    );
    let tokens = json!({"model":"embed","input":[[1,2]]});
    assert_eq!(
        gateway.post("/v1/embeddings", tokens).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(gateway.calls.lock().unwrap().len(), before);
}

#[tokio::test]
async fn images_come_from_fal_and_recraft() {
    let gateway = Harness::start().await;
    let path = "/v1/images/generations";
    let body = json!({"model":"fal","prompt":"A dot","size":"1536x1024","n":2,"quality":"auto","seed":null});
    let (status, _, body) = gateway.post(path, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        read(body.as_bytes())["data"],
        json!([{"url":"https://fal/1.png"}])
    );
    let (url, headers, sent) = gateway.sent();
    assert_eq!(
        (url.as_str(), &headers["authorization"]),
        ("/v1/fal-ai/flux/dev", &"Key secret".parse().unwrap())
    );
    let asked = json!({"prompt":"A dot","image_size":{"width":1536,"height":1024},"num_images":2});
    assert_eq!(read(&sent), asked);
    // It made one of the two.
    assert_eq!(gateway.cost(), 50_000);
    let body = json!({"model":"fal","prompt":"A dot","response_format":"b64_json"});
    let (_, _, body) = gateway.post(path, body).await;
    assert_eq!(read(body.as_bytes())["data"], json!([{"b64_json":"QUJD"}]));

    let body = json!({"model":"recraft","prompt":"A dot","style":"vivid","size":"1024x1024"});
    let (_, _, body) = gateway.post(path, body).await;
    assert_eq!(
        read(body.as_bytes())["data"],
        json!([{"url":"https://img/1"}])
    );
    assert_eq!(gateway.cost(), 35_000);
    let asked = json!({"model":"recraftv4_1","prompt":"A dot","size":"1024x1024"});
    assert_eq!(read(&gateway.sent().2), asked);
    for more in [
        json!({"model":"fal","size":"9999x9999"}),
        json!({"model":"fal","enable_prompt_expansion":true}),
        json!({"model":"fal","quality":"high"}),
    ] {
        let mut body = json!({"prompt":"A dot"});
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let (status, _, body) = gateway.post(path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

#[tokio::test]
async fn googles_images_cost_what_google_counts() {
    let gateway = Harness::start().await;
    let body = json!({"model":"banana","prompt":"A dot","size":"1536x1024","quality":"auto"});
    let (status, _, body) = gateway.post("/v1/images/generations", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply = read(body.as_bytes());
    // Not the sketch from its thoughts.
    assert_eq!(reply["data"], json!([{"b64_json":"QUJD"}]));
    assert_eq!(
        reply["usage"]["output_tokens_details"]["image_tokens"],
        1_120
    );
    // 1,000 in, 200 of thought, and the picture.
    assert_eq!(gateway.cost(), 1_500 + 1_500 + 33_600);
    let (_, headers, sent) = gateway.sent();
    assert_eq!(headers["x-goog-api-key"], "secret");
    let settings = &read(&sent)["generationConfig"]["imageConfig"];
    assert_eq!(settings, &json!({"aspectRatio":"3:2"}));

    let picture = Part::bytes(b"ABC".to_vec())
        .file_name("dot.png")
        .mime_str("image/png");
    let form = Form::new()
        .text("model", "banana")
        .text("prompt", "Make it red")
        .part("image", picture.unwrap());
    let request = (gateway.client)
        .post(format!("{}/v1/images/edits", gateway.url))
        .multipart(form);
    let (status, _, body) = gateway.answer(request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let parts = &read(&gateway.sent().2)["contents"][0]["parts"];
    assert_eq!(
        parts[1]["inlineData"],
        json!({"mimeType":"image/png","data":"QUJD"})
    );

    let path = "/v1/images/generations";
    for (path, more) in [
        (path, json!({"n":2})),
        (path, json!({"size":"4K"})),
        (path, json!({"size":"3000x100"})),
        (path, json!({"response_format":"url"})),
        // Its pictures cost more than the text that chats are charged for.
        (
            "/v1/chat/completions",
            json!({"messages":[{"role":"user","content":"Draw"}]}),
        ),
    ] {
        let mut body = json!({"model":"banana","prompt":"A dot"});
        (body.as_object_mut().unwrap()).extend(more.as_object().unwrap().clone());
        let (status, _, body) = gateway.post(path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

/// With a listed price, an image without a size gets the one that the price is for.
#[test]
fn listed_models_have_prices_for_what_they_do() {
    use super::super::{
        config::Api,
        media_requests::prepare,
        prices::{today, List},
    };
    let route = |provider: &str, model: &str| {
        let settings = serde_json::from_value(json!({"provider":provider,"model":model})).unwrap();
        List::shipped().resolve(&settings, today()).unwrap()
    };
    let cost = |route: &super::super::config::Route, api: Api, body: Value| {
        let request = prepare(api, body, &[], route).unwrap();
        (route.prices.reserve(request.demand).unwrap(), request.body)
    };
    let flux = route("fal", "fal-ai/flux/dev");
    let (price, body) = cost(&flux, Api::Images, json!({"prompt":"A dot"}));
    assert_eq!(body["size"], "1024x1024");
    let (wide, _) = cost(
        &flux,
        Api::Images,
        json!({"prompt":"A dot","size":"1536x1024"}),
    );
    assert_eq!(wide, price * 2);
    assert!(prepare(
        Api::Images,
        json!({"prompt":"A dot","size":"3000x3000"}),
        &[],
        &flux
    )
    .is_err());
    // The names of vector styles don't always say so.
    for (style, fits) in [
        ("Vector art", false),
        ("Linocut", false),
        ("Photorealism", true),
    ] {
        let body = json!({"prompt":"A dot","style":style});
        let raster = route("recraft", "recraftv3");
        assert_eq!(
            prepare(Api::Images, body.clone(), &[], &raster).is_ok(),
            fits,
            "{style}"
        );
        let vector = route("recraft", "recraftv3_vector");
        assert!(prepare(Api::Images, body, &[], &vector).is_ok());
    }
    let (price, _) = cost(
        &route("recraft", "recraftv4_1"),
        Api::Images,
        json!({"prompt":"A dot"}),
    );
    assert!(price > 0);
    for (provider, model) in [
        ("deepgram", "aura-2-thalia-en"),
        ("elevenlabs", "eleven_v4"),
    ] {
        let body = json!({"input":"Hello","voice":"alloy"});
        assert!(cost(&route(provider, model), Api::Speech, body).0 > 0);
    }
    let (price, _) = cost(
        &route("voyage", "voyage-4"),
        Api::Embeddings,
        json!({"input":"Hello"}),
    );
    assert!(price > 0);
}

#[tokio::test]
async fn ranking_looks_the_same_at_every_provider() {
    let gateway = Harness::start().await;
    let ask = |model: &str, more: Value| {
        let mut body = json!({"model":model,"query":"Italy","documents":["Paris",{"text":"Rome"}]});
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        body
    };
    let best = json!([{"index":1,"relevance_score":0.9,"document":{"text":"Rome"}}]);
    let both = json!([{"index":1,"relevance_score":0.9},{"index":0,"relevance_score":0.1}]);
    for (model, cost) in [("bedrock", 2_000), ("google", 2_000), ("deepinfra", 20)] {
        let one = ask(model, json!({"top_n":1,"return_documents":true}));
        let (status, _, body) = gateway.post("/v2/rerank", one).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(read(body.as_bytes())["results"], best, "{model}");
        assert_eq!(gateway.cost(), cost, "{model}");
        // Amazon doesn't say what it billed, so the cost can be corrected later.
        let rows = gateway.ledger.report(None, 20).unwrap();
        let row = rows.iter().find(|row| row.cost_micros.is_some()).unwrap();
        let is_estimate = row.outcome == "completed_estimate";
        assert_eq!(is_estimate, model == "bedrock", "{}", row.outcome);
        let (_, _, body) = gateway.post("/v1/rerank", ask(model, json!({}))).await;
        assert_eq!(read(body.as_bytes())["results"], both, "{model}");
        for wrong in [
            json!({"top_n":0}),
            json!({"max_chunks_per_doc":3}),
            json!({"documents":[{"title":"Rome"}]}),
        ] {
            let (status, _, body) = gateway.post("/v1/rerank", ask(model, wrong)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{model} {body}");
        }
    }
    let sent = |model: &'static str| {
        let body = ask(model, json!({"top_n":1}));
        let gateway = &gateway;
        async move {
            gateway.post("/v1/rerank", body).await;
            read(&gateway.sent().2)
        }
    };
    let text = |text: &str| json!({"type":"INLINE","inlineDocumentSource":{"type":"TEXT","textDocument":{"text":text}}});
    let model =
        json!({"modelArn":"arn:aws:bedrock:us-east-1::foundation-model/cohere.rerank-v3-5:0"});
    let asked = json!({"queries":[{"type":"TEXT","textQuery":{"text":"Italy"}}],
        "sources":[text("Paris"),text("Rome")],
        "rerankingConfiguration":{"type":"BEDROCK_RERANKING_MODEL",
            "bedrockRerankingConfiguration":{"modelConfiguration":model,"numberOfResults":1}}});
    assert_eq!(sent("bedrock").await, asked);
    let asked = json!({"model":"semantic-ranker-default-005","query":"Italy","topN":1,
        "records":[{"id":"0","content":"Paris"},{"id":"1","content":"Rome"}],
        "ignoreRecordDetailsInResponse":true});
    assert_eq!(sent("google").await, asked);
    let asked = json!({"queries":["Italy","Italy"],"documents":["Paris","Rome"]});
    assert_eq!(sent("deepinfra").await, asked);

    // More than 100 documents are another search. Google never counts a long one twice.
    let many = |size: usize| json!({"documents":vec!["a".repeat(size); 101]});
    gateway.post("/v1/rerank", ask("google", many(5_000))).await;
    assert_eq!(gateway.cost(), 4_000);
    gateway.post("/v1/rerank", ask("bedrock", many(100))).await;
    assert_eq!(gateway.cost(), 4_000);
    gateway
        .post("/v1/rerank", ask("bedrock", many(5_000)))
        .await;
    assert!(gateway.cost() > 4_000);
    // A long question doesn't make every letter a search.
    let long = json!({"query":"q".repeat(1_000),"documents":vec!["a".repeat(1_000); 100]});
    gateway.post("/v1/rerank", ask("bedrock", long)).await;
    assert_eq!(gateway.cost(), 2_000);
    // Amazon refuses to return more results than there are documents.
    gateway
        .post("/v1/rerank", ask("bedrock", json!({"top_n":10})))
        .await;
    let settings = &read(&gateway.sent().2)["rerankingConfiguration"];
    assert_eq!(
        settings["bedrockRerankingConfiguration"]["numberOfResults"],
        2
    );
}

#[test]
fn ranking_names_models_and_keys_as_the_providers_know_them() {
    use super::{request, Api, Content, RouteSettings};
    let sent = |route: Value| {
        let route: RouteSettings = serde_json::from_value(route).unwrap();
        let format = route.format_for(Api::Rerank).unwrap();
        let body = json!({"query":"q","documents":["a"]});
        match request(format, Api::Rerank, &route, &body, &[]) {
            Ok(sent) => match sent.body {
                Content::Json(body) => Ok(body),
                _ => panic!("a body that isn't JSON"),
            },
            Err(err) => Err(err.to_string()),
        }
    };
    let google =
        json!({"provider":"vertex","project":"p","model":"google/semantic-ranker-default-005"});
    assert_eq!(
        sent(google).unwrap()["model"],
        "semantic-ranker-default-005"
    );
    let mut bedrock =
        json!({"provider":"bedrock","region":"us-east-1","model":"cohere.rerank-v3-5:0"});
    assert!(sent(bedrock.clone()).is_ok());
    bedrock["key_env"] = json!("KEY");
    let refused = sent(bedrock).unwrap_err();
    assert!(refused.contains("AWS credentials"), "{refused}");
}

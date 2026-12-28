//! watsonx, SageMaker and Replicate, from the client's request to the ledger.

use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::super::{
    cloud::tests::frame,
    config::{Api, Config, RouteSettings},
    ledger::{test_path, Ledger},
    media_tests::serve,
};

type Call = (Method, String, HeaderMap, Value);
type Calls = Arc<Mutex<Vec<Call>>>;

struct Harness {
    url: String,
    calls: Calls,
    ledger: Ledger,
    client: reqwest::Client,
    _dir: TempDir,
}

const VERSION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn chunk(text: &str, reason: Value) -> String {
    let choice = json!({"index":0,"delta":{"content":text},"finish_reason":reason});
    format!(
        "id: 1\nevent: message\ndata: {}\n\n",
        json!({"choices":[choice]})
    )
}

fn events(text: String) -> Response {
    ([("content-type", "text/event-stream")], text).into_response()
}

fn schema(name: &str) -> Value {
    let number = json!({"type":"integer"});
    let fields = match name {
        "llama" => json!({"prompt":{"type":"string"},"system_prompt":{"type":"string"},
            "max_tokens":number,"temperature":{"type":"number"},"stop_sequences":{"type":"string"}}),
        "gpt" => json!({"prompt":{"type":"string"},"messages":{"type":"array"},
            "max_completion_tokens":{"type":"integer","minimum":16}}),
        "endless" => json!({"prompt":{"type":"string"}}),
        "flux" => json!({"prompt":{"type":"string"},"num_outputs":{"type":"integer","maximum":4},
            "aspect_ratio":{"allOf":[{"$ref":"#/components/schemas/aspect_ratio"}]},
            "output_format":{"enum":["webp","jpg","png"]}}),
        other => panic!("unexpected model {other}"),
    };
    json!({"id":VERSION,"openapi_schema":{"components":{"schemas":{"Input":{"properties":fields},
        "aspect_ratio":{"enum":["1:1","16:9","3:2"]}}}}})
}

async fn replicate(path: &str, body: &Value, base: &str, calls: &Calls) -> Response {
    let prompt = body["input"].to_string();
    let polls = |id: &str| {
        let end = format!("/predictions/{id}");
        let calls = calls.lock().unwrap();
        calls.iter().filter(|call| call.1.ends_with(&end)).count()
    };
    let tokens = json!({"input_token_count":12,"output_token_count":3,"predict_time":0.2});
    match path {
        "/models/meta/llama" => {
            Json(json!({"is_official":true,"latest_version":schema("llama")})).into_response()
        }
        "/models/openai/gpt" => {
            Json(json!({"is_official":true,"latest_version":schema("gpt")})).into_response()
        }
        "/models/some/endless" => {
            Json(json!({"is_official":true,"latest_version":schema("endless")})).into_response()
        }
        "/models/bfl/flux" => {
            Json(json!({"is_official":false,"latest_version":schema("flux")})).into_response()
        }
        "/models/no/body" => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail":"No such model."})),
        )
            .into_response(),
        "/deployments/me/mine" => {
            Json(json!({"current_release":{"model":"meta/llama","version":VERSION}}))
                .into_response()
        }
        path if path.starts_with("/models/meta/llama/versions/") => {
            Json(schema("llama")).into_response()
        }
        path if path.ends_with("/cancel") => Json(json!({})).into_response(),
        "/predictions/slow" if polls("slow") > 1 => Json(json!({"id":"slow","status":"succeeded",
            "output":["It"," took"," a while"],"metrics":tokens}))
        .into_response(),
        "/predictions/quick" => Json(json!({"id":"quick","status":"succeeded",
            "output":["Hi"," there","!"],"metrics":tokens}))
        .into_response(),
        "/predictions/slow" | "/predictions/never" => {
            Json(json!({"id":"x","status":"processing"})).into_response()
        }
        "/stream" => events(
            "event: output\ndata: Hi\n\nevent: output\ndata:  there\n\nevent: done\ndata: {}\n\n"
                .to_owned(),
        ),
        "/image.png" => "PNG".into_response(),
        path if path.ends_with("/predictions") => {
            let made = |more: Value| {
                let mut all = json!({"id":"quick","status":"starting"});
                all.as_object_mut()
                    .unwrap()
                    .extend(more.as_object().unwrap().clone());
                (StatusCode::CREATED, Json(all)).into_response()
            };
            if prompt.contains("fail") {
                return made(json!({"status":"failed","error":"It broke."}));
            }
            if prompt.contains("slow") {
                return made(json!({"id":"slow"}));
            }
            if prompt.contains("never") {
                return made(json!({"id":"never"}));
            }
            if prompt.contains("a cat") {
                return made(json!({"status":"succeeded",
                    "output":[format!("{base}/image.png"),"https://evil.example/x.png"]}));
            }
            made(json!({"urls":{"stream":format!("{base}/stream")}}))
        }
        other => panic!("unexpected call {other}"),
    }
}

async fn answers(
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    base: String,
    calls: Calls,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let call = (method, uri.to_string(), headers.clone(), body.clone());
    calls.lock().unwrap().push(call);
    let usage = json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":15});
    let whole = json!({"id":"c","object":"chat.completion","choices":[{"index":0,
        "message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],"usage":usage});
    let text = body.to_string();
    let last = format!(
        "data: {}\n\n",
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}})
    );
    match uri.path() {
        "/ml/v1/chat/completions" | "/ml/v1/deployments/abc/chat/completions" => {
            if text.contains("cut off") {
                return events(chunk("Hel", Value::Null));
            }
            match body["stream"] == true {
                true => events(chunk("Hel", Value::Null) + &chunk("lo", json!("stop")) + &last),
                false => Json(whole).into_response(),
            }
        }
        "/ml/v1/text/embeddings" => Json(json!({"model_id":"slate","results":[
            {"embedding":[0.5,-1.0]},{"embedding":[1.0,2.0]}],"input_token_count":7}))
        .into_response(),
        "/ml/v1/text/rerank" => Json(json!({"model_id":"ranker","results":[
            {"index":1,"score":0.9},{"index":0,"score":0.1}],"input_token_count":20}))
        .into_response(),
        "/endpoints/chatty/invocations" => {
            if text.contains("too much") {
                let said = json!({"error":{"message":"Too long.","type":"BadRequestError"}});
                let error = json!({"ErrorCode":"CLIENT_ERROR_FROM_MODEL","OriginalStatusCode":400,
                    "Message":"Received client error (400)","OriginalMessage":said.to_string()});
                return (StatusCode::FAILED_DEPENDENCY, Json(error)).into_response();
            }
            Json(whole).into_response()
        }
        "/endpoints/chatty/invocations-response-stream" => {
            let all = chunk("Hel", Value::Null) + &chunk("lo", json!("stop")) + &last;
            // The parts end anywhere.
            let part = [(":event-type", "PayloadPart"), (":message-type", "event")];
            let mut bytes: Vec<u8> = Vec::new();
            let failure = [
                (":exception-type", "ModelStreamError"),
                (":message-type", "exception"),
            ];
            if text.contains("breaks") {
                bytes.extend(frame(&part, &all[..60]));
                bytes.extend(frame(&failure, r#"{"Message":"The model crashed."}"#));
            } else {
                let parts = all.as_bytes().chunks(17);
                for text in parts.map(|text| std::str::from_utf8(text).unwrap()) {
                    bytes.extend(frame(&part, text));
                }
            }
            (
                [("content-type", "application/vnd.amazon.eventstream")],
                bytes,
            )
                .into_response()
        }
        "/endpoints/vectors/invocations" => Json(json!([[0.5, 1.0]])).into_response(),
        "/v1/flux-2-pro" => {
            assert_eq!(headers["x-key"], "secret");
            assert!(headers.get("authorization").is_none());
            let id = if text.contains("rude") {
                "rude"
            } else {
                "good"
            };
            let id = if text.contains("astray") { "" } else { id };
            let next = match id {
                "" => "https://evil.example/v1/get_result".to_owned(),
                id => format!("{base}/get_result?id={id}"),
            };
            Json(json!({"id":"1","polling_url":next,"cost":3})).into_response()
        }
        "/v1/get_result" => {
            assert_eq!(headers["x-key"], "secret");
            if uri.query() == Some("id=rude") {
                return Json(json!({"id":"1","status":"Request Moderated"})).into_response();
            }
            let done =
                json!({"id":"1","status":"Ready","result":{"sample":format!("{base}/image.png")}});
            Json(done).into_response()
        }
        path => {
            let path = path.strip_prefix("/v1").unwrap_or(path).to_owned();
            replicate(&path, &body, &base, &calls).await
        }
    }
}

impl Harness {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&test_path(dir.path())).unwrap();
        let calls = Calls::default();
        let seen = calls.clone();
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", socket.local_addr().unwrap());
        let base = format!("{host}/v1");
        let own = base.clone();
        let mock = Router::new().fallback(any(move |method, uri, headers, body| {
            answers(method, uri, headers, body, own.clone(), seen.clone())
        }));
        tokio::spawn(async move { axum::serve(socket, mock).await });
        let tokens =
            json!({"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000});
        let route = |provider: &str, model: &str, more: Value| {
            let mut route = json!({"provider":provider,"model":model,"retries":0,
                "context_tokens":8_000,"max_output_tokens":100,"prices":tokens});
            match provider {
                "sagemaker" => {
                    route["base_url"] = json!(host);
                    route["region"] = json!("us-east-1");
                }
                "watsonx" => {
                    route["base_url"] = json!(host);
                    route["key_env"] = json!("PROVIDER");
                    route["project"] = json!("p-1");
                }
                _ => {
                    route["base_url"] = json!(base);
                    route["key_env"] = json!("PROVIDER");
                }
            }
            let more = more.as_object().unwrap().clone();
            route.as_object_mut().unwrap().extend(more);
            route
        };
        let images = json!({"prices":{"media":{"micros_per_image":{"any":3_000}}},
            "context_tokens":null,"max_output_tokens":null});
        let routes = json!({
            "granite": route("watsonx", "ibm/granite-4-h-small", json!({})),
            "deployed": route("watsonx", "deployment/abc", json!({"project":"space:s-1"})),
            "slate": route("watsonx", "ibm/slate", json!({"max_output_tokens":1})),
            "chatty": route("sagemaker", "chatty/part-1", json!({})),
            "vectors": route("sagemaker", "vectors", json!({"max_output_tokens":1})),
            "llama": route("replicate", "meta/llama", json!({})),
            "mine": route("replicate", "deployments/me/mine", json!({})),
            "gpt": route("replicate", "openai/gpt", json!({})),
            "endless": route("replicate", "some/endless", json!({})),
            "nobody": route("replicate", "no/body", json!({})),
            "flux": route("replicate", "bfl/flux", images.clone()),
            "flux2": route("black_forest_labs", "flux-2-pro", images),
            "sized": route("black_forest_labs", "flux-2-pro",
                json!({"prices":{"media":{"micros_per_image":{"1024x1024":3_000,"2048x2048":7_500}}}})),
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

    async fn post(&self, path: &str, body: Value) -> (StatusCode, String) {
        let request = self.client.post(format!("{}{path}", self.url)).json(&body);
        let response = request.bearer_auth("app-key").send().await.unwrap();
        (response.status(), response.text().await.unwrap())
    }

    async fn chat(&self, model: &str, says: &str, more: Value) -> (StatusCode, String) {
        let mut body = json!({"model":model,"messages":[{"role":"system","content":"Be brief."},
            {"role":"user","content":says}]});
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        self.post("/v1/chat/completions", body).await
    }

    fn sent(&self) -> Call {
        self.calls.lock().unwrap().last().unwrap().clone()
    }

    /// The last body that asked for a prediction.
    fn input(&self) -> (String, Value) {
        let calls = self.calls.lock().unwrap();
        let mut made = calls.iter().rev();
        let call = made.find(|call| call.0 == Method::POST && !call.1.ends_with("/cancel"));
        call.map(|call| (call.1.clone(), call.3.clone())).unwrap()
    }

    fn last(&self) -> (String, i64) {
        let row = self.ledger.report(None, 1).unwrap().remove(0);
        (row.outcome, row.cost_micros.unwrap_or(0))
    }
}

fn read(body: &str) -> Value {
    serde_json::from_str(body).unwrap()
}

/// The text of a stream, which has to end as OpenAI's do.
fn told(body: &str) -> String {
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");
    let lines = body.lines().filter_map(|line| line.strip_prefix("data: "));
    lines
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter_map(|event| {
            let text = &event["choices"][0]["delta"]["content"];
            text.as_str().map(str::to_owned)
        })
        .collect()
}

#[tokio::test]
async fn watsonx_chats_embeds_and_ranks() {
    let gateway = Harness::start().await;
    let more = json!({"tool_choice":"auto","stop":"END","max_tokens":50,
        "tools":[{"type":"function","function":{"name":"f","parameters":{}}}]});
    let (status, body) = gateway.chat("granite", "Hi", more).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(read(&body)["choices"][0]["message"]["content"], "Hello");
    let (_, url, headers, sent) = gateway.sent();
    assert_eq!(url, "/ml/v1/chat/completions");
    // IBM's token service is only for IBM's own addresses.
    assert_eq!(headers["authorization"], "Bearer secret");
    assert_eq!(sent["model"], "ibm/granite-4-h-small");
    assert_eq!(sent["project_id"], "p-1");
    assert_eq!(sent["max_completion_tokens"], 50);
    assert_eq!(sent["tool_choice_option"], "auto");
    assert_eq!(sent["stop"], json!(["END"]));
    assert!(sent["tool_choice"].is_null() && sent["max_tokens"].is_null());
    assert_eq!(gateway.last(), ("completed".into(), 20));

    let (_, body) = gateway.chat("granite", "Hi", json!({"stream":true})).await;
    assert_eq!(told(&body), "Hello");
    assert_eq!(gateway.last(), ("completed".into(), 20));
    assert!(gateway.sent().3["stream_options"].is_null());

    // Without a reason to stop it was cut off, and doesn't look finished.
    let body = json!({"model":"granite","stream":true,
        "messages":[{"role":"user","content":"cut off"}]});
    let (_, body) = gateway.post("/v1/chat/completions", body).await;
    assert!(
        body.contains("was cut off") && !body.contains("[DONE]"),
        "{body}"
    );
    assert_eq!(gateway.last().0, "interrupted_estimate");

    let (status, _) = gateway.chat("deployed", "Hi", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let (_, url, _, sent) = gateway.sent();
    assert_eq!(url, "/ml/v1/deployments/abc/chat/completions");
    assert!(sent["model"].is_null() && sent["space_id"].is_null());

    let embed = |format: &str| json!({"model":"slate","input":["a","b"],"encoding_format":format});
    let (_, body) = gateway.post("/v1/embeddings", embed("float")).await;
    let body = read(&body);
    assert_eq!(body["data"][1]["embedding"], json!([1.0, 2.0]));
    assert_eq!(body["usage"]["prompt_tokens"], 7);
    let (_, url, _, sent) = gateway.sent();
    assert_eq!(url, "/ml/v1/text/embeddings?version=2025-12-02");
    let wanted = json!({"model_id":"ibm/slate","inputs":["a","b"],"project_id":"p-1"});
    assert_eq!(sent, wanted);
    assert_eq!(gateway.last(), ("completed".into(), 7));
    let (_, body) = gateway.post("/v1/embeddings", embed("base64")).await;
    assert_eq!(read(&body)["data"][0]["embedding"], "AAAAPwAAgL8=");

    let rank = json!({"model":"slate","query":"q","documents":["a",{"text":"b"}],"top_n":2,
        "return_documents":true});
    let (status, body) = gateway.post("/v1/rerank", rank).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = json!({"index":1,"relevance_score":0.9,"document":{"text":"b"}});
    assert_eq!(read(&body)["results"][0], first);
    let sent = gateway.sent().3;
    assert_eq!(sent["inputs"], json!([{"text":"a"},{"text":"b"}]));
    assert_eq!(sent["parameters"]["return_options"]["top_n"], 2);
    assert_eq!(gateway.last(), ("completed".into(), 20));

    let odd = json!({"model":"slate","input":"a","dimensions":5});
    let (status, body) = gateway.post("/v1/embeddings", odd).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn sagemaker_streams_through_its_own_framing() {
    let gateway = Harness::start().await;
    let (status, body) = gateway.chat("chatty", "Hi", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, url, _, sent) = gateway.sent();
    assert_eq!(url, "/endpoints/chatty/invocations");
    assert!(sent["model"].is_null() && sent["messages"].is_array());
    assert_eq!(gateway.last(), ("completed".into(), 20));

    let (_, body) = gateway.chat("chatty", "Hi", json!({"stream":true})).await;
    assert_eq!(told(&body), "Hello");
    assert_eq!(gateway.last(), ("completed".into(), 20));

    let (_, body) = gateway
        .chat("chatty", "breaks", json!({"stream":true}))
        .await;
    assert!(body.contains("The model crashed."), "{body}");
    assert!(!body.contains("[DONE]"));

    // What the model's server refuses is the client's mistake, and costs nothing.
    let (status, body) = gateway.chat("chatty", "too much", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(read(&body)["error"]["message"], "Too long.");
    assert_eq!(gateway.last(), ("provider_rejected".into(), 0));

    let embed = json!({"model":"vectors","input":"a"});
    let (status, body) = gateway.post("/v1/embeddings", embed).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(read(&body)["data"][0]["embedding"], json!([0.5, 1.0]));
    assert_eq!(gateway.sent().3["inputs"], json!(["a"]));
    assert_eq!(gateway.last().0, "completed_estimate");
}

#[tokio::test]
async fn replicate_waits_streams_and_counts() {
    let gateway = Harness::start().await;
    let more = json!({"max_tokens":50,"temperature":0.5,"stop":["A","B"]});
    let (status, body) = gateway.chat("llama", "slow", more).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = read(&body);
    assert_eq!(body["choices"][0]["message"]["content"], "It took a while");
    assert_eq!(body["usage"]["completion_tokens"], 3);
    let (url, sent) = gateway.input();
    assert_eq!(url, "/v1/models/meta/llama/predictions");
    let wanted = json!({"input":{"prompt":"slow","system_prompt":"Be brief.","max_tokens":50,
        "temperature":0.5,"stop_sequences":"A,B"}});
    assert_eq!(sent, wanted);
    assert_eq!(gateway.last(), ("completed".into(), 18));

    // The stream ended early, and the rest came from the prediction.
    let (_, body) = gateway
        .chat("llama", "Hi", json!({"stream":true,"max_tokens":3}))
        .await;
    assert_eq!(told(&body), "Hi there!");
    assert!(body.contains(r#""finish_reason":"length""#), "{body}");
    assert_eq!(gateway.last(), ("completed".into(), 18));

    let (status, _) = gateway.chat("mine", "slow", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gateway.input().0, "/v1/deployments/me/mine/predictions");

    let talk = json!({"messages":[{"role":"user","content":"a"},{"role":"assistant","content":"b"},
        {"role":"user","content":"slow"}]});
    gateway.chat("llama", "", talk.clone()).await;
    let prompt = "User: a\n\nAssistant: b\n\nUser: slow\n\nAssistant:";
    assert_eq!(gateway.input().1["input"]["prompt"], prompt);
    gateway.chat("gpt", "", talk.clone()).await;
    assert_eq!(gateway.input().1["input"]["messages"], talk["messages"]);

    // A setting that only tunes the answer is left out for a model without it.
    let (status, body) = gateway
        .chat("gpt", "slow", json!({"temperature":0.5}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(gateway.input().1["input"]["temperature"].is_null());

    let (status, body) = gateway.chat("llama", "fail", json!({})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body.contains("It broke."), "{body}");
    assert_eq!(gateway.last(), ("provider_error".into(), 0));

    for (model, more, why) in [
        (
            "llama",
            json!({"audio":{"voice":"a"}}),
            "doesn't support audio",
        ),
        ("llama", json!({"stop":[","]}), "comma"),
        ("gpt", json!({"max_tokens":5}), "at least 16"),
        ("endless", json!({}), "no limit for its output"),
        ("llama", json!({"n":2}), "one answer"),
        (
            "llama",
            json!({"tools":[{"type":"function","function":{"name":"f"}}]}),
            "call tools",
        ),
    ] {
        let (status, body) = gateway.chat(model, "Hi", more).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains(why), "{body}");
    }
    let (status, body) = gateway.chat("nobody", "Hi", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("No such model."), "{body}");
}

#[tokio::test]
async fn replicate_makes_images_in_the_shapes_it_has() {
    let gateway = Harness::start().await;
    let draw = |more: Value| {
        let mut body = json!({"model":"flux","prompt":"a cat"});
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        body
    };
    let path = "/v1/images/generations";
    let more =
        json!({"n":2,"size":"1792x1024","output_format":"jpeg","response_format":"b64_json"});
    let (status, body) = gateway.post(path, draw(more)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The second address isn't Replicate's, so nothing is fetched from there.
    let images = json!([{"b64_json":"UE5H"},{"url":"https://evil.example/x.png"}]);
    assert_eq!(read(&body)["data"], images);
    let (url, sent) = gateway.input();
    assert_eq!(url, "/v1/predictions");
    let input =
        json!({"num_outputs":2,"prompt":"a cat","aspect_ratio":"16:9","output_format":"jpg"});
    assert_eq!(sent, json!({"version":VERSION,"input":input}));
    assert_eq!(gateway.last(), ("completed".into(), 6_000));

    for (more, why) in [
        (json!({"size":"1024x1536"}), "1024x1536"),
        (json!({"n":5}), "up to 4"),
        (json!({"quality":"high"}), "quality"),
        (json!({"stream":true}), "streamed"),
    ] {
        let (status, body) = gateway.post(path, draw(more)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains(why), "{body}");
        assert_eq!(gateway.last().1 % 6_000, 0);
    }
}

#[tokio::test]
async fn a_prediction_that_nobody_waits_for_is_cancelled() {
    let gateway = Harness::start().await;
    let body =
        json!({"model":"llama","stream":true,"messages":[{"role":"user","content":"never"}]});
    let request = gateway
        .client
        .post(format!("{}/v1/chat/completions", gateway.url))
        .bearer_auth("app-key")
        .json(&body);
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let calls = gateway.calls.lock().unwrap();
        if calls
            .iter()
            .any(|call| call.1 == "/v1/predictions/never/cancel")
        {
            return;
        }
    }
    panic!("it still runs");
}

#[test]
fn addresses_follow_the_region_and_settings_are_checked() {
    let settings = |route: Value| -> anyhow::Result<RouteSettings> {
        let config = json!({"apps":{},"routes":{"r":route}});
        let config: Config = serde_json::from_value(config)?;
        config.validate()?;
        Ok(config.routes["r"].clone())
    };
    for (route, api, stream, url) in [
        (
            json!({"provider":"watsonx","model":"ibm/g","project":"p"}),
            Api::Chat,
            true,
            "https://us-south.ml.cloud.ibm.com/ml/v1/chat/completions",
        ),
        (
            json!({"provider":"watsonx","model":"ibm/g","project":"p","region":"ap-south-1"}),
            Api::Chat,
            true,
            "https://ap-south-1.aws.wxai.ibm.com/ml/v1/chat/completions",
        ),
        (
            json!({"provider":"sagemaker","model":"e","region":"cn-north-1"}),
            Api::Chat,
            true,
            "https://runtime.sagemaker.cn-north-1.amazonaws.com.cn/endpoints/e/invocations-response-stream",
        ),
        (
            json!({"provider":"sagemaker","model":"e/c","region":"eu-west-1"}),
            Api::Embeddings,
            false,
            "https://runtime.sagemaker.eu-west-1.amazonaws.com/endpoints/e/invocations",
        ),
    ] {
        assert_eq!(settings(route).unwrap().endpoint(api, stream), url);
    }
    for route in [
        json!({"provider":"watsonx","model":"ibm/g"}),
        json!({"provider":"watsonx","model":"ibm/g","project":"p","region":"evil.com/"}),
        json!({"provider":"watsonx","model":"m","project":"p","base_url":"https://example.com"}),
        json!({"provider":"sagemaker","model":"e"}),
        json!({"provider":"sagemaker","model":"../x","region":"us-east-1"}),
        json!({"provider":"sagemaker","model":"e","region":"us-east-1","key_env":"K"}),
        json!({"provider":"replicate","model":"flux"}),
        json!({"provider":"replicate","model":"a/b:1"}),
        json!({"provider":"replicate","model":"../b"}),
        json!({"provider":"groq","model":"m","project":"p"}),
    ] {
        assert!(settings(route.clone()).is_err(), "{route}");
    }
}

#[tokio::test]
async fn black_forest_labs_makes_images() {
    let gateway = Harness::start().await;
    let path = "/v1/images/generations";
    let body = json!({"model":"flux2","prompt":"a dog","size":"1536x1024","quality":"auto",
        "output_format":"png","response_format":"b64_json","n":1});
    let (status, body) = gateway.post(path, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(read(&body)["data"], json!([{"b64_json":"UE5H"}]));
    let sent = json!({"prompt":"a dog","width":1536,"height":1024,"output_format":"png"});
    assert_eq!(gateway.input(), ("/v1/flux-2-pro".into(), sent));
    assert_eq!(gateway.last(), ("completed".into(), 3_000));

    let (status, body) = gateway
        .post(path, json!({"model":"flux2","prompt":"rude"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("Request Moderated"), "{body}");
    assert_eq!(gateway.last().1, 0);

    // Without a size, the usual one is asked for, and that one's price counts.
    for size in [Value::Null, json!("auto")] {
        let body = json!({"model":"sized","prompt":"a dog","size":size});
        let (status, body) = gateway.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sent = gateway.input().1;
        assert_eq!(
            (&sent["width"], &sent["height"]),
            (&json!(1024), &json!(1024))
        );
        assert_eq!(gateway.last().1, 3_000);
    }

    // The key only goes to the provider itself.
    let (status, _) = gateway
        .post(path, json!({"model":"flux2","prompt":"astray"}))
        .await;
    assert!(status.is_server_error());

    let two = json!({"model":"flux2","prompt":"a dog","n":2});
    let (status, body) = gateway.post(path, two).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("one image at a time"), "{body}");
}

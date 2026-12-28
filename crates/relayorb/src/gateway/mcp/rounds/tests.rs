//! The gateway between a client, a model that follows a script, and MCP servers.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};

use crate::gateway::mcp::tests::{start, Setup};

/// What the model says in one round: a text, and calls with their arguments.
type Line = (&'static str, Vec<(&'static str, &'static str)>);

#[derive(Default)]
struct Script {
    lines: VecDeque<Line>,
    asked: Vec<Value>,
}

type Model = Arc<Mutex<Script>>;

fn events(events: Vec<Value>, end: &str) -> Response {
    let mut text = String::new();
    for event in events {
        if let Some(kind) = event["type"].as_str() {
            text += &format!("event: {kind}\n");
        }
        text += &format!("data: {event}\n\n");
    }
    ([(header::CONTENT_TYPE, "text/event-stream")], text + end).into_response()
}

async fn model(
    State(model): State<Model>,
    Path(path): Path<String>,
    Json(asked): Json<Value>,
) -> Response {
    let (round, (text, calls)) = {
        let mut model = model.lock().unwrap();
        model.asked.push(asked.clone());
        let line = model.lines.pop_front().unwrap_or(("Done.", vec![]));
        (model.asked.len(), line)
    };
    if text == "break" {
        let error = json!({"error":{"message":"no","code":"bad","type":"bad"}});
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    let streams = asked["stream"] == true;
    let id = |place: usize| format!("c{round}_{place}");
    let calls = calls.iter().enumerate();
    if path.ends_with("messages") {
        let mut content = vec![
            json!({"type":"thinking","thinking":"hm","signature":"sig"}),
            json!({"type":"text","text":text}),
        ];
        content.extend(calls.map(|(place, (name, arguments))| {
            json!({"type":"tool_use","id":id(place),"name":name,
                "input":serde_json::from_str::<Value>(arguments)
                    .unwrap_or_else(|_| (*arguments).into())})
        }));
        let reason = if text == "Cut." {
            "max_tokens"
        } else if content.len() > 2 {
            "tool_use"
        } else {
            "end_turn"
        };
        let mut message = json!({"id":format!("m{round}"),"type":"message","role":"assistant",
            "model":"m","content":content,"stop_reason":reason,"stop_sequence":null,
            "usage":{"input_tokens":10,"output_tokens":5}});
        if !streams {
            return Json(message).into_response();
        }
        let blocks = message["content"].take();
        message["content"] = json!([]);
        message["stop_reason"] = Value::Null;
        message["usage"]["output_tokens"] = 1.into();
        let mut all = vec![json!({"type":"message_start","message":message})];
        for (index, block) in blocks.as_array().unwrap().iter().enumerate() {
            let mut empty = block.clone();
            let deltas = match block["type"].as_str().unwrap() {
                "thinking" => {
                    empty["thinking"] = "".into();
                    empty["signature"] = "".into();
                    vec![
                        json!({"type":"thinking_delta","thinking":"hm"}),
                        json!({"type":"signature_delta","signature":"sig"}),
                    ]
                }
                "text" => {
                    empty["text"] = "".into();
                    let (one, two) = text.split_at(text.len() / 2);
                    vec![
                        json!({"type":"text_delta","text":one}),
                        json!({"type":"text_delta","text":two}),
                    ]
                }
                _ => {
                    empty["input"] = json!({});
                    let input = match &block["input"] {
                        Value::String(broken) => broken.clone(),
                        input => input.to_string(),
                    };
                    let (one, two) = input.split_at(1);
                    vec![
                        json!({"type":"input_json_delta","partial_json":one}),
                        json!({"type":"input_json_delta","partial_json":two}),
                    ]
                }
            };
            all.push(json!({"type":"content_block_start","index":index,"content_block":empty}));
            all.extend(
                deltas
                    .into_iter()
                    .map(|delta| json!({"type":"content_block_delta","index":index,"delta":delta})),
            );
            all.push(json!({"type":"content_block_stop","index":index}));
        }
        all.push(
            json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},
            "usage":{"output_tokens":5}}),
        );
        all.push(json!({"type":"message_stop"}));
        return events(all, "");
    }
    if path.ends_with("responses") {
        let mut output = vec![
            json!({"type":"message","id":format!("msg{round}"),"role":"assistant",
            "status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}),
        ];
        output.extend(calls.map(|(place, (name, arguments))| {
            json!({"type":"function_call","id":format!("f{}", id(place)),"call_id":id(place),
                "name":name,"arguments":arguments,"status":"completed"})
        }));
        let response = json!({"id":format!("r{round}"),"object":"response","status":"completed",
            "model":"m","output":output,"tools":asked["tools"],"tool_choice":asked["tool_choice"],
            "usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":0},
                "output_tokens":5,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":15}});
        if !streams {
            return Json(response).into_response();
        }
        let mut begun = response.clone();
        begun["output"] = json!([]);
        begun["status"] = "in_progress".into();
        begun["usage"] = Value::Null;
        let mut all = vec![
            json!({"type":"response.created","response":begun}),
            json!({"type":"response.in_progress","response":begun}),
        ];
        for (index, item) in output.iter().enumerate() {
            all.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
            if index == 0 {
                all.push(json!({"type":"response.output_text.delta","output_index":0,
                    "item_id":item["id"],"content_index":0,"delta":text}));
            }
            all.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
        }
        all.push(json!({"type":"response.completed","response":response}));
        for (number, event) in all.iter_mut().enumerate() {
            event["sequence_number"] = number.into();
        }
        return events(all, "");
    }
    let calls: Vec<Value> = calls
        .map(|(place, (name, arguments))| {
            json!({"index":place,"id":id(place),"type":"function",
                "function":{"name":name,"arguments":arguments}})
        })
        .collect();
    let reason = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let usage = json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":15});
    let about = json!({"id":format!("chat{round}"),"created":1,"model":"m"});
    let with = |more: Value| {
        let mut all = about.clone();
        for (name, value) in more.as_object().unwrap() {
            all[name] = value.clone();
        }
        all
    };
    if !streams {
        let mut message = json!({"role":"assistant","content":text});
        if !calls.is_empty() {
            message["tool_calls"] = calls.into();
        }
        return Json(with(json!({"object":"chat.completion","usage":usage,
            "choices":[{"index":0,"message":message,"finish_reason":reason}]})))
        .into_response();
    }
    let chunk = |delta: Value, reason: Value| {
        with(json!({"object":"chat.completion.chunk",
            "choices":[{"index":0,"delta":delta,"finish_reason":reason}]}))
    };
    let mut all = vec![
        // Azure begins with what its filters say.
        with(json!({"object":"chat.completion.chunk","choices":[],"prompt_filter_results":[]})),
        chunk(json!({"role":"assistant","content":""}), Value::Null),
    ];
    if !text.is_empty() {
        all.push(chunk(json!({"content":text}), Value::Null));
    }
    for call in calls {
        let mut first = call.clone();
        let arguments = first["function"]["arguments"].take();
        first["function"]["arguments"] = "".into();
        all.push(chunk(json!({"tool_calls":[first]}), Value::Null));
        for letter in arguments.as_str().unwrap().chars() {
            let piece = json!({"index":call["index"],"function":{"arguments":letter.to_string()}});
            all.push(chunk(json!({"tool_calls":[piece]}), Value::Null));
        }
    }
    all.push(chunk(json!({}), reason.into()));
    all.push(with(
        json!({"object":"chat.completion.chunk","choices":[],"usage":usage}),
    ));
    events(all, "data: [DONE]\n\n")
}

struct Stage {
    setup: Setup,
    model: Model,
}

const PATHS: [&str; 3] = ["chat/completions", "responses", "messages"];

/// A gateway with an MCP server `files`, and one with a price.
async fn stage(lines: Vec<Line>, extra: Value) -> Stage {
    let script = Model::default();
    script.lock().unwrap().lines = lines.into();
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/v1", socket.local_addr().unwrap());
    let app = Router::new()
        .route("/{*path}", post(model))
        .with_state(script.clone());
    tokio::spawn(async move { axum::serve(socket, app).await });
    let mut servers = json!({"files":{},"paid":{"call_price_micros":1000}});
    let mut extra = extra;
    let extra = extra.as_object_mut().unwrap();
    if extra.shift_remove("searching").is_some() {
        servers["web"] = json!({"search":"tavily","headers":{"authorization":"Bearer k"}});
    }
    let prices =
        json!({"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000});
    let mut config = json!({"routes":{}});
    for (name, provider) in [("main", "openai"), ("other", "anthropic")] {
        config["routes"][name] = json!({"provider":provider,"model":"m","key_env":"PROVIDER",
            "base_url":address,"context_tokens":100_000,"max_output_tokens":100,"prices":prices});
    }
    for (name, value) in extra {
        config[name.as_str()] = value.clone();
    }
    Stage {
        setup: start(servers, config).await,
        model: script,
    }
}

/// The same with a search service.
async fn searching(lines: Vec<Line>, extra: Value) -> Stage {
    let mut extra = extra;
    extra["searching"] = true.into();
    stage(lines, extra).await
}

impl Stage {
    async fn post(&self, path: &str, body: &Value) -> reqwest::Response {
        let gateway = &self.setup.gateway;
        let sent = gateway.client.post(format!("{}/v1/{path}", gateway.url));
        sent.bearer_auth("app-key").json(body).send().await.unwrap()
    }

    /// Asks with the tools of `files` and `paid`, and with `more` in the request.
    async fn ask(&self, path: &str, more: Value) -> (StatusCode, Value) {
        let response = self.post(path, &request(path, more)).await;
        (response.status(), response.json().await.unwrap())
    }

    /// The same as a stream. Returns its events.
    async fn stream(&self, path: &str, mut more: Value) -> Vec<Value> {
        more["stream"] = true.into();
        if path == "chat/completions" {
            more["stream_options"] = json!({"include_usage":true});
        }
        let response = self.post(path, &request(path, more)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let text = response.text().await.unwrap();
        let lines = text.lines().filter_map(|line| line.strip_prefix("data: "));
        lines
            .filter(|line| *line != "[DONE]")
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn asked(&self) -> Vec<Value> {
        self.model.lock().unwrap().asked.clone()
    }
}

fn mcp() -> Value {
    json!({"type":"mcp","server_label":"tools","server_url":"litellm_proxy",
        "require_approval":"never"})
}

fn request(path: &str, more: Value) -> Value {
    let question = json!([{"role":"user","content":"Go"}]);
    let mut request = match path {
        "responses" => json!({"model":"main","input":"Go"}),
        "messages" => json!({"model":"other","max_tokens":50,"messages":question}),
        _ => json!({"model":"main","messages":question}),
    };
    request["tools"] = json!([mcp()]);
    for (name, value) in more.as_object().unwrap() {
        request[name] = value.clone();
    }
    request
}

/// The names of the tools that the model was offered.
fn offered(asked: &Value) -> Vec<&str> {
    let tools = asked["tools"].as_array().unwrap().iter();
    tools
        .map(|tool| {
            tool["name"]
                .as_str()
                .or(tool["function"]["name"].as_str())
                .unwrap()
        })
        .collect()
}

#[tokio::test]
async fn the_gateway_runs_tools_until_there_is_an_answer() {
    for path in PATHS {
        let lines = vec![
            (
                "Let me look.",
                vec![("files-read", r#"{"a":1}"#), ("paid-write", "{}")],
            ),
            ("", vec![("files-fails", "{}")]),
            ("Found it.", vec![]),
        ];
        let stage = stage(lines, json!({})).await;
        let choice = match path {
            "messages" => json!({"type":"any"}),
            _ => "required".into(),
        };
        let (status, answer) = stage.ask(path, json!({"tool_choice":choice})).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        let asked = stage.asked();
        assert_eq!(asked.len(), 3, "{path}");
        assert!(offered(&asked[0]).contains(&"files-read"), "{path}");
        // A model that must call something could never answer.
        assert_eq!(asked[0]["tool_choice"], choice);
        let free = asked[1]["tool_choice"]
            .as_str()
            .or(asked[1]["tool_choice"]["type"].as_str());
        assert_eq!(free, Some("auto"), "{path}");
        let last = asked[2].to_string();
        for part in [
            "files did read",
            "paid did write",
            "files did fails",
            "Let me look.",
        ] {
            assert!(last.contains(part), "{path} {part}: {last}");
        }
        assert_eq!(stage.setup.calls_at("files"), 2);

        // The client sees what ran, what failed and what all of it used.
        let text = answer.to_string();
        assert!(text.contains("Found it."), "{answer}");
        match path {
            "responses" => {
                assert!(last.contains("Error: files did fails"));
                let kinds: Vec<&str> = answer["output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| item["type"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    kinds,
                    [
                        "mcp_list_tools",
                        "message",
                        "mcp_call",
                        "mcp_call",
                        "message",
                        "mcp_call",
                        "message"
                    ]
                );
                assert_eq!(answer["output"][2]["output"], "files did read");
                assert_eq!(answer["output"][2]["server_label"], "files");
                assert_eq!(answer["output"][5]["error"], "files did fails");
                assert_eq!(answer["usage"]["total_tokens"], 45);
                assert_eq!(answer["tools"], json!([mcp()]));
            }
            "messages" => {
                assert_eq!(asked[2]["messages"][4]["content"][0]["is_error"], true);
                // Thinking has to go back as it was.
                assert_eq!(asked[1]["messages"][1]["content"][0]["signature"], "sig");
                let block =
                    answer["content"].as_array().unwrap().iter().find(|block| {
                        block["type"] == "mcp_tool_result" && block["is_error"] == true
                    });
                assert_eq!(block.unwrap()["content"][0]["text"], "files did fails");
                assert_eq!(answer["stop_reason"], "end_turn");
                assert_eq!(answer["usage"]["output_tokens"], 15);
            }
            _ => {
                assert!(last.contains("Error: files did fails"));
                let message = &answer["choices"][0]["message"];
                assert_eq!(message["content"], "Found it.");
                assert_eq!(message["mcp_calls"][2]["is_error"], true);
                assert_eq!(message["mcp_calls"][0]["output"], "files did read");
                assert_eq!(answer["usage"]["prompt_tokens"], 30);
            }
        }
        // Three rounds and three calls, each in the ledger with its own cost.
        let rows = stage.setup.gateway.ledger.report(None, 10).unwrap();
        assert_eq!(rows.len(), 6, "{path}");
        let spent: i64 = rows.iter().filter_map(|row| row.cost_micros).sum();
        assert_eq!(spent, 3 * 20 + 1000, "{path}");
    }
}

/// The cost that the client is told has every round and every call in it.
#[tokio::test]
async fn the_cost_covers_all_rounds_and_tools() {
    for (path, streams) in PATHS.iter().flat_map(|path| [(path, false), (path, true)]) {
        let lines = vec![
            ("Let me look.", vec![("paid-write", "{}")]),
            ("Found it.", vec![]),
        ];
        let stage = stage(lines, json!({})).await;
        let sent = request(path, json!({"stream":streams}));
        let response = stage.post(path, &sent).await;
        let header = response.headers().get("x-relayorb-cost-micros").cloned();
        let text = response.text().await.unwrap();
        let told = match streams {
            false => header.unwrap().to_str().unwrap().to_owned(),
            true => {
                let notes: Vec<&str> = (text.lines())
                    .filter_map(|line| line.strip_prefix(": x-relayorb-cost-micros: "))
                    .collect();
                assert_eq!(notes.len(), 1, "{path}: {text}");
                notes[0].to_owned()
            }
        };
        let rows = stage.setup.gateway.ledger.report(None, 10).unwrap();
        assert_eq!(rows.len(), 3);
        let spent: i64 = rows.iter().filter_map(|row| row.cost_micros).sum();
        assert!(spent > 1000);
        assert_eq!(told, spent.to_string(), "{path} {streams}");
    }
}

#[tokio::test]
async fn streams_show_everything_in_one_piece() {
    for path in PATHS {
        let lines = vec![
            ("Let me look.", vec![("files-read", r#"{"a":1}"#)]),
            ("Found it.", vec![]),
        ];
        let stage = stage(lines, json!({})).await;
        let events = stage.stream(path, json!({})).await;
        let asked = stage.asked();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].to_string().contains("files did read"), "{path}");
        let all = json!(events).to_string();
        assert!(
            !all.contains("files-read") || path == "responses",
            "{path}: {all}"
        );
        match path {
            "responses" => {
                for (number, event) in events.iter().enumerate() {
                    assert_eq!(event["sequence_number"], number);
                }
                let count = |kind: &str| events.iter().filter(|it| it["type"] == kind).count();
                assert_eq!(count("response.created"), 1);
                assert_eq!(count("response.completed"), 1);
                assert_eq!(count("response.mcp_call.completed"), 1);
                // Each item has the place that it has in the whole answer.
                let output = &events.last().unwrap()["response"]["output"];
                let done = events
                    .iter()
                    .filter(|it| it["type"] == "response.output_item.done");
                let done: Vec<&Value> = done.collect();
                assert_eq!(done.len(), output.as_array().unwrap().len());
                for (index, event) in done.iter().enumerate() {
                    assert_eq!(event["output_index"], index);
                    assert_eq!(event["item"], output[index], "{index}");
                }
                assert_eq!(
                    events.last().unwrap()["response"]["usage"]["total_tokens"],
                    30
                );
            }
            "messages" => {
                let starts: Vec<(u64, &str)> = events
                    .iter()
                    .filter(|it| it["type"] == "content_block_start")
                    .map(|it| {
                        (
                            it["index"].as_u64().unwrap(),
                            it["content_block"]["type"].as_str().unwrap(),
                        )
                    })
                    .collect();
                assert_eq!(
                    starts,
                    [
                        (0, "thinking"),
                        (1, "text"),
                        (2, "mcp_tool_use"),
                        (3, "mcp_tool_result"),
                        (4, "thinking"),
                        (5, "text")
                    ]
                );
                let count = |kind: &str| events.iter().filter(|it| it["type"] == kind).count();
                assert_eq!((count("message_start"), count("message_stop")), (1, 1));
                let last = &events[events.len() - 2];
                assert_eq!(last["delta"]["stop_reason"], "end_turn");
                assert_eq!(last["usage"], json!({"input_tokens":20,"output_tokens":10}));
                // What the model said goes back whole.
                let said = &asked[1]["messages"][1]["content"];
                assert_eq!(
                    said[0],
                    json!({"type":"thinking","thinking":"hm","signature":"sig"})
                );
                assert_eq!(said[1]["text"], "Let me look.");
                assert_eq!(said[2]["input"], json!({"a":1}));
            }
            _ => {
                let part = |event: &Value| {
                    event["choices"][0]["delta"]["content"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                };
                let text: String = events.iter().map(part).collect();
                assert_eq!(text, "Let me look.\n\nFound it.");
                assert!(events.iter().all(|event| event["id"] == "chat1"));
                let roles = events
                    .iter()
                    .filter(|it| it["choices"][0]["delta"]["role"].is_string());
                assert_eq!(roles.count(), 1);
                assert_eq!(events.last().unwrap()["usage"]["total_tokens"], 30);
                let calls = events
                    .iter()
                    .find_map(|it| it["choices"][0]["delta"].get("mcp_calls"));
                assert_eq!(calls.unwrap()[0]["output"], "files did read");
                let ends: Vec<&Value> = events
                    .iter()
                    .map(|it| &it["choices"][0]["finish_reason"])
                    .filter(|reason| !reason.is_null())
                    .collect();
                assert_eq!(ends, ["stop"]);
            }
        }
    }
}

#[tokio::test]
async fn the_clients_own_tools_stay_with_the_client() {
    for path in PATHS {
        for streams in [false, true] {
            let both = vec![("files-read", "{}"), ("mine", r#"{"x":1}"#)];
            let lines = vec![("", vec![("files-read", "{}")]), ("", both)];
            let stage = stage(lines, json!({})).await;
            let schema = json!({"type":"object","properties":{}});
            let mine = match path {
                "messages" => json!({"name":"mine","input_schema":schema}),
                "responses" => json!({"type":"function","name":"mine","parameters":schema}),
                _ => json!({"type":"function","function":{"name":"mine","parameters":schema}}),
            };
            let more = json!({"tools":[mine, mcp()]});
            let all = if streams {
                json!(stage.stream(path, more).await)
            } else {
                stage.ask(path, more).await.1
            };
            // The call that nobody ran is left out, so that nobody waits for its result.
            assert_eq!(stage.asked().len(), 2, "{path}");
            assert_eq!(stage.setup.calls_at("files"), 1, "{path}");
            let text = all.to_string();
            assert!(
                text.contains("c2_1") && !text.contains("c2_0"),
                "{path}: {text}"
            );
            let reason = if path == "messages" {
                "\"tool_use\""
            } else {
                "tool_calls"
            };
            assert!(
                text.contains(reason) || path == "responses",
                "{path}: {text}"
            );
            if path == "chat/completions" && streams {
                assert!(
                    text.contains(r#""tool_calls":[{"index":0,"id":"c2_1""#),
                    "{text}"
                );
            }
        }
    }
}

#[tokio::test]
async fn without_a_yes_the_client_gets_the_calls() {
    for path in PATHS {
        let stage = stage(vec![("", vec![("files-read", "{}")])], json!({})).await;
        let mut ask = mcp();
        ask["require_approval"] = json!({"never":{"tool_names":["write"]}});
        ask["allowed_tools"] = json!(["files-read", "write"]);
        let (_, answer) = stage.ask(path, json!({"tools":[ask]})).await;
        assert_eq!(
            offered(&stage.asked()[0]),
            ["files-read", "files-write", "paid-write"]
        );
        assert_eq!(stage.setup.calls_at("files"), 0);
        assert!(answer.to_string().contains("c1_0"), "{path}: {answer}");
    }
}

#[tokio::test]
async fn budgets_and_limits_end_a_loop() {
    // The model never stops by itself.
    let endless = || vec![("", vec![("paid-read", "{}")]); 20];
    let three = stage(endless(), json!({"mcp":{"max_rounds":3}})).await;
    let (status, answer) = three.ask("chat/completions", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(three.asked().len(), 3);
    assert_eq!(three.asked()[2]["tool_choice"], "none");
    let choice = &answer["choices"][0];
    assert_eq!(choice["finish_reason"], "stop", "{answer}");
    assert!(choice["message"].get("tool_calls").is_none());

    let one = stage(endless(), json!({})).await;
    one.ask("responses", json!({"max_tool_calls":1})).await;
    assert_eq!(one.asked().len(), 2);
    assert_eq!(one.asked()[1]["tool_choice"], "none");
    assert!(one.asked()[0].get("max_tool_calls").is_none());

    // Every round and every call is reserved, so no loop goes over the budget.
    let poor = stage(endless(), json!({})).await;
    let key = json!({"allowed_mcp":["*"],"allowed_routes":["main"],"budget_micros":3_000});
    let key = poor.setup.gateway.key("poor", key).await;
    let body = request("chat/completions", json!({}));
    let gateway = &poor.setup.gateway;
    let sent = gateway
        .client
        .post(format!("{}/v1/chat/completions", gateway.url));
    let response = sent.bearer_auth(key).json(&body).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
    assert!(poor.setup.calls_at("paid") <= 2);
    let spent: i64 = gateway
        .ledger
        .report(None, 50)
        .unwrap()
        .iter()
        .filter_map(|row| row.cost_micros)
        .sum();
    assert!(spent <= 3_000, "{spent}");
}

#[tokio::test]
async fn a_model_that_fails_later_ends_the_stream_with_an_error() {
    for path in PATHS {
        let lines = || vec![("", vec![("files-read", "{}")]), ("break", vec![])];
        let one = stage(lines(), json!({})).await;
        assert_eq!(one.ask(path, json!({})).await.0, StatusCode::BAD_REQUEST);
        let two = stage(lines(), json!({})).await;
        let events = two.stream(path, json!({})).await;
        let last = events.last().unwrap();
        assert!(
            last["type"] == "error" || last["error"].is_object(),
            "{path}: {last}"
        );
    }
}

#[tokio::test]
async fn a_conversation_goes_on_with_calls_in_its_history() {
    for path in ["responses", "messages"] {
        let lines = vec![
            ("Look.", vec![("files-read", r#"{"a":1}"#)]),
            ("Found.", vec![]),
        ];
        let stage = stage(lines, json!({})).await;
        let (_, answer) = stage.ask(path, json!({})).await;
        let more = if path == "responses" {
            let mut input = answer["output"].as_array().unwrap().clone();
            input.push(json!({"role":"user","content":"More"}));
            json!({"input":input})
        } else {
            json!({"messages":[{"role":"user","content":"Go"},
                {"role":"assistant","content":answer["content"]},
                {"role":"user","content":"More"}]})
        };
        let (status, answer) = stage.ask(path, more).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let asked = &stage.asked()[2];
        assert!(!asked.to_string().contains("mcp_"), "{path}: {asked}");
        if path == "responses" {
            assert_eq!(asked["input"][1]["type"], "function_call");
            assert_eq!(asked["input"][1]["name"], "files-read");
            assert_eq!(asked["input"][2]["output"], "files did read");
        } else {
            let roles: Vec<&str> = asked["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|message| message["role"].as_str().unwrap())
                .collect();
            assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
            assert_eq!(asked["messages"][1]["content"][2]["type"], "tool_use");
            assert_eq!(asked["messages"][2]["content"][0]["type"], "tool_result");
        }
    }
}

#[tokio::test]
async fn many_tools_are_found_by_searching() {
    let extra = json!({"mcp":{"tool_search":{"above":3,"results":1}}});
    for path in PATHS {
        let lines = vec![
            ("", vec![("search_tools", r#"{"query":"write paid"}"#)]),
            ("", vec![("paid-write", "{}")]),
            ("Done.", vec![]),
        ];
        let stage = stage(lines, extra.clone()).await;
        let (status, answer) = stage.ask(path, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let asked = stage.asked();
        assert_eq!(offered(&asked[0]), ["search_tools"]);
        assert_eq!(offered(&asked[1]), ["search_tools", "paid-write"]);
        assert_eq!(stage.setup.calls_at("paid"), 1);
    }

    // Other MCP clients get two tools that stand for all.
    let setup = start(json!({"files":{},"paid":{}}), extra).await;
    assert_eq!(setup.tools("app-key").await, ["search_tools", "call_tool"]);
    let send = async |name: &str, arguments: Value| {
        let params = json!({"name":name,"arguments":arguments});
        setup.send("app-key", "/mcp", "tools/call", params).await.1
    };
    let found = send("search_tools", json!({"query":"paid write"})).await;
    let text = found["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("paid-write") && text.contains("inputSchema"),
        "{text}"
    );
    let done = send("call_tool", json!({"name":"paid-write","arguments":{}})).await;
    assert_eq!(done["result"]["content"][0]["text"], "paid did write");
    let done = send("call_tool", json!({"name":"gone-write"})).await;
    assert!(done["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Unknown tool"));
    assert_eq!(setup.call("app-key", "files-read").await, "files did read");
}

#[tokio::test]
async fn guardrails_see_what_tools_get_and_return() {
    let rails = json!({"guardrails":{
        "rules":{"type":"tools","blocked_tools":["files/write"]},
        "no-files":{"type":"words","words":["did read"],"check":["tool_results"],"action":"block"}}});
    let lines = vec![
        ("", vec![("files-write", "{}"), ("files-read", "{}")]),
        ("Ok.", vec![]),
    ];
    let stage = stage(lines, rails).await;
    let (status, answer) = stage.ask("chat/completions", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let calls = &answer["choices"][0]["message"]["mcp_calls"];
    assert_eq!(calls[0]["is_error"], true, "{calls}");
    assert_eq!(calls[1]["is_error"], true, "{calls}");
    assert!(!stage.asked()[1].to_string().contains("did read"));

    // One that only this request names counts for its tools, too. So do its tags.
    let rails = json!({"guardrails":{"strict":{"type":"tools","blocked_tools":["files/read"],
        "optional":true}}});
    let lines = vec![("", vec![("files-read", "{}")]), ("Ok.", vec![])];
    let stage = super::tests::stage(lines, rails).await;
    let more = json!({"guardrails":["strict"],"metadata":{"tags":["night"]}});
    let (status, answer) = stage.ask("chat/completions", more).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(stage.setup.calls_at("files"), 0);
    let rows = stage.setup.gateway.ledger.report(None, 10).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.tags == ["night"]));
}

#[tokio::test]
async fn mistakes_are_explained() {
    let stage = stage(vec![], json!({})).await;
    for (entry, reason) in [
        (json!({"server_url":"relayorb/nothing"}), "named nothing"),
        (json!({"allowed_tools":["nothing"]}), "leaves none"),
    ] {
        let mut tool = mcp();
        for (name, value) in entry.as_object().unwrap() {
            tool[name] = value.clone();
        }
        let (status, answer) = stage.ask("chat/completions", json!({"tools":[tool]})).await;
        assert!(status.is_client_error(), "{status}");
        assert!(
            answer["error"]["message"]
                .as_str()
                .unwrap()
                .contains(reason),
            "{answer}"
        );
    }
    assert!(stage.asked().is_empty());
    // A label can name one server.
    let one = json!({"type":"mcp","server_label":"files","require_approval":"never"});
    stage.ask("responses", json!({"tools":[one]})).await;
    let names = ["files-read", "files-write", "files-slow", "files-fails"];
    assert_eq!(offered(&stage.asked()[0]), names);
}

#[test]
fn only_the_gateways_own_servers_are_meant() {
    let servers = [("files".to_owned(), Default::default())].into();
    for (entry, expected) in [
        (json!({"server_url":"relayorb"}), Some(None)),
        (
            json!({"server_url":"litellm_proxy","server_label":"litellm"}),
            Some(None),
        ),
        (
            json!({"server_url":"litellm_proxy/mcp/a,b"}),
            Some(Some("a,b")),
        ),
        (
            json!({"server_url":"relayorb/","server_label":"files"}),
            Some(Some("files")),
        ),
        (json!({"server_label":"files"}), Some(Some("files"))),
        (json!({"server_label":"other"}), None),
        (
            json!({"server_label":"files","connector_id":"connector_x"}),
            None,
        ),
        (
            json!({"server_url":"https://mcp.example.com","server_label":"files"}),
            None,
        ),
        (json!({"server_url":"relayorb.example.com"}), None),
    ] {
        let mut tool = entry.clone();
        tool["type"] = "mcp".into();
        let expected = expected.map(|named: Option<&str>| named.map(str::to_owned));
        assert_eq!(super::meant(&tool, &servers), expected, "{entry}");
    }
}

#[test]
fn names_fit_every_provider() {
    let mut taken = ["a-b".to_owned()].into();
    assert_eq!(super::shown_as("a-b", &mut taken), "a-b_2");
    assert_eq!(super::shown_as("x-get.it", &mut taken), "x-get_it");
    let long = "s-".to_owned() + &"x".repeat(100);
    let one = super::shown_as(&(long.clone() + "1"), &mut taken);
    let two = super::shown_as(&(long + "2"), &mut taken);
    assert!(one != two && one.len() <= 64 && two.len() <= 64);
}

/// A tool of the client's own.
fn mine(path: &str) -> Value {
    let schema = json!({"type":"object","properties":{}});
    match path {
        "messages" => json!({"name":"mine","input_schema":schema}),
        "responses" => json!({"type":"function","name":"mine","parameters":schema}),
        _ => json!({"type":"function","function":{"name":"mine","parameters":schema}}),
    }
}

#[tokio::test]
async fn a_kept_response_gets_results_for_all_its_calls() {
    for streams in [false, true] {
        for with_tools in [true, false] {
            for conversation in [false, true] {
                let both = vec![("files-read", "{}"), ("mine", "{}")];
                let lines = vec![("", vec![("files-read", "{}")]), ("", both)];
                let stage = stage(lines, json!({})).await;
                let mut more = json!({"tools":[mine("responses"), mcp()]});
                if conversation {
                    more["conversation"] = "conv_1".into();
                }
                let ids = if streams {
                    let events = stage.stream("responses", more.clone()).await;
                    let id = |event: &Value| event["response"]["id"].as_str().unwrap().to_owned();
                    vec![id(&events[0]), id(events.last().unwrap())]
                } else {
                    let (_, answer) = stage.ask("responses", more.clone()).await;
                    vec![answer["id"].as_str().unwrap().to_owned()]
                };
                assert_eq!(ids.last().unwrap(), "r2");
                for id in ids {
                    let result =
                        json!({"type":"function_call_output","call_id":"c2_1","output":"x"});
                    let mut next = more.clone();
                    next["input"] = json!([result]);
                    if !with_tools {
                        next["tools"] = json!([mine("responses")]);
                    }
                    if !conversation {
                        next["previous_response_id"] = id.into();
                    }
                    let (status, answer) = stage.ask("responses", next.clone()).await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    let asked = stage.asked().pop().unwrap();
                    let input = asked["input"].as_array().unwrap();
                    let calls: Vec<&str> = input
                        .iter()
                        .map(|it| it["call_id"].as_str().unwrap_or_else(|| panic!("{asked}")))
                        .collect();
                    assert_eq!(calls, ["c2_0", "c2_1"], "{asked}");
                    assert!(input[0]["output"].as_str().unwrap().contains("didn't run"));
                    if conversation {
                        // It knows from now on.
                        stage.ask("responses", next).await;
                        let asked = stage.asked().pop().unwrap();
                        assert_eq!(asked["input"].as_array().unwrap().len(), 1);
                        break;
                    }
                    assert_eq!(asked["previous_response_id"], "r2");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_tool_that_must_be_called_is_not_hidden() {
    let extra = json!({"mcp":{"tool_search":{"above":3,"results":1}}});
    for path in PATHS {
        let stage = stage(vec![("", vec![("paid-write", "{}")])], extra.clone()).await;
        let choice = match path {
            "messages" => json!({"type":"tool","name":"paid-write"}),
            "responses" => json!({"type":"function","name":"paid-write"}),
            _ => json!({"type":"function","function":{"name":"paid-write"}}),
        };
        let (_, answer) = stage.ask(path, json!({"tool_choice":choice})).await;
        let asked = stage.asked();
        assert_eq!(
            offered(&asked[0]),
            ["search_tools", "paid-write"],
            "{answer}"
        );
        assert_eq!(asked[0]["tool_choice"], choice);
        assert_eq!(stage.setup.calls_at("paid"), 1);
    }
}

#[tokio::test]
async fn a_clients_limit_on_calls_holds_within_a_round() {
    let three = vec![
        ("files-read", "{}"),
        ("files-write", "{}"),
        ("files-read", "{}"),
    ];
    for streams in [false, true] {
        let stage = stage(vec![("", three.clone())], json!({})).await;
        let more = json!({"max_tool_calls":2});
        match streams {
            true => drop(stage.stream("responses", more).await),
            false => drop(stage.ask("responses", more).await),
        }
        assert_eq!(stage.setup.calls_at("files"), 2);
        let asked = &stage.asked()[1];
        assert_eq!(asked["tool_choice"], "none");
        let refused = asked["input"].as_array().unwrap().last().unwrap();
        assert_eq!(refused["call_id"], "c1_2");
        assert!(refused["output"]
            .as_str()
            .unwrap()
            .contains("no more tool calls"));
    }
    // Where none can run, the model answers at once, or uses the client's tools.
    let none = stage(vec![], json!({})).await;
    let more = json!({"max_tool_calls":0,"tool_choice":"required"});
    none.ask("responses", more).await;
    assert_eq!(none.asked()[0]["tool_choice"], "none");
    for path in PATHS {
        let one = stage(vec![], json!({"mcp":{"max_rounds":1}})).await;
        one.ask(path, json!({})).await;
        let choice = &one.asked()[0]["tool_choice"];
        assert!(choice == "none" || choice["type"] == "none", "{choice}");
        one.ask(path, json!({"tools":[mine(path), mcp()]})).await;
        assert_eq!(offered(&one.asked()[1]), ["mine"]);
        assert!(one.asked()[1]["tool_choice"].is_null());
    }
}

#[tokio::test]
async fn providers_get_only_what_they_take() {
    for streams in [false, true] {
        let calls = vec![("files-empty", "{}"), ("files-read", r#"{"a":"#)];
        let stage = stage(vec![("", calls)], json!({})).await;
        stage.setup.world.lock().unwrap().tools = vec!["empty".into(), "read".into()];
        let shown = match streams {
            true => json!(stage.stream("messages", json!({})).await),
            false => stage.ask("messages", json!({})).await.1,
        };
        assert!(
            shown.to_string().contains("The tool returned nothing."),
            "{shown}"
        );
        let messages = &stage.asked()[1]["messages"];
        let said = messages[1]["content"].as_array().unwrap();
        // The model's own words were empty, too, but that isn't the gateway's to change.
        assert_eq!(said.last().unwrap()["input"], json!({}));
        let results = &messages[2]["content"];
        assert_eq!(
            results[0]["content"][0]["text"],
            "The tool returned nothing."
        );
        let why = results[1]["content"][0]["text"].as_str().unwrap();
        assert!(why.contains(r#"{"a":"#), "{why}");
        assert_eq!(stage.setup.calls_at("files"), 1);
    }
}

#[tokio::test]
async fn an_answer_that_was_cut_off_says_so() {
    for streams in [false, true] {
        let stage = stage(vec![("Cut.", vec![("files-read", "{}")])], json!({})).await;
        let answer = match streams {
            true => {
                let events = stage.stream("messages", json!({})).await;
                events[events.len() - 2]["delta"].clone()
            }
            false => stage.ask("messages", json!({})).await.1,
        };
        assert_eq!(answer["stop_reason"], "max_tokens", "{answer}");
        assert_eq!(stage.setup.calls_at("files"), 0);
    }
}

#[tokio::test]
async fn calls_on_a_chat_message_go_back_as_calls() {
    let lines = vec![("", vec![("files-read", "{}")]), ("Found.", vec![])];
    let stage = stage(lines, json!({})).await;
    let (_, answer) = stage.ask("chat/completions", json!({})).await;
    let message = &answer["choices"][0]["message"];
    assert!(message["mcp_calls"].is_array());
    let messages =
        json!([{"role":"user","content":"Go"}, message, {"role":"user","content":"More"}]);
    for (tools, roles) in [
        (
            json!([mcp()]),
            &["user", "assistant", "tool", "assistant", "user"][..],
        ),
        // Some providers take no calls from a request without tools.
        (json!([]), &["user", "assistant", "user"]),
    ] {
        let more = json!({"messages":messages,"tools":tools});
        let (status, answer) = stage.ask("chat/completions", more).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let asked = stage.asked().pop().unwrap();
        assert!(!asked.to_string().contains("mcp_calls"), "{asked}");
        let sent = asked["messages"].as_array().unwrap().iter();
        let sent: Vec<&str> = sent.map(|it| it["role"].as_str().unwrap()).collect();
        assert_eq!(sent, roles);
    }
}

#[tokio::test]
async fn rules_know_the_gateways_tools_by_all_their_names() {
    for name in ["read", "files-read", "files/read"] {
        for path in PATHS {
            for streams in [false, true] {
                let rails = json!({"guardrails":{"rules":{"type":"tools","allowed_tools":[name]}}});
                let lines = vec![("", vec![("files-read", "{}")]), ("Ok.", vec![])];
                let one = stage(lines, rails).await;
                let answer = match streams {
                    true => json!(one.stream(path, json!({})).await),
                    false => one.ask(path, json!({})).await.1,
                };
                let asked = one.asked();
                let all = offered(&asked[0]);
                assert!(all.contains(&"files-read") && !all.contains(&"files-write"));
                assert_eq!(asked.len(), 2, "{name} {path}: {answer}");
                assert_eq!(one.setup.calls_at("files"), 1);

                let rails = json!({"guardrails":{"rules":{"type":"tools","blocked_tools":[name]}}});
                let two = stage(vec![("Ok.", vec![])], rails).await;
                two.ask(path, json!({})).await;
                assert!(
                    !offered(&two.asked()[0]).contains(&"files-read"),
                    "{name} {path}"
                );
            }
        }
    }
}

#[tokio::test]
async fn an_allow_list_works_with_a_search() {
    let extra = json!({"mcp":{"tool_search":{"above":3,"results":5}},
        "guardrails":{"rules":{"type":"tools","allowed_tools":["paid/write"]}}});
    let lines = vec![
        ("", vec![("search_tools", r#"{"query":"paid"}"#)]),
        ("", vec![("paid-write", "{}"), ("paid-read", "{}")]),
    ];
    let stage = stage(lines, extra).await;
    let (_, answer) = stage.ask("chat/completions", json!({})).await;
    let asked = stage.asked();
    assert_eq!(offered(&asked[0]), ["search_tools"]);
    assert_eq!(offered(&asked[1]), ["search_tools", "paid-write"]);
    assert_eq!(stage.setup.calls_at("paid"), 1, "{answer}");
}

/// A web search that a client asks for as its provider wants it, on models without one.
#[tokio::test]
async fn models_without_a_search_of_their_own_get_one() {
    let entry = |path: &str| match path {
        "chat/completions" => json!({"web_search_options":{},"tools":null}),
        "responses" => json!({"tools":[{"type":"web_search","external_web_access":true,
            "filters":{"allowed_domains":["a.example"]}}],
            "include":["web_search_call.action.sources"]}),
        _ => json!({"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":1,
            "allowed_domains":["a.example"]}],
            "tool_choice":{"type":"tool","name":"web_search"}}),
    };
    let web = json!({});
    for streams in [false, true] {
        for path in PATHS {
            let question = ("web_search", r#"{"query":"news"}"#);
            let lines = vec![("Let me look.", vec![question]), ("Found it.", vec![])];
            let stage = searching(lines, web.clone()).await;
            let answer = match streams {
                true => {
                    let events = stage.stream(path, entry(path)).await;
                    match path {
                        "responses" => events.last().unwrap()["response"].clone(),
                        "messages" => {
                            let blocks = events
                                .iter()
                                .filter(|it| it["type"] == "content_block_start");
                            let content: Vec<Value> =
                                blocks.map(|it| it["content_block"].clone()).collect();
                            let usage = events
                                .iter()
                                .find(|it| it["type"] == "message_delta")
                                .unwrap();
                            json!({"content":content,"usage":usage["usage"]})
                        }
                        _ => {
                            let mut calls = events
                                .iter()
                                .map(|it| &it["choices"][0]["delta"]["mcp_calls"]);
                            let calls = calls.find(|it| it.is_array()).cloned().unwrap();
                            json!({"choices":[{"message":{"mcp_calls":calls}}]})
                        }
                    }
                }
                false => {
                    let (status, answer) = stage.ask(path, entry(path)).await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    answer
                }
            };
            let asked = stage.asked();
            assert_eq!(asked.len(), 2, "{path}");
            assert_eq!(offered(&asked[0]), ["web_search"], "{path}");
            assert!(asked[0].get("web_search_options").is_none());
            let told = asked[1].to_string();
            assert!(
                told.contains("https://a.example/x") && told.contains("News."),
                "{told}"
            );
            // Only where the client named domains.
            assert_eq!(
                told.contains("b.example"),
                path == "chat/completions",
                "{told}"
            );
            match path {
                "responses" => {
                    let output = answer["output"].as_array().unwrap();
                    let call = output
                        .iter()
                        .find(|it| it["type"] == "web_search_call")
                        .unwrap();
                    assert_eq!(call["action"]["query"], "news");
                    assert_eq!(
                        call["action"]["sources"],
                        json!([{"type":"url","url":"https://a.example/x"}])
                    );
                    assert_eq!(answer["tools"], entry(path)["tools"]);
                }
                "messages" => {
                    let content = answer["content"].as_array().unwrap();
                    let kind = |kind: &str| content.iter().find(|it| it["type"] == kind).unwrap();
                    assert_eq!(kind("server_tool_use")["name"], "web_search");
                    let found = &kind("web_search_tool_result")["content"][0];
                    assert_eq!(found["title"], "a.example");
                    assert_eq!(found["page_age"], "2026-12-01");
                    assert_eq!(answer["usage"]["server_tool_use"]["web_search_requests"], 1);
                }
                _ => assert!(answer["choices"][0]["message"]["mcp_calls"][0]["output"]
                    .as_str()
                    .unwrap()
                    .contains("a.example")),
            }
            let rows = stage.setup.gateway.ledger.report(None, 10).unwrap();
            let spent: i64 = rows.iter().filter_map(|row| row.cost_micros).sum();
            assert_eq!(spent, 2 * 20 + 8_000, "{path}");
        }
    }
}

#[tokio::test]
async fn searches_keep_to_the_clients_limit_and_come_back_later() {
    let tools = json!([{"type":"web_search_20250305","name":"web_search","max_uses":1}]);
    let search = ("web_search", r#"{"query":"news"}"#);
    let lines = vec![
        ("", vec![search, search]),
        ("Done.", vec![]),
        ("Again.", vec![]),
    ];
    let stage = searching(lines, json!({})).await;
    let (_, answer) = stage.ask("messages", json!({"tools":tools})).await;
    let errors = answer["content"].as_array().unwrap().iter();
    let errors = errors.filter(|it| it["content"]["type"] == "web_search_tool_result_error");
    assert_eq!(errors.count(), 1, "{answer}");
    let messages = json!([{"role":"user","content":"Go"},
        {"role":"assistant","content":answer["content"]},{"role":"user","content":"And?"}]);
    let (status, answer) = stage
        .ask("messages", json!({"tools":tools,"messages":messages}))
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let last = stage.asked().pop().unwrap();
    let told = last["messages"].to_string();
    assert!(
        told.contains("News.") && told.contains("tool_result"),
        "{told}"
    );
    assert!(
        !told.contains("server_tool_use") && !told.contains("encrypted"),
        "{told}"
    );
}

#[tokio::test]
async fn apps_can_search_without_a_model() {
    let stage = searching(vec![], json!({})).await;
    let asked = json!({"query":"news","search_domain_filter":["-b.example"]});
    for path in ["search", "search/web"] {
        let response = stage.post(path, &asked).await;
        assert_eq!(response.status(), StatusCode::OK);
        let answer: Value = response.json().await.unwrap();
        let page = json!({"title":"a.example","url":"https://a.example/x","snippet":"News.",
            "date":"2026-12-01"});
        assert_eq!(answer, json!({"object":"search","results":[page]}));
    }
    // `files` is a server, but searches nothing.
    for (path, status) in [("search/files", 404), ("search/gone", 404)] {
        assert_eq!(stage.post(path, &asked).await.status().as_u16(), status);
    }
    assert_eq!(
        stage.post("search", &json!({})).await.status().as_u16(),
        400
    );
    let rows = stage.setup.gateway.ledger.report(None, 10).unwrap();
    let spent: i64 = rows.iter().filter_map(|row| row.cost_micros).sum();
    assert_eq!(spent, 2 * 8_000);
}

#[tokio::test]
async fn searches_leave_the_clients_own_tools_and_limits_alone() {
    let search = ("web_search", r#"{"query":"news"}"#);
    // One of its own with the same name.
    let own = json!({"tools":[{"type":"function","name":"web_search","parameters":{"type":"object"}},
        {"type":"web_search"}]});
    let stage = searching(vec![("", vec![search])], json!({})).await;
    let (_, answer) = stage.ask("responses", own).await;
    assert_eq!(offered(&stage.asked()[0]), ["web_search", "web_search_2"]);
    assert_eq!(answer["output"][1]["type"], "function_call", "{answer}");

    let limited = json!({"tools":[{"type":"web_search"}],"max_tool_calls":1});
    let stage = searching(vec![("", vec![search, search])], json!({})).await;
    let (_, answer) = stage.ask("responses", limited).await;
    assert_eq!(
        answer["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|it| it["status"] == "failed")
            .count(),
        1,
        "{answer}"
    );
    assert_eq!(stage.asked()[1]["tool_choice"], "none");

    // A name that nobody has is the model's mistake, which it can put right.
    let only = json!({"tools":[{"type":"web_search_20250305","name":"web_search"}]});
    let stage = searching(
        vec![("", vec![("search", "{}")]), ("Fine.", vec![])],
        json!({}),
    )
    .await;
    let (_, answer) = stage.ask("messages", only).await;
    assert_eq!(answer["stop_reason"], "end_turn", "{answer}");
    // A search without a question costs nothing.
    let stage = searching(vec![("", vec![("web_search", "{}")])], json!({})).await;
    let more = json!({"web_search_options":{"user_location":"US"},"tools":null});
    let (status, answer) = stage.ask("chat/completions", more).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let rows = stage.setup.gateway.ledger.report(None, 10).unwrap();
    assert_eq!(
        rows.iter().filter_map(|row| row.cost_micros).sum::<i64>(),
        2 * 20
    );

    // What was found stays in a chat.
    let stage = searching(vec![("", vec![search])], json!({})).await;
    let options = json!({"web_search_options":{},"tools":null});
    let (_, answer) = stage.ask("chat/completions", options).await;
    let next = json!({"web_search_options":{},"tools":null,"messages":[{"role":"user","content":"Go"},
        answer["choices"][0]["message"],{"role":"user","content":"And?"}]});
    stage.ask("chat/completions", next).await;
    assert!(stage.asked().pop().unwrap()["messages"]
        .to_string()
        .contains("News."));

    let gateway = &stage.setup.gateway;
    let list = gateway.client.get(format!("{}/v1/models", gateway.url));
    let list: Value = list
        .bearer_auth("app-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["web_search"], true);
}

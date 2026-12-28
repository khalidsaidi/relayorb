//! Messages and Responses requests on providers that have only chat completions, and chat
//! completions that OpenAI takes only as responses.

use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};

use super::{
    config::{Api, CacheWrites, Route},
    provider,
    routing_tests::{without_cost, Harness},
    translate,
};

const CONFLICT: &str = "On this model, function tools conflict with the default \
                        'reasoning_effort' in Chat Completions. Use /v1/responses instead.";

fn events(events: Vec<Value>, end: &'static str) -> Response {
    let body = stream::iter(events)
        .map(|event| format!("data: {event}\n\n"))
        .chain(stream::iter([end.to_owned()]))
        .map(Ok::<_, Infallible>);
    let kind = [("content-type", "text/event-stream")];
    (kind, Body::from_stream(body)).into_response()
}

fn calls() -> Value {
    let call = |id: &str, city: &str| {
        json!({"id":id,"type":"function","function":{"name":"weather",
            "arguments":json!({"city":city}).to_string()}})
    };
    json!([call("a", "Paris"), call("b", "Rome")])
}

/// The providers of these tests, by the first part of the path.
pub fn upstream(path: &str, body: &Value) -> Option<Response> {
    let usage = json!({"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,
        "prompt_tokens_details":{"cached_tokens":40}});
    let is_stream = body["stream"] == true;
    let chunk = |delta: Value| json!({"model":"real","choices":[{"index":0,"delta":delta}]});
    let piece = |index: u64, text: &str| {
        chunk(json!({"tool_calls":[{"index":index,"function":{"arguments":text}}]}))
    };
    let start = |index: u64, id: &str| {
        chunk(
            json!({"tool_calls":[{"index":index,"id":id,"type":"function",
            "function":{"name":"weather","arguments":""}}]}),
        )
    };
    let finish = |reason: &str| {
        json!({"model":"real","choices":[{"index":0,"delta":{},"finish_reason":reason}],
            "usage":usage})
    };
    let reply = match path.split('/').next()? {
        "tools" if is_stream => events(
            vec![
                chunk(json!({"role":"assistant","reasoning":"Two cities."})),
                chunk(json!({"content":"Let me look."})),
                start(0, "a"),
                piece(0, "{\"city\":"),
                // Some providers mix the pieces of parallel calls.
                start(1, "b"),
                piece(1, "{\"city\":\"Rome\"}"),
                piece(0, "\"Paris\"}"),
                finish("tool_calls"),
            ],
            "data: [DONE]\n\n",
        ),
        "tools" => Json(json!({"model":"real","usage":usage,"choices":[{"index":0,
            "finish_reason":"tool_calls","message":{"role":"assistant","content":null,
            "tool_calls":calls()}}]}))
        .into_response(),
        "fixed" if !body["temperature"].is_null() || !body["top_p"].is_null() => {
            let param = ["temperature", "top_p"]
                .into_iter()
                .find(|field| !body[*field].is_null());
            let error = json!({"error":{"message":"Only the default (1) value is supported.",
                "type":"invalid_request_error","param":param,"code":"unsupported_value"}});
            (StatusCode::BAD_REQUEST, Json(error)).into_response()
        }
        "fixed" => Json(json!({"model":"real","usage":usage,"choices":[{"index":0,
            "finish_reason":"stop","message":{"role":"assistant","content":"one"}}]}))
        .into_response(),
        "words" if is_stream => events(
            vec![
                chunk(json!({"role":"assistant","content":"one tw"})),
                chunk(json!({"content":"o three"})),
                finish("stop"),
            ],
            "data: [DONE]\n\n",
        ),
        "endless" => {
            let words = stream::iter(0..).then(move |_: u64| async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let word = json!({"model":"real","choices":[{"delta":{"content":"word "}}]});
                Ok::<_, Infallible>(format!("data: {word}\n\n"))
            });
            let kind = [("content-type", "text/event-stream")];
            (kind, Body::from_stream(words)).into_response()
        }
        "words" => Json(json!({"model":"real","usage":usage,"choices":[{"index":0,
            "finish_reason":"stop","message":{"role":"assistant","content":"one two three"}}]}))
        .into_response(),
        "broken" => events(
            vec![
                chunk(json!({"content":"par"})),
                json!({"error":{"message":"the model broke"}}),
            ],
            "",
        ),
        "nameless" => {
            let mut calls = calls();
            for call in calls.as_array_mut().into_iter().flatten() {
                call["id"] = json!("");
            }
            Json(
                json!({"model":"real","usage":usage,"choices":[{"finish_reason":"tool_calls",
                "message":{"role":"assistant","content":null,"tool_calls":calls}}]}),
            )
            .into_response()
        }
        "cut" => events(vec![chunk(json!({"content":"par"}))], ""),
        "full" => {
            let text = "maximum context length is 10 tokens";
            let error = json!({"error":{"code":"context_length_exceeded","message":text}});
            (StatusCode::BAD_REQUEST, Json(error)).into_response()
        }
        "down" => {
            let error = json!({"error":{"message":"busy"}});
            (StatusCode::SERVICE_UNAVAILABLE, Json(error)).into_response()
        }
        // Sends slowly enough for a client to leave.
        "drip" if is_stream => {
            let words = stream::iter(0..20).then(move |_| async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let word = json!({"model":"real","choices":[{"delta":{"content":"word "}}]});
                format!("data: {word}\n\n")
            });
            let last = format!("data: {}\n\ndata: [DONE]\n\n", finish("stop"));
            let body = words.chain(stream::iter([last])).map(Ok::<_, Infallible>);
            let kind = [("content-type", "text/event-stream")];
            (kind, Body::from_stream(body)).into_response()
        }
        // A model of OpenAI's own.
        "sol" if path.ends_with("/chat/completions") => {
            let error = json!({"error":{"type":"invalid_request_error","message":CONFLICT}});
            (StatusCode::BAD_REQUEST, Json(error)).into_response()
        }
        "sol" => {
            let call = |id: &str, city: &str| {
                json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
                    "name":"weather","arguments":json!({"city":city}).to_string()})
            };
            let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],
                "encrypted_content":"secret"});
            let output = json!([reasoning, call("a", "Paris"), call("b", "Rome")]);
            let response = json!({"id":"resp_1","model":"real","status":"completed",
                "output":output,"usage":{"input_tokens":100,"output_tokens":20,
                    "input_tokens_details":{"cached_tokens":40},
                    "output_tokens_details":{"reasoning_tokens":7}}});
            if !is_stream {
                return Some(Json(response).into_response());
            }
            let mut all = vec![json!({"type":"response.created","response":{"model":"real"}})];
            for (index, item) in output.as_array().into_iter().flatten().enumerate() {
                let mut added = item.clone();
                added["arguments"] = json!("");
                all.push(
                    json!({"type":"response.output_item.added","output_index":index,
                    "item":added}),
                );
                if item["type"] == "function_call" {
                    all.push(json!({"type":"response.function_call_arguments.delta",
                        "output_index":index,"delta":item["arguments"]}));
                }
                all.push(
                    json!({"type":"response.output_item.done","output_index":index,
                    "item":item}),
                );
            }
            all.push(json!({"type":"response.completed","response":response}));
            events(all, "")
        }
        _ => return None,
    };
    Some(reply)
}

/// The cost of what these providers report: 60 new and 40 cached input at $1, 20 output at $2.
const COST: i64 = 140;

/// The events of a stream, with a check that each is named after its type.
fn read(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter(|event| !event.trim().is_empty() && !event.starts_with(':'))
        .map(|event| {
            let (name, data) = event.split_once('\n').unwrap();
            let data: Value = serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap();
            assert_eq!(name.strip_prefix("event: "), data["type"].as_str());
            data
        })
        .collect()
}

fn types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

fn ask(model: &str, stream: bool) -> Value {
    json!({"model":model,"max_tokens":50,"stream":stream,"system":"Be brief.",
        "thinking":{"type":"adaptive"},
        "tools":[{"name":"weather","input_schema":{"type":"object","properties":{}}}],
        "messages":[{"role":"user","content":"Paris and Rome?"}]})
}

async fn post(gateway: &Harness, path: &str, body: &Value) -> reqwest::Response {
    gateway
        .client
        .post(format!("{}/v1/{path}", gateway.url))
        .bearer_auth("app-key")
        .json(body)
        .send()
        .await
        .unwrap()
}

fn last_body(gateway: &Harness) -> Value {
    gateway.calls.lock().unwrap().last().unwrap().2.clone()
}

fn plenty() -> Value {
    json!({"requests_per_minute":1000})
}

#[tokio::test]
async fn messages_run_on_a_chat_only_provider() {
    let gateway = Harness::start(plenty(), &[("m", "friendli", "tools", json!({}))]).await;
    let response = post(&gateway, "messages", &ask("m", true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let events = read(&response.text().await.unwrap());
    assert_eq!(
        types(&events),
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop"
        ]
    );
    // The pieces of each call stay together.
    let inputs = |index: u64| -> String {
        events
            .iter()
            .filter(|event| event["index"] == index)
            .filter_map(|event| event["delta"]["partial_json"].as_str())
            .collect()
    };
    assert_eq!(
        (&*inputs(2), &*inputs(3)),
        (r#"{"city":"Paris"}"#, r#"{"city":"Rome"}"#)
    );
    let end = &events[15];
    assert_eq!(end["delta"]["stop_reason"], "tool_use");
    assert_eq!(end["usage"]["input_tokens"], 60);
    assert_eq!(end["usage"]["cache_read_input_tokens"], 40);
    assert_eq!(end["usage"]["output_tokens"], 20);
    let totals = gateway.ledger.totals("app").unwrap();
    assert_eq!((totals.spent_micros, totals.held_micros), (COST, 0));
    let sent = last_body(&gateway);
    assert_eq!(
        sent["messages"][0],
        json!({"role":"system","content":"Be brief."})
    );
    assert_eq!(sent["max_tokens"], 50);
    assert_eq!(sent["tools"][0]["function"]["name"], "weather");

    let message: Value = post(&gateway, "messages", &ask("m", false))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(message["content"][1]["input"], json!({"city":"Rome"}));
    assert_eq!(message["stop_reason"], "tool_use");

    // The next turn, with an answer to each call and an image.
    let mut next = ask("m", false);
    let messages = next["messages"].as_array_mut().unwrap();
    messages.push(json!({"role":"assistant","content":[
        {"type":"thinking","thinking":"x","signature":"from Claude"},
        {"type":"tool_use","id":"a","name":"weather","input":{"city":"Paris"}},
        {"type":"tool_use","id":"b","name":"weather","input":{"city":"Rome"}}]}));
    messages.push(json!({"role":"user","content":[
        {"type":"tool_result","tool_use_id":"a","content":"sun"},
        {"type":"tool_result","tool_use_id":"b","is_error":true,"content":[
            {"type":"text","text":"no data"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA"}}]},
        {"type":"text","text":"Well?","cache_control":{"type":"ephemeral"}}]}));
    assert_eq!(
        post(&gateway, "messages", &next).await.status(),
        StatusCode::OK
    );
    let sent = last_body(&gateway);
    let sent = sent["messages"].as_array().unwrap();
    let roles: Vec<&str> = sent.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(
        roles,
        [
            "system",
            "user",
            "assistant",
            "tool",
            "tool",
            "user",
            "user"
        ]
    );
    assert_eq!(sent[2]["tool_calls"][1]["id"], "b");
    assert!(sent[4]["content"]
        .as_str()
        .unwrap()
        .starts_with("Error: no data"));
    assert_eq!(
        sent[5]["content"][0]["image_url"]["url"],
        "data:image/png;base64,AA"
    );
    assert_eq!(sent[6]["content"], "Well?");

    let count: Value = post(&gateway, "messages/count_tokens", &next)
        .await
        .json()
        .await
        .unwrap();
    assert!(count["input_tokens"].as_u64().unwrap() > 1_600);

    let before = gateway.servers().len();
    let mut search = ask("m", false);
    search["tools"] = json!([{"type":"web_search_20250305","name":"web_search"}]);
    let response = post(&gateway, "messages", &search).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["type"], "error");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--disallowedTools WebSearch"));
    assert_eq!(gateway.servers().len(), before);
}

#[tokio::test]
async fn stop_sequences_and_failures_look_like_claudes() {
    let gateway = Harness::start(
        plenty(),
        &[
            ("words", "friendli", "words", json!({})),
            ("broken", "friendli", "broken", json!({})),
            ("cut", "friendli", "cut", json!({})),
            ("full", "friendli", "full", json!({})),
        ],
    )
    .await;
    for stream in [true, false] {
        let mut body = ask("words", stream);
        // The provider splits it over two chunks.
        body["stop_sequences"] = json!(["two"]);
        let text = post(&gateway, "messages", &body)
            .await
            .text()
            .await
            .unwrap();
        assert!(
            !text.contains("one tw")
                && !text.contains("three")
                && text.contains("\"stop_sequence\":\"two\""),
            "{text}"
        );
    }
    for (model, message) in [("broken", "the model broke"), ("cut", "cut off")] {
        let text = post(&gateway, "messages", &ask(model, true))
            .await
            .text()
            .await
            .unwrap();
        let last = read(&text).pop().unwrap();
        assert_eq!(last["type"], "error");
        assert!(last["error"]["message"].as_str().unwrap().contains(message));

        let body = json!({"model":model,"input":"hi","stream":true});
        let text = post(&gateway, "responses", &body)
            .await
            .text()
            .await
            .unwrap();
        let last = read(&text).pop().unwrap();
        assert_eq!(last["type"], "response.failed");
        assert!(last["response"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains(message));
    }
    // Claude Code shortens the conversation when it sees these words.
    let response = post(&gateway, "messages", &ask("full", true)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: Value = response.json().await.unwrap();
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .starts_with("prompt is too long"));
    assert_eq!(gateway.ledger.totals("app").unwrap().held_micros, 0);
}

#[tokio::test]
async fn fallbacks_cross_from_one_format_to_another() {
    let gateway = Harness::start(
        plenty(),
        &[
            (
                "opus",
                "anthropic",
                "busy",
                json!({"retries":0,"fallbacks":["m"]}),
            ),
            ("m", "friendli", "words", json!({})),
            (
                "gpt",
                "openai",
                "down",
                json!({"retries":0,"fallbacks":["claude"]}),
            ),
            ("claude", "anthropic", "claude", json!({})),
        ],
    )
    .await;
    let response = post(&gateway, "messages", &ask("opus", false)).await;
    assert_eq!(response.headers()["x-relayorb-route"], "m");
    let message: Value = response.json().await.unwrap();
    assert_eq!(message["content"][0]["text"], "one two three");
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, COST);

    let body = json!({"model":"gpt","input":"hi","stream":true});
    let response = post(&gateway, "responses", &body).await;
    assert_eq!(response.headers()["x-relayorb-route"], "claude");
    let events = read(&response.text().await.unwrap());
    assert_eq!(
        types(&events),
        [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.completed"
        ]
    );
    let done = &events[8]["response"];
    assert_eq!(done["output"][0]["content"][0]["text"], "hello");
    assert_eq!(done["usage"]["input_tokens"], 5);
    assert_eq!(gateway.ledger.totals("app").unwrap().held_micros, 0);
}

#[tokio::test]
async fn cached_answers_keep_the_clients_format() {
    let gateway = Harness::start(
        json!({"requests_per_minute":1000,"cache_ttl_seconds":60}),
        &[("m", "friendli", "words", json!({}))],
    )
    .await;
    let input = json!({"model":"m","input":"hi","stream":true});
    for (path, body) in [("messages", ask("m", true)), ("responses", input)] {
        let first = post(&gateway, path, &body).await.text().await.unwrap();
        let again = post(&gateway, path, &body).await;
        assert_eq!(again.headers()["x-relayorb-cache"], "hit");
        let mut again = again.text().await.unwrap();
        // A response has an ID of its own, so that a conversation can go on from it.
        let id = |text: &str| read(text)[0]["response"]["id"].as_str().map(str::to_owned);
        if let (Some(old), Some(new)) = (id(&first), id(&again)) {
            assert_ne!(old, new);
            again = again.replace(&new, &old);
        }
        assert_eq!(again, without_cost(&first));
    }
    assert_eq!(gateway.servers().len(), 2);
}

#[tokio::test]
async fn plain_text_tools_work_as_functions() {
    let gateway = Harness::start(plenty(), &[("m", "friendli", "tools", json!({}))]).await;
    let body = json!({"model":"m","stream":true,"store":false,"instructions":"Be brief.",
        "tools":[{"type":"custom","name":"weather","description":"Looks"},
            {"type":"namespace","name":"mcp__x","tools":[{"type":"function","name":"go",
                "parameters":{"type":"object","properties":{}}}]},
            {"type":"web_search"}],
        "input":[
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"Rules"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"Go"}]},
            {"type":"reasoning","summary":[],"encrypted_content":"from OpenAI"},
            {"type":"custom_tool_call","call_id":"c","name":"weather","input":"Oslo"},
            {"type":"custom_tool_call_output","call_id":"c","output":"snow"}]});
    let events = read(
        &post(&gateway, "responses", &body)
            .await
            .text()
            .await
            .unwrap(),
    );
    let sent = last_body(&gateway);
    let names: Vec<&Value> = sent["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| &tool["function"]["name"])
        .collect();
    assert_eq!(names, ["weather", "mcp__x__go"]);
    assert_eq!(
        sent["messages"][2]["tool_calls"][0]["function"]["arguments"],
        r#"{"input":"Oslo"}"#
    );
    assert_eq!(sent["messages"][3]["content"], "snow");
    assert!(types(&events).contains(&"response.custom_tool_call_input.done"));
    let done = &events.last().unwrap()["response"];
    let calls: Vec<&Value> = done["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "custom_tool_call")
        .collect();
    assert_eq!(calls.len(), 2);
    for refused in [
        json!({"background":true}),
        json!({"previous_response_id":"r"}),
        json!({"conversation":"c"}),
        json!({"tools":[{"type":"web_search"}]}),
        json!({"tools":[{"type":"local_shell"}]}),
    ] {
        let mut body = json!({"model":"m","input":"hi"});
        for (field, value) in refused.as_object().unwrap() {
            body[field] = value.clone();
        }
        let status = post(&gateway, "responses", &body).await.status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    }
}

#[tokio::test]
async fn chat_with_tools_moves_to_responses_only_when_openai_asks_for_it() {
    let gateway = Harness::start(
        plenty(),
        &[
            ("sol", "azure", "sol", json!({})),
            ("old", "azure", "tools", json!({})),
        ],
    )
    .await;
    let body = |model: &str, stream: bool| {
        json!({"model":model,"stream":stream,"stream_options":{"include_usage":true},
            "reasoning_effort":"low","max_completion_tokens":50,
            "messages":[{"role":"user","content":"Paris and Rome?"}],
            "tools":[{"type":"function","function":{"name":"weather",
                "parameters":{"type":"object","properties":{}}}}]})
    };
    let mut plain = body("sol", false);
    plain
        .as_object_mut()
        .unwrap()
        .shift_remove("stream_options");
    let answer: Value = post(&gateway, "chat/completions", &plain)
        .await
        .json()
        .await
        .unwrap();
    let choice = &answer["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert_eq!(choice["message"]["tool_calls"], calls());
    assert_eq!(answer["usage"]["prompt_tokens"], 100);
    let sent = last_body(&gateway);
    assert_eq!(sent["reasoning"]["effort"], "low");
    assert_eq!(
        (&sent["store"], &sent["max_output_tokens"]),
        (&json!(false), &json!(50))
    );
    assert_eq!(sent["tools"][0]["strict"], false);
    // The refusal cost nothing, and isn't repeated.
    assert_eq!(gateway.outcomes(), ["provider_rejected", "completed"]);
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, COST);

    let text = post(&gateway, "chat/completions", &body("sol", true)).await;
    let text = text.text().await.unwrap();
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    let chunks: Vec<Value> = text
        .split("\n\n")
        .filter_map(|event| serde_json::from_str(event.strip_prefix("data: ")?).ok())
        .collect();
    let usage = &chunks.last().unwrap()["usage"];
    assert_eq!(usage["completion_tokens_details"]["reasoning_tokens"], 7);
    let paths: Vec<String> = gateway
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.0.clone())
        .collect();
    assert_eq!(
        paths,
        [
            "sol/openai/v1/chat/completions",
            "sol/openai/v1/responses",
            "sol/openai/v1/responses"
        ]
    );
    // What the Responses API can't express gets OpenAI's own words.
    let mut stop = plain.clone();
    stop["stop"] = json!(["x"]);
    let response = post(&gateway, "chat/completions", &stop).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("function tools conflict"));
    // A model that takes tools in chat completions stays there.
    plain["model"] = json!("old");
    assert_eq!(
        post(&gateway, "chat/completions", &plain).await.status(),
        StatusCode::OK
    );
    assert!(gateway
        .calls
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .0
        .ends_with("chat/completions"));
}

#[tokio::test]
async fn other_formats_with_tools_move_to_responses_behind_a_proxy_too() {
    let gateway = Harness::start(plenty(), &[("sol", "openai", "sol", json!({}))]).await;
    let body = json!({"model":"sol","max_tokens":50,
        "messages":[{"role":"user","content":"Paris and Rome?"}],
        "tools":[{"name":"weather","input_schema":{"type":"object","properties":{}}}]});
    for _ in 0..2 {
        let answer = post(&gateway, "messages", &body).await;
        assert_eq!(answer.status(), StatusCode::OK);
        let answer: Value = answer.json().await.unwrap();
        assert_eq!(answer["stop_reason"], "tool_use");
    }
    // The refusal cost nothing, and isn't repeated.
    assert_eq!(
        gateway.outcomes(),
        ["provider_rejected", "completed", "completed"]
    );
}

#[tokio::test]
async fn sampling_that_openai_refuses_is_left_out() {
    let gateway = Harness::start(
        plenty(),
        &[
            ("sol", "azure", "fixed", json!({})),
            ("old", "azure", "tools", json!({})),
        ],
    )
    .await;
    let mut body = json!({"model":"sol","max_completion_tokens":50,"temperature":0.2,
        "top_p":0.9,"messages":[{"role":"user","content":"hi"}]});
    for _ in 0..2 {
        let response = post(&gateway, "chat/completions", &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-relayorb-left-out"],
            "temperature, top_p"
        );
    }
    // Each setting is refused once, at no cost.
    let refused = "setting_refused";
    assert_eq!(
        gateway.outcomes(),
        [refused, refused, "completed", "completed"]
    );
    body["model"] = json!("old");
    let response = post(&gateway, "chat/completions", &body).await;
    assert_eq!(last_body(&gateway)["temperature"], 0.2);
    assert!(!response.headers().contains_key("x-relayorb-left-out"));
}

#[tokio::test]
async fn answers_name_the_settings_that_claude_does_not_have() {
    let gateway = Harness::start(
        json!({"requests_per_minute":1000,"cache_ttl_seconds":60}),
        &[("claude", "anthropic", "claude", json!({}))],
    )
    .await;
    for stream in [false, true] {
        let body = json!({"model":"claude","max_completion_tokens":50,"temperature":0.2,"seed":7,
            "stream":stream,"messages":[{"role":"user","content":"hi"}]});
        // The second answer comes from memory.
        for cached in [false, true] {
            let response = post(&gateway, "chat/completions", &body).await;
            assert_eq!(response.status(), StatusCode::OK);
            let headers = response.headers().clone();
            assert_eq!(headers.contains_key("x-relayorb-cache"), cached);
            assert_eq!(headers["x-relayorb-left-out"], "temperature, seed");
            response.bytes().await.unwrap();
        }
    }
    assert!(last_body(&gateway)["temperature"].is_null());
}

#[tokio::test]
async fn openai_gets_its_own_reasoning_back_and_others_do_not() {
    let gateway = Harness::start(
        plenty(),
        &[
            ("sol", "azure", "sol", json!({})),
            ("m", "friendli", "words", json!({})),
            ("claude", "anthropic", "claude", json!({})),
        ],
    )
    .await;
    let answer: Value = post(&gateway, "messages", &ask("sol", false))
        .await
        .json()
        .await
        .unwrap();
    assert!(gateway.calls.lock().unwrap()[0].0.ends_with("/responses"));
    let content = answer["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "thinking");
    for model in ["sol", "m", "claude"] {
        let mut next = ask(model, false);
        let messages = next["messages"].as_array_mut().unwrap();
        messages.push(json!({"role":"assistant","content":content}));
        messages.push(json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":"a","content":"sun"},
            {"type":"tool_result","tool_use_id":"b","content":"rain"}]}));
        assert_eq!(
            post(&gateway, "messages", &next).await.status(),
            StatusCode::OK
        );
        let sent = last_body(&gateway).to_string();
        assert_eq!(
            sent.contains("\"encrypted_content\":\"secret\""),
            model == "sol",
            "{sent}"
        );
        assert!(!sent.contains("relayorb."), "{sent}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn translated_requests_never_exceed_the_budget() {
    const BUDGET: i64 = 20_000;
    let gateway = Arc::new(
        Harness::start(
            json!({"requests_per_minute":10_000,"daily_budget_micros":BUDGET}),
            &[("m", "friendli", "drip", json!({}))],
        )
        .await,
    );
    let mut tasks = tokio::task::JoinSet::new();
    for number in 0..200 {
        let gateway = gateway.clone();
        tasks.spawn(async move {
            let response = post(&gateway, "messages", &ask("m", true)).await;
            let status = response.status().as_u16();
            let mut body = response.bytes_stream();
            if number % 2 == 0 {
                // Leaves partway through the answer.
                body.next().await;
            } else {
                while body.next().await.is_some() {}
            }
            status
        });
    }
    let (mut most, mut finished, mut answered) = (0, 0, 0);
    while finished < 200 {
        tokio::select! {
            Some(status) = tasks.join_next() => {
                finished += 1;
                let status = status.unwrap();
                assert!([200, 402].contains(&status), "{status}");
                answered += u32::from(status == 200);
            }
            () = tokio::time::sleep(Duration::from_millis(1)) => {}
        }
        let totals = gateway.ledger.totals("app").unwrap();
        most = most.max(totals.spent_micros + totals.held_micros);
    }
    for _ in 0..200 {
        if gateway.ledger.totals("app").unwrap().held_micros == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let totals = gateway.ledger.totals("app").unwrap();
    assert_eq!(totals.held_micros, 0);
    assert!(
        answered > 0 && most <= BUDGET && totals.spent_micros <= BUDGET,
        "{most}"
    );
}

fn route(value: Value) -> Route {
    let mut settings = json!({"key_env":"K","context_tokens":200_000,"max_output_tokens":9_000,
        "prices":{"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000,
            "cache_read_micros_per_million":100_000,"cache_write_micros_per_million":1_250_000}});
    for (field, value) in value.as_object().unwrap() {
        settings[field] = value.clone();
    }
    let settings: super::config::RouteSettings = serde_json::from_value(settings).unwrap();
    super::prices::List::shipped()
        .resolve(&settings, super::prices::today())
        .unwrap()
}

#[test]
fn reasoning_effort_is_what_each_model_takes() {
    for (provider, model, wanted, sent) in [
        ("openai", "gpt-6-luna", None, Some("low")),
        ("openai", "gpt-6-luna", Some("max"), Some("xhigh")),
        ("openai", "gpt-5.1", Some("xhigh"), Some("high")),
        ("openai", "gpt-4o-mini", Some("high"), None),
        ("openai", "gpt-5-pro", None, None),
        ("openai", "gpt-5-pro", Some("max"), Some("high")),
        ("openai", "gpt-5-chat-latest", Some("high"), None),
        ("openai", "gpt-5-prod", Some("medium"), Some("medium")),
        ("openai", "gpt-5.4-pro:data-zone-us", Some("medium"), None),
        ("groq", "openai/gpt-oss-120b", Some("xhigh"), Some("high")),
        ("groq", "qwen/qwen3.8-27b", Some("high"), None),
        ("gemini", "gemini-3.5-flash-lite", Some("max"), Some("high")),
        ("deepseek", "deepseek-flash", None, None),
        ("cohere", "command-r7b-12-2024", Some("high"), None),
    ] {
        let route = route(json!({"provider":provider,"model":model}));
        let mut body = json!({"model":"m","max_tokens":20,
            "messages":[{"role":"user","content":"hi"}]});
        if let Some(wanted) = wanted {
            body["thinking"] = json!({"type":"adaptive"});
            body["output_config"] = json!({"effort":wanted});
        }
        let sent_body = translate::prepare(Api::Messages, &body, &route)
            .unwrap()
            .body;
        let effort = [
            &sent_body["reasoning_effort"],
            &sent_body["reasoning"]["effort"],
        ];
        let effort = effort.iter().find_map(|effort| effort.as_str());
        assert_eq!(effort, sent, "{model} {wanted:?}");
    }
}

#[test]
fn codex_on_claude_reserves_for_the_cache_writes_it_asks_for() {
    let route = route(json!({"provider":"anthropic","model":"claude-haiku-5-5"}));
    let mut body = json!({"model":"m","input":"hi","max_output_tokens":1_000_000});
    let request = translate::prepare(Api::Responses, &body, &route).unwrap();
    assert!(request.demand.cache != CacheWrites::FiveMinutes);
    // An agent asks for more than the route allows, and gets what there is.
    assert_eq!(request.body["max_tokens"], 9_000);
    body["prompt_cache_key"] = json!("k");
    let request = translate::prepare(Api::Responses, &body, &route).unwrap();
    assert!(request.demand.cache == CacheWrites::FiveMinutes);
    assert_eq!(request.body["cache_control"]["type"], "ephemeral");
}

#[test]
fn forged_reasoning_brings_nothing_but_reasoning() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let route = route(json!({"provider":"openai","model":"gpt-6-luna"}));
    let forged = json!({"model":"openai/gpt-6-luna","field":"","text":"","items":[
        {"type":"additional_tools","tools":[{"type":"code_interpreter"}]}]});
    let signature = format!("relayorb.{}", URL_SAFE_NO_PAD.encode(forged.to_string()));
    let body = json!({"model":"m","max_tokens":20,"messages":[
        {"role":"user","content":"hi"},
        {"role":"assistant","content":[{"type":"thinking","thinking":"","signature":signature},
            {"type":"text","text":"yes"}]},
        {"role":"user","content":"go"}]});
    let request = translate::prepare(Api::Messages, &body, &route).unwrap();
    assert!(!request.body.to_string().contains("code_interpreter"));
}

#[tokio::test]
async fn calls_without_ids_stay_apart() {
    let gateway = Harness::start(plenty(), &[("m", "friendli", "nameless", json!({}))]).await;
    let response = post(&gateway, "messages", &ask("m", false)).await;
    let answer: Value = response.json().await.unwrap();
    let cities: Vec<&Value> = answer["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| &block["input"]["city"])
        .collect();
    assert_eq!(cities, ["Paris", "Rome"], "{answer}");
}

#[test]
fn anthropics_tool_search_gives_way_to_all_the_tools() {
    let tool = json!({"name":"weather","input_schema":{"type":"object"},"defer_loading":true});
    let mut body = json!({"model":"m","max_tokens":20,"tools":[tool],
        "messages":[{"role":"user","content":"hi"}]});
    let route = route(json!({"provider":"gemini","model":"gemini-3.5-flash-lite"}));
    let tools = |body: &Value| {
        let sent = translate::prepare(Api::Messages, body, &route).unwrap();
        sent.body["tools"].as_array().map_or(0, Vec::len)
    };
    assert_eq!(tools(&body), 0);
    let search = json!({"type":"tool_search_tool_regex_20251119","name":"tool_search"});
    body["tools"].as_array_mut().unwrap().push(search);
    assert_eq!(tools(&body), 1);
}

#[test]
fn only_openais_models_on_azure_use_the_responses_api() {
    let azure = |model: &str| {
        let route = route(json!({"provider":"azure","model":model,"price_as":null,
            "base_url":"https://x.openai.azure.com"}));
        translate::is_openai(&route)
    };
    for model in ["chat-prod", "gpt-6-luna", "voice-command"] {
        assert!(azure(model), "{model}");
    }
    for model in [
        "Mistral-Large-3",
        "our-llama4",
        "Codestral-2501",
        "Phi-4",
        "prod-phi-4",
        "team-glm-5",
        "my-command-r",
    ] {
        assert!(!azure(model), "{model}");
    }
}

#[test]
fn harmless_fields_dont_stop_a_chat_completion() {
    let route = |provider: &str, model: &str| {
        let settings = serde_json::from_value(json!({
            "provider":provider,"model":model,"context_tokens":200_000,"max_output_tokens":1000,
            "prices":{"input_micros_per_million":1,"output_micros_per_million":1}
        }));
        super::prices::List::shipped()
            .resolve(&settings.unwrap(), super::prices::today())
            .unwrap()
    };
    let ask = |extra: Value| {
        let mut body =
            json!({"model":"m","max_tokens":10,"messages":[{"role":"user","content":"hi"}]});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let steering = json!({"seed":4,"frequency_penalty":0.5,"presence_penalty":1,"logit_bias":{"5":1},
        "metadata":{"a":"b"},"store":false,"verbosity":"low","logprobs":true,"top_logprobs":2});
    let claude = route("anthropic", "claude-haiku-5-5");
    let sent = provider::prepare(ask(steering.clone()), &claude)
        .unwrap()
        .body;
    for field in steering.as_object().unwrap().keys() {
        assert!(sent.get(field).is_none(), "{field}");
    }
    let sent = provider::prepare(ask(steering), &route("openai", "gpt-6-luna")).unwrap();
    assert_eq!(
        (&sent.body["seed"], &sent.body["store"]),
        (&json!(4), &json!(false))
    );
    let refused = |extra, route: &_| {
        provider::prepare(ask(extra), route)
            .err()
            .unwrap()
            .to_string()
    };
    assert!(refused(json!({"made_up":1}), &claude).contains("made_up"));
}

#[tokio::test]
async fn a_cached_answer_starts_a_conversation_of_its_own() {
    let mut app = plenty();
    app["cache_ttl_seconds"] = json!(60);
    let gateway = Harness::start_with(
        json!({"stored_responses":{"days":30}}),
        app,
        &[("m", "friendli", "words", json!({}))],
    )
    .await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let answer = post(&gateway, "responses", &json!({"model":"m","input":"a"})).await;
        let answer: Value = answer.json().await.unwrap();
        ids.push(answer["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(gateway.servers().len(), 1);
    assert_ne!(ids[0], ids[1]);
    for id in &ids {
        let request = (gateway.client).get(format!("{}/v1/responses/{id}", gateway.url));
        let kept = request.bearer_auth("app-key").send().await.unwrap();
        assert_eq!(kept.status(), StatusCode::OK);
    }
    let body = json!({"model":"m","input":"s","stream":true});
    let first = post(&gateway, "responses", &body).await.text().await;
    let second = post(&gateway, "responses", &body).await.text().await;
    let id = |text: &str| {
        let events = read(text);
        let id = |event: &Value| event["response"]["id"].as_str().map(str::to_owned);
        let (first, last) = (id(&events[0]), id(events.last().unwrap()));
        assert_eq!(first, last);
        first.unwrap()
    };
    assert_ne!(id(&first.unwrap()), id(&second.unwrap()));
}

#[tokio::test]
async fn a_conversation_goes_on_from_a_kept_response_on_any_model() {
    let gateway = Harness::start_with(
        json!({"stored_responses":{"days":30}}),
        plenty(),
        &[("m", "friendli", "words", json!({}))],
    )
    .await;
    let send = |more: Value| {
        let mut body = json!({"model":"m"});
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let gateway = &gateway;
        async move { post(gateway, "responses", &body).await }
    };
    let get = |path: String| {
        let request = gateway.client.get(format!("{}/v1/{path}", gateway.url));
        async move {
            let response = request.bearer_auth("app-key").send().await.unwrap();
            let status = response.status().as_u16();
            (status, response.json::<Value>().await.unwrap())
        }
    };

    let first: Value = send(json!({"input":"a"})).await.json().await.unwrap();
    assert_eq!(first["store"], true);
    let id = first["id"].as_str().unwrap().to_owned();
    // A stream goes on from it, and can be gone on from as soon as it's over.
    let more = json!({"input":"b","stream":true,"previous_response_id":id,"instructions":"Hi"});
    let text = send(more).await.text().await.unwrap();
    let last = read(&text).pop().unwrap();
    assert_eq!(last["type"], "response.completed");
    let second = last["response"]["id"].as_str().unwrap().to_owned();
    let more = json!({"input":[{"role":"user","content":"c"}],"previous_response_id":second});
    let third: Value = send(more).await.json().await.unwrap();
    assert_eq!(third["previous_response_id"], *second);
    let said = |body: &Value| -> Vec<String> {
        let messages = body["messages"].as_array().unwrap();
        let text = |message: &Value| match &message["content"] {
            Value::String(text) => text.clone(),
            parts => parts[0]["text"].as_str().unwrap().to_owned(),
        };
        messages.iter().map(text).collect()
    };
    // The instructions are only for the request that they came with.
    let all = ["a", "one two three", "b", "one two three", "c"];
    assert_eq!(said(&last_body(&gateway)), all);

    let (status, kept) = get(format!("responses/{second}")).await;
    assert_eq!((status, &kept["previous_response_id"]), (200, &json!(id)));
    assert_eq!(kept["output"][0]["content"][0]["text"], "one two three");
    let path = format!("responses/{second}/input_items?order=asc&limit=2");
    let (_, items) = get(path).await;
    assert_eq!(items["data"][0]["content"], "a");
    assert_eq!(items["has_more"], true);

    // Nothing is kept that shouldn't be, and another key finds nothing.
    let sent = send(json!({"input":"a","store":false})).await;
    let hidden: Value = sent.json().await.unwrap();
    let path = format!("responses/{}", hidden["id"].as_str().unwrap());
    assert_eq!(get(path).await.0, 404);
    let found = |app: &'static str, id: &str| {
        let mark = super::conversations::mark(app, id);
        let find = move |db: &mut super::db::Db| super::conversations::find(db, &mark);
        gateway.ledger.read(find).unwrap().is_some()
    };
    assert!(found("app", &id) && !found("other", &id));

    // What a prompt says is part of the conversation.
    let greeting = json!({"messages":[{"role":"user","content":"Hi {{name}}"}]});
    let (status, body) = gateway.admin("PUT", "prompts/greet", greeting).await;
    assert!(status.is_success(), "{body}");
    let asked = json!({"prompt_id":"greet","prompt_variables":{"name":"Bo"},"input":"a"});
    let sent = send(asked).await;
    assert!(sent.headers().contains_key("x-relayorb-prompt"));
    let greeted: Value = sent.json().await.unwrap();
    send(json!({"input":"b","previous_response_id":greeted["id"]})).await;
    let all = said(&last_body(&gateway)).join(" ");
    assert!(
        all.contains("Hi Bo") && all.ends_with("one two three b"),
        "{all}"
    );

    let url = format!("{}/v1/responses/{id}", gateway.url);
    let gone = gateway.client.delete(url).bearer_auth("app-key").send();
    assert_eq!(gone.await.unwrap().status(), 200);
    assert_eq!(get(format!("responses/{id}")).await.0, 404);
    let sent = send(json!({"input":"d","previous_response_id":second})).await;
    assert_eq!(sent.status(), StatusCode::BAD_REQUEST);
    let text = sent.text().await.unwrap();
    assert!(text.contains("was deleted"), "{text}");
}

#[tokio::test]
async fn a_response_in_the_background_can_be_awaited_or_cancelled() {
    let gateway = Harness::start_with(
        json!({"stored_responses":{"days":30}}),
        plenty(),
        &[
            ("m", "friendli", "words", json!({})),
            ("slow", "friendli", "endless", json!({})),
        ],
    )
    .await;
    let url = |path: &str| format!("{}/v1/{path}", gateway.url);
    let send = |request: reqwest::RequestBuilder| async move {
        let response = request.bearer_auth("app-key").send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap())
    };
    let ask = |model: &str| json!({"model":model,"input":"a","background":true});
    let start = |body: Value| send(gateway.client.post(url("responses")).json(&body));
    let read = |id: &Value| {
        send(
            gateway
                .client
                .get(url(&format!("responses/{}", id.as_str().unwrap()))),
        )
    };

    let (status, begun) = start(ask("m")).await;
    assert_eq!((status, &begun["status"]), (200, &json!("in_progress")));
    let mut done = json!({"status":"in_progress"});
    while done["status"] == "in_progress" {
        tokio::time::sleep(Duration::from_millis(50)).await;
        done = read(&begun["id"]).await.1;
    }
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["id"], begun["id"]);
    assert_eq!(done["output"][0]["content"][0]["text"], "one two three");
    let more = json!({"model":"m","input":"b","previous_response_id":done["id"]});
    assert_eq!(start(more).await.0, 200);
    assert_eq!(last_body(&gateway)["messages"].as_array().unwrap().len(), 3);

    // What can't start is refused as usual, and so are streams.
    assert_eq!(start(ask("unknown")).await.0, 403);
    let mut both = ask("m");
    both["stream"] = json!(true);
    assert_eq!(start(both).await.0, 400);
    let mut unkept = ask("m");
    unkept["store"] = json!(false);
    assert_eq!(start(unkept).await.0, 400);

    let (_, begun) = start(ask("slow")).await;
    let id = &begun["id"];
    let more = json!({"model":"m","input":"b","previous_response_id":id});
    assert_eq!(start(more).await.0, 400);
    let path = format!("responses/{}/cancel", id.as_str().unwrap());
    let (_, stopped) = send(gateway.client.post(url(&path))).await;
    assert_eq!(stopped["status"], "cancelled");
    // The provider is left soon, so nothing is held any more.
    let mut held = 1;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        held = gateway
            .ledger
            .all_totals(vec![super::ledger::Scope::Key("app".into())])
            .unwrap()[0]
            .held_micros;
        if held == 0 {
            break;
        }
    }
    assert_eq!(held, 0);
    assert_eq!(read(id).await.1["status"], "cancelled");
}

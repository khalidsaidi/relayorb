//! The other APIs for text, the settings of a request and a route, and what a request cost.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use super::{
    config::{Api, Route, RouteSettings, Usage},
    extras::apply_defaults,
    prices::{today, List},
    provider::{self, prepare, prepare_for},
    routing_tests::Harness,
    translate,
};

/// The providers of these tests, by the first part of the path.
pub fn upstream(path: &str, body: &Value) -> Option<Response> {
    let usage = json!({"prompt_tokens":100,"completion_tokens":20,"total_tokens":120});
    let answer = |index: u64| {
        json!({"index":index,"finish_reason":"stop",
            "message":{"role":"assistant","content":"Hello."}})
    };
    match path.split('/').next()? {
        "policy" => {
            let error = json!({"error":{"code":"content_policy_violation",
                "message":"Your request was rejected by our safety system."}});
            Some((StatusCode::BAD_REQUEST, Json(error)).into_response())
        }
        "tiers" => {
            let busy = body["messages"][0]["content"] == "busy";
            let tier = if busy {
                json!("default")
            } else {
                body["service_tier"].clone()
            };
            Some(
                Json(json!({"choices":[answer(0)],"usage":usage,"service_tier":tier}))
                    .into_response(),
            )
        }
        "plain" if path.ends_with("/moderations") => {
            Some(Json(json!({"id":"m","results":[{"flagged":false}]})).into_response())
        }
        "plain" if body["stream"] == true => {
            let piece = |text: &str, reason: Value| {
                json!({"id":"c","created":1,"model":"real","choices":[{"index":0,
                    "delta":{"content":text},"finish_reason":reason}]})
            };
            let usage = json!({"id":"c","created":1,"model":"real","choices":[],"usage":usage});
            let events = [
                piece("Hel", Value::Null),
                piece("lo.", Value::Null),
                piece("", json!("stop")),
                usage,
            ];
            let text: String = events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect();
            let kind = [("content-type", "text/event-stream")];
            Some((kind, text + "data: [DONE]\n\n").into_response())
        }
        "plain" => {
            let answers = body["n"].as_u64().unwrap_or(1);
            let choices: Vec<Value> = (0..answers).map(answer).collect();
            Some(
                Json(json!({"id":"c","created":1,"model":"real","choices":choices,"usage":usage}))
                    .into_response(),
            )
        }
        _ => None,
    }
}

async fn post(gateway: &Harness, path: &str, body: &Value) -> reqwest::Response {
    gateway
        .client
        .post(format!("{}{path}", gateway.url))
        .header("x-goog-api-key", "app-key")
        .json(body)
        .send()
        .await
        .unwrap()
}

/// The data of a stream's events, and its comments.
async fn read(response: reqwest::Response) -> (Vec<Value>, Vec<String>) {
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    let events = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let comments = text.lines().filter_map(|line| line.strip_prefix(':'));
    (
        events,
        comments.map(|text| text.trim().to_owned()).collect(),
    )
}

/// What the provider got last.
fn sent(gateway: &Harness) -> Value {
    gateway.calls.lock().unwrap().last().unwrap().2.clone()
}

fn cost(response: &reqwest::Response) -> &str {
    let value = response.headers().get("x-relayorb-cost-micros");
    value.map_or("", |value| value.to_str().unwrap())
}

fn route(extra: Value) -> Route {
    let mut settings = json!({"provider":"openai","model":"gpt-4.1","key_env":"K",
        "context_tokens":200_000,"max_output_tokens":9_000,
        "prices":{"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000}});
    for (field, value) in extra.as_object().unwrap() {
        settings[field] = value.clone();
    }
    let settings: RouteSettings = serde_json::from_value(settings).unwrap();
    List::shipped().resolve(&settings, today()).unwrap()
}

fn chat(extra: Value) -> Value {
    let mut body = json!({"model":"r","messages":[{"role":"user","content":"hi"}]});
    let fields = extra.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(fields);
    body
}

const OPEN: &str = "requests_per_minute";

#[tokio::test]
async fn text_completions_work_on_any_route() {
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "openai", "plain", json!({})),
            ("claude", "anthropic", "claude", json!({})),
        ],
    )
    .await;
    let ask = |extra: Value| {
        let mut body = json!({"model":"main","prompt":"Say hello."});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let path = "/v1/completions";
    let reply = post(&gateway, path, &ask(json!({"max_tokens":50,"echo":false}))).await;
    assert_eq!(cost(&reply), "140");
    let reply: Value = reply.json().await.unwrap();
    assert_eq!(reply["object"], "text_completion");
    assert_eq!(reply["choices"][0]["text"], "Hello.");
    assert_eq!(reply["usage"]["completion_tokens"], 20);
    assert_eq!(
        sent(&gateway)["messages"],
        json!([{"role":"user","content":"Say hello."}])
    );
    assert_eq!(sent(&gateway)["max_tokens"], 50);

    let reply = post(&gateway, path, &ask(json!({"n":3,"max_tokens":50}))).await;
    let reply: Value = reply.json().await.unwrap();
    assert_eq!(reply["choices"][2]["index"], 2);

    let stream = json!({"stream":true,"stream_options":{"include_usage":true}});
    let (events, comments) = read(post(&gateway, path, &ask(stream)).await).await;
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|event| event["choices"][0]["text"].as_str())
        .collect();
    assert_eq!(texts, ["Hel", "lo.", ""]);
    assert_eq!(events[2]["choices"][0]["finish_reason"], "stop");
    assert_eq!(events[3]["usage"]["cost"], 0.000_14);
    assert_eq!(comments, ["x-relayorb-cost-micros: 140"]);
    let (events, _) = read(post(&gateway, path, &ask(json!({"stream":true}))).await).await;
    assert_eq!(events.len(), 3, "nobody asked for the usage");

    let claude = json!({"model":"claude","prompt":["hi"],"max_tokens":9});
    let reply: Value = post(&gateway, path, &claude).await.json().await.unwrap();
    assert_eq!(reply["choices"][0]["text"], "native");

    for wrong in [
        json!({"prompt":["a", "b"]}),
        json!({"prompt":[1, 2]}),
        json!({"echo":true}),
        json!({"logprobs":2}),
        json!({"nonsense":2}),
    ] {
        let reply = post(&gateway, path, &ask(wrong.clone())).await;
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST, "{wrong}");
    }
}

#[tokio::test]
async fn gemini_clients_can_use_any_route() {
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "openai", "plain", json!({})),
            ("tools", "openai", "tools", json!({})),
        ],
    )
    .await;
    let hello = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
        "systemInstruction":{"parts":[{"text":"Be brief."}]},
        "generationConfig":{"maxOutputTokens":60,"temperature":0.5,"topP":0.9}});
    let reply = post(&gateway, "/v1beta/models/main:generateContent", &hello).await;
    assert_eq!(cost(&reply), "140");
    let reply: Value = reply.json().await.unwrap();
    let candidate = &reply["candidates"][0];
    assert_eq!(candidate["content"]["parts"][0]["text"], "Hello.");
    assert_eq!(candidate["finishReason"], "STOP");
    assert_eq!(reply["usageMetadata"]["totalTokenCount"], 120);
    let got = sent(&gateway);
    assert_eq!(got["messages"][0]["content"], "Be brief.");
    assert_eq!(
        (&got["max_tokens"], &got["temperature"], &got["top_p"]),
        (&json!(60), &json!(0.5), &json!(0.9))
    );

    let path = "/v1beta/models/main:streamGenerateContent";
    let (events, comments) = read(post(&gateway, &format!("{path}?alt=sse"), &hello).await).await;
    // Google's SDK for Python fails on them.
    assert!(comments.is_empty());
    let text = |event: &Value| {
        let part = &event["candidates"][0]["content"]["parts"][0];
        part["text"].as_str().unwrap().to_owned()
    };
    assert_eq!(events.iter().map(text).collect::<String>(), "Hello.");
    let last = events.last().unwrap();
    assert_eq!(last["usageMetadata"]["promptTokenCount"], 100);
    // Without it, the answer is one list.
    let list: Vec<Value> = post(&gateway, path, &hello).await.json().await.unwrap();
    assert_eq!(list.len(), events.len());

    // A key in the address, as older clients send it.
    let address = format!("{}{path}?alt=sse&key=wrong", gateway.url);
    let reply = gateway.client.post(address).json(&hello).send();
    let reply = reply.await.unwrap();
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    let reply: Value = reply.json().await.unwrap();
    assert_eq!(reply["error"]["status"], "UNAUTHENTICATED");

    let list = format!("{}/v1beta/models?key=app-key", gateway.url);
    let list: Value = gateway
        .client
        .get(list)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["models"][0]["name"], "models/main");
    let count = post(&gateway, "/v1beta/models/main:countTokens", &hello).await;
    let count: Value = count.json().await.unwrap();
    assert!(count["totalTokens"].as_u64().unwrap() > 5);
    assert_eq!(gateway.outcomes().len(), 3);
}

#[tokio::test]
async fn gemini_tools_go_there_and_back() {
    let gateway =
        Harness::start(json!({OPEN:20}), &[("tools", "openai", "tools", json!({}))]).await;
    let mut talk = json!({"contents":[{"role":"user","parts":[{"text":"Weather?"}]}],
        "tools":[{"functionDeclarations":[{"name":"weather","description":"d","parameters":{
            "type":"OBJECT","properties":{"city":{"type":"STRING","nullable":true},
                "type":{"type":"ARRAY","items":{"type":"NUMBER"}}},"required":["city"]}}]}],
        "toolConfig":{"functionCallingConfig":{"mode":"ANY"}}});
    let whole = "/v1beta/models/tools:generateContent";
    let stream = "/v1beta/models/tools:streamGenerateContent?alt=sse";
    let (events, _) = read(post(&gateway, stream, &talk).await).await;
    let got = sent(&gateway);
    assert_eq!(got["tool_choice"], "required");
    let schema = &got["tools"][0]["function"]["parameters"];
    assert_eq!(schema["type"], "object");
    assert_eq!(
        schema["properties"]["city"]["type"],
        json!(["string", "null"])
    );
    assert_eq!(schema["properties"]["type"]["items"]["type"], "number");
    let calls = |reply: &Value| -> Vec<Value> {
        let parts = reply["candidates"][0]["content"]["parts"].as_array();
        let parts = parts.into_iter().flatten();
        parts
            .filter(|part| part["functionCall"].is_object())
            .cloned()
            .collect()
    };
    let streamed: Vec<Value> = events.iter().flat_map(calls).collect();
    let reply: Value = post(&gateway, whole, &talk).await.json().await.unwrap();
    let once = calls(&reply);
    for found in [&streamed, &once] {
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["functionCall"]["args"], json!({"city":"Paris"}));
        assert_eq!(found[1]["functionCall"]["name"], "weather");
    }

    // Clients may leave out the IDs. The results then belong to the calls in order.
    let part = |city: &str| json!({"functionCall":{"name":"weather","args":{"city":city}}});
    let result =
        |text: &str| json!({"functionResponse":{"name":"weather","response":{"output":text}}});
    let contents = talk["contents"].as_array_mut().unwrap();
    contents.push(json!({"role":"model","parts":[part("Paris"), part("Rome")]}));
    contents.push(json!({"role":"user","parts":[result("rain"), result("sun")]}));
    assert_eq!(post(&gateway, whole, &talk).await.status(), StatusCode::OK);
    let messages = &sent(&gateway)["messages"];
    assert_eq!(
        messages[1]["tool_calls"][1]["id"],
        messages[3]["tool_call_id"]
    );
    assert_eq!(
        (&messages[2]["content"], &messages[3]["content"]),
        (&json!("rain"), &json!("sun"))
    );

    talk["tools"] = json!([{"googleSearch":{}}]);
    let reply = post(&gateway, whole, &talk).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    let reply: Value = reply.json().await.unwrap();
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("googleSearch"),
        "{reply}"
    );
}

#[test]
fn a_gemini_signature_brings_back_what_the_model_thought() {
    let route = route(json!({"provider":"deepseek","model":"deepseek-flash"}));
    let ask = |contents: Value| {
        json!({"model":"m","stream":false,"contents":contents,"tools":[{"functionDeclarations":[
            {"name":"f"}]}]})
    };
    let first = ask(json!([{"parts":[{"text":"go"}]}]));
    let request = translate::prepare(Api::Gemini, &first, &route).unwrap();
    let reply = json!({"model":"m","choices":[{"message":{"content":null,
        "reasoning_content":"Think.","tool_calls":[{"id":"1","function":{"name":"f",
        "arguments":"{}"}}]},"finish_reason":"tool_calls"}]});
    let answer = request.translation.unwrap().whole(&reply, None).unwrap();
    let content = &answer["candidates"][0]["content"];
    assert_eq!(content["parts"].as_array().unwrap().len(), 1, "{content}");
    assert!(content["parts"][0]["thoughtSignature"].is_string());
    let second = ask(json!([{"parts":[{"text":"go"}]}, content,
        {"parts":[{"functionResponse":{"name":"f","id":"1","response":{"output":"done"}}}]}]));
    let request = translate::prepare(Api::Gemini, &second, &route).unwrap();
    assert_eq!(request.body["messages"][1]["reasoning_content"], "Think.");
}

#[tokio::test]
async fn moderations_find_a_route_by_themselves() {
    let listed = json!({"base_url":null,"provider":"openai"});
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("other", "openai", "plain", json!({})),
            ("own", "openai", "plain", listed),
        ],
    )
    .await;
    // The harness has no way to OpenAI itself, so only the choice shows.
    let named = json!({"model":"other","input":"hi"});
    let reply = post(&gateway, "/v1/moderations", &named).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(sent(&gateway)["model"], "other-model");
    let reply: Value = reply.json().await.unwrap();
    assert_eq!(reply["results"][0]["flagged"], false);
    let wrong = post(
        &gateway,
        "/v1/moderations",
        &json!({"model":"gpt-x","input":"hi"}),
    )
    .await;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

    let own = route(json!({}));
    for (asked, model) in [
        (json!(null), "omni-moderation-latest"),
        (json!("text-moderation-stable"), "text-moderation-stable"),
        (json!("own"), "omni-moderation-latest"),
    ] {
        let body = json!({"model":asked,"input":"hi"});
        let request = prepare_for(Api::Moderations, body, &own).unwrap();
        assert_eq!(request.body["model"], model);
        assert_eq!(own.prices.reserve(request.demand).unwrap(), 0);
    }
}

#[test]
fn every_answer_and_every_prediction_is_reserved() {
    let route = route(json!({}));
    let limited = |n: u64| chat(json!({"max_tokens":100,"n":n}));
    let one = prepare(limited(1), &route).unwrap();
    let five = prepare(limited(5), &route).unwrap();
    assert_eq!(five.demand.output_tokens, 5 * one.demand.output_tokens);
    assert_eq!(five.body["n"], 5);
    assert!(prepare(limited(0), &route).is_err() && prepare(limited(129), &route).is_err());
    let claude = self::route(json!({"provider":"anthropic","model":"claude-haiku-4-5"}));
    assert!(prepare(limited(2), &claude).is_err() && prepare(limited(1), &claude).is_ok());
    // A server of someone else's may run the prompt every time.
    let other = self::route(json!({"base_url":"https://example.com/v1"}));
    let (one, five) = (prepare(limited(1), &other), prepare(limited(5), &other));
    assert!(five.unwrap().demand.input_tokens >= 5 * one.unwrap().demand.input_tokens);

    let predict = json!({"prediction":{"type":"content","content":"x".repeat(1_000)}});
    let request = prepare(chat(predict.clone()), &route).unwrap();
    assert!(request.body["max_completion_tokens"].is_null());
    // This route has a limit of its own, and the model's isn't known here.
    assert!(request.demand.output_tokens > route.context_tokens);
    let request = prepare(chat(predict), &other).unwrap();
    assert!(request.body["prediction"].is_null());
    assert_eq!(request.body["max_tokens"].as_u64(), Some(9_000));
}

#[tokio::test]
async fn a_service_tier_costs_what_it_says() {
    let prices = json!({"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000,
        "priority":{"input_micros_per_million":2_000_000,"output_micros_per_million":4_000_000}});
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "azure", "tiers", json!({"prices":prices})),
            ("plain", "azure", "tiers", json!({})),
        ],
    )
    .await;
    let ask = async |model: &str, prompt: &str, tier: Value| {
        let body = json!({"model":model,"service_tier":tier,
            "messages":[{"role":"user","content":prompt}]});
        post(&gateway, "/v1/chat/completions", &body).await
    };
    assert_eq!(cost(&ask("main", "hi", json!(null)).await), "140");
    assert_eq!(sent(&gateway)["service_tier"], "default");
    assert_eq!(cost(&ask("main", "hi", json!("priority")).await), "280");
    assert_eq!(sent(&gateway)["service_tier"], "priority");
    // OpenAI had no room, and charges the usual price.
    assert_eq!(cost(&ask("main", "busy", json!("priority")).await), "140");
    // Without a price for it, the usual tier answers, and the client can see that.
    let reply = ask("plain", "hi", json!("priority")).await;
    assert_eq!(cost(&reply), "140");
    assert_eq!(reply.headers()["x-relayorb-left-out"], "service_tier");
    assert_eq!(sent(&gateway)["service_tier"], "default");

    // OpenAI bills flex processing like a batch.
    let own = route(json!({"prices":null,"context_tokens":null,"max_output_tokens":null}));
    let flex = own.at_tier(&json!("flex")).unwrap();
    assert!(flex.prices.moved_beyond(&own.prices, 1));
    assert!(own.at_tier(&json!("priority")).is_none() && own.at_tier(&json!("auto")).is_none());
}

#[tokio::test]
async fn a_route_can_let_unknown_fields_through() {
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "openai", "plain", json!({"extra_fields":["min_p"]})),
            ("own", "openai", "plain", json!({"extra_fields":["*"]})),
            (
                "claude",
                "anthropic",
                "claude",
                json!({"extra_fields":["top_k"]}),
            ),
        ],
    )
    .await;
    let ask = async |model: &str, extra: Value| {
        let mut body = chat(extra);
        body["model"] = json!(model);
        post(&gateway, "/v1/chat/completions", &body).await.status()
    };
    assert_eq!(ask("main", json!({"min_p":0.1})).await, StatusCode::OK);
    assert_eq!(sent(&gateway)["min_p"], 0.1);
    assert_eq!(ask("main", json!({"top_k":1})).await, StatusCode::OK);
    assert!(sent(&gateway)["top_k"].is_null());
    let template = json!({"chat_template_kwargs":{"thinking":false},"top_k":4});
    assert_eq!(ask("own", template).await, StatusCode::OK);
    assert_eq!(sent(&gateway)["chat_template_kwargs"]["thinking"], false);
    assert_eq!(ask("claude", json!({"top_k":4})).await, StatusCode::OK);
    assert_eq!(sent(&gateway)["top_k"], 4);
    // What decides the cost never passes.
    for field in ["best_of", "max_new_tokens", "web_search_options", "models"] {
        let status = ask("own", json!({field:9})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
    }
}

#[test]
fn settings_that_would_hide_a_cost_are_refused() {
    let check = |extra: Value| {
        let mut route = json!({"provider":"openai","model":"gpt-4.1"});
        for (field, value) in extra.as_object().unwrap() {
            route[field] = value.clone();
        }
        super::extras::validate(&serde_json::from_value(route).unwrap())
    };
    for fine in [
        json!({"extra_fields":["top_k"],"defaults":{"top_k":3,"system":"Hi","temperature":0}}),
        json!({"headers":{"x-team":"${RELAYORB_TEAM:-none}"},"forward_headers":["x-trace-*"]}),
        json!({"provider":"ollama","extra_fields":["*"]}),
    ] {
        check(fine.clone()).unwrap_or_else(|err| panic!("{fine}: {err:#}"));
    }
    for wrong in [
        json!({"extra_fields":["n"]}),
        json!({"extra_fields":["*"]}),
        json!({"provider":"openrouter","extra_fields":["*"]}),
        json!({"defaults":{"n":3}}),
        json!({"defaults":{"max_tokens":0}}),
        json!({"defaults":{"system":3}}),
        json!({"headers":{"Content-Length":"3"}}),
        json!({"headers":{"x-team":"${BROKEN"}}),
        json!({"forward_headers":["Authorization"]}),
        json!({"forward_headers":["*"]}),
    ] {
        assert!(check(wrong.clone()).is_err(), "{wrong}");
    }
}

#[test]
fn defaults_fill_what_the_client_left_out() {
    let route = route(
        json!({"defaults":{"system":"Be kind.","temperature":0.2,"max_tokens":50,
        "reasoning_effort":"low","stop":"END"}}),
    );
    let with = |api: Api, mut body: Value| {
        apply_defaults(api, &mut body, &route);
        body
    };
    let body = with(
        Api::Chat,
        chat(json!({"temperature":1,"max_completion_tokens":7})),
    );
    assert_eq!(body["messages"][0]["content"], "Be kind.");
    assert_eq!(body["temperature"], 1);
    assert!(body["max_tokens"].is_null());
    let own = json!({"messages":[{"role":"system","content":"Mine."}]});
    let body = with(Api::Chat, own);
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["max_tokens"], 50);
    let body = with(
        Api::Responses,
        json!({"input":"hi","reasoning":{"summary":"auto"}}),
    );
    assert_eq!(body["instructions"], "Be kind.");
    assert_eq!(body["max_output_tokens"], 50);
    assert_eq!(body["reasoning"], json!({"summary":"auto","effort":"low"}));
    assert!(body["stop"].is_null());
    let claude = self::route(json!({"provider":"anthropic","model":"claude-haiku-4-5",
        "defaults":{"system":"Be kind.","max_tokens":50_000,"stop":"END"}}));
    let mut body = json!({"messages":[]});
    apply_defaults(Api::Messages, &mut body, &claude);
    assert_eq!(body["system"], "Be kind.");
    assert_eq!(body["stop_sequences"], json!(["END"]));
    assert_eq!(body["max_tokens"], 9_000, "the route's own limit is lower");
}

#[tokio::test]
async fn headers_reach_the_provider() {
    let gateway = Harness::start(
        json!({}),
        &[(
            "main",
            "openai",
            "plain",
            json!({"headers":{"x-team":"${RELAYORB_NO_SUCH_TEAM:-blue}"},
                "forward_headers":["x-trace-*","x-team"]}),
        )],
    )
    .await;
    let address = format!("{}/v1/chat/completions", gateway.url);
    let request = gateway.client.post(address).bearer_auth("app-key");
    let request = request.header("x-trace-id", "7").header("x-team", "red");
    let reply = request
        .header("cookie", "a=b")
        .json(&chat(json!({"model":"main"})));
    assert_eq!(reply.send().await.unwrap().status(), StatusCode::OK);
    let headers = gateway.calls.lock().unwrap()[0].1.clone();
    assert_eq!(headers["x-trace-id"], "7");
    assert_eq!(
        headers.get_all("x-team").iter().collect::<Vec<_>>(),
        ["blue"]
    );
    assert_eq!(headers["authorization"], "Bearer provider-key");
    assert!(!headers.contains_key("cookie"));
    // Some providers turn away a caller that doesn't say what it is.
    assert_eq!(headers["user-agent"], crate::gateway::USER_AGENT);
}

#[tokio::test]
async fn a_refusal_by_policy_moves_on() {
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "openai", "policy", json!({"fallbacks":["backup"]})),
            ("alone", "openai", "policy", json!({})),
            ("backup", "openai", "plain", json!({})),
        ],
    )
    .await;
    let reply = gateway.chat("main").await;
    assert_eq!(reply.headers()["x-relayorb-route"], "backup");
    // The route itself is fine, and is tried first again.
    gateway.chat("main").await;
    assert_eq!(gateway.servers(), ["policy", "plain", "policy", "plain"]);
    let reply = gateway.chat("alone").await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    let reply: Value = reply.json().await.unwrap();
    assert_eq!(reply["error"]["code"], "content_policy_violation");
}

#[tokio::test]
async fn a_request_can_name_its_fallbacks() {
    let gateway = Harness::start(
        json!({OPEN:20,"allowed_routes":["main","backup","last"]}),
        &[
            (
                "main",
                "openai",
                "busy",
                json!({"retries":0,"fallbacks":["last"]}),
            ),
            ("backup", "openai", "plain", json!({})),
            ("last", "openai", "good", json!({})),
            ("secret", "openai", "good", json!({})),
        ],
    )
    .await;
    let ask = async |fallbacks: Value| {
        let body = chat(json!({"model":"main","fallbacks":fallbacks}));
        post(&gateway, "/v1/chat/completions", &body).await
    };
    let used = |reply: &reqwest::Response| {
        let route = &reply.headers()["x-relayorb-route"];
        route.to_str().unwrap().to_owned()
    };
    assert_eq!(used(&ask(json!([])).await), "last");
    assert_eq!(used(&ask(json!(["backup"])).await), "backup");
    assert_eq!(used(&ask(json!([{"model":"backup"}])).await), "backup");
    assert!(sent(&gateway)["fallbacks"].is_null());
    let refused = ask(json!(["backup", "secret"])).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
}

/// Pools with these settings over routes with these.
async fn pools(pools: Value, app: Value, routes: &[(&str, &str, &str, Value)]) -> Harness {
    let mut settings = json!({OPEN:200,"allowed_routes":["pool"]});
    for (field, value) in app.as_object().unwrap() {
        settings[field] = value.clone();
    }
    Harness::start_with(json!({"pools":{"pool":pools}}), settings, routes).await
}

async fn used(gateway: &Harness, headers: &[(&'static str, &str)], extra: Value) -> String {
    let mut body = chat(extra);
    body["model"] = json!("pool");
    let address = format!("{}/v1/chat/completions", gateway.url);
    let mut request = gateway.client.post(address).bearer_auth("app-key");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let reply = request.json(&body).send().await.unwrap();
    match reply.headers().get("x-relayorb-route") {
        Some(route) => route.to_str().unwrap().to_owned(),
        None => reply.status().as_str().to_owned(),
    }
}

#[tokio::test]
async fn a_pool_can_choose_the_cheapest_fastest_or_least_busy_route() {
    let dear = json!({"prices":{"input_micros_per_million":9_000_000,
        "output_micros_per_million":9_000_000}});
    let routes = [
        ("dear", "openai", "good", dear),
        ("cheap", "openai", "good", json!({})),
    ];
    let weights = json!({"dear":1_000,"cheap":1});
    let gateway = pools(
        json!({"routes":weights,"strategy":"cheapest"}),
        json!({}),
        &routes,
    )
    .await;
    for _ in 0..5 {
        assert_eq!(used(&gateway, &[], json!({})).await, "cheap");
    }

    let routes = [
        ("stuck", "openai", "stuck", json!({})),
        ("free", "openai", "good", json!({})),
    ];
    for strategy in ["least_busy", "fastest"] {
        let settings = json!({"routes":{"stuck":1_000_000,"free":1},"strategy":strategy});
        let gateway = pools(settings, json!({}), &routes).await;
        let waits = tokio::spawn({
            let (client, url) = (gateway.client.clone(), gateway.url.clone());
            let body = chat(json!({"model":"pool"}));
            let request = client.post(format!("{url}/v1/chat/completions"));
            request.bearer_auth("app-key").json(&body).send()
        });
        while gateway.servers().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        for _ in 0..5 {
            assert_eq!(used(&gateway, &[], json!({})).await, "free", "{strategy}");
        }
        waits.abort();
    }
}

#[tokio::test]
async fn a_conversation_stays_on_its_route() {
    let routes = ["a", "b", "c"].map(|name| (name, "openai", "good", json!({})));
    let settings = json!({"routes":{"a":1,"b":1,"c":1},"session_affinity":true});
    let gateway = pools(settings, json!({}), &routes).await;
    let mut seen = std::collections::BTreeSet::new();
    for session in 0..12 {
        let name = session.to_string();
        let first = used(&gateway, &[("x-relayorb-session", &name)], json!({})).await;
        let again = used(&gateway, &[("x-litellm-session-id", &name)], json!({})).await;
        let third = used(&gateway, &[], json!({"prompt_cache_key":name})).await;
        assert_eq!((&first, &first), (&again, &third));
        seen.insert(first);
    }
    assert!(seen.len() > 1);
}

#[tokio::test]
async fn a_stored_response_is_continued_where_it_is() {
    let routes = ["a", "b", "c", "d"].map(|name| (name, "openai", "good", json!({})));
    let weights = json!({"a":1,"b":1,"c":1,"d":1});
    let gateway = pools(json!({"routes":weights}), json!({}), &routes).await;
    let ask = async |extra: Value| {
        let mut body = json!({"model":"pool","input":"hi"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let reply = post(&gateway, "/v1/responses", &body).await;
        let route = reply.headers()["x-relayorb-route"]
            .to_str()
            .unwrap()
            .to_owned();
        let _ = reply.bytes().await;
        route
    };
    let first = ask(json!({})).await;
    // The fake provider calls every response `r`.
    for _ in 0..6 {
        assert_eq!(ask(json!({"previous_response_id":"r"})).await, first);
    }
    // What came before can fill the whole context.
    let route = route(json!({}));
    let body = json!({"model":"m","input":"hi","previous_response_id":"r"});
    let request = prepare_for(Api::Responses, body, &route).unwrap();
    assert_eq!(request.demand.input_tokens, route.context_tokens);
}

#[tokio::test]
async fn tags_choose_the_routes_of_a_pool() {
    let routes = [
        ("eu", "openai", "good", json!({"tags":["eu","fast"]})),
        ("us", "openai", "good", json!({"tags":["us"]})),
        ("any", "openai", "good", json!({})),
    ];
    let weights = json!({"eu":1,"us":1,"any":1});
    let settings = json!({"routes":weights});
    let gateway = pools(settings.clone(), json!({}), &routes).await;
    for _ in 0..5 {
        assert_eq!(used(&gateway, &[], json!({})).await, "any");
        assert_eq!(
            used(&gateway, &[("x-relayorb-tags", "eu")], json!({})).await,
            "eu"
        );
        assert_eq!(
            used(&gateway, &[], json!({"metadata":{"tags":["us"]}})).await,
            "us"
        );
        assert_eq!(
            used(&gateway, &[("x-relayorb-tags", "asia")], json!({})).await,
            "any"
        );
    }
    // A key's own tags can't be talked around.
    let gateway = pools(settings, json!({"tags":["eu"]}), &routes).await;
    for _ in 0..5 {
        assert_eq!(used(&gateway, &[], json!({})).await, "eu");
    }
    assert_eq!(
        used(&gateway, &[("x-relayorb-tags", "us")], json!({})).await,
        "403"
    );
    let gateway = pools(json!({"routes":{"us":1}}), json!({"tags":["eu"]}), &routes).await;
    assert_eq!(used(&gateway, &[], json!({})).await, "403");
}

#[tokio::test]
async fn hard_prompts_get_the_large_model() {
    let routes = [
        ("small", "openai", "good", json!({})),
        ("large", "openai", "good", json!({})),
    ];
    let settings = json!({"routes":{"small":1,"large":1},"hard_routes":["large"]});
    let gateway = pools(settings, json!({}), &routes).await;
    for _ in 0..4 {
        assert_eq!(used(&gateway, &[], json!({})).await, "small");
        assert_eq!(
            used(&gateway, &[], json!({"reasoning_effort":"high"})).await,
            "large"
        );
    }
    let body = json!({"model":"pool","messages":[
        {"role":"user","content":"Prove step by step that 2 is prime."}]});
    let reply = post(&gateway, "/v1/chat/completions", &body).await;
    assert_eq!(reply.headers()["x-relayorb-difficulty"], "hard: reasoning");
}

#[tokio::test]
async fn a_mirror_gets_a_copy_that_the_key_pays_for() {
    let mirror = json!({"mirror":{"route":"shadow","percent":100}});
    let gateway = Harness::start(
        json!({"allowed_routes":["main"]}),
        &[
            ("main", "openai", "plain", mirror),
            ("shadow", "openai", "good", json!({})),
        ],
    )
    .await;
    let body = json!({"model":"main","stream":true,"messages":[{"role":"user","content":"hi"}]});
    let reply = post(&gateway, "/v1/chat/completions", &body).await;
    assert_eq!(read(reply).await.0.len(), 3);
    while gateway.ledger.totals("app").unwrap().spent_micros < 154 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let totals = gateway.ledger.totals("app").unwrap();
    assert_eq!((totals.spent_micros, totals.held_micros), (154, 0));
    let copy = sent(&gateway);
    assert_eq!(
        (&copy["model"], &copy["stream"]),
        (&json!("shadow-model"), &json!(false))
    );
    // The copy isn't a request of the client's: two are allowed in a minute.
    assert_eq!(gateway.chat("main").await.status(), StatusCode::OK);
}

#[test]
fn pools_are_checked() {
    let check = |pool: Value| {
        let route = json!({"provider":"ollama","model":"m"});
        let config = json!({"routes":{"a":route,"b":route},"pools":{"p":pool}});
        serde_json::from_value::<super::config::Config>(config)
            .map_err(anyhow::Error::from)
            .and_then(|config| config.validate())
    };
    let routes = json!({"a":1,"b":1});
    check(
        json!({"routes":routes,"strategy":"fastest","session_affinity":true,
        "hard_routes":["b"],"mirror":{"route":"a","percent":5}}),
    )
    .unwrap();
    for wrong in [
        json!({"routes":routes,"strategy":"random"}),
        json!({"routes":routes,"hard_routes":["a","b"]}),
        json!({"routes":routes,"hard_routes":["c"]}),
        json!({"routes":routes,"mirror":{"route":"c","percent":5}}),
        json!({"routes":routes,"mirror":{"route":"a","percent":0}}),
    ] {
        assert!(check(wrong.clone()).is_err(), "{wrong}");
    }
}

#[tokio::test]
async fn paths_pass_through_for_a_fixed_price() {
    use axum::{extract::Request, routing::any, Router};
    let echo = |request: Request| async move {
        let (parts, body) = request.into_parts();
        if parts.uri.path().ends_with("/broken") {
            return (StatusCode::BAD_REQUEST, "no").into_response();
        }
        let body = axum::body::to_bytes(body, 1_000).await.unwrap();
        let header = |name: &str| {
            let value = parts.headers.get(name);
            value.map(|value| value.to_str().unwrap().to_owned())
        };
        let seen = json!({"method":parts.method.as_str(),"uri":parts.uri.to_string(),
            "body":String::from_utf8_lossy(&body),"key":header("x-key"),
            "authorization":header("authorization"),"team":header("x-team"),"other":header("x-other")});
        ([("set-cookie", "a=b"), ("x-kept", "1")], Json(seen)).into_response()
    };
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/base", socket.local_addr().unwrap());
    let server = Router::new().fallback(any(echo));
    tokio::spawn(async move { axum::serve(socket, server).await });
    let path = |keys: &str, url: &str| {
        json!({"url":url,"keys":[keys],"price_micros":700,"headers":{"x-key":"theirs"},
            "forward_headers":["x-team"]})
    };
    let gateway = Harness::start_with(
        json!({"pass_through":{"/tool":path("app", &url),"/tool/closed":path("other", &url),
            "/offline":path("app", "http://127.0.0.1:1")}}),
        json!({OPEN:100,"budget_micros":2_000}),
        &[("main", "openai", "good", json!({}))],
    )
    .await;
    let send = async |path: &str| {
        let request = gateway.client.put(format!("{}{path}", gateway.url));
        let request = request.bearer_auth("app-key").header("x-team", "red");
        request
            .header("x-other", "no")
            .body("hello")
            .send()
            .await
            .unwrap()
    };
    let reply = send("/tool/a/b?c=1").await;
    assert_eq!(reply.headers()["x-relayorb-cost-micros"], "700");
    assert_eq!(reply.headers()["x-kept"], "1");
    assert!(reply.headers().get("set-cookie").is_none());
    let seen: Value = reply.json().await.unwrap();
    assert_eq!(
        seen,
        json!({"method":"PUT","uri":"/base/a/b?c=1","body":"hello","key":"theirs",
            "authorization":null,"team":"red","other":null})
    );
    // What is refused or never arrives is free.
    assert_eq!(send("/tool/broken").await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(send("/tool/closed/x").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(send("/offline").await.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(send("/tools").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, 700);
    assert_eq!(send("/tool").await.status(), StatusCode::OK);
    assert_eq!(send("/tool").await.status(), StatusCode::PAYMENT_REQUIRED);
    let totals = gateway.ledger.totals("app").unwrap();
    assert_eq!((totals.spent_micros, totals.held_micros), (1_400, 0));
    let nobody = gateway.client.get(format!("{}/tool", gateway.url));
    assert_eq!(
        nobody.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn paths_that_climb_out_are_refused() {
    let target: super::pass_through::PassThrough =
        serde_json::from_value(json!({"url":"https://example.com/v2/search","keys":["*"],
            "price_micros":0}))
        .unwrap();
    for fine in ["", "/a", "/a%2Fb", "/a..b", "/v1.2/..c"] {
        assert!(target.address(fine, None).is_some(), "{fine}");
    }
    for wrong in [
        "/..",
        "/a/../../b",
        "/..%2f..%2fadmin",
        "/%2e%2e/admin",
        "/%252e%252e%252fadmin",
        "/..%5cadmin",
        "/..;/admin",
    ] {
        assert!(target.address(wrong, None).is_none(), "{wrong}");
    }
    let began = std::time::Instant::now();
    assert!(target
        .address(&format!("/%{}", "25".repeat(30_000)), None)
        .is_none());
    assert!(began.elapsed().as_millis() < 200);
}

#[test]
fn defaults_leave_out_what_a_model_refuses() {
    let defaults = json!({"temperature":0.2,"top_p":0.5});
    let of = |provider: &str, model: &str| {
        route(json!({"provider":provider,"model":model,"defaults":defaults}))
    };
    let with = |api: Api, mut body: Value, route: &Route| {
        apply_defaults(api, &mut body, route);
        body["temperature"] == 0.2 && body["top_p"] == 0.5
    };
    let haiku = of("anthropic", "claude-haiku-4-5");
    assert!(with(Api::Messages, json!({}), &haiku));
    let off = json!({"thinking":{"type":"disabled"}});
    assert!(with(Api::Messages, off, &haiku));
    let on = json!({"thinking":{"type":"enabled","budget_tokens":2_000}});
    assert!(!with(Api::Messages, on, &haiku));
    assert!(!with(
        Api::Messages,
        json!({}),
        &of("anthropic", "claude-opus-4-8")
    ));
    assert!(with(Api::Responses, json!({}), &of("openai", "gpt-4.1")));
    assert!(!with(Api::Responses, json!({}), &of("openai", "gpt-5.4")));
    assert!(!with(Api::Responses, json!({}), &of("openai", "o3")));
}

#[test]
fn a_default_limit_goes_with_an_empty_one() {
    let route = route(json!({"provider":"mistral","defaults":{"max_tokens":400}}));
    let body = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]});
    let request = translate::prepare(Api::Gemini, &body, &route).unwrap();
    assert_eq!(request.demand.output_tokens, 400);
    let mut body = chat(json!({"max_completion_tokens":null}));
    apply_defaults(Api::Chat, &mut body, &route);
    assert_eq!(prepare(body, &route).unwrap().demand.output_tokens, 400);
}

#[test]
fn text_completions_stop_where_they_should() {
    use translate::completions::Stops;
    let piece = |text: &str, reason: Value| json!({"choices":[{"index":0,"text":text,"finish_reason":reason}]});
    let stops = ["\nQ:".to_owned()];
    let run = |pieces: &[&str]| {
        let mut cut = Stops::new(&stops);
        let mut heard = String::new();
        let mut ends = 0;
        for text in pieces {
            let mut event = piece(text, Value::Null);
            if cut.cut(&mut event, false) {
                heard += event["choices"][0]["text"].as_str().unwrap();
                ends += usize::from(!event["choices"][0]["finish_reason"].is_null());
            }
        }
        let mut last = piece("", json!("length"));
        if cut.cut(&mut last, false) {
            heard += last["choices"][0]["text"].as_str().unwrap();
            ends += 1;
        }
        assert_eq!(ends, 1, "{pieces:?}");
        heard
    };
    assert_eq!(run(&["It is 4.\n", "Q", ": And", " then?"]), "It is 4.");
    assert_eq!(run(&["One\n", "Two\nQ"]), "One\nTwo\nQ");
    let mut whole = piece("4\nQ: more\nQ:", json!("length"));
    assert!(Stops::new(&stops).cut(&mut whole, true));
    assert_eq!(whole, piece("4", json!("stop")));
    // The provider refuses them for these models, so the gateway cuts.
    let route = route(json!({"model":"gpt-5.4"}));
    let body = json!({"prompt":"Q: 2+2?","stop":"\nQ:"});
    let request = translate::prepare(Api::Completions, &body, &route).unwrap();
    let answer = json!({"choices":[{"index":0,"finish_reason":"stop",
        "message":{"role":"assistant","content":"4\nQ: 3+3?"}}]});
    let text = request.translation.unwrap().whole(&answer, None).unwrap();
    assert_eq!(text["choices"][0]["text"], "4");
}

#[tokio::test]
async fn models_come_with_their_limits_and_prices() {
    let routes = [
        (
            "a",
            "openai",
            "good",
            json!({"context_tokens":1_000,"max_output_tokens":100}),
        ),
        (
            "b",
            "openai",
            "good",
            json!({"context_tokens":2_000,"max_output_tokens":50}),
        ),
    ];
    let gateway = pools(json!({"routes":{"a":1,"b":1}}), json!({}), &routes).await;
    let get = async |path: &str| {
        let request = gateway.client.get(format!("{}{path}", gateway.url));
        let reply = request.bearer_auth("app-key").send().await.unwrap();
        reply.json::<Value>().await.unwrap()["data"].clone()
    };
    let models = get("/v1/models").await;
    let models = models.as_array().unwrap();
    let pool = models.iter().find(|model| model["id"] == "pool").unwrap();
    assert_eq!(
        (&pool["context_tokens"], &pool["max_output_tokens"]),
        (&json!(1_000), &json!(50))
    );
    assert!(
        pool["prices"]["input_micros_per_million"].is_number(),
        "{pool}"
    );
    for path in ["/model/info", "/v1/model/info"] {
        let all = get(path).await;
        let all = all.as_array().unwrap();
        let one = all
            .iter()
            .find(|model| model["model_name"] == "pool")
            .unwrap();
        assert_eq!(one["model_info"]["mode"], "chat");
        assert_eq!(one["model_info"]["max_input_tokens"], 1_000);
        let micros = pool["prices"]["input_micros_per_million"].as_f64().unwrap();
        let price = one["model_info"]["input_cost_per_token"].as_f64().unwrap();
        assert!((price - micros / 1e12).abs() < 1e-15);
    }
}

#[tokio::test]
async fn a_cached_stream_is_whole_as_a_list() {
    let route = ("main", "openai", "plain", json!({}));
    let gateway = Harness::start(json!({OPEN:9,"cache_ttl_seconds":60}), &[route]).await;
    let body = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]});
    let mut all = Vec::new();
    for _ in 0..2 {
        let answer = post(&gateway, "/v1beta/models/main:streamGenerateContent", &body).await;
        all.push(answer.json::<Vec<Value>>().await.unwrap());
    }
    assert!(all[0].len() > 1);
    let text = |list: &Vec<Value>| -> String {
        let texts = list.iter().map(|event| {
            let part = &event["candidates"][0]["content"]["parts"][0]["text"];
            part.as_str().unwrap_or_default().to_owned()
        });
        texts.collect()
    };
    assert_eq!(text(&all[0]), "Hello.");
    assert_eq!(text(&all[1]), "Hello.");
    assert_eq!(all[0].len(), all[1].len());
}

#[test]
fn hosted_search_is_left_out_where_it_is_not_allowed() {
    let body = json!({"model":"r","input":[{"role":"user","content":"hi"},
            {"type":"additional_tools","tools":[{"type":"web_search"},{"type":"custom","name":"b"}]}],
        "client_metadata":{"installation":"x"},
        "tools":[{"type":"function","name":"shell","parameters":{}},{"type":"web_search"}]});
    let sent = |route: &Route| {
        prepare_for(Api::Responses, body.clone(), route)
            .unwrap()
            .body
    };
    let own = route(json!({"base_url":"http://127.0.0.1:1/v1"}));
    let there = sent(&own);
    assert_eq!(there["tools"].as_array().unwrap().len(), 1, "{there}");
    assert!(!there.to_string().contains("web_search"), "{there}");
    assert!(there["client_metadata"].is_null());
    // Who insists on it is told.
    let mut only = body.clone();
    only["tools"] = json!([{"type":"web_search"}]);
    assert!(prepare_for(Api::Responses, only, &own).is_err());
}

#[test]
fn a_default_output_limit_can_shrink_and_a_chosen_one_stays() {
    let route = route(json!({}));
    for (api, body, field) in [
        (Api::Chat, chat(json!({})), "max_completion_tokens"),
        (
            Api::Responses,
            json!({"model":"r","input":"hi"}),
            "max_output_tokens",
        ),
    ] {
        let request = prepare_for(api, body.clone(), &route).unwrap();
        assert_eq!(request.body[field], 9_000);
        let least = request.shortest().unwrap();
        assert_eq!(least.output_tokens, 4_096);
        let cost = |demand| route.prices.reserve(demand).unwrap();
        let budget = cost(least) + 2_000;
        let shorter = request.within(|demand| cost(demand) <= budget).unwrap();
        assert_eq!(shorter.body[field], shorter.demand.output_tokens);
        assert!(cost(shorter.demand) <= budget);
        assert!(shorter.demand.output_tokens > 4_096 && shorter.demand.output_tokens < 9_000);
        let mut chosen = body;
        chosen[field] = json!(9_000);
        assert!(prepare_for(api, chosen, &route)
            .unwrap()
            .shortest()
            .is_none());
    }
}

#[tokio::test]
async fn a_request_can_say_how_long_and_how_often_to_try() {
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "openai", "plain", json!({"retries":0})),
            ("claude", "anthropic", "claude", json!({})),
        ],
    )
    .await;
    let extras =
        json!({"model":"main","timeout":30.5,"num_retries":2,"caching":false,"stream_timeout":9});
    let reply = post(&gateway, "/v1/chat/completions", &chat(extras)).await;
    assert_eq!(reply.status(), StatusCode::OK);
    for field in ["timeout", "num_retries", "caching", "stream_timeout"] {
        assert!(sent(&gateway).get(field).is_none(), "{field}");
    }
    // What Claude doesn't have is left out, and the answer says so.
    let mut body = chat(json!({"logprobs":true,"top_k":3}));
    body["model"] = json!("claude");
    let reply = post(&gateway, "/v1/chat/completions", &body).await;
    assert_eq!(reply.headers()["x-relayorb-left-out"], "logprobs, top_k");
    assert_eq!(reply.headers()["x-relayorb-route"], "claude");
}

#[tokio::test]
async fn addresses_of_azure_and_anthropic_clients_work() {
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "openai", "plain", json!({})),
            ("claude", "anthropic", "claude", json!({})),
        ],
    )
    .await;
    let mut body = chat(json!({}));
    body.as_object_mut().unwrap().remove("model");
    let path = "/openai/deployments/main/chat/completions?api-version=2025-01-01";
    assert_eq!(post(&gateway, path, &body).await.status(), StatusCode::OK);
    let body =
        json!({"model":"claude","max_tokens":20,"messages":[{"role":"user","content":"hi"}]});
    let reply = post(&gateway, "/anthropic/v1/messages", &body).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let reply = post(&gateway, "/no/such/place", &body).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    let answer: Value = reply.json().await.unwrap();
    assert_eq!(answer["error"]["code"], "not_found");
}

#[test]
fn a_short_budget_goes_without_the_search_that_codex_only_offers() {
    let route = route(json!({"provider":"openai","model":"gpt-5.4-mini"}));
    let body = json!({"model":"r","input":"hi","tools":[{"type":"web_search"},
        {"type":"function","name":"shell","parameters":{}}]});
    let request = prepare_for(Api::Responses, body.clone(), &route).unwrap();
    let cost = |demand| route.prices.reserve(demand).unwrap();
    let least = request.shortest().unwrap();
    assert!(cost(least) * 3 < cost(request.demand));
    let shorter = request
        .within(|demand| cost(demand) <= cost(least))
        .unwrap();
    assert!(shorter.is_without_search);
    assert!(!shorter.body.to_string().contains("web_search"));
    // While there is enough, it stays, and so it does for whoever wants nothing else.
    let plenty = request.within(|_| true).unwrap();
    assert!(plenty.body.to_string().contains("web_search"));
    let mut only = body;
    only["tool_choice"] = json!({"type":"web_search"});
    let only = prepare_for(Api::Responses, only, &route).unwrap();
    assert!(only.without_search.is_none());
}

#[test]
fn thinking_shrinks_with_the_limit_that_it_has_to_fit_into() {
    let settings = json!({"provider":"anthropic","model":"claude-haiku-4-5","max_output_tokens":8_000,"base_url":null});
    let route = route(settings);
    let ask = |max: u32, budget: u32| {
        let body = json!({"model":"r","max_tokens":max,"messages":[{"role":"user","content":"hi"}],
            "thinking":{"type":"enabled","budget_tokens":budget}});
        prepare_for(Api::Messages, body, &route)
    };
    let sent = ask(32_000, 31_999).unwrap().body;
    assert_eq!(sent["max_tokens"], 8_000);
    assert_eq!(sent["thinking"]["budget_tokens"], 4_000);
    // This was wrong from the start.
    assert!(ask(4_000, 5_000).is_err());
}

#[tokio::test]
async fn claudes_clients_get_their_own_list_of_models() {
    let gateway = Harness::start(json!({OPEN:20}), &[("main", "openai", "plain", json!({}))]).await;
    let ask = reqwest::Client::new()
        .get(format!("{}/v1/models", gateway.url))
        .header("x-litellm-api-key", "Bearer app-key")
        .header("anthropic-version", "2023-06-01");
    let list: Value = ask.send().await.unwrap().json().await.unwrap();
    assert_eq!(list["data"][0]["type"], "model", "{list}");
    assert_eq!(list["data"][0]["display_name"], list["first_id"]);
}

#[tokio::test]
async fn requests_that_arrive_together_spread_over_the_least_busy_routes() {
    let routes = ["one", "two"].map(|name| (name, "openai", "brief", json!({})));
    let settings = json!({"routes":{"one":1,"two":1},"strategy":"least_busy"});
    let gateway = pools(settings, json!({}), &routes).await;
    for _ in 0..4 {
        let all = (0..4).map(|_| used(&gateway, &[], json!({})));
        let used = futures_util::future::join_all(all).await;
        let on_one = used.iter().filter(|name| *name == "one").count();
        assert_eq!(on_one, 2, "{used:?}");
    }
}

#[tokio::test]
async fn a_client_in_a_hurry_says_nothing_about_the_route() {
    let gateway = Harness::start(
        json!({OPEN:20}),
        &[
            ("main", "openai", "stuck", json!({"fallbacks":["backup"]})),
            ("backup", "openai", "good", json!({})),
        ],
    )
    .await;
    // A route that cools down would go last the second time.
    for _ in 0..2 {
        let hurried = json!({"model":"main","timeout":0.5});
        let reply = post(&gateway, "/v1/chat/completions", &chat(hurried)).await;
        assert_eq!(reply.status(), StatusCode::OK);
    }
    assert_eq!(gateway.servers(), ["stuck", "good", "stuck", "good"]);

    use super::labels::read_patience;
    let mut body = json!({"drop_params":true});
    read_patience(&mut body);
    assert_eq!(body, json!({}));
    // Waiting longer than most routes ever would isn't being in a hurry.
    let mut patient = route(json!({}));
    patient.give_up_after(Some(600));
    assert!(!patient.is_hurried);
    patient.give_up_after(Some(5));
    assert!(patient.is_hurried);

    let mut body = json!({"stream":false,"timeout":300,"stream_timeout":9});
    assert_eq!(read_patience(&mut body).seconds, Some(300));
    let mut body = json!({"stream":true,"timeout":300,"stream_timeout":9});
    assert_eq!(read_patience(&mut body).seconds, Some(9));
}

#[test]
fn a_server_of_its_own_can_have_values_of_its_own() {
    let own = route(json!({"base_url":"http://127.0.0.1:1/v1","extra_fields":["*"]}));
    let sent = prepare_for(Api::Chat, chat(json!({"top_k":-1})), &own).unwrap();
    assert_eq!(sent.body["top_k"], -1);
}

#[test]
fn a_secret_is_read_back_as_it_was_written() {
    use super::config::{parse_variables, variable_line};
    for value in [
        "plain",
        "with #hash",
        "a #1 b",
        " ends ",
        "\"quoted\"",
        "'x",
    ] {
        let line = variable_line("NAME", value);
        assert_eq!(parse_variables(&line).unwrap()["NAME"], value, "{line}");
    }
}

#[test]
fn the_moderation_model_can_have_its_provider_in_front() {
    let body = json!({"model":"openai/omni-moderation-latest","input":"hi"});
    let sent = prepare_for(Api::Moderations, body, &route(json!({}))).unwrap();
    assert_eq!(sent.body["model"], "omni-moderation-latest");
    let groq =
        json!({"error":{"message":"Please reduce the length of the messages or completion."}});
    assert!(super::provider::prompt_too_long(&groq));
}

#[test]
fn audio_in_chat_has_its_own_price_and_bounds() {
    let settings = |extra: Value| {
        let settings: RouteSettings = serde_json::from_value(extra).unwrap();
        List::shipped().resolve(&settings, today()).unwrap()
    };
    let talks = json!({"provider":"openai","model":"gpt-audio","key_env":"K"});
    let route = settings(talks.clone());
    let prepare = |body: Value, route: &Route| prepare_for(Api::Chat, body, route);
    let sound = STANDARD.encode(super::health::one_second());
    let heard = json!([{"role":"user","content":[{"type":"text","text":"What is this?"},
        {"type":"input_audio","input_audio":{"data":sound,"format":"wav"}}]}]);
    let sent = prepare(chat(json!({"messages":heard,"max_tokens":50})), &route).unwrap();
    // The header makes the second a little longer.
    assert_eq!(sent.demand.media.audio_input_tokens, 60);
    assert_eq!(sent.demand.media.audio_output_tokens, 0);
    // The sound doesn't count as text too.
    assert!(sent.demand.input_tokens < 5_000);

    let spoken = json!({"modalities":["text","audio"],"audio":{"voice":"alloy","format":"wav"}});
    let sent = prepare(chat(spoken.clone()), &route).unwrap();
    let most = sent.demand;
    assert_eq!(
        most.media.audio_output_tokens,
        u64::from(most.output_tokens)
    );
    assert_eq!(sent.body["audio"]["voice"], "alloy");
    // A short budget shortens speech as well as text.
    let less = sent.within(|demand| demand.output_tokens <= 5_000).unwrap();
    assert_eq!(less.demand.media.audio_output_tokens, 5_000);

    // SDKs send back an earlier answer with everything it had.
    let again = json!({"messages":[{"role":"user","content":"hi"},
        {"role":"assistant","content":null,"audio":{"id":"audio_1","data":"AA","transcript":"hey"}},
        {"role":"user","content":"again"}]});
    let sent = prepare(chat(again), &route).unwrap();
    assert_eq!(sent.body["messages"][1]["audio"], json!({"id":"audio_1"}));
    assert!(sent.demand.media.audio_input_tokens >= u64::from(route.max_output_tokens));

    // Not where audio has no price.
    let silent = settings(json!({"provider":"openai","model":"gpt-6-luna","key_env":"K"}));
    for body in [json!({"messages":heard}), spoken] {
        let refused = prepare(chat(body), &silent).err().unwrap().to_string();
        assert!(refused.contains("no price for"), "{refused}");
    }

    let answer = json!({"usage":{"prompt_tokens":60,"completion_tokens":90,"total_tokens":150,
        "prompt_tokens_details":{"audio_tokens":10,"cached_tokens":0},
        "completion_tokens_details":{"audio_tokens":70}}});
    let usage = provider::reported_usage(route.wire(), Api::Chat, &answer).unwrap();
    assert_eq!(
        (usage.input, usage.output, usage.total_tokens()),
        (50, 20, 150)
    );
    // $2.50, $10, $32 and $64 for a million.
    assert_eq!(route.prices.cost(usage).unwrap(), 125 + 200 + 320 + 4_480);
    // Another model's audio costs what its text does.
    let same = Usage {
        input: 60,
        output: 90,
        ..Usage::default()
    };
    assert_eq!(
        silent.prices.cost(usage).unwrap(),
        silent.prices.cost(same).unwrap()
    );

    // The provider's own address, written out, changes nothing.
    let mut spelled = talks;
    spelled["base_url"] = json!("https://api.openai.com/v1/");
    assert!(settings(spelled).first_party());
}

#[test]
fn chat_searches_with_the_providers_own_search() {
    let settings = |extra: Value| {
        let settings: RouteSettings = serde_json::from_value(extra).unwrap();
        List::shipped().resolve(&settings, today()).unwrap()
    };
    let claude = json!({"provider":"anthropic","model":"claude-haiku-5-5","key_env":"K"});
    let openai = settings(json!({"provider":"openai","model":"gpt-6-luna","key_env":"K"}));
    let options = json!({"search_context_size":"low",
        "user_location":{"type":"approximate","approximate":{"country":"CA","city":null}}});
    let place = json!({"type":"approximate","country":"CA"});
    // What an SDK sends back from an earlier answer goes along.
    let asked = chat(json!({"web_search_options":options,"messages":[
        {"role":"user","content":"hi"},{"role":"assistant","content":"a","annotations":[{}]},
        {"role":"user","content":"News?"}]}));

    let route = settings(claude.clone());
    let sent = prepare_for(Api::Chat, asked.clone(), &route).unwrap();
    let tool = &sent.body["tools"][0];
    assert_eq!(
        (&tool["name"], &tool["user_location"]),
        (&json!("web_search"), &place)
    );
    assert_eq!(tool["max_uses"], sent.demand.web_searches);
    assert!(sent.demand.web_searches > 0);
    let mut off = claude;
    off["max_web_searches"] = json!(0);
    assert!(prepare_for(Api::Chat, asked.clone(), &settings(off)).is_err());

    assert!(translate::searches(&asked, &openai));
    let sent = translate::prepare_bridged(Api::Chat, asked.clone(), &openai).unwrap();
    assert_eq!(sent.body["tools"][0]["type"], "web_search");
    assert_eq!(sent.body["tools"][0]["user_location"], place);
    assert!(sent.demand.web_searches > 0);
    // The Responses API has no stop words.
    let mut stops = asked;
    stops["stop"] = json!("x");
    assert!(!translate::searches(&stops, &openai));
    assert!(prepare_for(Api::Chat, stops, &openai).is_err());

    let answer = json!({"stop_reason":"end_turn","content":[{"type":"text","text":"Één moment."},
        {"type":"server_tool_use","name":"web_search"},{"type":"web_search_tool_result","content":[]},
        {"type":"text","text":"It "},
        {"type":"text","text":"rains","citations":[{"url":"https://a.example","title":"A"}]}]});
    let answer = provider::claude_completion(&answer, None, false).unwrap();
    let message = &answer["choices"][0]["message"];
    assert_eq!(message["content"], "Één moment.\n\nIt rains");
    let source = &message["annotations"][0]["url_citation"];
    assert_eq!(
        (&source["start_index"], &source["end_index"]),
        (&json!(16), &json!(21))
    );
    assert_eq!(source["url"], "https://a.example");
}

#[test]
fn moderation_is_free_and_takes_nothing_else() {
    let settings = json!({"provider":"openai","model":"omni-moderation-latest","key_env":"K"});
    let settings: RouteSettings = serde_json::from_value(settings).unwrap();
    let route = List::shipped().resolve(&settings, today()).unwrap();
    let sent = prepare_for(Api::Moderations, json!({"input":"hi"}), &route).unwrap();
    assert_eq!(route.prices.reserve(sent.demand).unwrap(), 0);
    assert!(prepare_for(Api::Chat, chat(json!({})), &route).is_err());
}

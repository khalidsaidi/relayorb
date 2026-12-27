//! Agents that are called through a gateway, and call it back while they work.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    extract::{Form, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::future::join_all;
use serde_json::{json, Value};

use crate::gateway::routing_tests::Harness;

#[derive(Default)]
struct World {
    /// Where the agents find the gateway.
    gateway: String,
    /// Name of the agent, what it was told and the headers with it.
    seen: Vec<(String, String, HeaderMap)>,
    /// Tasks by ID, with how often someone asked for them.
    tasks: BTreeMap<String, (String, u32)>,
}
type Shared = Arc<Mutex<World>>;

/// Agents whose name begins with `old` speak version 0.3, and the others 1.0.
async fn card(State(world): State<Shared>, Path(name): Path<String>, head: HeaderMap) -> Response {
    let _ = world;
    let host = head["host"].to_str().unwrap();
    let url = format!("http://{host}/a/{name}");
    let skills = json!([{"id":"talk","name":"Talk","description":"Talks","tags":[]}]);
    let mut card = json!({"name":format!("The {name}"),"description":"A test","version":"1",
        "capabilities":{"streaming":!name.starts_with("plain")},"skills":skills,
        "defaultInputModes":["text/plain"],"defaultOutputModes":["text/plain"]});
    if name.starts_with("old") {
        card["url"] = url.into();
        card["protocolVersion"] = "0.3.0".into();
        card["preferredTransport"] = "JSONRPC".into();
    } else {
        card["supportedInterfaces"] =
            json!([{"url":url,"protocolBinding":"JSONRPC","protocolVersion":"1.0"}]);
    }
    Json(card).into_response()
}

fn fresh() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn state(old: bool, name: &str) -> String {
    if old {
        name.to_owned()
    } else {
        format!("TASK_STATE_{}", name.to_uppercase().replace('-', "_"))
    }
}

fn part(old: bool, text: &str) -> Value {
    if old {
        json!({"kind":"text","text":text})
    } else {
        json!({"text":text})
    }
}

fn message(old: bool, text: &str) -> Value {
    let role = if old { "agent" } else { "ROLE_AGENT" };
    let mut message =
        json!({"messageId":fresh(),"contextId":fresh(),"role":role,"parts":[part(old, text)]});
    if old {
        message["kind"] = "message".into();
    }
    message
}

fn task(old: bool, id: &str, now: &str) -> Value {
    let mut task =
        json!({"id":id,"contextId":format!("c-{id}"),"status":{"state":state(old, now)}});
    if id.starts_with("half") {
        // It has written a part, and goes on.
        let rest = if now == "completed" { "1 Thanks" } else { "" };
        let text = format!("The card is 4111 1111 1111 111{rest}");
        task["artifacts"] = json!([{"artifactId":"a","parts":[part(old, &text)]}]);
    } else if now == "completed" {
        task["artifacts"] = json!([{"artifactId":"a","parts":[part(old, "Done at last")]}]);
    }
    if old {
        task["kind"] = "task".into();
    }
    task
}

async fn agent(
    State(world): State<Shared>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<Value>,
) -> Response {
    let old = name.starts_with("old");
    let answer = |result: Value| {
        Json(json!({"jsonrpc":"2.0","id":asked["id"],"result":result})).into_response()
    };
    let method = asked["method"].as_str().unwrap();
    if name.starts_with("guarded") {
        let token = headers.get("authorization").map(|it| it.to_str().unwrap());
        if !token.is_some_and(|token| token.starts_with("Bearer good")) {
            let how = [("www-authenticate", "Bearer")];
            return (StatusCode::UNAUTHORIZED, how).into_response();
        }
    }
    let params = &asked["params"];
    let found = |id: &Value| id.as_str().unwrap_or_default().to_owned();
    match method {
        "GetTask" | "tasks/get" => {
            let id = found(&params["id"]);
            let mut world = world.lock().unwrap();
            let Some((now, asked)) = world.tasks.get_mut(&id) else {
                let error = json!({"code":-32001,"message":"no such task"});
                let error = json!({"jsonrpc":"2.0","id":asked["id"],"error":error});
                return Json(error).into_response();
            };
            *asked += 1;
            if *asked > 1 && now == "working" {
                *now = "completed".to_owned();
            }
            return answer(task(old, &id, now));
        }
        "CancelTask" | "tasks/cancel" => {
            let id = found(&params["id"]);
            world.lock().unwrap().tasks.get_mut(&id).unwrap().0 = "canceled".to_owned();
            return answer(task(old, &id, "canceled"));
        }
        _ => {}
    }
    assert_eq!(old, method.starts_with("message/"), "{name} got {method}");
    let first = &params["message"]["parts"][0];
    let text = match first["raw"].as_str() {
        Some(raw) => String::from_utf8(STANDARD.decode(raw).unwrap()).unwrap(),
        None => first["text"].as_str().unwrap().to_owned(),
    };
    let gateway = {
        let mut world = world.lock().unwrap();
        world
            .seen
            .push((name.clone(), text.clone(), headers.clone()));
        world.gateway.clone()
    };
    let pass = headers
        .get("x-relayorb-pass")
        .map(|it| it.to_str().unwrap().to_owned());
    let pass = pass.unwrap_or_else(|| "none".to_owned());
    let (verb, rest) = text.split_once(' ').unwrap_or((&text, ""));
    let say = |text: &str| {
        let message = message(old, text);
        answer(if old {
            message
        } else {
            json!({"message":message})
        })
    };
    match verb {
        // Asks a model so many times, with whatever key follows or else its pass.
        "model" => {
            let mut words = rest.split(' ');
            let (times, model) = (words.next().unwrap(), words.next().unwrap_or("main"));
            let key = words.next().unwrap_or(&pass);
            let mut statuses = Vec::new();
            for _ in 0..times.parse().unwrap() {
                let asked = reqwest::Client::new()
                    .post(format!("{gateway}/v1/chat/completions"))
                    .bearer_auth(key)
                    .json(&json!({"model":model,"messages":[{"role":"user","content":"hi"}]}))
                    .send()
                    .await
                    .unwrap();
                statuses.push(asked.status().as_u16().to_string());
            }
            say(&statuses.join(" "))
        }
        "call" => {
            let (other, rest) = rest.split_once(' ').unwrap();
            let (status, answer) = send(&gateway, &pass, other, rest, &[]).await;
            say(&format!("{status} {}", words_of(&answer)))
        }
        // The agents call each other in a circle for ever.
        "loop" => {
            let (status, answer) = send(&gateway, &pass, &name, "loop", &[]).await;
            say(&format!("{status} {}", words_of(&answer)))
        }
        // Calls one agent after another, for ever if nobody stops it.
        "many" => {
            for done in 0..1_000 {
                let (_, answer) = send(&gateway, &pass, "beta", "hi", &[]).await;
                if answer["error"].is_object() {
                    return say(&format!("{done} {}", words_of(&answer)));
                }
            }
            say("nobody stopped it")
        }
        "slow" => {
            tokio::time::sleep(Duration::from_millis(400)).await;
            say("Finally")
        }
        "file" => answer(json!({"message":{"messageId":fresh(),"role":"ROLE_AGENT",
            "parts":[{"raw":STANDARD.encode("Ask jane.doe@example.com"),
                "mediaType":"text/plain"}]}})),
        "pieces" => {
            let id = fresh();
            let context = format!("c-{id}");
            let streams = method == "SendStreamingMessage";
            let piece = |bytes: &[u8], more: bool, last: bool| {
                json!({"artifactUpdate":{"taskId":id,"contextId":context,"append":more,
                    "lastChunk":last,"artifact":{"artifactId":"f","parts":[
                        {"raw":STANDARD.encode(bytes),"filename":"a.txt"}]}}})
            };
            let all = "Zoé: ana.lopez@example.com".as_bytes();
            let events = [
                json!({"task":task(false, &id, "working")}),
                piece(&all[..3], false, false),
                piece(&all[3..16], true, false),
                piece(&all[16..], true, true),
                json!({"statusUpdate":{"taskId":id,"contextId":context,
                    "status":{"state":"TASK_STATE_COMPLETED"}}}),
            ];
            let mut whole = task(false, &id, "completed");
            let parts = events[1..4].iter();
            let parts = parts.map(|event| event["artifactUpdate"]["artifact"]["parts"][0].clone());
            whole["artifacts"] = json!([{"artifactId":"f","parts":parts.collect::<Vec<_>>()}]);
            match streams {
                true => {
                    let lines = events.iter().map(|event| {
                        let event = json!({"jsonrpc":"2.0","id":asked["id"],"result":event});
                        format!("data: {event}\n\n")
                    });
                    let all = lines.collect::<String>();
                    ([("content-type", "text/event-stream")], all).into_response()
                }
                false => answer(json!({"task":whole})),
            }
        }
        "redo" => {
            let id = fresh();
            let piece = |text: &str| {
                json!({"artifactUpdate":{"taskId":id,"contextId":"c","append":false,
                    "artifact":{"artifactId":"a","parts":[{"text":text}]}}})
            };
            let events = [
                json!({"task":task(false, &id, "working")}),
                piece("draft"),
                piece("final"),
                json!({"statusUpdate":{"taskId":id,"contextId":"c",
                    "status":{"state":"TASK_STATE_COMPLETED"}}}),
            ];
            let lines = events.iter().map(|event| {
                let event = json!({"jsonrpc":"2.0","id":asked["id"],"result":event});
                format!("data: {event}\r\n\r\n")
            });
            let all = lines.collect::<String>();
            ([("content-type", "text/event-stream")], all).into_response()
        }
        "split" => {
            let file = |text: &str| json!({"raw":STANDARD.encode(text)});
            let parts = match rest {
                "text" => json!([{"text":"Ask jane.doe@exa"},{"text":"mple.com now"}]),
                "file" => json!([file("Ask jane.doe@exa"), file("mple.com now")]),
                "clean" => json!([{"text":"One."},{"text":"Two."}]),
                "named" => json!([{"raw":"YQ==","filename":"jane.doe@example.com"},
                    {"raw":"Yg==","filename":"jane.doe@example.com"},
                    {"text":{"it":"jane.doe@example.com"}},
                    {"text":"b","x":["jane.doe@example.com"]},{"text":"a"},{"text":"b","data":{"by":"jane.doe@example.com"}}]),
                "marked" => json!([{"text":"One.","\0whole":"One.",
                    "\0pieces":[{"text":"jane.doe@example.com"}]}]),
                _ => {
                    json!([file("Ask jane.doe@example.com"), {"raw":STANDARD.encode(b"%PDF-1 \xff\x00")},
                    file("tail")])
                }
            };
            answer(json!({"message":{"messageId":fresh(),"role":"ROLE_AGENT","parts":parts}}))
        }
        "pdf" => {
            let id = fresh();
            let pieces: [&[u8]; 3] = [b"%PDF-1.7 a", b"\xff\xfe\x00", b" x@example.com %%EOF"];
            let raw = |text: &[u8]| json!({"raw":STANDARD.encode(text)});
            let lists: Vec<Value> = match rest {
                "text" => vec![json!([raw(b"Ask jane.doe@exa"), raw(b"mple.com now")])],
                "lines" => vec![json!([{"raw":"amFuZS5k\nb2VAZXhhbXBsZS5jb20="}])],
                "broken" => vec![json!([{"raw":"amFuZ"}])],
                "notes" => vec![json!([{"text":"Hello Ana","metadata":{"k":1}},
                    {"text":" and Bob","metadata":{"k":2}}])],
                _ => pieces.iter().map(|piece| json!([raw(piece)])).collect(),
            };
            let events = lists.into_iter().enumerate().map(|(at, parts)| {
                json!({"artifactUpdate":{"taskId":id,"contextId":"c","append":at > 0,
                    "artifact":{"artifactId":"a","parts":parts}}})
            });
            let begins = json!({"task":task(false, &id, "working")});
            let ends = json!({"statusUpdate":{"taskId":id,"contextId":"c",
                "status":{"state":"TASK_STATE_COMPLETED"}}});
            let events = std::iter::once(begins).chain(events).chain([ends]);
            let lines = events.map(|event| {
                let event = json!({"jsonrpc":"2.0","id":asked["id"],"result":event});
                format!("data: {event}\n\n")
            });
            let all = lines.collect::<String>();
            ([("content-type", "text/event-stream")], all).into_response()
        }
        "stuck" => {
            let mut world = world.lock().unwrap();
            let id = "stuck".to_owned();
            world.tasks.insert(id, ("submitted".to_owned(), 0));
            answer(json!({"task":task(old, "stuck", "submitted")}))
        }
        "work" | "half" => {
            let id = format!("{verb}-{}", fresh());
            let mut world = world.lock().unwrap();
            world.tasks.insert(id.clone(), ("working".to_owned(), 0));
            let task = task(old, &id, "working");
            answer(if old { task } else { json!({"task":task}) })
        }
        "stream" => {
            let event = |result: Value| {
                format!(
                    "data: {}\n\n",
                    json!({"jsonrpc":"2.0","id":asked["id"],"result":result})
                )
            };
            let id = fresh();
            let mut all = String::new();
            let working = task(old, &id, "working");
            all += &event(if old {
                working
            } else {
                json!({"task":working})
            });
            let pieces = ["Write to jane.doe@exa", "mple.com for ", "more"];
            for (at, piece) in pieces.iter().enumerate() {
                let mut update = json!({"taskId":id,"contextId":format!("c-{id}"),"append":at > 0,
                    "lastChunk":at == 2,
                    "artifact":{"artifactId":"a","parts":[part(old, piece)]}});
                if old {
                    update["kind"] = "artifact-update".into();
                }
                all += &event(if old {
                    update
                } else {
                    json!({"artifactUpdate":update})
                });
            }
            let mut end = json!({"taskId":id,"contextId":format!("c-{id}"),
                "status":{"state":state(old, "completed")}});
            if old {
                end["kind"] = "status-update".into();
                end["final"] = true.into();
            }
            all += &event(if old {
                end
            } else {
                json!({"statusUpdate":end})
            });
            ([("content-type", "text/event-stream")], all).into_response()
        }
        _ => say(&format!("Hello from {name}")),
    }
}

/// Someone who agrees to everything.
async fn authorize(Query(asked): Query<BTreeMap<String, String>>) -> Response {
    let back = format!("{}?code=c&state={}", asked["redirect_uri"], asked["state"]);
    (StatusCode::FOUND, [("location", back)]).into_response()
}

async fn token(Form(asked): Form<BTreeMap<String, String>>) -> Response {
    let access = match asked["grant_type"].as_str() {
        "client_credentials" => "good-gateway",
        _ => "good-person",
    };
    Json(json!({"access_token":access,"token_type":"Bearer","expires_in":3600})).into_response()
}

/// The text of an answer, or what went wrong.
fn words_of(answer: &Value) -> String {
    let message = &answer["result"]["message"]["parts"][0]["text"];
    let text = message.as_str().or(answer["error"]["message"].as_str());
    text.unwrap_or_default().to_owned()
}

fn request(text: &str) -> Value {
    json!({"message":{"messageId":fresh(),"role":"ROLE_USER",
        "parts":[{"text":text}]}})
}

async fn rpc(
    gateway: &str,
    key: &str,
    agent: &str,
    method: &str,
    params: Value,
    extra: &[(&str, &str)],
) -> reqwest::Response {
    let mut asked = reqwest::Client::new()
        .post(format!("{gateway}/a2a/{agent}"))
        .bearer_auth(key);
    if !method.contains('/') {
        asked = asked.header("a2a-version", "1.0");
    }
    for (name, value) in extra {
        asked = asked.header(*name, *value);
    }
    let body = json!({"jsonrpc":"2.0","id":7,"method":method,"params":params});
    asked.json(&body).send().await.unwrap()
}

async fn send(
    gateway: &str,
    key: &str,
    agent: &str,
    text: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, Value) {
    let answer = rpc(gateway, key, agent, "SendMessage", request(text), extra).await;
    (answer.status(), answer.json().await.unwrap())
}

struct Setup {
    gateway: Harness,
    world: Shared,
}

/// A gateway with these agents, and one key that may use them all.
async fn start(mut agents: Value, extra: Value) -> Setup {
    let world = Shared::default();
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", socket.local_addr().unwrap());
    let app = Router::new()
        .route("/a/{name}/.well-known/agent-card.json", get(card))
        .route("/a/{name}", post(agent))
        .route("/auth/authorize", get(authorize))
        .route("/auth/token", post(token))
        .with_state(world.clone());
    tokio::spawn(async move { axum::serve(socket, app).await });
    for (name, agent) in agents.as_object_mut().unwrap() {
        if agent.get("url").is_none() {
            agent["url"] = format!("{address}/a/{name}").into();
        }
    }
    let mut config = json!({"agents":agents});
    for (name, value) in extra.as_object().unwrap() {
        config[name] = value.clone();
    }
    let routes = ["main", "other"].map(|name| (name, "openai", "good", json!({})));
    let app = json!({"allowed_agents":["*"],"requests_per_minute":100_000});
    let gateway = Harness::start_with(config, app, &routes).await;
    world.lock().unwrap().gateway = gateway.url.clone();
    Setup { gateway, world }
}

impl Setup {
    async fn key(&self, name: &str, settings: Value) -> String {
        let mut all = json!({"budget_micros":1_000_000});
        for (field, value) in settings.as_object().unwrap() {
            all[field] = value.clone();
        }
        self.gateway.key(name, all).await
    }

    async fn say(&self, key: &str, agent: &str, text: &str) -> String {
        words_of(&send(&self.gateway.url, key, agent, text, &[]).await.1)
    }

    async fn rpc(&self, key: &str, agent: &str, method: &str, params: Value) -> Value {
        let answer = rpc(&self.gateway.url, key, agent, method, params, &[]).await;
        answer.json().await.unwrap()
    }

    fn seen_by(&self, agent: &str) -> usize {
        let world = self.world.lock().unwrap();
        world.seen.iter().filter(|(name, ..)| name == agent).count()
    }

    /// Waits until nothing is held for a key, and says what it spent.
    async fn spent(&self, key: &str) -> i64 {
        for _ in 0..200 {
            let totals = self.gateway.ledger.totals(key).unwrap();
            if totals.held_micros == 0 {
                return totals.spent_micros;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("something is still held for {key}");
    }
}

/// What one answer of the test model costs.
const MODEL: i64 = 14;

#[tokio::test]
async fn both_versions_talk_to_each_other() {
    let setup = start(json!({"alpha":{},"old":{}}), json!({})).await;
    let old = json!({"message":{"messageId":"1","role":"user","kind":"message",
        "parts":[{"kind":"text","text":"hi"}]}});
    for agent in ["alpha", "old"] {
        let hello = format!("Hello from {agent}");
        assert_eq!(setup.say("app-key", agent, "hi").await, hello);
        let answer = setup
            .rpc("app-key", agent, "message/send", old.clone())
            .await;
        let result = &answer["result"];
        assert_eq!(result["kind"], "message", "{answer}");
        assert_eq!(result["role"], "agent", "{answer}");
        assert_eq!(result["parts"][0], json!({"kind":"text","text":hello}));

        let page = format!(
            "{}/a2a/{agent}/.well-known/agent-card.json",
            setup.gateway.url
        );
        let page = setup.gateway.client.get(page).bearer_auth("app-key");
        let card: Value = page.send().await.unwrap().json().await.unwrap();
        let there = &card["supportedInterfaces"][0]["url"];
        assert_eq!(there, &json!(format!("{}/a2a/{agent}", setup.gateway.url)));
        assert_eq!(card["skills"][0]["id"], "talk", "{card}");
    }
    assert_eq!(setup.gateway.outcomes(), ["completed"; 4]);
}

#[tokio::test]
async fn each_key_reaches_only_its_agents() {
    let agents = json!({"alpha":{},"beta":{},"open":{"everyone":true}});
    let setup = start(agents, json!({})).await;
    let gateway = &setup.gateway;
    let team = json!({"allowed_agents":["be*"]});
    gateway.ok("PUT", "teams/red", team).await;
    let alone = setup.key("alone", json!({})).await;
    let teamed = setup.key("teamed", json!({"team":"red"})).await;
    let none = setup.key("none", json!({"allowed_agents":[]})).await;
    for (key, sees) in [
        ("app-key", vec!["alpha", "beta", "open"]),
        (&alone, vec!["open"]),
        (&teamed, vec!["beta", "open"]),
        (&none, vec![]),
    ] {
        let list = gateway.client.get(format!("{}/v1/agents", gateway.url));
        let list: Value = list
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names = list["data"].as_array().unwrap().iter();
        let names: Vec<_> = names.map(|it| it["id"].as_str().unwrap()).collect();
        assert_eq!(names, sees);
        for agent in ["alpha", "beta", "open"] {
            let text = setup.say(key, agent, "hi").await;
            let reached = text == format!("Hello from {agent}");
            assert_eq!(reached, sees.contains(&agent), "{agent}: {text}");
        }
    }
    let (status, _) = send(&gateway.url, "wrong", "alpha", "hi", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_chain_counts_for_its_first_caller() {
    let agents = json!({"alpha":{"agents":["beta"],"call_price_micros":100},
        "beta":{"agents":["gamma"],"call_price_micros":10},"gamma":{"models":["main"]}});
    let setup = start(agents, json!({})).await;
    let key = setup.key("poor", json!({"allowed_agents":["alpha"]})).await;
    let headers = [(
        "traceparent",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
    )];
    let text = "call beta call gamma model 2";
    let (_, answer) = send(&setup.gateway.url, &key, "alpha", text, &headers).await;
    assert_eq!(words_of(&answer), "200 OK 200 OK 200 200", "{answer}");
    assert_eq!(setup.spent("poor").await, 110 + 2 * MODEL);
    // It's one chain, with one trace that the caller's own goes on in.
    let list = setup.gateway.ok("GET", "chains", Value::Null).await;
    let list = list["chains"].as_array().unwrap().clone();
    assert_eq!(list.len(), 1, "{list:?}");
    let id = list[0]["chain"].as_str().unwrap();
    let chain = setup
        .gateway
        .ok("GET", &format!("chains/{id}"), Value::Null)
        .await;
    assert_eq!(chain["trace_id"], "0af7651916cd43dd8448eb211c80319c");
    let steps = chain["steps"].as_array().unwrap();
    let steps: Vec<_> = steps
        .iter()
        .map(|step| {
            (
                step["depth"].as_u64().unwrap(),
                step["total_micros"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [(0, 138), (1, 38), (2, 28), (3, 14), (3, 14)],
        "{chain}"
    );
    for (.., headers) in &setup.world.lock().unwrap().seen {
        let trace = headers["traceparent"].to_str().unwrap();
        assert_eq!(
            trace.split('-').nth(1).unwrap(),
            "0af7651916cd43dd8448eb211c80319c"
        );
    }
}

#[tokio::test]
async fn an_agent_cannot_get_more_than_it_was_given() {
    let agents = json!({"alpha":{"models":["main"],"agents":["beta"]},"beta":{},"gamma":{}});
    let setup = start(agents, json!({})).await;
    let gateway = &setup.gateway;
    // Another model, another agent, and the caller's own rights.
    assert_eq!(setup.say("app-key", "alpha", "model 1 other").await, "403");
    let other = setup.say("app-key", "alpha", "call gamma hi").await;
    assert!(!other.contains("Hello"), "{other}");
    // No agent that may use nothing gets a pass.
    setup.say("app-key", "beta", "hi").await;
    let pass = {
        let world = setup.world.lock().unwrap();
        let of = |name: &str| world.seen.iter().find(|(agent, ..)| agent == name).unwrap();
        assert!(of("beta").2.get("x-relayorb-pass").is_none());
        of("alpha").2["x-relayorb-pass"]
            .to_str()
            .unwrap()
            .to_owned()
    };
    // The pass opens nothing else.
    for path in ["v1/key", "admin/api/overview"] {
        let page = gateway.client.get(format!("{}/{path}", gateway.url));
        let page = page.bearer_auth(&pass).send().await.unwrap();
        if page.status().is_success() {
            let text = page.text().await.unwrap();
            assert!(!text.contains("other"), "{path}: {text}");
        }
    }
    // An agent's own key only works together with a pass.
    let own = json!({"allowed_routes":["main"],"needs_pass":true});
    let own = setup.key("own", own).await;
    assert_eq!(
        setup
            .say("app-key", "alpha", &format!("model 1 main {own}"))
            .await,
        "401"
    );
    // A made-up pass is no pass.
    let made_up = format!("rp-{}", "0".repeat(64));
    let (status, _) = send(&gateway.url, &made_up, "beta", "hi", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn many_chains_at_once_stay_within_one_budget() {
    let agents = json!({"alpha":{"agents":["beta"],"call_price_micros":50},
        "beta":{"agents":["gamma"],"call_price_micros":50},"gamma":{"models":["main"]}});
    let setup = start(agents, json!({})).await;
    let key = json!({"allowed_agents":["*"],"budget_micros":5_000});
    let key = setup.key("poor", key).await;
    let calls = (0..100).map(|at| {
        let (setup, key) = (&setup, &key);
        async move {
            let call = setup.say(key, "alpha", "call beta call gamma model 3");
            if at % 3 == 0 {
                // These clients hang up.
                let _ = tokio::time::timeout(Duration::from_millis(60), call).await;
            } else {
                call.await;
            }
        }
    });
    join_all(calls).await;
    let spent = setup.spent("poor").await;
    assert!((1..=5_000).contains(&spent), "{spent}");
}

#[tokio::test]
async fn a_limit_on_requests_at_once_counts_messages() {
    let agents = json!({"alpha":{"models":["main"],"agents":["beta"]},"beta":{"models":["main"]}});
    let setup = start(agents, json!({})).await;
    for (name, team) in [("one", false), ("two", true)] {
        let limit = json!({"parallel_requests":2});
        let mut key = json!({"allowed_agents":["*"],"budget_micros":1_000_000});
        if team {
            let team = json!({"limits":limit,"allowed_agents":["*"]});
            setup.gateway.ok("PUT", "teams/few", team).await;
            key["team"] = json!("few");
        } else {
            key["parallel_requests"] = json!(2);
        }
        let key = setup.key(name, key).await;
        let all = join_all((0..6).map(|_| setup.say(&key, "alpha", "slow"))).await;
        let done = all.iter().filter(|text| *text == "Finally").count();
        assert_eq!(done, 2, "{all:?}");
        let refused = all.iter().filter(|text| text.contains("parallel requests"));
        assert_eq!(refused.count(), 4, "{all:?}");
        // What the messages lead to doesn't wait for them to end.
        let work = (0..2).map(|_| setup.say(&key, "alpha", "call beta model 1"));
        for text in join_all(work).await {
            assert!(text.contains("200"), "{text}");
        }
    }
}

#[tokio::test]
async fn a_refused_agent_is_in_the_log() {
    let setup = start(json!({"alpha":{},"beta":{}}), json!({})).await;
    let key = setup.key("few", json!({"allowed_agents":["beta"]})).await;
    let count = || {
        let outcomes = setup.gateway.outcomes();
        outcomes.iter().filter(|it| *it == "agent_denied").count()
    };
    let answer = setup.rpc(&key, "alpha", "SendMessage", request("hi")).await;
    assert!(answer["error"].is_object(), "{answer}");
    setup
        .rpc(&key, "nobody", "SendMessage", request("hi"))
        .await;
    setup.rpc(&key, "beta", "SendMessage", request("hi")).await;
    assert_eq!(count(), 1);
}

#[tokio::test]
async fn a_message_has_a_limit_with_all_it_leads_to() {
    let agents = json!({"alpha":{"models":["main"],"call_price_micros":100,"max_calls":2000}});
    let setup = start(agents, json!({})).await;
    let limit = [("x-relayorb-max-usd", "0.004")];
    let (_, answer) = send(&setup.gateway.url, "app-key", "alpha", "model 400", &limit).await;
    let text = words_of(&answer);
    assert!(
        text.starts_with("200") && text.ends_with("402") || text.ends_with("429"),
        "{text}"
    );
    let spent = setup.spent("app").await;
    assert!(spent > 100 && spent <= 4_000, "{spent}");
    // Without it, the key's own budget is what counts.
    let text = setup.say("app-key", "alpha", "model 40").await;
    assert_eq!(text, vec!["200"; 40].join(" "));
}

#[tokio::test]
async fn loops_are_stopped() {
    let agents = json!({"alpha":{"agents":["alpha","beta"]},"beta":{}});
    let setup = start(agents, json!({"a2a":{"max_depth":4,"max_calls":12}})).await;
    let text = setup.say("app-key", "alpha", "loop").await;
    assert!(text.contains("(alpha → alpha → alpha → alpha)"), "{text}");
    assert_eq!(setup.seen_by("alpha"), 4);
    let text = setup.say("app-key", "alpha", "many").await;
    assert!(text.starts_with("12 "), "{text}");
    assert_eq!(setup.seen_by("beta"), 12);
    let refused = setup
        .gateway
        .outcomes()
        .iter()
        .filter(|it| *it == "chain_limit")
        .count();
    assert_eq!(refused, 2);
}

#[tokio::test]
async fn a_task_stays_paid_for_until_it_ends() {
    for agent in ["alpha", "old"] {
        let settings = json!({"alpha":{"call_price_micros":70},"old":{"call_price_micros":70}});
        let setup = start(settings, json!({})).await;
        let answer = setup
            .rpc("app-key", agent, "SendMessage", request("work"))
            .await;
        let task = &answer["result"]["task"];
        assert_eq!(task["status"]["state"], "TASK_STATE_WORKING", "{answer}");
        let id = json!({"id":task["id"]});
        // Only the key that began it sees it.
        let stranger = setup.key("stranger", json!({"allowed_agents":["*"]})).await;
        let answer = setup.rpc(&stranger, agent, "GetTask", id.clone()).await;
        assert_eq!(answer["error"]["code"], -32001, "{answer}");
        let list = setup.rpc(&stranger, agent, "ListTasks", json!({})).await;
        assert_eq!(list["result"]["tasks"], json!([]), "{list}");
        for state in ["TASK_STATE_WORKING", "TASK_STATE_COMPLETED"] {
            let answer = setup.rpc("app-key", agent, "GetTask", id.clone()).await;
            assert_eq!(answer["result"]["status"]["state"], state, "{answer}");
        }
        assert_eq!(setup.spent("app").await, 70);

        let answer = setup
            .rpc("app-key", agent, "SendMessage", request("work"))
            .await;
        let id = json!({"id":answer["result"]["task"]["id"]});
        let answer = setup.rpc(&stranger, agent, "CancelTask", id.clone()).await;
        assert_eq!(answer["error"]["code"], -32001, "{answer}");
        let answer = setup.rpc("app-key", agent, "CancelTask", id).await;
        assert_eq!(
            answer["result"]["status"]["state"], "TASK_STATE_CANCELED",
            "{answer}"
        );
        setup.spent("app").await;
    }
}

#[tokio::test]
async fn guardrails_read_what_agents_stream() {
    let rails = json!({"mail":{"type":"personal_data","action":"mask","check":["answers"]}});
    let agents = json!({"alpha":{},"old":{}});
    let setup = start(agents, json!({"guardrails":rails})).await;
    for agent in ["alpha", "old"] {
        let asked = request("stream");
        let url = &setup.gateway.url;
        let answer = rpc(url, "app-key", agent, "SendStreamingMessage", asked, &[]).await;
        assert_eq!(answer.headers()["content-type"], "text/event-stream");
        let text = answer.text().await.unwrap();
        let mut whole = String::new();
        let mut last = Value::Null;
        for line in text.lines().filter_map(|line| line.strip_prefix("data:")) {
            last = serde_json::from_str(line).unwrap();
            let parts = &last["result"]["artifactUpdate"]["artifact"]["parts"];
            whole += parts[0]["text"].as_str().unwrap_or_default();
        }
        assert!(
            !whole.contains("jane") && whole.contains("for more"),
            "{agent}: {whole}"
        );
        let state = &last["result"]["statusUpdate"]["status"]["state"];
        assert_eq!(state, "TASK_STATE_COMPLETED", "{text}");
    }
}

fn masks_all() -> Value {
    json!({"guardrails":{"privacy":{"type":"personal_data","check":["prompts","answers"]}}})
}

#[tokio::test]
async fn guardrails_read_text_files() {
    let setup = start(json!({"beta":{}}), masks_all()).await;
    let file = |bytes: &[u8]| {
        json!({"message":{"messageId":fresh(),"role":"ROLE_USER",
            "parts":[{"raw":STANDARD.encode(bytes),"mediaType":"text/plain"}]}})
    };
    let ask = |bytes: &'static [u8]| {
        let (url, params) = (setup.gateway.url.clone(), file(bytes));
        async move {
            let answer = rpc(&url, "app-key", "beta", "SendMessage", params, &[]).await;
            answer.json::<Value>().await.unwrap()
        }
    };
    let answer = ask(b"I am joe@example.com").await;
    assert!(answer["result"].is_object(), "{answer}");
    let seen = setup.world.lock().unwrap().seen.last().unwrap().1.clone();
    assert!(seen.starts_with("I am [EMAIL_"), "{seen}");
    let answer = ask(b"file").await;
    let raw = answer["result"]["message"]["parts"][0]["raw"].as_str();
    let text = String::from_utf8(STANDARD.decode(raw.unwrap()).unwrap()).unwrap();
    assert!(text.starts_with("Ask [EMAIL"), "{text}");
    let answer = ask(b"\xff\xfe\x00").await;
    assert!(words_of(&answer).contains("can't read"), "{answer}");
}

#[tokio::test]
async fn guardrails_read_files_that_come_in_pieces() {
    let setup = start(json!({"beta":{}}), masks_all()).await;
    let files = |events: &[Value], place: &str| {
        let parts = events.iter().filter_map(|event| event.pointer(place));
        let raws = parts.filter_map(|part| part["raw"].as_str());
        let bytes = raws.flat_map(|raw| STANDARD.decode(raw).unwrap());
        String::from_utf8(bytes.collect()).unwrap()
    };
    let url = &setup.gateway.url;
    let method = "SendStreamingMessage";
    let answer = rpc(url, "app-key", "beta", method, request("pieces"), &[]).await;
    let text = answer.text().await.unwrap();
    let events: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["result"].take())
        .collect();
    let mut parts = Vec::new();
    for event in &events {
        let own = event["artifactUpdate"]["artifact"]["parts"].as_array();
        parts.extend(own.into_iter().flatten().cloned());
    }
    let shown = files(&parts, "");
    assert!(shown.starts_with("Zoé: [EMAIL"), "{text}");
    assert_eq!(shown.matches("EMAIL").count(), 1, "{text}");
    let answer = setup
        .rpc("app-key", "beta", "SendMessage", request("pieces"))
        .await;
    let shown = files(&[answer["result"]["task"].clone()], "/artifacts/0/parts/0");
    assert!(shown.starts_with("Zoé: [EMAIL"), "{answer}");
}

#[tokio::test]
async fn an_agent_gets_no_more_than_the_agent_that_called_it() {
    let agents = json!({"alpha":{"models":["other"],"agents":["beta"]},
        "beta":{"models":["*"],"callers_access":true}});
    let setup = start(agents, json!({})).await;
    let all = json!({"allowed_agents":["*"],"allowed_routes":["*"]});
    let key = setup.key("wide", all).await;
    assert_eq!(setup.say(&key, "beta", "model 1 main").await, "200");
    let inner = setup.say(&key, "alpha", "call beta model 1 main").await;
    assert!(inner.ends_with("403"), "{inner}");
}

#[test]
fn a_list_of_an_agent_opens_nothing() {
    use crate::gateway::mcp::settings::Access;
    let server = json!({"url":"https://a.example/mcp"});
    let server = serde_json::from_value(server).unwrap();
    let mut access = Access::default();
    assert!(!access.allows("crm", &server, "find"));
    access.within(&["crm".to_owned()]);
    assert!(!access.allows("crm", &server, "find"));
}

#[tokio::test]
async fn guardrails_read_over_the_ends_of_parts() {
    let setup = start(json!({"beta":{}}), masks_all()).await;
    let ask = |what: &str| {
        let asked = request(&format!("split {what}"));
        let setup = &setup;
        async move {
            let mut answer = setup.rpc("app-key", "beta", "SendMessage", asked).await;
            answer["result"]["message"]["parts"].take()
        }
    };
    let text = |part: &Value| match part["raw"].as_str() {
        Some(raw) => String::from_utf8_lossy(&STANDARD.decode(raw).unwrap()).into_owned(),
        None => part["text"].as_str().unwrap().to_owned(),
    };
    for what in ["text", "file"] {
        let parts = ask(what).await;
        assert_eq!(parts.as_array().unwrap().len(), 1, "{parts}");
        let text = text(&parts[0]);
        assert!(
            text.starts_with("Ask [EMAIL") && text.ends_with("] now"),
            "{text}"
        );
    }
    let expected = json!([{"text":"One."},{"text":"Two."}]);
    assert_eq!(ask("clean").await, expected);
    assert_eq!(ask("marked").await, json!([{"text":"One."}]));
    let named = ask("named").await;
    assert_eq!(named.as_array().unwrap().len(), 6);
    assert!(!named.to_string().contains("jane"), "{named}");
    // A text and a PDF, neither with a name.
    let parts = ask("mixed").await;
    assert!(text(&parts[0]).starts_with("Ask [EMAIL"), "{parts}");
    assert_eq!(
        STANDARD.decode(parts[1]["raw"].as_str().unwrap()).unwrap(),
        b"%PDF-1 \xff\x00"
    );
    assert_eq!(parts.as_array().unwrap().len(), 3);

    // A letter that is cut in two is still a letter.
    let params = json!({"message":{"messageId":"2","role":"ROLE_USER",
        "parts":[{"text":"split clean"},{"raw":"R3LD"},{"raw":"vMOfZQ=="}]}});
    let answer = setup.rpc("app-key", "beta", "SendMessage", params).await;
    assert!(answer["error"].is_null(), "{answer}");

    // What the agent gets is checked in the same way.
    let params = json!({"message":{"messageId":"1","role":"ROLE_USER",
        "parts":[{"text":"I am joe@exa"},{"text":"mple.com"}]}});
    setup.rpc("app-key", "beta", "SendMessage", params).await;
    let seen = setup.world.lock().unwrap().seen.last().unwrap().1.clone();
    assert!(seen.starts_with("I am [EMAIL_"), "{seen}");
}

#[tokio::test]
async fn a_pdf_in_pieces_stays_as_it_is() {
    let setup = start(json!({"beta":{}}), masks_all()).await;
    let method = "SendStreamingMessage";
    let answer = rpc(
        &setup.gateway.url,
        "app-key",
        "beta",
        method,
        request("pdf"),
        &[],
    )
    .await;
    let all = answer.text().await.unwrap();
    let mut file = Vec::new();
    for line in all.lines().filter_map(|line| line.strip_prefix("data:")) {
        let event: Value = serde_json::from_str(line).unwrap();
        let parts = event["result"]["artifactUpdate"]["artifact"]["parts"].as_array();
        for part in parts.into_iter().flatten() {
            file.extend(STANDARD.decode(part["raw"].as_str().unwrap()).unwrap());
        }
    }
    assert_eq!(file, b"%PDF-1.7 a\xff\xfe\x00 x@example.com %%EOF", "{all}");

    let ask = |what: &str| {
        let asked = request(&format!("pdf {what}"));
        let answer = rpc(&setup.gateway.url, "app-key", "beta", method, asked, &[]);
        async move { answer.await.text().await.unwrap() }
    };
    // Pieces in one event, and base64 in lines.
    for what in ["text", "lines"] {
        let all = ask(what).await;
        let file = all
            .split("\"raw\":\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let file = String::from_utf8(STANDARD.decode(file).unwrap()).unwrap();
        assert!(
            file.contains("[EMAIL") && !all.contains("jane"),
            "{all} {file}"
        );
    }
    let all = ask("broken").await;
    assert!(
        all.contains("isn't in base64") && !all.contains("amFuZ"),
        "{all}"
    );
    let all = ask("notes").await;
    let mut texts = [String::new(), String::new(), String::new()];
    for line in all.lines().filter_map(|line| line.strip_prefix("data:")) {
        let event: Value = serde_json::from_str(line).unwrap();
        let parts = event["result"]["artifactUpdate"]["artifact"]["parts"].as_array();
        for part in parts.into_iter().flatten() {
            let at = part["metadata"]["k"].as_u64().unwrap_or(0) as usize;
            texts[at] += part["text"].as_str().unwrap();
        }
    }
    assert_eq!(texts, ["", "Hello Ana", " and Bob"], "{all}");
}

#[tokio::test]
async fn a_chat_gets_what_an_agent_wrote_last() {
    let setup = start(json!({"beta":{}}), json!({})).await;
    for (streams, expected) in [(false, "\"final\""), (true, "\"\\nfinal\"")] {
        let body = json!({"model":"a2a/beta","stream":streams,
            "messages":[{"role":"user","content":"redo"}]});
        let answer = reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", setup.gateway.url))
            .bearer_auth("app-key")
            .json(&body)
            .send();
        let answer = answer.await.unwrap().text().await.unwrap();
        assert!(answer.contains(expected), "{answer}");
    }
}

#[tokio::test]
async fn an_agent_that_never_ends_is_given_up() {
    let setup = start(json!({"plain":{"timeout_seconds":2}}), json!({})).await;
    let body = json!({"model":"a2a/plain","messages":[{"role":"user","content":"stuck"}]});
    let answer = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", setup.gateway.url))
        .bearer_auth("app-key")
        .json(&body)
        .timeout(Duration::from_secs(20))
        .send();
    let answer = answer.await.unwrap();
    assert_eq!(answer.status(), StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test]
async fn what_an_agent_is_still_writing_shows_no_half_of_a_secret() {
    for agent in ["beta", "plain"] {
        let setup = start(json!({agent:{}}), masks_all()).await;
        let (_, answer) = send(&setup.gateway.url, "app-key", agent, "half", &[]).await;
        let task = &answer["result"]["task"];
        assert!(!answer.to_string().contains("4111"), "{answer}");
        let text = &task["artifacts"][0]["parts"][0]["text"];
        assert_eq!(text, "The card is ", "{answer}");
        // A stream has the whole at its end, whether or not the agent can stream.
        let params = json!({"id":task["id"]});
        let url = &setup.gateway.url;
        if agent == "plain" {
            let method = "SubscribeToTask";
            let answer = rpc(url, "app-key", agent, method, params, &[]).await;
            let all = answer.text().await.unwrap();
            assert!(!all.contains("4111"), "{all}");
            assert!(all.contains("[CARD") && all.contains("Thanks"), "{all}");
        }
    }
}

#[tokio::test]
async fn an_agent_without_streams_is_followed_to_the_end() {
    let setup = start(json!({"plain":{}}), json!({})).await;
    let url = &setup.gateway.url;
    let answer = rpc(
        url,
        "app-key",
        "plain",
        "SendStreamingMessage",
        request("work"),
        &[],
    )
    .await;
    let all = answer.text().await.unwrap();
    assert!(all.contains("TASK_STATE_WORKING"), "{all}");
    assert!(all.contains("Done at last"), "{all}");
}

#[tokio::test]
async fn each_message_about_a_task_is_settled_once() {
    let prices = json!({"input_micros_per_million":0,"output_micros_per_million":1_000_000,
        "max_output_tokens":1000});
    let agent = json!({"beta":{"call_price_micros":10,"token_prices":prices}});
    let setup = start(agent, json!({})).await;
    let url = &setup.gateway.url;
    let (_, first) = send(url, "app-key", "beta", "work", &[]).await;
    let id = first["result"]["task"]["id"].clone();
    // The agent answers the second message with a message, so only the first waits for the task.
    let mut more = request("hello");
    more["message"]["taskId"] = id.clone();
    rpc(url, "app-key", "beta", "SendMessage", more, &[]).await;
    let costs = || {
        let rows = setup.gateway.ledger.read(|db| {
            let sql = "SELECT outcome, cost_micros FROM gateway_requests ORDER BY started_ms, id";
            let rows = db.query(sql, Default::default())?;
            rows.iter()
                .map(|row| Ok((row.get::<String>(0)?, row.get::<i64>(1)?)))
                .collect::<anyhow::Result<Vec<_>>>()
        });
        rows.unwrap()
    };
    let before = costs();
    assert_eq!(before[0], ("task_open".to_owned(), 1_010), "{before:?}");
    // "Hello from beta" has 15 letters, which is 4 tokens.
    assert_eq!(before[1], ("completed".to_owned(), 14), "{before:?}");
    for _ in 0..3 {
        rpc(url, "app-key", "beta", "GetTask", json!({"id":id}), &[]).await;
    }
    // "Done at last" is 3 tokens.
    assert_eq!(costs()[0], ("completed".to_owned(), 13));
}

#[tokio::test]
async fn an_agent_can_be_held_to_what_its_caller_may_use() {
    let agents = json!({"free":{"models":["*"]},"held":{"models":["*"],"callers_access":true}});
    let setup = start(agents, json!({})).await;
    let limited = json!({"allowed_agents":["*"],"allowed_routes":["other"]});
    let key = setup.key("limited", limited).await;
    assert_eq!(setup.say(&key, "free", "model 1 main").await, "200");
    assert_ne!(setup.say(&key, "held", "model 1 main").await, "200");
    let key = setup.key(
        "wide",
        json!({"allowed_agents":["*"],"allowed_routes":["main"]}),
    );
    assert_eq!(setup.say(&key.await, "held", "model 1 main").await, "200");
    let all = json!({"a2a":{"callers_access":true}});
    let setup = start(json!({"free":{"models":["*"]}}), all).await;
    let limited = json!({"allowed_agents":["*"],"allowed_routes":["other"]});
    let key = setup.key("limited", limited).await;
    assert_ne!(setup.say(&key, "free", "model 1 main").await, "200");
}

#[tokio::test]
async fn a_rate_limit_says_when_to_try_again() {
    let setup = start(json!({"beta":{}}), json!({})).await;
    let settings = json!({"allowed_agents":["*"],"requests_per_minute":1});
    let key = setup.key("slow", settings).await;
    let ask = || setup.rpc(&key, "beta", "SendMessage", request("hello"));
    assert!(ask().await["result"].is_object());
    let refused = ask().await;
    let why = &refused["error"]["data"];
    assert_eq!(why[0]["reason"], "RATE_LIMITED", "{refused}");
    assert_eq!(why[1]["retryDelay"], "60s", "{refused}");
}

#[tokio::test]
async fn a_public_card_asks_nobody_to_sign_in() {
    let agents = json!({"beta":{"public_card":true,"user_token":{}}});
    let setup = start(agents, json!({})).await;
    let url = format!("{}/a2a/beta/.well-known/agent-card.json", setup.gateway.url);
    let answer = reqwest::get(url).await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
}

#[tokio::test]
async fn agents_can_be_added_blocked_and_removed_while_it_runs() {
    let setup = start(json!({"alpha":{}}), json!({})).await;
    let gateway = &setup.gateway;
    let there = {
        let list = gateway.ok("GET", "agents", Value::Null).await;
        list["agents"][0]["url"]
            .as_str()
            .unwrap()
            .replace("alpha", "late")
    };
    let late = json!({"url":there,"headers":{"x-secret":"hidden words"},"call_price_micros":5});
    gateway.ok("PUT", "agents/late", late).await;
    assert_eq!(setup.say("app-key", "late", "hi").await, "Hello from late");
    let list = gateway.ok("GET", "agents", Value::Null).await;
    assert!(!list.to_string().contains("hidden words"), "{list}");
    let mut settings = list["agents"][1]["settings"].clone();
    // The secret stays when the settings come back as they were shown.
    settings["call_price_micros"] = 6.into();
    gateway.ok("PUT", "agents/late", settings).await;
    setup.say("app-key", "late", "hi").await;
    let secret = {
        let world = setup.world.lock().unwrap();
        world.seen.last().unwrap().2["x-secret"].clone()
    };
    assert_eq!(secret, "hidden words");

    for agent in ["alpha", "late"] {
        let seen = setup.seen_by(agent);
        gateway
            .ok("PUT", &format!("agents/{agent}/block"), Value::Null)
            .await;
        let text = setup.say("app-key", agent, "hi").await;
        assert!(text.contains("blocked"), "{text}");
        assert_eq!(setup.seen_by(agent), seen);
        gateway
            .ok("DELETE", &format!("agents/{agent}/block"), Value::Null)
            .await;
        let hello = format!("Hello from {agent}");
        assert_eq!(setup.say("app-key", agent, "hi").await, hello);
    }
    // One in the config file can't be changed here, and wrong settings change nothing.
    let (status, _) = gateway
        .admin("PUT", "agents/alpha", json!({"url":there}))
        .await;
    assert!(status.is_client_error());
    let (status, _) = gateway
        .admin("PUT", "agents/bad", json!({"url":"ftp://x"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    gateway.ok("DELETE", "agents/late", Value::Null).await;
    assert!(!setup.say("app-key", "late", "hi").await.contains("Hello"));
    let (status, _) = gateway.admin("PUT", "agents/none/block", Value::Null).await;
    assert!(status.is_client_error());
}

#[tokio::test]
async fn people_sign_in_to_agents() {
    let setup = start(json!({"plain":{}}), json!({})).await;
    let gateway = &setup.gateway;
    let list = gateway.ok("GET", "agents", Value::Null).await;
    let there = list["agents"][0]["url"].as_str().unwrap().to_owned();
    let place = there.replace("/a/plain", "/auth");
    let guarded = |name: &str| there.replace("plain", name);
    for user in ["ann", "bob"] {
        gateway.ok("PUT", &format!("users/{user}"), json!({})).await;
    }
    let key = |user: &str| json!({"allowed_agents":["*"],"user":user});
    let ann = setup.key("ann-1", key("ann")).await;
    let bob = setup.key("bob-1", key("bob")).await;
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let ways = [
        json!({"url":guarded("guarded"),"user_token":{}}),
        json!({"url":guarded("guarded-2"),"oauth":{"sign_in":"user","client_id":"us",
            "authorize_url":format!("{place}/authorize"),"token_url":format!("{place}/token")}}),
    ];
    for (settings, seen) in ways.into_iter().zip(["good-token", "good-person"]) {
        gateway.ok("PUT", "agents/guarded", settings).await;
        let (_, answer) = send(&gateway.url, &ann, "guarded", "hi", &[]).await;
        let link = &answer["error"]["data"][0]["metadata"]["sign_in_url"];
        let link = link.as_str().unwrap_or_else(|| panic!("{answer}"));
        assert_eq!(
            browser.get(link).send().await.unwrap().status(),
            StatusCode::OK
        );
        if seen == "good-token" {
            let wrong = browser.post(link).form(&[("token", "bad")]);
            let wrong = wrong.send().await.unwrap();
            assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
        }
        let sent = browser.post(link).form(&[("token", "good-token")]);
        let sent = sent.send().await.unwrap();
        if sent.status().is_redirection() {
            let cookie = sent.headers()["set-cookie"].to_str().unwrap();
            let cookie = cookie.split(';').next().unwrap().to_owned();
            let next = sent.headers()["location"].to_str().unwrap().to_owned();
            let agreed = browser.get(next).send().await.unwrap();
            let back = agreed.headers()["location"].to_str().unwrap().to_owned();
            let last = browser
                .get(back)
                .header("cookie", cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(
                last.status(),
                StatusCode::OK,
                "{}",
                last.text().await.unwrap()
            );
        }
        let text = setup.say(&ann, "guarded", "hi").await;
        assert!(text.starts_with("Hello"), "{text}");
        assert!(setup
            .say(&bob, "guarded", "hi")
            .await
            .contains("Open this link"));
        let world = setup.world.lock().unwrap();
        let sent = world
            .seen
            .iter()
            .rfind(|(name, ..)| name.starts_with("guarded"))
            .unwrap();
        assert_eq!(sent.2["authorization"], format!("Bearer {seen}"));
    }
}

#[tokio::test]
async fn clients_can_keep_old_names_and_send_headers() {
    let agents = json!({"alpha":{"aliases":["Old Name","0b1c"],
        "forward_headers":["x-lang","authorization"]},"beta":{}});
    let setup = start(agents, json!({})).await;
    let key = json!({"allowed_agents":["beta"]});
    let other = setup.key("other", key).await;
    for name in ["alpha", "Old%20Name", "0b1c"] {
        let headers = [("x-lang", "fr"), ("x-other", "no")];
        let (_, answer) = send(&setup.gateway.url, "app-key", name, "hi", &headers).await;
        assert_eq!(words_of(&answer), "Hello from alpha");
        let (status, answer) = send(&setup.gateway.url, &other, name, "hi", &[]).await;
        assert_eq!(answer["id"], 7, "{status} {answer}");
        assert!(answer["error"].is_object(), "{answer}");
    }
    let own = [("x-a2a-alpha-authorization", "Bearer theirs")];
    send(&setup.gateway.url, "app-key", "alpha", "hi", &own).await;
    let world = setup.world.lock().unwrap();
    for (.., headers) in &world.seen[..3] {
        assert_eq!(headers["x-lang"], "fr");
        // The client's key for the gateway stays here.
        assert!(headers.get("authorization").is_none() && headers.get("x-other").is_none());
    }
    assert_eq!(world.seen[3].2["authorization"], "Bearer theirs");
}

#[tokio::test]
async fn chat_clients_can_talk_to_agents() {
    let setup = start(json!({"alpha":{"call_price_micros":30}}), json!({})).await;
    let answer = setup.gateway.chat("a2a/alpha").await;
    assert_eq!(answer.status(), StatusCode::OK);
    let answer: Value = answer.json().await.unwrap();
    let text = &answer["choices"][0]["message"]["content"];
    assert_eq!(text, "Hello from alpha", "{answer}");
    assert_eq!(setup.spent("app").await, 30);
    let none = setup.key("none", json!({})).await;
    let body = json!({"model":"a2a/alpha","messages":[{"role":"user","content":"hi"}]});
    let asked = setup
        .gateway
        .client
        .post(format!("{}/v1/chat/completions", setup.gateway.url));
    let asked = asked.bearer_auth(none).json(&body).send().await.unwrap();
    assert!(asked.status().is_client_error(), "{}", asked.status());
}

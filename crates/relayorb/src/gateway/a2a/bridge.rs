//! Agents as models: `"model": "a2a/<agent>"` in a chat completion sends the conversation to the
//! agent, for programs that only know models.

use std::{sync::Arc, time::Duration};

use axum::{
    http::{HeaderMap, StatusCode},
    response::{sse::Event, sse::KeepAlive, IntoResponse, Response, Sse},
    Json,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, StreamExt};

use super::{
    calls::{Flow, Visit},
    settings::find,
    upstream::DEFAULT_SILENCE,
    wire::{self, Problem, Tally},
};
use crate::{
    gateway::{
        config::Api,
        http::{error, internal, unauthorized, with_request_id, Gateway},
        ledger::AGENT_PREFIX,
    },
    store::now_ms,
};

/// The agent that a request's `model` names.
pub fn named(body: &[u8]) -> Option<(String, Value)> {
    // Most requests are for models, and reading them twice would take time. Some programs write
    // a slash as `\/`, and letters can be written as numbers.
    let start = |part: &[u8]| matches!(part, b"\"a2a/" | b"\"a2a\\");
    if !body.windows(5).any(start) {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let name = value["model"].as_str()?.strip_prefix(AGENT_PREFIX)?;
    Some((name.to_owned(), value))
}

fn parts(content: &Value) -> Vec<Value> {
    let Some(items) = content.as_array() else {
        let text = content.as_str().unwrap_or_default();
        return vec![json!({"text":text})];
    };
    let each = items.iter().filter_map(|item| {
        let url = item["image_url"]["url"].as_str();
        if let Some(url) = url {
            let inline = url
                .strip_prefix("data:")
                .and_then(|it| it.split_once(";base64,"));
            return Some(match inline {
                Some((kind, data)) => json!({"raw":data,"mediaType":kind}),
                None => json!({"url":url,"mediaType":"image/*"}),
            });
        }
        Some(json!({"text":item["text"].as_str()?}))
    });
    each.collect()
}

/// The conversation as one message. An agent has its own instructions and keeps nothing of
/// earlier requests, so it gets all that was said.
fn message(value: &Value) -> Option<Value> {
    let all = value["messages"].as_array()?;
    let last = all.iter().rposition(|message| message["role"] == "user")?;
    let mut said = parts(&all[last]["content"]);
    let mut before = String::new();
    for message in &all[..last] {
        let who = match message["role"].as_str() {
            Some("system" | "developer") => "Instructions",
            Some("assistant") => "Assistant",
            Some("tool") => "Tool",
            _ => "User",
        };
        let text = wire::text(&json!({"parts":parts(&message["content"])}));
        if !text.is_empty() {
            before += &format!("{who}: {text}\n\n");
        }
    }
    if !before.is_empty() {
        before.insert_str(0, "The conversation so far:\n\n");
        before += "The user's new message:";
        said.insert(0, json!({"text":before}));
    }
    said.retain(|part| part["text"] != "");
    (!said.is_empty()).then(|| {
        json!({"message":{"messageId":uuid::Uuid::new_v4().to_string(),"role":"ROLE_USER",
            "parts":said}})
    })
}

fn refuse(problem: &Problem) -> Response {
    let code = problem.refusal.map_or("agent_failed", |(code, _)| code);
    let status = match problem.refusal {
        Some((_, status)) => status,
        None => StatusCode::BAD_GATEWAY,
    };
    error(Api::Chat, status, code, &problem.message)
}

fn failure(whole: &Value) -> Option<Problem> {
    let state = wire::state_of(whole)?;
    let ended = match state.as_str() {
        "TASK_STATE_FAILED" => "failed",
        "TASK_STATE_REJECTED" => "refused to do this",
        "TASK_STATE_CANCELED" => "was stopped",
        _ => return None,
    };
    let why = wire::answer_text(whole);
    let status = StatusCode::BAD_GATEWAY;
    let message = match why.is_empty() {
        true => format!("The agent {ended}."),
        false => format!("The agent {ended}: {why}"),
    };
    Some(Problem::refused("agent_failed", status, message))
}

pub async fn complete(
    state: Arc<Gateway>,
    headers: HeaderMap,
    name: String,
    value: Value,
) -> Response {
    let caller = match state.app(&headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return unauthorized(Api::Chat),
        Err(_) => return internal(Api::Chat),
    };
    let found = find(&state.config().agents, &name);
    let found = found.filter(|(name, agent)| agent.is_open_to(name, &caller.agents));
    let Some((name, agent)) = found else {
        super::serve::denied(&state, &caller, &name);
        let name: String = name.chars().take(64).collect();
        let message = format!("This key can't use an agent named {name}.");
        return error(Api::Chat, StatusCode::NOT_FOUND, "unknown_agent", &message);
    };
    let Some(params) = message(&value) else {
        let message = "messages needs a message from the user.";
        return error(
            Api::Chat,
            StatusCode::BAD_REQUEST,
            "invalid_request",
            message,
        );
    };
    let streams = value["stream"] == true;
    let wants_usage = value["stream_options"]["include_usage"] == true;
    let input = wire::text_bytes(&params["message"]);
    let visit = Visit::new(state, caller, headers, name.clone(), agent);
    let flow = match visit.clone().send(params, true).await {
        Ok(flow) => flow,
        Err(problem) => return refuse(&problem),
    };
    let id = flow.id.clone().unwrap_or_default();
    let model = format!("{AGENT_PREFIX}{name}");
    let (send, receive) = mpsc::channel(32);
    tokio::spawn(write(visit, flow, send, streams));
    let mut texts = ReceiverStream::new(receive);
    let base = json!({"id":format!("chatcmpl-{id}"),"created":now_ms() / 1_000,"model":model});
    let usage = move |output: usize| {
        let (input, output) = (input.div_ceil(4), output.div_ceil(4));
        json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":input + output})
    };
    if !streams {
        let mut whole = String::new();
        while let Some(piece) = texts.next().await {
            match piece {
                Ok(text) => whole += &text,
                Err(problem) => return with_request_id(refuse(&problem), &id),
            }
        }
        let mut answer = base;
        answer["object"] = "chat.completion".into();
        answer["usage"] = usage(whole.len());
        answer["choices"] = json!([{"index":0,"finish_reason":"stop",
            "message":{"role":"assistant","content":whole}}]);
        return with_request_id(Json(answer).into_response(), &id);
    }
    let (out, events) = mpsc::channel(32);
    tokio::spawn(async move {
        let chunk = |delta: Value, end: Value| {
            let mut chunk = base.clone();
            chunk["object"] = "chat.completion.chunk".into();
            chunk["choices"] = json!([{"index":0,"delta":delta,"finish_reason":end}]);
            chunk.to_string()
        };
        let give = |text: String| {
            out.send(Ok::<_, std::convert::Infallible>(
                Event::default().data(text),
            ))
        };
        let _ = give(chunk(json!({"role":"assistant","content":""}), Value::Null)).await;
        let mut written = 0;
        while let Some(piece) = texts.next().await {
            match piece {
                Ok(text) => {
                    written += text.len();
                    let _ = give(chunk(json!({"content":text}), Value::Null)).await;
                }
                Err(problem) => {
                    let code = problem.refusal.map_or("agent_failed", |(code, _)| code);
                    let error = json!({"error":{"code":code,"type":code,
                        "message":problem.message}});
                    let _ = give(error.to_string()).await;
                    return;
                }
            }
        }
        let _ = give(chunk(json!({}), "stop".into())).await;
        if wants_usage {
            let mut last = base.clone();
            last["object"] = "chat.completion.chunk".into();
            last["choices"] = json!([]);
            last["usage"] = usage(written);
            let _ = give(last.to_string()).await;
        }
        let _ = give("[DONE]".to_owned()).await;
    });
    let alive = KeepAlive::new().interval(Duration::from_secs(15));
    let response = Sse::new(ReceiverStream::new(events))
        .keep_alive(alive)
        .into_response();
    with_request_id(response, &id)
}

/// What of an agent's answer a client has already.
#[derive(Default)]
struct Told {
    /// The text of each artifact so far, without line breaks.
    artifacts: std::collections::BTreeMap<String, String>,
    last: Option<String>,
    question: Option<String>,
}

impl Told {
    /// Notes a text that goes out, and puts a line break before it if it begins something new.
    fn say(&mut self, id: &str, text: &str) -> String {
        let is_new = self.last.as_deref().is_some_and(|last| last != id);
        self.last = Some(id.to_owned());
        let known = self.artifacts.entry(id.to_owned()).or_default();
        known.extend(text.chars().filter(|c| *c != '\n'));
        match is_new {
            true => format!("\n{text}"),
            false => text.to_owned(),
        }
    }

    /// Notes that the agent writes an artifact anew.
    fn replace(&mut self, id: &str) {
        if self.artifacts.remove(id).is_some() {
            self.last = Some(String::new());
        }
    }

    /// What of a whole artifact is still missing.
    fn rest(&self, id: &str, whole: &str) -> String {
        let Some(known) = self.artifacts.get(id) else {
            return whole.to_owned();
        };
        let mut known = known.chars().peekable();
        let mut at = 0;
        for (place, c) in whole.char_indices() {
            if known.peek().is_none() {
                break;
            }
            // What went out can't be taken back, so a text that has changed isn't sent again.
            if c != '\n' && known.next() != Some(c) {
                return String::new();
            }
            at = place + c.len_utf8();
        }
        whole[at..].to_owned()
    }

    /// The texts that a whole answer adds.
    fn add(&mut self, whole: &Value) -> Vec<String> {
        let mut new = Vec::new();
        if whole["message"].is_object() {
            let text = wire::text(&whole["message"]);
            return vec![self.say("message", &text)];
        }
        let task = &whole["task"];
        for artifact in task["artifacts"].as_array().into_iter().flatten() {
            let id = artifact["artifactId"].to_string();
            let rest = self.rest(&id, &wire::text(artifact));
            if !rest.is_empty() {
                new.push(self.say(&id, &rest));
            }
        }
        // A question comes after what the agent found out. Of an agent that is done, its last
        // words only matter if it has made nothing.
        let asks = wire::state_of(whole).is_some_and(|state| !wire::is_final(&state));
        let words = wire::text(&task["status"]["message"]);
        let is_said = self.question.as_ref() == Some(&words);
        if !words.is_empty() && !is_said && (asks || self.last.is_none()) {
            self.question = Some(words.clone());
            new.push(self.say("status", &words));
        }
        new
    }
}

/// Turns the events of an agent into the text that a model would write.
async fn write(
    visit: Visit,
    mut flow: Flow,
    out: mpsc::Sender<Result<String, Problem>>,
    streams: bool,
) {
    let mut tally = Tally::default();
    let mut told = Told::default();
    while let Some(answer) = tokio::select! {
        answer = flow.events.recv() => answer,
        () = out.closed() => return,
    } {
        let event = match answer {
            Ok(event) => event,
            Err(problem) => {
                let _ = out.send(Err(problem)).await;
                return;
            }
        };
        tally.add(&event);
        if !streams {
            // The agent can still replace what it wrote, so this takes it all from the end.
            continue;
        }
        let artifact = &event["artifactUpdate"]["artifact"];
        let text = wire::text(artifact);
        if !text.is_empty() {
            let id = artifact["artifactId"].to_string();
            if event["artifactUpdate"]["append"] != true {
                told.replace(&id);
            }
            let text = told.say(&id, &text);
            let _ = out.send(Ok(text)).await;
        }
    }
    // Some agents answer at once and go on. A model doesn't, so this waits for the end.
    let limit = visit.agent.timeout_seconds.unwrap_or(DEFAULT_SILENCE);
    let end = tokio::time::Instant::now() + Duration::from_secs(limit.into());
    while let Some(state) = wire::state_of(&tally.whole).filter(|state| !wire::pauses(state)) {
        if out.is_closed() {
            return;
        }
        if tokio::time::Instant::now() > end {
            let message = format!("The agent {} still has the state {state}.", visit.name);
            let status = StatusCode::GATEWAY_TIMEOUT;
            let _ = out
                .send(Err(Problem::refused("agent_timeout", status, message)))
                .await;
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let id = tally.whole["task"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let read = async {
            let task = visit.task(&id).await?;
            visit.read(&task, json!({})).await
        };
        match read.await {
            Ok(now) => tally.whole = json!({"task":now}),
            Err(problem) => {
                let _ = out.send(Err(problem)).await;
                return;
            }
        }
    }
    if let Some(problem) = failure(&tally.whole) {
        let _ = out.send(Err(problem)).await;
        return;
    }
    for text in told.add(&tally.whole) {
        let _ = out.send(Ok(text)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversation_becomes_one_message() {
        let (name, value) = named(
            br#"{"model":"a2a/helper","messages":[{"role":"system","content":"Be brief."},
                {"role":"user","content":"Hi"},{"role":"assistant","content":"Hello"},
                {"role":"user","content":[{"type":"text","text":"What is this?"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,aGk="}}]}]}"#,
        )
        .unwrap();
        assert_eq!(name, "helper");
        let said = message(&value).unwrap();
        let parts = said["message"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        let before = parts[0]["text"].as_str().unwrap();
        assert!(before.contains("Instructions: Be brief.") && before.contains("Assistant: Hello"));
        assert_eq!(parts[1]["text"], "What is this?");
        assert_eq!(parts[2], json!({"raw":"aGk=","mediaType":"image/png"}));
        assert!(named(br#"{"model":"a2a\/helper","messages":[]}"#).is_some());
        assert!(named(br#"{"model":"gpt","messages":[{"content":"\"a2a/x"}]}"#).is_none());
    }

    #[test]
    fn nothing_is_written_twice_or_left_out() {
        let mut told = Told::default();
        assert_eq!(told.say("\"a\"", "Part one"), "Part one");
        let task = |state: &str, words: &str| {
            json!({"task":{"status":{"state":state,"message":{"parts":[{"text":words}]}},
                "artifacts":[{"artifactId":"a","parts":[{"text":"Part"},{"text":" one"},
                    {"text":"Part two"}]},{"artifactId":"b","parts":[{"text":"More"}]}]}})
        };
        let new = told.add(&task("TASK_STATE_INPUT_REQUIRED", "Which one?"));
        assert_eq!(new.concat(), "\nPart two\nMore\nWhich one?");
        let new = told.add(&task("TASK_STATE_COMPLETED", "Done"));
        assert_eq!(new.concat(), "");
    }
}

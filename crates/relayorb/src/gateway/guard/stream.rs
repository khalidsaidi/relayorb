//! Checks an answer while it arrives.
//!
//! Text goes on as soon as nothing at its end could still become a match, which is usually one
//! word later. Where a service has to agree, it goes on sentence by sentence. The arguments of a
//! tool call wait until they are complete, because nobody can run a part of a call.

use std::{collections::HashMap, sync::Arc};

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::{
    walk::{self, By, Place, Spot},
    Action, Guard, Stop,
};
use crate::gateway::{config::Api, gemini};

/// How much text a service gets to see at once, in bytes.
const SEGMENT: usize = 300;
const LONGEST_SEGMENT: usize = 1_200;
/// How much of what came before it gets with that.
const BEFORE: usize = 4_000;

/// One text that arrives in pieces.
struct Channel {
    place: Place,
    /// Set for the arguments of a tool call, with the tool's name.
    call: Option<String>,
    /// All that the model wrote so far.
    raw: String,
    /// How much of it the patterns are done with.
    settled: usize,
    /// All that the client got.
    sent: String,
    /// The end of that as services see it, without what was hidden.
    seen: String,
    /// What waits for a service.
    waiting: String,
    /// An event that carries more of this text.
    template: Value,
    /// Where the text is in the event.
    field: Field,
    /// The parts of an artifact whose text isn't sent yet, or not all of it.
    owed: Vec<Owed>,
}

/// A part of an artifact, and how much of its text is still to be sent.
#[derive(Debug)]
struct Owed {
    part: Value,
    left: usize,
    has_begun: bool,
}

impl Owed {
    fn new(part: Value, left: usize) -> Self {
        Self {
            part,
            left,
            has_begun: false,
        }
    }

    /// The part with this much of its text. What isn't about the text goes with the first.
    fn take(&mut self, text: &str) -> Value {
        let mut part = self.part.clone();
        part["text"] = json!(text);
        self.has_begun = true;
        if let Some(fields) = self.part.as_object_mut() {
            fields
                .retain(|name, _| ["text", "metadata", "filename", "mediaType"].contains(&&**name));
        }
        part
    }
}

/// Adds parts to those that go on now. The first may continue the last one there.
fn add_parts(all: &mut Vec<Value>, parts: Vec<Value>, is_same: bool) {
    for (at, part) in parts.into_iter().enumerate() {
        match all.last_mut() {
            Some(last) if at == 0 && is_same && last["text"].is_string() => {
                let own = last["text"].as_str().unwrap_or_default().to_owned();
                last["text"] = json!(own + part["text"].as_str().unwrap_or_default());
            }
            _ => all.push(part),
        }
    }
}

#[derive(Clone, Debug)]
enum Field {
    /// A field of a chat completion's delta.
    Chat(&'static str),
    /// The arguments of a tool call, which has its own form for free text.
    ChatCall(&'static str, &'static str),
    /// The arguments of a function call as the first models with tools wrote them.
    ChatFunction,
    /// A part of a candidate of Google's, which may be a thought.
    Part(bool),
    /// The field `delta` itself, or one inside it.
    Delta,
    Inside(&'static str),
    /// A part of what an agent makes.
    Artifact,
}

impl Channel {
    /// How much of the text is held.
    fn held(&self) -> usize {
        self.raw.len() - self.settled + self.waiting.len()
    }

    /// The parts that this text belongs to, if so much stays behind.
    fn parts(&mut self, ready: &str, held: usize) -> Vec<Value> {
        let all: usize = self.owed.iter().map(|owed| owed.left).sum();
        let begin = self.raw.len().saturating_sub(all);
        let is_unchanged = self
            .raw
            .get(begin..)
            .is_some_and(|raw| raw.starts_with(ready));
        let mut parts = Vec::new();
        // What was changed can come from several parts, and goes with the first.
        let mut text = ready;
        let mut gone = match is_unchanged {
            true => ready.len(),
            false => all.saturating_sub(held),
        };
        while let Some(owed) = self.owed.first_mut() {
            let size = owed.left.min(gone);
            let own = match is_unchanged {
                true => text.split_at(size).0,
                false => text,
            };
            text = &text[own.len()..];
            let is_done = size == owed.left;
            if !own.is_empty() || (is_done && !owed.has_begun && has_more(&owed.part)) {
                parts.push(owed.take(own));
            }
            gone -= size;
            owed.left -= size;
            if !is_done {
                break;
            }
            self.owed.remove(0);
        }
        if !text.is_empty() {
            parts.push(json!({"text":text}));
        }
        parts
    }

    fn event(&self, text: String) -> Value {
        let mut event = self.template.clone();
        match self.field {
            Field::Chat(name) => event["choices"][0]["delta"] = json!({name:text}),
            Field::ChatCall(kind, name) => {
                let index = event["choices"][0]["delta"]["tool_calls"][0]["index"].take();
                event["choices"][0]["delta"] =
                    json!({"tool_calls":[{"index":index,kind:{name:text}}]});
            }
            Field::ChatFunction => {
                event["choices"][0]["delta"] = json!({"function_call":{"arguments":text}});
            }
            Field::Part(is_thought) => {
                let mut part = json!({"text":text});
                if is_thought {
                    part["thought"] = json!(true);
                }
                event["candidates"][0]["content"]["parts"] = json!([part]);
            }
            Field::Delta => event["delta"] = json!(text),
            Field::Inside(name) => event["delta"][name] = json!(text),
            Field::Artifact => {
                event["artifactUpdate"]["artifact"]["parts"][0]["text"] = json!(text);
            }
        }
        event
    }
}

/// What to send on, and why the stream has to end, if it has to.
pub type Checked = (Vec<String>, Option<Stop>);

pub struct Stream {
    guard: Arc<Guard>,
    api: Api,
    channels: Vec<(String, Channel)>,
    /// Text files in the artifacts of an agent that may have more to come.
    files: Vec<OpenFile>,
    /// Complete texts, as the model wrote them and as the client got them.
    finished: HashMap<String, String>,
    /// The number of the last event, for APIs that number them.
    number: Option<u64>,
    holds_calls: bool,
    checks: bool,
    /// The answer as the Responses API described it when it began.
    began: Value,
}

impl Stream {
    pub fn new(guard: Arc<Guard>, api: Api) -> Self {
        Self {
            api,
            channels: Vec::new(),
            files: Vec::new(),
            finished: HashMap::new(),
            number: None,
            began: json!({}),
            holds_calls: guard.has_hidden()
                || guard.has_tool_rules()
                || guard.rails.iter().any(|rail| rail.checks(Place::ToolCalls)),
            checks: guard.checks_answers(),
            guard,
        }
    }

    /// Takes in events and gives back those that may go to the client.
    pub async fn step(&mut self, events: Vec<String>) -> Checked {
        let mut out = Vec::new();
        for event in events {
            let stop = match serde_json::from_str::<Value>(&event) {
                Ok(value) if value.is_object() => self.event(value, &mut out).await.err(),
                // Such as the [DONE] at the end.
                _ => {
                    let stop = self.finish(|_| true, &mut out).await.err();
                    if stop.is_none() {
                        out.push(Out::Text(event));
                    }
                    stop
                }
            };
            if stop.is_some() {
                return (self.write(out), stop);
            }
        }
        (self.write(out), None)
    }

    /// What was still held when the stream broke off.
    pub async fn rest(&mut self) -> Checked {
        let mut out = Vec::new();
        let stop = self
            .finish(|channel| channel.call.is_none(), &mut out)
            .await
            .err();
        (self.write(out), stop)
    }

    /// The event that ends an answer which isn't allowed.
    pub fn refusal(&mut self, stop: &Stop) -> String {
        let (code, message) = (stop.code, &stop.message);
        match self.api {
            Api::Messages => json!({"type":"error",
                "error":{"type":"invalid_request_error","code":code,"message":message}})
            .to_string(),
            Api::Responses => {
                let mut response = self.began.take();
                response["status"] = json!("failed");
                response["error"] = json!({"code":code,"message":message});
                let number = self.number.map_or(0, |last| last + 1);
                json!({"type":"response.failed","sequence_number":number,"response":response})
                    .to_string()
            }
            Api::Gemini => gemini::error_body(StatusCode::BAD_REQUEST, code, message).to_string(),
            _ => json!({"error":{"code":code,"type":code,"message":message}}).to_string(),
        }
    }

    fn write(&mut self, out: Vec<Out>) -> Vec<String> {
        let (number, texts) = (&mut self.number, self.api == Api::Completions);
        out.into_iter()
            .map(|out| match out {
                Out::Text(text) => text,
                Out::Event(mut event) => {
                    if let Some(given) = event["sequence_number"].as_u64() {
                        // Events were added and left out, and clients expect no gaps.
                        let next = number.map_or(given, |last| last + 1);
                        *number = Some(next);
                        event["sequence_number"] = json!(next);
                    }
                    if texts {
                        as_texts(&mut event);
                    }
                    event.to_string()
                }
            })
            .collect()
    }

    async fn event(&mut self, mut event: Value, out: &mut Vec<Out>) -> Result<(), Stop> {
        if self.checks {
            walk::drop_logprobs(&mut event);
        }
        if self.api == Api::Completions {
            let choices = event["choices"].as_array_mut();
            for choice in choices.into_iter().flatten() {
                choice["delta"] = json!({"content":choice["text"].take()});
            }
        }
        if event["candidates"].is_array() {
            return self.candidates(event, out).await;
        }
        if event["choices"].is_array() {
            return self.chat(event, out).await;
        }
        match self.api {
            Api::Messages => self.messages(event, out).await,
            Api::Agent => self.agent(event, out).await,
            _ => self.typed(event, out).await,
        }
    }

    /// The events of chat completions.
    async fn chat(&mut self, mut event: Value, out: &mut Vec<Out>) -> Result<(), Stop> {
        const TEXTS: [&str; 4] = ["reasoning_content", "reasoning", "content", "refusal"];
        let choices = match event["choices"].take() {
            Value::Array(choices) => choices,
            _ => Vec::new(),
        };
        if choices.is_empty() {
            event["choices"] = json!([]);
            out.push(Out::Event(event));
            return Ok(());
        }
        let count = choices.len();
        let mut kept = Vec::new();
        for mut choice in choices {
            let index = choice["index"].as_u64().unwrap_or(0);
            let mut template = event.clone();
            if let Some(fields) = template.as_object_mut() {
                fields.shift_remove("usage");
            }
            let own = format!("{index}.");
            let mut was_text = false;
            // What follows a text ends it, so its own part has to go first.
            let written = TEXTS.iter().filter(|name| {
                let text = choice["delta"][**name].as_str();
                text.is_some_and(|text| !text.is_empty())
            });
            let goes_alone = written.count() > 1
                || !choice["finish_reason"].is_null()
                || !choice["delta"]["tool_calls"].is_null()
                || !choice["delta"]["function_call"].is_null();
            for name in TEXTS {
                let Some(text) = choice["delta"][name].as_str().map(str::to_owned) else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                was_text = true;
                let key = format!("{own}{name}");
                // One text ends where the next one begins.
                self.finish_others(&own, &key, out).await?;
                template["choices"] = json!([{"index":index,"delta":{},"finish_reason":null}]);
                let passed = self
                    .more(&key, &text, || {
                        (Place::Answers, None, template.clone(), Field::Chat(name))
                    })
                    .await?;
                if goes_alone && !passed.is_empty() {
                    let mut delta = json!({});
                    if let Some(fields) = choice["delta"].as_object_mut() {
                        if let Some(role) = fields.shift_remove("role") {
                            delta["role"] = role;
                        }
                    }
                    delta[name] = json!(passed);
                    template["choices"][0]["delta"] = delta;
                    out.push(Out::Event(template.clone()));
                    choice["delta"][name] = json!("");
                } else {
                    choice["delta"][name] = json!(passed);
                }
            }
            let mut has_calls = false;
            let calls = choice
                .pointer_mut("/delta/tool_calls")
                .and_then(Value::as_array_mut);
            let calls = calls.into_iter().flatten();
            let mut held = Vec::new();
            for call in calls {
                has_calls = true;
                let place = call["index"].as_u64().unwrap_or(0);
                let (kind, field) = match call["custom"].is_object() {
                    true => ("custom", "input"),
                    false => ("function", "arguments"),
                };
                let name = call[kind]["name"].as_str().map(str::to_owned);
                if let Some(name) = name.as_deref().filter(|name| !name.is_empty()) {
                    self.guard.tool(name)?;
                }
                if !self.holds_calls {
                    continue;
                }
                let text = match call.get_mut(kind).and_then(|call| call.get_mut(field)) {
                    Some(Value::String(text)) => std::mem::take(text),
                    _ => String::new(),
                };
                let field = Field::ChatCall(kind, field);
                held.push((format!("{own}call.{place}"), place, name, text, field));
            }
            if let Some(Value::Object(call)) = choice["delta"].get_mut("function_call") {
                has_calls = true;
                let name = call.get("name").and_then(Value::as_str).map(str::to_owned);
                if let Some(name) = name.as_deref().filter(|name| !name.is_empty()) {
                    self.guard.tool(name)?;
                }
                if self.holds_calls {
                    let text = match call.get_mut("arguments") {
                        Some(Value::String(text)) => std::mem::take(text),
                        _ => String::new(),
                    };
                    held.push((format!("{own}call"), 0, name, text, Field::ChatFunction));
                }
            }
            for (key, place, name, text, field) in held {
                self.finish_others(&own, &key, out).await?;
                template["choices"] = json!([{"index":index,
                    "delta":{"tool_calls":[{"index":place}]},"finish_reason":null}]);
                self.hold(&key, name, &text, &template, field);
            }
            if !choice["delta"]["reasoning_details"].is_null() && self.checks {
                // They repeat the reasoning in pieces that can't be checked on their own.
                if let Some(delta) = choice["delta"].as_object_mut() {
                    delta.shift_remove("reasoning_details");
                }
            }
            if !choice["finish_reason"].is_null() {
                let ends = |(key, _): &(String, Channel)| key.starts_with(&own);
                self.finish_where(ends, out).await?;
            }
            let delta = &choice["delta"];
            let is_silent = was_text
                && !has_calls
                && choice["finish_reason"].is_null()
                && delta["role"].is_null()
                && TEXTS
                    .iter()
                    .all(|name| delta[*name].as_str().is_none_or(str::is_empty));
            if !is_silent {
                kept.push(choice);
            }
        }
        if !kept.is_empty() || !event["usage"].is_null() || count == 0 {
            event["choices"] = Value::Array(kept);
            out.push(Out::Event(event));
        }
        Ok(())
    }

    /// The events of Google's API, where tool calls arrive whole.
    async fn candidates(&mut self, mut event: Value, out: &mut Vec<Out>) -> Result<(), Stop> {
        let candidates = match event["candidates"].take() {
            Value::Array(candidates) => candidates,
            _ => Vec::new(),
        };
        let mut kept = Vec::new();
        for mut candidate in candidates {
            let index = candidate["index"].as_u64().unwrap_or(0);
            let own = format!("{index}.");
            let mut template = event.clone();
            if let Some(fields) = template.as_object_mut() {
                fields.shift_remove("usageMetadata");
            }
            template["candidates"] = json!([{"content":{"role":"model","parts":[]},"index":index}]);
            let parts = match candidate.pointer_mut("/content/parts") {
                Some(Value::Array(parts)) => std::mem::take(parts),
                _ => Vec::new(),
            };
            let was_empty = parts.is_empty();
            let mut passed = Vec::new();
            for mut part in parts {
                let text = part["text"].as_str().unwrap_or_default().to_owned();
                if !text.is_empty() {
                    let is_thought = part["thought"] == true;
                    let key = format!("{own}{is_thought}");
                    self.finish_parts(&own, &key, &mut passed).await?;
                    let ready = self
                        .more(&key, &text, || {
                            let field = Field::Part(is_thought);
                            (Place::Answers, None, template.clone(), field)
                        })
                        .await?;
                    part["text"] = json!(ready);
                    if ready.is_empty() && part["thoughtSignature"].is_null() {
                        continue;
                    }
                } else if !part["functionCall"].is_null() {
                    self.finish_parts(&own, "", &mut passed).await?;
                    self.guard.calls(&part)?;
                    let mut whole = json!({"candidates":[{"content":{"parts":[part]}}]});
                    self.whole(&mut whole).await?;
                    part = whole["candidates"][0]["content"]["parts"][0].take();
                }
                passed.push(part);
            }
            if !candidate["finishReason"].is_null() {
                self.finish_parts(&own, "", &mut passed).await?;
                // The last event often has an empty text, which would now be in front.
                if passed.len() > 1 {
                    passed.retain(|part| part["text"] != "" || !part["thoughtSignature"].is_null());
                }
            }
            if was_empty || !passed.is_empty() || !candidate["finishReason"].is_null() {
                if !was_empty || !passed.is_empty() {
                    if candidate["content"]["role"].is_null() {
                        candidate["content"] = json!({"role":"model"});
                    }
                    candidate["content"]["parts"] = Value::Array(passed);
                }
                kept.push(candidate);
            }
        }
        if !kept.is_empty() || !event["usageMetadata"].is_null() {
            event["candidates"] = Value::Array(kept);
            out.push(Out::Event(event));
        }
        Ok(())
    }

    /// The events of an agent. The text of an artifact can arrive in pieces, and all else is whole.
    async fn agent(&mut self, mut event: Value, out: &mut Vec<Out>) -> Result<(), Stop> {
        if event
            .pointer("/artifactUpdate/artifact")
            .is_none_or(|it| !it.is_object())
        {
            if crate::gateway::a2a::wire::state_of(&event)
                .is_none_or(|state| crate::gateway::a2a::wire::pauses(&state))
            {
                self.finish(|_| true, out).await?;
            }
            if super::is_unfinished(&event) {
                return self.agent_task(event, out).await;
            }
            self.guard.agent_answer(&mut event).await?;
            out.push(Out::Event(event));
            return Ok(());
        }
        let update = &event["artifactUpdate"];
        let key = update["artifact"]["artifactId"].to_string();
        let is_known = self.channels.iter().any(|(own, _)| *own == key)
            || self.files.iter().any(|file| file.key == key);
        let is_first = update["append"] != true;
        if is_first && is_known {
            // This replaces the artifact, with what was still held of it.
            self.files.retain(|file| file.key != key);
            self.channels.retain(|(own, _)| *own != key);
        }
        let is_last = event["artifactUpdate"]["lastChunk"] == true;
        let parts = match event["artifactUpdate"]["artifact"]["parts"].take() {
            Value::Array(parts) => parts,
            _ => Vec::new(),
        };
        // What else it has, such as its name, comes with the first piece.
        self.guard.agent_answer(&mut event).await?;
        let mut template = event.clone();
        if let Some(update) = template["artifactUpdate"].as_object_mut() {
            update.insert("append".into(), json!(true));
            update.shift_remove("lastChunk");
            update.shift_remove("metadata");
        }
        template["artifactUpdate"]["artifact"] =
            json!({"artifactId":event["artifactUpdate"]["artifact"]["artifactId"]});
        let mut passed: Vec<Value> = Vec::new();
        // The event that would have begun the artifact, if it was held.
        let mut starts = None;
        for mut part in parts {
            let bytes = walk::bytes_of_file(&part).filter(|_| self.holds_files());
            if let Some(bytes) = bytes {
                let more = self
                    .files
                    .iter()
                    .position(|file| file.key == key && walk::continues(&file.first, &part));
                if let Some(at) = more {
                    let file = &mut self.files[at];
                    if file.is_text && file.takes(&bytes) {
                        file.pieces.push(part);
                        continue;
                    }
                    if !file.is_text || file.is_one {
                        // It isn't text, even if some pieces of it look like it.
                        file.is_text = false;
                        let pieces = std::mem::take(&mut file.pieces);
                        starts = starts.or(file.start.take());
                        for mut piece in pieces.into_iter().chain([part]) {
                            let raw = piece["raw"].take();
                            let mut piece = self.checked_parts(vec![piece]).await?;
                            piece[0]["raw"] = raw;
                            passed.append(&mut piece);
                        }
                        continue;
                    }
                }
                starts = starts.or(self.finish_artifact(&key, &mut passed).await?);
                let mut file = OpenFile::new(key.clone(), template.clone(), part.clone());
                if file.takes(&bytes) {
                    file.pieces.push(part);
                    self.files.push(file);
                } else {
                    passed.append(&mut self.checked_parts(vec![part.clone()]).await?);
                    if file.is_one {
                        file.is_text = false;
                        self.files.push(file);
                    }
                }
                continue;
            }
            if let Some(text) = part["text"].as_str().map(str::to_owned) {
                if self.files.iter().any(|file| file.key == key) {
                    starts = starts.or(self.finish_artifact(&key, &mut passed).await?);
                }
                let mut template = template.clone();
                part["text"] = json!("");
                if part.as_object().is_some_and(|fields| fields.len() > 1) {
                    part = self.checked_parts(vec![part]).await?.remove(0);
                }
                template["artifactUpdate"]["artifact"]["parts"] = json!([{"text":""}]);
                let new = || (Place::Answers, None, template, Field::Artifact);
                self.channel(&key, new)
                    .owed
                    .push(Owed::new(part, text.len()));
                let ready = self.more(&key, &text, || unreachable!()).await?;
                if let Some((_, channel)) = self.channels.iter_mut().find(|(own, _)| *own == key) {
                    let is_same = channel.owed.first().is_some_and(|owed| owed.has_begun);
                    let parts = channel.parts(&ready, channel.held());
                    add_parts(&mut passed, parts, is_same);
                }
                continue;
            }
            starts = starts.or(self.finish_artifact(&key, &mut passed).await?);
            passed.append(&mut self.checked_parts(vec![part]).await?);
        }
        if is_last {
            starts = starts.or(self.finish_artifact(&key, &mut passed).await?);
        }
        if passed.is_empty() {
            if !is_first && !is_last {
                return Ok(());
            }
            let held = self.files.iter_mut().find(|file| file.key == key);
            if let Some(file) = held.filter(|_| !is_last) {
                file.start = Some(event);
                return Ok(());
            }
            passed.push(json!({"text":""}));
        }
        if let Some(mut start) = starts {
            for name in ["lastChunk", "metadata"] {
                let value = event["artifactUpdate"][name].take();
                if !value.is_null() {
                    start["artifactUpdate"][name] = value;
                }
            }
            event = start;
        }
        event["artifactUpdate"]["artifact"]["parts"] = Value::Array(passed);
        out.push(Out::Event(event));
        Ok(())
    }

    /// A task as it is, whose artifacts may go on in later events.
    async fn agent_task(&mut self, mut event: Value, out: &mut Vec<Out>) -> Result<(), Stop> {
        let holds = self.holds_files();
        walk::without_marks(&mut event);
        if holds && walk::has_broken_files(&event) {
            self.guard.unread("a file that isn't in base64")?;
        }
        if let Some(whole) = walk::joined(&event) {
            event = whole;
        }
        // This has all of these artifacts again.
        for artifact in event["task"]["artifacts"].as_array().into_iter().flatten() {
            let key = artifact["artifactId"].to_string();
            self.files.retain(|file| file.key != key);
            self.channels.retain(|(own, _)| *own != key);
        }
        for (id, mut part) in walk::open_files(&mut event, |_| !holds) {
            let key = id.to_string();
            let template = json!({"artifactUpdate":{"taskId":event["task"]["id"],
                "contextId":event["task"]["contextId"],"append":true,
                "artifact":{"artifactId":id}}});
            let bytes = walk::bytes_of_file(&part).unwrap_or_default();
            let pieces = walk::pieces(&mut part).map(|(pieces, _)| pieces);
            let mut file = OpenFile::new(key, template, part.clone());
            file.takes(&bytes);
            file.pieces = pieces.unwrap_or_else(|| vec![part]);
            self.files.push(file);
        }
        // More can come of the text that an artifact ends in.
        let mut ends = Vec::new();
        let artifacts = event["task"]["artifacts"].as_array_mut();
        for (at, artifact) in artifacts.into_iter().flatten().enumerate() {
            let id = artifact["artifactId"].clone();
            let Some(parts) = artifact["parts"].as_array_mut() else {
                continue;
            };
            if let Some(mut last) = parts.pop_if(|part| part["text"].is_string()) {
                let text = last["text"].as_str().unwrap_or_default().to_owned();
                let pieces = walk::pieces(&mut last).map(|(pieces, _)| pieces);
                ends.push((at, id, text, pieces.unwrap_or_else(|| vec![last])));
            }
        }
        self.guard.agent_event(&mut event).await?;
        for (at, id, text, lasts) in ends {
            let key = id.to_string();
            let template = json!({"artifactUpdate":{"taskId":event["task"]["id"],
                "contextId":event["task"]["contextId"],"append":true,
                "artifact":{"artifactId":id,"parts":[{"text":""}]}}});
            let mut owed = Vec::new();
            for mut last in lasts {
                let size = last["text"].as_str().map_or(0, str::len);
                last["text"] = json!("");
                owed.push(Owed::new(
                    self.checked_parts(vec![last]).await?.remove(0),
                    size,
                ));
            }
            let new = || (Place::Answers, None, template, Field::Artifact);
            self.channel(&key, new).owed = owed;
            let ready_text = self.more(&key, &text, || unreachable!()).await?;
            let channel = self.channels.iter_mut().find(|(own, _)| *own == key);
            let ready = channel.map_or_else(Vec::new, |(_, channel)| {
                channel.parts(&ready_text, channel.held())
            });
            if let Some(parts) = event["task"]["artifacts"][at]["parts"].as_array_mut() {
                parts.extend(ready);
            }
        }
        out.push(Out::Event(event));
        Ok(())
    }

    /// Whether something in a file could be cut in two.
    fn holds_files(&self) -> bool {
        self.guard.follows_answers()
    }

    async fn checked_parts(&self, parts: Vec<Value>) -> Result<Vec<Value>, Stop> {
        let mut whole = json!({"message":{"parts":parts}});
        self.guard.agent_answer(&mut whole).await?;
        match whole["message"]["parts"].take() {
            Value::Array(parts) => Ok(parts),
            _ => Ok(Vec::new()),
        }
    }

    /// Sends the files that were held, of one artifact or of all.
    async fn finish_files(&mut self, key: Option<&str>, out: &mut Vec<Out>) -> Result<(), Stop> {
        let ends = |file: &OpenFile| key.is_none_or(|key| file.key == key);
        while let Some(at) = self.files.iter().position(ends) {
            let file = self.files.remove(at);
            if file.pieces.is_empty() {
                continue;
            }
            let parts = self.checked_parts(file.pieces).await?;
            let mut event = file.start.unwrap_or(file.template);
            event["artifactUpdate"]["artifact"]["parts"] = Value::Array(parts);
            out.push(Out::Event(event));
        }
        Ok(())
    }

    /// Ends the text of an artifact, and adds what was still held of it to these parts. If the
    /// event that begins the artifact was held too, that is returned.
    async fn finish_artifact(
        &mut self,
        key: &str,
        parts: &mut Vec<Value>,
    ) -> Result<Option<Value>, Stop> {
        let channel = self.channels.iter().find(|(own, _)| own == key);
        let owed = channel.and_then(|(_, channel)| channel.owed.first());
        let mut is_same = owed.is_some_and(|owed| owed.has_begun);
        let mut held = Vec::new();
        self.finish_where(|(own, _)| own == key, &mut held).await?;
        self.finish_files(Some(key), &mut held).await?;
        let mut start = None;
        for event in held {
            let Out::Event(mut event) = event else {
                continue;
            };
            let Value::Array(more) = event["artifactUpdate"]["artifact"]["parts"].take() else {
                continue;
            };
            add_parts(parts, more, std::mem::take(&mut is_same));
            if event["artifactUpdate"]["append"] != true {
                start = Some(event);
            }
        }
        Ok(start)
    }

    /// The events of Anthropic's Messages API.
    async fn messages(&mut self, mut event: Value, out: &mut Vec<Out>) -> Result<(), Stop> {
        let index = event["index"].as_u64().unwrap_or(0);
        let key = format!("{index}.");
        match event["type"].as_str().unwrap_or_default() {
            "content_block_start" => {
                let block = &event["content_block"];
                let kind = block["type"].as_str().unwrap_or_default();
                if kind.ends_with("tool_use") {
                    let name = block["name"].as_str().unwrap_or_default().to_owned();
                    self.guard.tool(&name)?;
                    if self.holds_calls {
                        let template = json!({"type":"content_block_delta","index":index,
                            "delta":{"type":"input_json_delta","partial_json":""}});
                        self.hold(
                            &key,
                            Some(name),
                            "",
                            &template,
                            Field::Inside("partial_json"),
                        );
                    }
                } else {
                    self.whole(&mut event).await?;
                }
            }
            "content_block_delta" => {
                let kind = event["delta"]["type"].as_str().unwrap_or_default();
                let name = match kind {
                    "text_delta" => "text",
                    "thinking_delta" => "thinking",
                    "input_json_delta" => "partial_json",
                    "signature_delta" => {
                        self.finish_where(|(own, _)| *own == key, out).await?;
                        out.push(Out::Event(event));
                        return Ok(());
                    }
                    _ => {
                        self.whole(&mut event).await?;
                        out.push(Out::Event(event));
                        return Ok(());
                    }
                };
                let text = event["delta"][name].as_str().unwrap_or_default().to_owned();
                if name == "partial_json" {
                    if self.holds_calls {
                        self.hold(&key, None, &text, &event, Field::Inside(name));
                        // Clients that wait for a long call see that it is still coming.
                        event["delta"][name] = json!("");
                    }
                } else {
                    let passed = self
                        .more(&key, &text, || {
                            (Place::Answers, None, event.clone(), Field::Inside(name))
                        })
                        .await?;
                    if passed.is_empty() && !text.is_empty() {
                        return Ok(());
                    }
                    event["delta"][name] = json!(passed);
                }
            }
            "content_block_stop" => self.finish_where(|(own, _)| *own == key, out).await?,
            "message_start" | "message_delta" | "ping" | "error" => {}
            _ => self.finish(|_| true, out).await?,
        }
        out.push(Out::Event(event));
        Ok(())
    }

    /// Events that say what they are in `type`, as those of the Responses API do.
    async fn typed(&mut self, mut event: Value, out: &mut Vec<Out>) -> Result<(), Stop> {
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        let place = |name: &str| event[name].as_u64().unwrap_or(0);
        let key = format!(
            "{}.{}.{}.{}",
            place("output_index"),
            place("content_index"),
            place("summary_index"),
            kind.rsplit_once('.').map_or("", |(own, _)| own),
        );
        if let Some(text) = event["delta"].as_str().filter(|_| kind.ends_with(".delta")) {
            if kind.contains("audio.delta") {
                out.push(Out::Event(event));
                return Ok(());
            }
            let text = text.to_owned();
            if kind.ends_with("arguments.delta") {
                if self.holds_calls {
                    self.hold(&key, None, &text, &event, Field::Delta);
                    event["delta"] = json!("");
                }
                out.push(Out::Event(event));
                return Ok(());
            }
            let of_call = kind.contains("_call");
            let place = if of_call {
                Place::ToolCalls
            } else {
                Place::Answers
            };
            let passed = self
                .more(&key, &text, || (place, None, event.clone(), Field::Delta))
                .await?;
            if !passed.is_empty() || text.is_empty() {
                event["delta"] = json!(passed);
                out.push(Out::Event(event));
            }
            return Ok(());
        }
        if kind.ends_with(".done") {
            self.finish_where(|(own, _)| *own == key, out).await?;
        }
        if kind == "response.created" {
            self.began = event["response"].clone();
            self.guard.turn_back_all(&mut self.began);
        }
        let item = &event["item"];
        if kind == "response.output_item.added" {
            let of_call = item["type"].as_str().is_some_and(|kind| {
                matches!(kind, "function_call" | "custom_tool_call" | "mcp_call")
            });
            if let Some(name) = item["name"].as_str().filter(|_| of_call) {
                self.guard.tool(name)?;
                let key = format!(
                    "{}.0.0.response.function_call_arguments",
                    event["output_index"]
                );
                if self.holds_calls && item["type"] == "function_call" {
                    let template = json!({"type":"response.function_call_arguments.delta",
                        "item_id":item["id"],"output_index":event["output_index"],"delta":"",
                        "sequence_number":event["sequence_number"]});
                    let name = Some(name.to_owned());
                    self.hold(&key, name, "", &template, Field::Delta);
                }
            }
        }
        let ends = matches!(
            kind.as_str(),
            "response.completed" | "response.incomplete" | "response.failed"
        );
        if ends {
            self.finish(|_| true, out).await?;
        }
        if kind == "response.output_item.done" {
            // Those that were streamed have been checked.
            let given = item["arguments"].as_str().or(item["input"].as_str());
            let is_new = given.is_some_and(|given| !self.finished.contains_key(given));
            if let Some(name) = item["name"].as_str().filter(|_| is_new) {
                self.guard.call_arguments(name, item)?;
            }
        }
        self.whole(&mut event).await?;
        if kind == "response.completed" || kind == "response.incomplete" {
            self.guard.keep_for_later(&event["response"]);
        }
        out.push(Out::Event(event));
        Ok(())
    }

    /// Checks an event that carries complete texts. Those that were streamed before stay as the
    /// client got them.
    async fn whole(&mut self, event: &mut Value) -> Result<(), Stop> {
        let mut known = Vec::new();
        set_aside(event, &self.finished, &mut known);
        let (mut spots, mut texts) = (Vec::new(), Vec::new());
        walk::answer(event, &mut |spot, text| {
            if !text.starts_with('\0') {
                spots.push(spot);
                texts.push(text.clone());
            }
        });
        self.guard.texts(&spots, &mut texts, false).await?;
        let mut texts = texts.into_iter();
        walk::answer(event, &mut |_, text| {
            if !text.starts_with('\0') {
                if let Some(changed) = texts.next() {
                    *text = changed;
                }
            }
        });
        bring_back(event, &known);
        Ok(())
    }

    fn channel(
        &mut self,
        key: &str,
        new: impl FnOnce() -> (Place, Option<String>, Value, Field),
    ) -> &mut Channel {
        let at = match self.channels.iter().position(|(own, _)| own == key) {
            Some(at) => at,
            None => {
                let (place, call, template, field) = new();
                self.channels.push((
                    key.to_owned(),
                    Channel {
                        place,
                        call,
                        raw: String::new(),
                        settled: 0,
                        sent: String::new(),
                        seen: String::new(),
                        waiting: String::new(),
                        template,
                        field,
                        owed: Vec::new(),
                    },
                ));
                self.channels.len() - 1
            }
        };
        &mut self.channels[at].1
    }

    /// Keeps a part of a tool call until the rest is there.
    fn hold(
        &mut self,
        key: &str,
        name: Option<String>,
        text: &str,
        template: &Value,
        field: Field,
    ) {
        let channel = self.channel(key, || {
            (
                Place::ToolCalls,
                Some(String::new()),
                template.clone(),
                field,
            )
        });
        channel.raw += text;
        if let (Some(known), Some(name)) = (&mut channel.call, name) {
            if known.is_empty() {
                *known = name;
            }
        }
    }

    /// Takes in more of a text, and returns what may go on.
    async fn more(
        &mut self,
        key: &str,
        text: &str,
        new: impl FnOnce() -> (Place, Option<String>, Value, Field),
    ) -> Result<String, Stop> {
        let guard = self.guard.clone();
        let channel = self.channel(key, new);
        channel.raw += text;
        let set = guard.set(channel.place);
        let (hits, cut) = set.act.settle(&channel.raw, channel.settled);
        let ready = replaced(&guard, channel, &hits, cut)?;
        if !guard.needs_services(&[channel.place]) {
            return Ok(turned_back(&guard, channel, ready));
        }
        channel.waiting += &ready;
        let Some(end) = segment(&channel.waiting) else {
            return Ok(String::new());
        };
        let rest = channel.waiting.split_off(end);
        let part = std::mem::replace(&mut channel.waiting, rest);
        served(&guard, channel, part).await
    }

    async fn finish_others(
        &mut self,
        own: &str,
        key: &str,
        out: &mut Vec<Out>,
    ) -> Result<(), Stop> {
        self.finish_where(|(other, _)| other.starts_with(own) && other != key, out)
            .await
    }

    /// Ends the texts of a candidate, and adds what was still held of them to its parts.
    async fn finish_parts(
        &mut self,
        own: &str,
        key: &str,
        parts: &mut Vec<Value>,
    ) -> Result<(), Stop> {
        let mut held = Vec::new();
        self.finish_others(own, key, &mut held).await?;
        for event in held {
            if let Out::Event(mut event) = event {
                parts.push(event["candidates"][0]["content"]["parts"][0].take());
            }
        }
        Ok(())
    }

    async fn finish(
        &mut self,
        which: impl Fn(&Channel) -> bool,
        out: &mut Vec<Out>,
    ) -> Result<(), Stop> {
        self.finish_where(|(_, channel)| which(channel), out)
            .await?;
        self.finish_files(None, out).await
    }

    /// Ends the texts that are complete, and sends what was still held of them.
    async fn finish_where(
        &mut self,
        which: impl Fn(&(String, Channel)) -> bool,
        out: &mut Vec<Out>,
    ) -> Result<(), Stop> {
        let guard = self.guard.clone();
        while let Some(at) = self.channels.iter().position(&which) {
            let (_, mut channel) = self.channels.remove(at);
            let rest = if let Some(name) = &channel.call {
                complete_call(&guard, name, channel.raw.clone()).await?
            } else {
                let set = guard.set(channel.place);
                for hit in set.watch.find(&channel.raw, 0) {
                    let meaning = &set.watch.entries[hit.entry].meaning;
                    if let Some(rail) = meaning
                        .rail
                        .as_ref()
                        .filter(|_| meaning.action == Action::Log)
                    {
                        guard.note(rail, "found", &meaning.kind);
                    }
                }
                let hits = set.act.find(&channel.raw, channel.settled);
                let end = channel.raw.len();
                let ready = replaced(&guard, &mut channel, &hits, end)?;
                let part = std::mem::take(&mut channel.waiting) + &ready;
                match part.is_empty() {
                    true => part,
                    false => served(&guard, &mut channel, part).await?,
                }
            };
            if channel.call.is_some() {
                channel.sent.clone_from(&rest);
            }
            if !channel.owed.is_empty() {
                let parts = channel.parts(&rest, 0);
                if !parts.is_empty() {
                    let mut event = channel.template;
                    event["artifactUpdate"]["artifact"]["parts"] = Value::Array(parts);
                    out.push(Out::Event(event));
                }
            } else if !rest.is_empty() {
                out.push(Out::Event(channel.event(rest)));
            }
            if !channel.raw.is_empty() {
                self.finished.insert(channel.raw, channel.sent);
            }
        }
        Ok(())
    }
}

/// Whether a part of an artifact has more than its text.
fn has_more(part: &Value) -> bool {
    let fields = part.as_object().into_iter().flatten();
    fields
        .filter(|(name, _)| *name != "text" && *name != "mediaType")
        .count()
        > 0
}

/// A file that arrives in pieces. If it's text, it waits until all of it is checked.
struct OpenFile {
    /// The artifact that it's in.
    key: String,
    /// An event for more of that artifact.
    template: Value,
    /// The event that begins the artifact, if it waits too.
    start: Option<Value>,
    /// Its first part, for its name and type.
    first: Value,
    /// Whether more of it is surely the same file, whatever is in it.
    is_one: bool,
    is_text: bool,
    pieces: Vec<Value>,
    /// The beginning of a letter that the last piece ended in.
    rest: Vec<u8>,
}

impl OpenFile {
    fn new(key: String, template: Value, mut first: Value) -> Self {
        let is_one = walk::is_one_file(&first);
        first["raw"] = Value::Null;
        Self {
            key,
            template,
            start: None,
            first,
            is_one,
            is_text: true,
            pieces: Vec::new(),
            rest: Vec::new(),
        }
    }

    /// Whether it's still text with these bytes after it.
    fn takes(&mut self, bytes: &[u8]) -> bool {
        let all = [&self.rest[..], bytes].concat();
        if !walk::may_be_text(&all) {
            return false;
        }
        let end = match std::str::from_utf8(&all) {
            Ok(_) => all.len(),
            Err(err) => err.valid_up_to(),
        };
        self.rest = all[end..].to_vec();
        true
    }
}

enum Out {
    Text(String),
    Event(Value),
}

/// Turns the pieces of a chat back into those of a text completion.
fn as_texts(event: &mut Value) {
    let choices = event.get_mut("choices").and_then(Value::as_array_mut);
    for fields in choices
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        if let Some(mut delta) = fields.shift_remove("delta") {
            let text = delta["content"].take();
            fields.insert("text".into(), if text.is_null() { json!("") } else { text });
        }
    }
}

/// The text up to `cut`, with its matches replaced.
fn replaced(
    guard: &Guard,
    channel: &mut Channel,
    hits: &[super::find::Hit],
    cut: usize,
) -> Result<String, Stop> {
    let set = guard.set(channel.place);
    let (mut ready, mut at) = (String::new(), channel.settled);
    for hit in hits {
        let meaning = &set.act.entries[hit.entry].meaning;
        ready += &channel.raw[at..hit.start];
        ready += &guard.replace(
            meaning,
            &channel.raw[hit.start..hit.end],
            channel.place,
            false,
        )?;
        at = hit.end;
    }
    ready += &channel.raw[at..cut];
    channel.settled = cut;
    Ok(ready)
}

/// The next part of a text as the client gets it, with what was hidden back in its place.
fn turned_back(guard: &Guard, channel: &mut Channel, mut part: String) -> String {
    let spot = Spot {
        place: channel.place,
        by: By::Assistant,
        label: None,
    };
    guard.turn_back(spot, &mut part);
    channel.sent += &part;
    part
}

/// Asks the services about the next part of a text.
async fn served(guard: &Guard, channel: &mut Channel, part: String) -> Result<String, Stop> {
    let spot = Spot {
        place: channel.place,
        by: By::Assistant,
        label: None,
    };
    let mut texts = [part];
    guard
        .services(&[spot], &mut texts, false, &channel.seen)
        .await?;
    let [part] = texts;
    channel.seen += &part;
    let mut start = channel.seen.len().saturating_sub(BEFORE);
    while !channel.seen.is_char_boundary(start) {
        start += 1;
    }
    channel.seen.drain(..start);
    Ok(turned_back(guard, channel, part))
}

async fn complete_call(guard: &Guard, name: &str, mut text: String) -> Result<String, Stop> {
    if guard.has_tool_rules() {
        guard.tool_arguments(name, &super::parsed(Some(&json!(text))))?;
    }
    let spot = Spot {
        place: Place::ToolCalls,
        by: By::Assistant,
        label: None,
    };
    let (mut spots, mut texts) = (Vec::new(), Vec::new());
    walk::arguments(&mut text, spot, &mut |spot, text| {
        spots.push(spot);
        texts.push(text.clone());
    });
    guard.texts(&spots, &mut texts, false).await?;
    let mut texts = texts.into_iter();
    walk::arguments(&mut text, spot, &mut |_, text| {
        if let Some(changed) = texts.next() {
            *text = changed;
        }
    });
    Ok(text)
}

/// Where the next part for a service ends: after a sentence, if one ends in time.
fn segment(text: &str) -> Option<usize> {
    if text.len() < SEGMENT {
        return None;
    }
    let sentence = text
        .char_indices()
        .zip(text.chars().skip(1))
        .filter(|((_, letter), next)| {
            *letter == '\n' || matches!(letter, '.' | '!' | '?') && next.is_whitespace()
        })
        .map(|((at, _), _)| at + 1)
        .last();
    let long = (text.len() >= LONGEST_SEGMENT).then(|| {
        let space = text
            .char_indices()
            .rfind(|(_, letter)| letter.is_whitespace());
        // Without a space, at least a stand-in stays whole.
        let whole = text
            .rfind('[')
            .filter(|at| *at > 0 && !text[*at..].contains(']'));
        space.map_or(whole.unwrap_or(text.len()), |(at, letter)| {
            at + letter.len_utf8()
        })
    });
    sentence
        .or_else(|| text.rfind(['。', '！', '？']).map(|at| at + 3))
        .or(long)
}

/// Puts a mark in the place of texts whose final form is known.
fn set_aside(value: &mut Value, finished: &HashMap<String, String>, known: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            if let Some(sent) = finished.get(text.as_str()) {
                *text = format!("\0{}", known.len());
                known.push(sent.clone());
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| set_aside(item, finished, known)),
        Value::Object(fields) => {
            for (name, value) in fields {
                if !matches!(
                    name.as_str(),
                    "type" | "id" | "item_id" | "role" | "status" | "name"
                ) {
                    set_aside(value, finished, known);
                }
            }
        }
        _ => {}
    }
}

fn bring_back(value: &mut Value, known: &[String]) {
    match value {
        Value::String(text) => {
            let sent = text
                .strip_prefix('\0')
                .and_then(|index| known.get(index.parse::<usize>().ok()?));
            if let Some(sent) = sent {
                text.clone_from(sent);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| bring_back(item, known)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|value| bring_back(value, known)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_texts_are_cut_at_whole_letters_and_stand_ins() {
        let wide = "a\u{3000}".repeat(LONGEST_SEGMENT / 4) + "b";
        assert_eq!(segment(&wide), Some(wide.len() - 1));
        let solid = "x".repeat(LONGEST_SEGMENT) + "[EMAIL_BC";
        assert_eq!(segment(&solid), Some(LONGEST_SEGMENT));
        assert_eq!(segment("Short. Yes"), None);
    }
}

//! Several streams of a model, and the tools between them, as one stream for the client.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    future::Future,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
};

use axum::{
    body::{to_bytes, Body, Bytes},
    http::{header, HeaderValue},
    response::Response,
};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{
    shape::{self, Round},
    Ran, Talk, COST, QUIET,
};
use crate::gateway::{config::Api, http::Gateway};

pub fn answer(state: Arc<Gateway>, talk: Talk, first: Response) -> Response {
    let (mut parts, body) = first.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    let (out, sent) = mpsc::channel(64);
    tokio::spawn(async move {
        let gone = out.clone();
        let mut flow = Flow::new(talk, out);
        tokio::select! {
            () = flow.run(&state, body) => {}
            // Dropping the rest cancels the model's work and the tools'.
            () = gone.closed() => {}
        }
    });
    let sent = ReceiverStream::new(sent).map(Ok::<Bytes, Infallible>);
    Response::from_parts(parts, Body::from_stream(sent))
}

/// Why reading a round ended.
enum End {
    Round(Round),
    /// The model's side failed, and the client has been told.
    Broken,
}

/// Waits for something, and says from time to time that the stream is still there.
async fn quietly<T>(out: &mpsc::Sender<Bytes>, wanted: impl Future<Output = T>) -> T {
    let mut wanted = std::pin::pin!(wanted);
    loop {
        tokio::select! {
            it = &mut wanted => return it,
            () = tokio::time::sleep(QUIET) => {
                let _ = out.send(Bytes::from_static(b": keep-alive\n\n")).await;
            }
        }
    }
}

struct Flow {
    talk: Talk,
    out: mpsc::Sender<Bytes>,
    begun: bool,
    /// The first round's ID, which all chunks of a chat have.
    id: Value,
    /// Chat: whether there was any text yet.
    wrote: bool,
    /// The place of the next item, block or tool call.
    next: usize,
    /// Responses count their events.
    count: u64,
    /// The client's view of what came before the last round.
    shown: Vec<Value>,
}

/// What is known about one round while it comes in.
#[derive(Default)]
struct Part {
    /// Where the client sees the items, blocks or calls of this round. None if it doesn't.
    places: BTreeMap<u64, Option<usize>>,
    /// Chat: the message so far. Otherwise the items or blocks, by their place.
    message: Value,
    items: BTreeMap<u64, Value>,
    /// The arguments of calls, which come as pieces of JSON.
    inputs: BTreeMap<u64, String>,
    usage: Value,
    /// Chat: the last chunk with a reason, and the one with the usage.
    ending: Option<Value>,
    counted: Option<Value>,
}

impl Flow {
    fn new(talk: Talk, out: mpsc::Sender<Bytes>) -> Self {
        Self {
            talk,
            out,
            begun: false,
            id: Value::Null,
            wrote: false,
            next: 0,
            count: 0,
            shown: Vec::new(),
        }
    }

    async fn run(&mut self, state: &Arc<Gateway>, first: Body) {
        let mut body = first;
        loop {
            let mut part = Part::default();
            let round = match self.read(body, &mut part).await {
                End::Round(round) => round,
                End::Broken => return,
            };
            let Some(asked) = self.talk.to_run(&round) else {
                self.end(state, part, round).await;
                return;
            };
            let ran = quietly(&self.out, self.talk.run_all(asked)).await;
            self.show(&part, &ran).await;
            self.talk.go_on(round, &ran);
            let response = quietly(&self.out, self.talk.ask(state, None)).await;
            let status = response.status();
            body = response.into_body();
            if !status.is_success() {
                let bytes = to_bytes(body, 1 << 20).await.unwrap_or_default();
                let answer: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                self.fail(&answer["error"]).await;
                return;
            }
        }
    }

    async fn send(&mut self, mut data: Value) {
        let text = match self.talk.api {
            Api::Chat => format!("data: {data}\n\n"),
            api => {
                if api == Api::Responses {
                    data["sequence_number"] = self.count.into();
                    self.count += 1;
                }
                let kind = data["type"].as_str().unwrap_or("message");
                format!("event: {kind}\ndata: {data}\n\n")
            }
        };
        let _ = self.out.send(text.into()).await;
    }

    /// Tells the client about an error in the middle of a stream.
    async fn fail(&mut self, error: &Value) {
        let event = match self.talk.api {
            Api::Messages => json!({"type":"error","error":error}),
            Api::Responses => json!({"type":"error","code":error["code"],
                "message":error["message"],"param":null}),
            _ => json!({"error":error}),
        };
        self.send(event).await;
    }

    fn place(&mut self) -> usize {
        self.next += 1;
        self.next - 1
    }

    async fn read(&mut self, body: Body, part: &mut Part) -> End {
        // The gateway writes what a round cost as a comment, which the reader of events skips.
        let cost = Arc::new(AtomicI64::new(0));
        let noted = cost.clone();
        let body = body.into_data_stream().inspect(move |piece| {
            let text = piece
                .as_ref()
                .map_or("", |piece| std::str::from_utf8(piece).unwrap_or(""));
            let micros = text.lines().find_map(|line| {
                let line = line.strip_prefix(':')?.trim_start().strip_prefix(COST)?;
                line.strip_prefix(':')?.trim().parse::<i64>().ok()
            });
            if let Some(micros) = micros {
                noted.store(micros, Ordering::Relaxed);
            }
        });
        let mut events = body.eventsource();
        loop {
            let event = quietly(&self.out, events.next()).await;
            let event = match event {
                Some(Ok(event)) => event,
                _ => break,
            };
            let Ok(data) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            let end = match self.talk.api {
                Api::Responses => self.responses(data, part).await,
                Api::Messages => self.messages(data, part).await,
                _ => self.chat(data, part).await,
            };
            if let Some(end) = end {
                // The rest has nothing in it, but reading it lets the gateway settle its cost.
                while let Some(Ok(_)) = events.next().await {}
                self.talk.cost += cost.load(Ordering::Relaxed);
                return end;
            }
        }
        self.talk.cost += cost.load(Ordering::Relaxed);
        if let (Api::Chat, Some(ending)) = (self.talk.api, &part.ending) {
            // Numbers that a provider skipped left holes.
            if let Some(calls) = part.message["tool_calls"].as_array_mut() {
                calls.retain(|call| call["function"]["name"].is_string());
            }
            let whole = shape::is_whole(&ending["choices"][0]["finish_reason"]);
            let said = vec![part.message.clone()];
            let usage = part.usage.clone();
            return End::Round(Round::new(Api::Chat, said, whole, usage));
        }
        let error = json!({"code":"stream_interrupted","type":"stream_interrupted",
            "message":"The model's answer broke off."});
        self.fail(&error).await;
        End::Broken
    }

    async fn chat(&mut self, mut data: Value, part: &mut Part) -> Option<End> {
        if data.get("error").is_some_and(|error| !error.is_null()) {
            self.send(data).await;
            return Some(End::Broken);
        }
        if self.id.is_null() {
            self.id = data["id"].clone();
        }
        data["id"] = self.id.clone();
        if data["usage"].is_object() {
            part.usage = data["usage"].take();
            let mut counted = data.clone();
            counted["choices"] = json!([]);
            part.counted = Some(counted);
        }
        // The chunk with the usage has none, and neither has one that some providers begin with.
        data["choices"].get(0)?;
        let first = !std::mem::replace(&mut self.begun, true);
        let choice = &mut data["choices"][0];
        let mut delta = choice["delta"].take();
        let calls = delta
            .as_object_mut()
            .and_then(|delta| delta.shift_remove("tool_calls"));
        merge(&mut part.message, &delta);
        let mut passed = Vec::new();
        for mut call in calls
            .as_ref()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let index = call["index"].as_u64().unwrap_or(0);
            merge_call(&mut part.message, index, &call);
            if let std::collections::btree_map::Entry::Vacant(new) = part.places.entry(index) {
                // The first piece has the name.
                let name = call["function"]["name"].as_str().unwrap_or_default();
                let place = (!self.talk.runs(name)).then(|| {
                    self.next += 1;
                    self.next - 1
                });
                new.insert(place);
            }
            if let Some(place) = part.places[&index] {
                call["index"] = place.into();
                passed.push(call);
            }
        }
        if let Some(fields) = delta.as_object_mut() {
            if !first {
                // Clients add up what they get, so this has to come once.
                fields.shift_remove("role");
            }
            let writes = fields
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty());
            if writes && std::mem::take(&mut self.wrote) {
                let text = fields["content"].as_str().unwrap_or_default();
                fields["content"] = format!("\n\n{text}").into();
            }
            if !passed.is_empty() {
                fields.insert("tool_calls".into(), passed.into());
            }
            fields.retain(|name, value| !value.is_null() || (first && name == "content"));
        }
        let said = delta.as_object().is_some_and(|fields| !fields.is_empty());
        let ends = !choice["finish_reason"].is_null();
        if ends {
            let mut ending = data.clone();
            ending["choices"][0]["delta"] = json!({});
            part.ending = Some(ending);
        }
        if said {
            data["choices"][0]["delta"] = delta;
            data["choices"][0]["finish_reason"] = Value::Null;
            self.send(data).await;
        }
        None
    }

    async fn responses(&mut self, mut data: Value, part: &mut Part) -> Option<End> {
        let kind = data["type"].as_str().unwrap_or_default().to_owned();
        match kind.as_str() {
            "response.created" | "response.queued" | "response.in_progress" => {
                if self.begun {
                    return None;
                }
                if self.id.is_null() {
                    self.id = data["response"]["id"].clone();
                }
                self.talk.echo(&mut data["response"]);
                self.send(data).await;
                if kind == "response.in_progress" {
                    self.begun = true;
                    self.list_tools().await;
                }
            }
            "response.completed" | "response.incomplete" => {
                let mut round = Round::read(Api::Responses, &data["response"]);
                if round.said.is_empty() && !part.items.is_empty() {
                    let said: Vec<Value> = part.items.values().cloned().collect();
                    data["response"]["output"] = said.into();
                    round = Round::read(Api::Responses, &data["response"]);
                }
                part.ending = Some(data);
                return Some(End::Round(round));
            }
            "response.failed" | "error" => {
                self.send(data).await;
                return Some(End::Broken);
            }
            _ => {
                let Some(index) = data["output_index"].as_u64() else {
                    self.send(data).await;
                    return None;
                };
                if !self.begun {
                    self.begun = true;
                    self.list_tools().await;
                }
                if kind == "response.output_item.added" {
                    let item = &data["item"];
                    let name = item["name"].as_str().unwrap_or_default();
                    let ours = item["type"] == "function_call" && self.talk.runs(name);
                    let place = (!ours).then(|| self.place());
                    part.places.insert(index, place);
                }
                if kind == "response.output_item.done" {
                    part.items.insert(index, data["item"].clone());
                }
                if let Some(Some(place)) = part.places.get(&index) {
                    data["output_index"] = (*place).into();
                    self.send(data).await;
                }
            }
        }
        None
    }

    /// Says which tools there are, as OpenAI does for MCP servers.
    async fn list_tools(&mut self) {
        for item in shape::lists(&self.talk) {
            let index = self.place();
            let mut empty = item.clone();
            empty["tools"] = json!([]);
            let id = item["id"].clone();
            for event in [
                json!({"type":"response.output_item.added","output_index":index,"item":empty}),
                json!({"type":"response.mcp_list_tools.in_progress","output_index":index,
                    "item_id":id}),
                json!({"type":"response.mcp_list_tools.completed","output_index":index,
                    "item_id":id}),
                json!({"type":"response.output_item.done","output_index":index,"item":item}),
            ] {
                self.send(event).await;
            }
        }
    }

    async fn messages(&mut self, mut data: Value, part: &mut Part) -> Option<End> {
        let index = data["index"].as_u64().unwrap_or(0);
        match data["type"].as_str().unwrap_or_default() {
            "message_start" => {
                part.usage = data["message"]["usage"].clone();
                if !std::mem::replace(&mut self.begun, true) {
                    self.send(data).await;
                }
            }
            "content_block_start" => {
                let block = data["content_block"].clone();
                let name = block["name"].as_str().unwrap_or_default();
                let ours = block["type"] == "tool_use" && self.talk.runs(name);
                part.items.insert(index, block);
                let place = (!ours).then(|| self.place());
                part.places.insert(index, place);
                self.pass(data, part).await;
            }
            "content_block_delta" => {
                let delta = &data["delta"];
                if let Some(block) = part.items.get_mut(&index) {
                    if delta["type"] == "input_json_delta" {
                        let piece = delta["partial_json"].as_str().unwrap_or_default();
                        *part.inputs.entry(index).or_default() += piece;
                    } else if delta["type"] == "citations_delta" {
                        if !block["citations"].is_array() {
                            block["citations"] = json!([]);
                        }
                        if let Some(all) = block["citations"].as_array_mut() {
                            all.push(delta["citation"].clone());
                        }
                    } else {
                        for (name, more) in delta.as_object().into_iter().flatten() {
                            if name != "type" {
                                append(block, name, more);
                            }
                        }
                    }
                }
                self.pass(data, part).await;
            }
            "content_block_stop" => {
                if let (Some(block), Some(input)) =
                    (part.items.get_mut(&index), part.inputs.remove(&index))
                {
                    // Broken JSON stays a text, which is refused before it runs.
                    let input = input.trim();
                    block["input"] = match input.is_empty() {
                        true => json!({}),
                        false => serde_json::from_str(input).unwrap_or_else(|_| input.into()),
                    };
                }
                self.pass(data, part).await;
            }
            "message_delta" => {
                if let (Some(all), Some(new)) =
                    (part.usage.as_object_mut(), data["usage"].as_object())
                {
                    // These are totals for the round, and not all fields are in both.
                    let new = new.iter().filter(|(_, value)| !value.is_null());
                    all.extend(new.map(|(name, value)| (name.clone(), value.clone())));
                } else if data["usage"].is_object() {
                    part.usage = data["usage"].clone();
                }
                part.ending = Some(data.take());
            }
            "message_stop" => {
                let reason = part.ending.as_ref().map(|it| &it["delta"]["stop_reason"]);
                let whole = reason.is_some_and(|reason| reason == "tool_use");
                let said = part.items.values().cloned().collect();
                let usage = part.usage.clone();
                return Some(End::Round(Round::new(Api::Messages, said, whole, usage)));
            }
            "error" => {
                self.send(data).await;
                return Some(End::Broken);
            }
            _ => self.send(data).await,
        }
        None
    }

    /// Passes a block's event on, under the number that the block has for the client.
    async fn pass(&mut self, mut data: Value, part: &Part) {
        let index = data["index"].as_u64().unwrap_or(0);
        if let Some(Some(place)) = part.places.get(&index) {
            data["index"] = (*place).into();
            self.send(data).await;
        }
    }

    /// Shows the client which tools ran, and what they returned.
    async fn show(&mut self, part: &Part, ran: &[Ran]) {
        let api = self.talk.api;
        match api {
            Api::Responses => {
                let answer = part.ending.as_ref().map(|data| &data["response"]);
                shape::show(api, answer.unwrap_or(&Value::Null), ran, &mut self.shown);
                for item in ran.iter().flat_map(|ran| ran.shown(api)) {
                    let index = self.place();
                    let id = item["id"].clone();
                    let mut begun = item.clone();
                    begun["status"] = "in_progress".into();
                    if item["type"] == "web_search_call" {
                        begun["action"] = Value::Null;
                        self.send(
                            json!({"type":"response.output_item.added","output_index":index,
                            "item":begun}),
                        )
                        .await;
                        for word in ["in_progress", "searching", "completed"] {
                            self.send(json!({"type":format!("response.web_search_call.{word}"),
                                "output_index":index,"item_id":id}))
                                .await;
                        }
                        self.send(
                            json!({"type":"response.output_item.done","output_index":index,
                            "item":item}),
                        )
                        .await;
                        continue;
                    }
                    begun["arguments"] = "".into();
                    begun["output"] = Value::Null;
                    begun["error"] = Value::Null;
                    let word = item["status"].as_str().unwrap_or_default();
                    let about = |kind: &str| json!({"type":kind,"output_index":index,"item_id":id});
                    let mut delta = about("response.mcp_call_arguments.delta");
                    delta["delta"] = item["arguments"].clone();
                    let mut done = about("response.mcp_call_arguments.done");
                    done["arguments"] = item["arguments"].clone();
                    for event in [
                        json!({"type":"response.output_item.added","output_index":index,
                            "item":begun}),
                        about("response.mcp_call.in_progress"),
                        delta,
                        done,
                        about(&format!("response.mcp_call.{word}")),
                        json!({"type":"response.output_item.done","output_index":index,
                            "item":item}),
                    ] {
                        self.send(event).await;
                    }
                }
            }
            Api::Messages => {
                for mut block in ran.iter().flat_map(|ran| ran.shown(api)) {
                    let index = self.place();
                    let input = block
                        .as_object_mut()
                        .and_then(|block| block.shift_remove("input"));
                    if input.is_some() {
                        block["input"] = json!({});
                    }
                    self.send(json!({"type":"content_block_start","index":index,
                        "content_block":block}))
                        .await;
                    if let Some(input) = input {
                        self.send(json!({"type":"content_block_delta","index":index,
                            "delta":{"type":"input_json_delta","partial_json":input.to_string()}}))
                            .await;
                    }
                    self.send(json!({"type":"content_block_stop","index":index}))
                        .await;
                }
            }
            _ => {
                let calls: Vec<Value> = ran
                    .iter()
                    .flat_map(|ran| ran.shown(api))
                    .enumerate()
                    .map(|(place, mut call)| {
                        // Clients put lists together by this number.
                        call["index"] = (self.shown.len() + place).into();
                        call
                    })
                    .collect();
                self.shown.extend(calls.iter().cloned());
                self.wrote |= part.message["content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty());
                if let Some(mut chunk) = part.ending.clone() {
                    chunk["choices"][0]["finish_reason"] = Value::Null;
                    chunk["choices"][0]["delta"] = json!({"mcp_calls":calls});
                    self.send(chunk).await;
                }
            }
        }
    }

    /// Ends the stream after the last round.
    async fn end(&mut self, state: &Gateway, part: Part, round: Round) {
        let Some(mut ending) = part.ending else {
            return;
        };
        let note = format!(": {COST}: {}\n\n", self.talk.spent());
        match self.talk.api {
            Api::Responses => {
                let last = &ending["response"]["id"];
                // Before the client can go on from it.
                self.talk.keep(state, &round, self.id.as_str(), last).await;
                let shown = std::mem::take(&mut self.shown);
                self.talk.finish(&mut ending["response"], &round, shown);
                let _ = self.out.send(note.into()).await;
                self.send(ending).await;
            }
            Api::Messages => {
                shape::add_usage(&mut self.talk.usage, &round.usage);
                ending["usage"] = self.talk.usage.clone();
                let left = part.places.values().flatten().count();
                let calls = round.calls.iter().any(|call| !self.talk.runs(&call.name));
                let stops = &ending["delta"]["stop_reason"];
                if left < part.places.len() && !calls && stops == "tool_use" {
                    // The calls that were left out were the reason to stop.
                    ending["delta"]["stop_reason"] = "end_turn".into();
                }
                let _ = self.out.send(note.into()).await;
                self.send(ending).await;
                self.send(json!({"type":"message_stop"})).await;
            }
            _ => {
                shape::add_usage(&mut self.talk.usage, &round.usage);
                let calls = round.calls.iter().any(|call| !self.talk.runs(&call.name));
                let choice = &mut ending["choices"][0];
                if choice["finish_reason"] == "tool_calls" && !calls {
                    choice["finish_reason"] = "stop".into();
                }
                let _ = self.out.send(note.into()).await;
                self.send(ending).await;
                if let Some(mut counted) = part.counted {
                    counted["usage"] = self.talk.usage.clone();
                    self.send(counted).await;
                }
                let _ = self.out.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
            }
        }
    }
}

/// Adds text to a field, or sets it.
fn append(value: &mut Value, name: &str, more: &Value) {
    match (value.get_mut(name), more) {
        (Some(Value::String(all)), Value::String(more)) => all.push_str(more),
        (_, Value::Null) => {}
        _ => value[name] = more.clone(),
    }
}

/// Adds a piece of a chat message to the message so far.
fn merge(message: &mut Value, delta: &Value) {
    if !message.is_object() {
        *message = json!({"role":"assistant"});
    }
    for (name, more) in delta.as_object().into_iter().flatten() {
        match (message.get_mut(name), more) {
            _ if name == "role" => {}
            (Some(Value::Array(all)), Value::Array(more)) => all.extend(more.iter().cloned()),
            _ => append(message, name, more),
        }
    }
}

/// Adds a piece of a tool call.
fn merge_call(message: &mut Value, index: u64, piece: &Value) {
    if !message.is_object() {
        *message = json!({"role":"assistant"});
    }
    if !message["tool_calls"].is_array() {
        message["tool_calls"] = json!([]);
    }
    let Some(calls) = message["tool_calls"].as_array_mut() else {
        return;
    };
    // Those that skip numbers would leave holes.
    while calls.len() <= index.min(255) as usize {
        calls.push(json!({"type":"function","function":{"arguments":""}}));
    }
    let call = &mut calls[index.min(255) as usize];
    let nothing = Map::new();
    for (name, more) in piece.as_object().unwrap_or(&nothing) {
        match name.as_str() {
            "index" => {}
            "function" => {
                if call["function"]["name"].as_str().is_none_or(str::is_empty) {
                    append(&mut call["function"], "name", &more["name"]);
                }
                append(&mut call["function"], "arguments", &more["arguments"]);
            }
            // Some repeat these with every piece.
            _ if !more.is_null() => call[name.as_str()] = more.clone(),
            _ => {}
        }
    }
}

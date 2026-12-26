//! Prompts and answers in one form, whichever API they came through. Only text is kept: images and
//! files are named, not copied.

use std::collections::BTreeMap;

use serde_json::{json, Value};

#[derive(Clone, Debug, Default)]
pub struct Content {
    pub input: Vec<Message>,
    pub output: Vec<Message>,
    /// Whether anything was left out to stay within the size limit.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub role: String,
    pub parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Text(String),
    Reasoning(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    ToolResult {
        id: String,
        result: String,
    },
    /// Something that isn't text, by its type.
    Other(String),
}

impl Part {
    fn texts(&mut self) -> Vec<&mut String> {
        match self {
            Self::Text(text) | Self::Reasoning(text) | Self::Other(text) => vec![text],
            Self::ToolCall {
                id,
                name,
                arguments,
            } => vec![id, name, arguments],
            Self::ToolResult { id, result } => vec![id, result],
        }
    }
}

impl Message {
    pub fn text(role: &str, text: &str) -> Self {
        Self {
            role: role.to_owned(),
            parts: vec![Part::Text(text.to_owned())],
        }
    }

    fn bytes(&self) -> usize {
        let texts = |part: &Part| match part {
            Part::Text(text) | Part::Reasoning(text) | Part::Other(text) => text.len(),
            Part::ToolCall {
                id,
                name,
                arguments,
            } => id.len() + name.len() + arguments.len(),
            Part::ToolResult { id, result } => id.len() + result.len(),
        };
        self.role.len()
            + self
                .parts
                .iter()
                .map(|part| 32 + texts(part))
                .sum::<usize>()
    }
}

/// What is left of the size limit.
struct Room {
    left: usize,
    truncated: bool,
}

impl Room {
    fn new(limit: usize) -> Self {
        Self {
            left: limit,
            truncated: false,
        }
    }

    /// As much of a text as still fits.
    fn take(&mut self, text: &str) -> String {
        if text.len() <= self.left {
            self.left -= text.len();
            return text.to_owned();
        }
        let mut end = self.left;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.left = 0;
        self.truncated = true;
        text[..end].to_owned()
    }

    /// Text, or anything else as JSON.
    fn value(&mut self, value: &Value) -> String {
        match value {
            Value::String(text) => self.take(text),
            Value::Null => String::new(),
            value => self.take(&value.to_string()),
        }
    }
}

impl Content {
    pub fn bytes(&self) -> usize {
        self.input
            .iter()
            .chain(&self.output)
            .map(Message::bytes)
            .sum()
    }

    /// Keeps a prompt. If it's too long, the instructions and the newest messages stay.
    pub fn set_input(&mut self, body: &Value, limit: usize) {
        let mut room = Room::new(limit);
        let mut messages = Vec::new();
        for field in ["system", "instructions"] {
            if !body[field].is_null() {
                messages.push(message("system", &body[field], &mut room));
            }
        }
        let first = messages.len();
        let mut single = |value: &Value| messages.push(message("user", value, &mut room));
        match (&body["messages"], &body["input"], &body["commands"]) {
            (Value::Array(items), _, _) | (_, Value::Array(items), _)
                if items.iter().any(Value::is_object) =>
            {
                for item in items.iter().rev() {
                    if room.left == 0 {
                        room.truncated = true;
                        break;
                    }
                    messages.push(item_message(item, &mut room));
                }
                messages[first..].reverse();
            }
            (_, input @ (Value::String(_) | Value::Array(_)), _) => single(input),
            (_, _, Value::Null) => {}
            (_, _, commands) => single(commands),
        }
        self.truncated |= room.truncated;
        self.input = messages;
    }

    pub fn set_output(&mut self, transcript: Transcript) {
        self.truncated |= transcript.room.truncated;
        self.output = transcript.finish();
    }
}

/// One entry of `messages` or `input`, which can be a message, a tool call or a tool's result.
fn item_message(item: &Value, room: &mut Room) -> Message {
    let role = item["role"].as_str();
    if role.is_none() {
        let part = part(item, room);
        let role = match part {
            Part::ToolResult { .. } => "tool",
            _ => "assistant",
        };
        return Message {
            role: role.to_owned(),
            parts: vec![part],
        };
    }
    let role = role.unwrap_or("user");
    if role == "tool" {
        return Message {
            role: role.to_owned(),
            parts: vec![Part::ToolResult {
                id: room.value(&item["tool_call_id"]),
                result: room.value(&item["content"]),
            }],
        };
    }
    let mut message = message(role, &item["content"], room);
    for call in item["tool_calls"].as_array().into_iter().flatten() {
        message.parts.push(chat_tool_call(call, room));
    }
    message
}

fn chat_tool_call(call: &Value, room: &mut Room) -> Part {
    Part::ToolCall {
        id: room.value(&call["id"]),
        name: room.value(&call["function"]["name"]),
        arguments: room.value(&call["function"]["arguments"]),
    }
}

fn message(role: &str, content: &Value, room: &mut Room) -> Message {
    let parts = match content {
        Value::Array(parts) => parts.iter().map(|item| part(item, room)).collect(),
        Value::Null => Vec::new(),
        content => vec![Part::Text(room.value(content))],
    };
    Message {
        role: role.to_owned(),
        parts,
    }
}

fn part(item: &Value, room: &mut Room) -> Part {
    let kind = item["type"].as_str().unwrap_or("text");
    match kind {
        "tool_use" | "server_tool_use" => Part::ToolCall {
            id: room.value(&item["id"]),
            name: room.value(&item["name"]),
            arguments: room.value(&item["input"]),
        },
        "function_call" | "custom_tool_call" => Part::ToolCall {
            id: room.value(&item["call_id"]),
            name: room.value(&item["name"]),
            arguments: room.value(if item["arguments"].is_null() {
                &item["input"]
            } else {
                &item["arguments"]
            }),
        },
        "tool_result" => Part::ToolResult {
            id: room.value(&item["tool_use_id"]),
            result: texts(&item["content"], room),
        },
        "function_call_output" | "custom_tool_call_output" => Part::ToolResult {
            id: room.value(&item["call_id"]),
            result: texts(&item["output"], room),
        },
        "thinking" => Part::Reasoning(room.value(&item["thinking"])),
        "reasoning" => Part::Reasoning(texts(&item["summary"], room)),
        _ if item.is_string() => Part::Text(room.value(item)),
        _ if item["text"].is_string() => Part::Text(room.value(&item["text"])),
        _ if item["refusal"].is_string() => Part::Text(room.value(&item["refusal"])),
        kind => Part::Other(room.take(kind)),
    }
}

/// The text in a tool's result, without images and files.
fn texts(value: &Value, room: &mut Room) -> String {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| match part(item, room) {
                Part::Text(text) => text,
                _ => format!("[{}]", item["type"].as_str().unwrap_or("other")),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        value => room.value(value),
    }
}

/// An answer as it comes in, whole or in pieces.
pub struct Transcript {
    room: Room,
    whole: Vec<Message>,
    /// Pieces by the choice and the block they belong to.
    pieces: BTreeMap<(u64, u64), Part>,
}

impl Transcript {
    pub fn new(limit: usize) -> Self {
        Self {
            room: Room::new(limit),
            whole: Vec::new(),
            pieces: BTreeMap::new(),
        }
    }

    /// Reads a complete reply of any API.
    pub fn read(&mut self, reply: &Value) {
        let room = &mut self.room;
        if let Some(choices) = reply["choices"].as_array() {
            let messages = choices.iter().map(|choice| {
                let mut message = item_message(&choice["message"], room);
                message.role = "assistant".to_owned();
                message
            });
            self.whole = messages.collect();
        } else if let Some(items) = reply["output"].as_array() {
            self.whole = items.iter().map(|item| item_message(item, room)).collect();
        } else if reply["content"].is_array() {
            self.whole = vec![message("assistant", &reply["content"], room)];
        }
    }

    /// Reads an answer from the cache, which holds what a client got.
    pub fn read_cached(&mut self, body: &[u8]) {
        if let Ok(reply) = serde_json::from_slice(body) {
            return self.read(&reply);
        }
        for line in String::from_utf8_lossy(body).lines() {
            if let Some(data) = line.strip_prefix("data: ") {
                self.read_event(data);
            }
        }
    }

    /// Reads one event of a stream, as the client gets it.
    pub fn read_event(&mut self, data: &str) {
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if let Some(choices) = event["choices"].as_array() {
            for choice in choices {
                let index = choice["index"].as_u64().unwrap_or(0);
                let delta = &choice["delta"];
                self.append((index, 0), Part::Text(String::new()), &delta["content"]);
                for call in delta["tool_calls"].as_array().into_iter().flatten() {
                    let block = 1 + call["index"].as_u64().unwrap_or(0);
                    let start = Part::ToolCall {
                        id: self.room.value(&call["id"]),
                        name: self.room.value(&call["function"]["name"]),
                        arguments: String::new(),
                    };
                    self.append((index, block), start, &call["function"]["arguments"]);
                }
            }
            return;
        }
        let block = (0, event["index"].as_u64().unwrap_or(0));
        match event["type"].as_str() {
            Some("content_block_start") => {
                let mut start = part(&event["content_block"], &mut self.room);
                if let Part::ToolCall { arguments, .. } = &mut start {
                    // It starts as `{}`, and the real arguments follow.
                    arguments.clear();
                }
                self.pieces.insert(block, start);
            }
            Some("content_block_delta") => {
                let delta = &event["delta"];
                for field in ["text", "thinking", "partial_json"] {
                    self.append(block, Part::Text(String::new()), &delta[field]);
                }
            }
            Some("response.output_text.delta") => {
                let block = (0, event["output_index"].as_u64().unwrap_or(0));
                self.append(block, Part::Text(String::new()), &event["delta"]);
            }
            Some("response.completed" | "response.incomplete" | "response.failed") => {
                // The last event repeats the whole answer.
                if event["response"]["output"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                {
                    let seen: usize = self
                        .pieces
                        .values_mut()
                        .flat_map(Part::texts)
                        .map(|text| text.len())
                        .sum();
                    self.room.left += seen;
                    self.room.truncated = false;
                    self.pieces.clear();
                    self.read(&event["response"]);
                }
            }
            _ => {}
        }
    }

    fn append(&mut self, place: (u64, u64), start: Part, more: &Value) {
        let Some(more) = more.as_str() else {
            return;
        };
        let more = self.room.take(more);
        let text = self
            .pieces
            .entry(place)
            .or_insert(start)
            .texts()
            .into_iter()
            .last();
        if let Some(text) = text {
            text.push_str(&more);
        }
    }

    fn finish(self) -> Vec<Message> {
        let mut messages = self.whole;
        let mut choice = None;
        for ((index, _), part) in self.pieces {
            if choice != Some(index) {
                choice = Some(index);
                messages.push(Message {
                    role: "assistant".to_owned(),
                    parts: Vec::new(),
                });
            }
            if let Some(message) = messages.last_mut() {
                message.parts.push(part);
            }
        }
        messages
    }
}

/// Arguments as JSON when they are valid, as they came otherwise.
fn arguments(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

/// Messages in the form of OpenTelemetry's GenAI conventions.
pub fn genai(messages: &[Message]) -> Value {
    messages
        .iter()
        .map(|message| {
            let parts: Vec<Value> = message
                .parts
                .iter()
                .map(|part| match part {
                    Part::Text(text) => json!({"type":"text","content":text}),
                    Part::Reasoning(text) => json!({"type":"reasoning","content":text}),
                    Part::ToolCall {
                        id,
                        name,
                        arguments: text,
                    } => {
                        json!({"type":"tool_call","id":id,"name":name,"arguments":arguments(text)})
                    }
                    Part::ToolResult { id, result } => {
                        json!({"type":"tool_call_response","id":id,"response":result})
                    }
                    Part::Other(kind) => json!({"type":"_OTHER","type_original":kind}),
                })
                .collect();
            json!({"role":message.role,"parts":parts})
        })
        .collect()
}

/// Messages as text with a role, the way most tools show a conversation.
pub fn plain(messages: &[Message]) -> Value {
    messages
        .iter()
        .map(|message| {
            let (mut text, mut calls) = (Vec::new(), Vec::new());
            for part in &message.parts {
                match part {
                    Part::Text(part) => text.push(part.clone()),
                    Part::Reasoning(_) => {}
                    Part::ToolCall {
                        id,
                        name,
                        arguments: text,
                    } => calls.push(json!({"id":id,"name":name,"arguments":arguments(text)})),
                    Part::ToolResult { result, .. } => text.push(result.clone()),
                    Part::Other(kind) => text.push(format!("[{kind}]")),
                }
            }
            let mut shown = json!({"role":message.role,"content":text.join("\n")});
            if !calls.is_empty() {
                shown["tool_calls"] = json!(calls);
            }
            shown
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(body: Value, limit: usize) -> (Value, bool) {
        let mut content = Content::default();
        content.set_input(&body, limit);
        (plain(&content.input), content.truncated)
    }

    #[test]
    fn prompts_of_every_api_read_the_same() {
        let wanted = json!([{"role":"system","content":"Be brief"},{"role":"user","content":"Hi"}]);
        for body in [
            json!({"messages":[{"role":"system","content":"Be brief"},{"role":"user","content":"Hi"}]}),
            json!({"system":[{"type":"text","text":"Be brief"}],
                "messages":[{"role":"user","content":[{"type":"text","text":"Hi"}]}]}),
            json!({"instructions":"Be brief","input":[{"role":"user",
                "content":[{"type":"input_text","text":"Hi"}]}]}),
            json!({"instructions":"Be brief","input":"Hi"}),
        ] {
            assert_eq!(input(body, 100), (wanted.clone(), false));
        }
        let embedded = input(json!({"input":["a","b"]}), 100).0;
        assert_eq!(embedded, json!([{"role":"user","content":"a\nb"}]));
    }

    #[test]
    fn long_prompts_keep_the_instructions_and_the_newest_messages() {
        let body = json!({"system":"Rules","messages":[
            {"role":"user","content":"oldest"},
            {"role":"assistant","content":"ééé"},
            {"role":"user","content":"newest"}]});
        let (kept, truncated) = input(body, 14);
        assert!(truncated);
        assert_eq!(
            kept,
            json!([{"role":"system","content":"Rules"},
                {"role":"assistant","content":"é"},
                {"role":"user","content":"newest"}])
        );
    }

    #[test]
    fn images_and_files_are_only_named() {
        let secret = "data:image/png;base64,AAAA";
        let body = json!({"messages":[
            {"role":"user","content":[{"type":"image_url","image_url":{"url":secret}},{"type":"text","text":"see"}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[
                {"type":"text","text":"done"},{"type":"image","source":{"data":secret}}]}]}]});
        let (kept, _) = input(body, 1_000);
        assert!(!kept.to_string().contains("AAAA"), "{kept}");
        assert_eq!(kept[0]["content"], "[image_url]\nsee");
        assert_eq!(kept[1]["content"], "done\n[image]");
    }

    #[test]
    fn streams_and_whole_answers_read_the_same() {
        let whole = |reply: Value| {
            let mut transcript = Transcript::new(1_000);
            transcript.read(&reply);
            genai(&transcript.finish())
        };
        let stream = |events: &[Value]| {
            let mut transcript = Transcript::new(1_000);
            for event in events {
                transcript.read_event(&event.to_string());
            }
            genai(&transcript.finish())
        };
        let wanted = json!([{"role":"assistant","parts":[{"type":"text","content":"Hello"},
            {"type":"tool_call","id":"t1","name":"find","arguments":{"q":1}}]}]);
        let chat = |delta: Value| json!({"choices":[{"index":0,"delta":delta}]});
        assert_eq!(
            whole(
                json!({"choices":[{"message":{"role":"assistant","content":"Hello","tool_calls":[
                {"id":"t1","function":{"name":"find","arguments":"{\"q\":1}"}}]}}]})
            ),
            wanted
        );
        assert_eq!(
            stream(&[
                chat(json!({"role":"assistant","content":"Hel"})),
                chat(json!({"content":"lo"})),
                chat(
                    json!({"tool_calls":[{"index":0,"id":"t1","function":{"name":"find","arguments":"{\"q\""}}]})
                ),
                chat(json!({"tool_calls":[{"index":0,"function":{"arguments":":1}"}}]})),
                json!({"choices":[],"usage":{}}),
            ]),
            wanted
        );
        assert_eq!(
            whole(json!({"content":[{"type":"text","text":"Hello"},
                {"type":"tool_use","id":"t1","name":"find","input":{"q":1}}]})),
            wanted
        );
        assert_eq!(
            stream(&[
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"find","input":{}}}),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":1}"}}),
            ]),
            wanted
        );
        let output = json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}]);
        let said = json!([{"role":"assistant","parts":[{"type":"text","content":"Hello"}]}]);
        assert_eq!(whole(json!({"output":output})), said);
        let delta = json!({"type":"response.output_text.delta","output_index":0,"delta":"Hello"});
        // A stream that broke off has no last event.
        assert_eq!(stream(std::slice::from_ref(&delta)), said);
        assert_eq!(
            stream(&[
                delta,
                json!({"type":"response.completed","response":{"output":output}})
            ]),
            said
        );
    }

    #[test]
    fn answers_stay_within_the_limit() {
        let mut transcript = Transcript::new(4);
        for _ in 0..3 {
            transcript.read_event(r#"{"choices":[{"index":0,"delta":{"content":"abc"}}]}"#);
        }
        let mut content = Content::default();
        content.set_output(transcript);
        assert!(content.truncated);
        assert_eq!(plain(&content.output)[0]["content"], "abca");
    }
}

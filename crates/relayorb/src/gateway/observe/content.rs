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
                .map(|part| OVERHEAD + texts(part))
                .sum::<usize>()
    }
}

/// What each message and each part takes of the size limit besides its text, so that empty ones
/// can't add up to more than the limit.
const OVERHEAD: usize = 32;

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

    /// Makes room for one more message or part, if there is any.
    fn open(&mut self) -> bool {
        self.truncated |= self.left == 0;
        let fits = self.left > 0;
        self.left = self.left.saturating_sub(OVERHEAD);
        fits
    }

    /// Reads messages or parts until the room is full.
    fn each<'a, T>(
        &mut self,
        items: impl IntoIterator<Item = &'a Value>,
        read: impl Fn(&Value, &mut Self) -> T,
    ) -> Vec<T> {
        let mut all = Vec::new();
        for item in items {
            if !self.open() {
                break;
            }
            all.push(read(item, self));
        }
        all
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
        let system = [
            &body["system"],
            &body["instructions"],
            // Google's names, with the text in `parts`.
            &body["systemInstruction"],
            &body["system_instruction"],
        ];
        let system = system.into_iter().filter(|text| !text.is_null());
        let mut messages = room.each(system, |text, room| match text["parts"].is_array() {
            true => Message {
                role: "system".to_owned(),
                ..gemini_message(text, room)
            },
            false => message("system", text, room),
        });
        let mut single = |value: &Value| {
            messages.extend(room.each([value], |value, room| message("user", value, room)));
        };
        match (&body["messages"], &body["input"], &body["commands"]) {
            (Value::Array(items), _, _) | (_, Value::Array(items), _)
                if items.iter().any(Value::is_object) =>
            {
                let mut newest = room.each(items.iter().rev(), item_message);
                newest.reverse();
                messages.extend(newest);
            }
            (_, input @ (Value::String(_) | Value::Array(_)), _) => single(input),
            (_, _, commands) if !commands.is_null() => single(commands),
            _ if !body["prompt"].is_null() => single(&body["prompt"]),
            _ => {
                let contents = body["contents"].as_array().into_iter().flatten();
                let mut newest = room.each(contents.rev(), gemini_message);
                newest.reverse();
                messages.extend(newest);
            }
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
            parts: room.each([item], |item, room| Part::ToolResult {
                id: room.value(&item["tool_call_id"]),
                result: room.value(&item["content"]),
            }),
        };
    }
    let mut message = message(role, &item["content"], room);
    let calls = item["tool_calls"].as_array().into_iter().flatten();
    message.parts.extend(room.each(calls, chat_tool_call));
    message
}

/// One entry of Google's `contents`, or a candidate's `content`.
fn gemini_message(item: &Value, room: &mut Room) -> Message {
    let parts = item["parts"].as_array().into_iter().flatten();
    let role = match item["role"].as_str() {
        Some("model") => "assistant",
        _ => "user",
    };
    Message {
        role: role.to_owned(),
        parts: room.each(parts, |part, room| {
            let (call, result) = (&part["functionCall"], &part["functionResponse"]);
            if call.is_object() {
                Part::ToolCall {
                    id: room.value(&call["id"]),
                    name: room.value(&call["name"]),
                    arguments: room.value(&call["args"]),
                }
            } else if result.is_object() {
                Part::ToolResult {
                    id: room.value(&result["id"]),
                    result: room.value(&result["response"]),
                }
            } else if part["thought"] == true {
                Part::Reasoning(room.value(&part["text"]))
            } else if part["text"].is_string() {
                Part::Text(room.value(&part["text"]))
            } else {
                Part::Other("file".to_owned())
            }
        }),
    }
}

fn chat_tool_call(call: &Value, room: &mut Room) -> Part {
    Part::ToolCall {
        id: room.value(&call["id"]),
        name: room.value(&call["function"]["name"]),
        arguments: room.value(&call["function"]["arguments"]),
    }
}

fn message(role: &str, content: &Value, room: &mut Room) -> Message {
    let role = room.take(role);
    let parts = match content {
        // Embeddings take text as the numbers of its tokens, which nobody can read.
        Value::Array(parts) if parts.iter().any(|part| part.is_number() || part.is_array()) => {
            vec![Part::Other("tokens".to_owned())]
        }
        Value::Array(parts) => room.each(parts, part),
        Value::Null => Vec::new(),
        content => room.each([content], |text, room| Part::Text(room.value(text))),
    };
    Message { role, parts }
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
        Value::Array(items) => room
            .each(items, |item, room| match part(item, room) {
                Part::Text(text) => text,
                Part::Other(kind) => format!("[{kind}]"),
                _ => format!("[{}]", item["type"].as_str().unwrap_or("other")),
            })
            .join("\n"),
        value => room.value(value),
    }
}

/// An answer as it comes in, whole or in pieces.
pub struct Transcript {
    limit: usize,
    room: Room,
    whole: Vec<Message>,
    /// Pieces by the choice and the block they belong to.
    pieces: BTreeMap<(u64, u64), Part>,
}

impl Transcript {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            room: Room::new(limit),
            whole: Vec::new(),
            pieces: BTreeMap::new(),
        }
    }

    /// Reads a complete reply of any API.
    pub fn read(&mut self, reply: &Value) {
        let room = &mut self.room;
        if let Some(choices) = reply["choices"].as_array() {
            self.whole = room.each(choices, |choice, room| {
                if choice["text"].is_string() {
                    return message("assistant", &choice["text"], room);
                }
                let mut message = item_message(&choice["message"], room);
                message.role = "assistant".to_owned();
                message
            });
        } else if let Some(items) = reply["candidates"].as_array() {
            self.whole = room.each(items, |item, room| gemini_message(&item["content"], room));
        } else if let Some(items) = reply["output"].as_array() {
            self.whole = room.each(items, item_message);
        } else if reply["content"].is_array() {
            self.whole = room.each([&reply["content"]], |content, room| {
                message("assistant", content, room)
            });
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
                self.append((index, 0), Part::Text(String::new()), &choice["text"]);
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
        for part in event["candidates"][0]["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let call = &part["functionCall"];
            if call.is_object() {
                let block = 1 + self.pieces.len() as u64;
                let start = Part::ToolCall {
                    id: self.room.value(&call["id"]),
                    name: self.room.value(&call["name"]),
                    arguments: String::new(),
                };
                self.append((0, block), start, &json!(call["args"].to_string()));
            } else if part["thought"] != true {
                self.append((0, 0), Part::Text(String::new()), &part["text"]);
            }
        }
        let block = (0, event["index"].as_u64().unwrap_or(0));
        match event["type"].as_str() {
            Some("content_block_start") => {
                if !self.room.open() {
                    return;
                }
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
                    self.room = Room::new(self.limit);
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
        if !self.pieces.contains_key(&place) && !self.room.open() {
            return;
        }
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
            json!({"systemInstruction":{"parts":[{"text":"Be brief"}]},
                "contents":[{"role":"user","parts":[{"text":"Hi"}]}]}),
            json!({"system_instruction":{"parts":[{"text":"Be brief"}]},
                "contents":[{"role":"user","parts":[{"text":"Hi"}]}]}),
        ] {
            assert_eq!(input(body, 1_000), (wanted.clone(), false));
        }
        let embedded = input(json!({"input":["a","b"]}), 1_000).0;
        assert_eq!(embedded, json!([{"role":"user","content":"a\nb"}]));
    }

    #[test]
    fn long_prompts_keep_the_instructions_and_the_newest_messages() {
        let body = json!({"system":"Rules","messages":[
            {"role":"user","content":"oldest"},
            {"role":"assistant","content":"ééé"},
            {"role":"user","content":"newest"}]});
        // Room for all but the oldest message and most of the second one: 32 for each message and
        // each part, and 32 more bytes of text.
        let (kept, truncated) = input(body, 6 * OVERHEAD + 32);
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
    fn empty_parts_roles_and_numbers_cannot_get_around_the_limit() {
        let bytes = |body: Value| {
            let mut content = Content::default();
            content.set_input(&body, 1_000);
            assert!(content.bytes() < 1_200, "{}", content.bytes());
            (content.input.len(), content.truncated)
        };
        let part = json!({"type":"text","text":""});
        let many = |item: Value| Value::from(vec![item; 5_000]);
        let empty = json!({"role":"user","content":""});
        let result = json!({"type":"tool_result","tool_use_id":"t","content":many(part.clone())});
        for body in [
            json!({"messages":[{"role":"user","content":many(part)}]}),
            json!({"messages":many(empty)}),
            json!({"messages":[{"role":"r".repeat(5_000),"content":"hi"}]}),
            json!({"messages":[{"role":"user","content":[result]}]}),
            json!({"messages":[{"role":"assistant","content":null,"tool_calls":many(json!({}))}]}),
        ] {
            assert!(bytes(body).1);
        }
        for tokens in [many(json!(1)), many(json!([1, 2]))] {
            let body = json!({"input":tokens});
            assert_eq!(bytes(body.clone()), (1, false));
            assert_eq!(input(body, 1_000).0[0]["content"], "[tokens]");
        }
    }

    #[test]
    fn answers_stay_within_the_limit() {
        let mut transcript = Transcript::new(OVERHEAD + 4);
        for _ in 0..3 {
            transcript.read_event(r#"{"choices":[{"index":0,"delta":{"content":"abc"}}]}"#);
        }
        let mut content = Content::default();
        content.set_output(transcript);
        assert!(content.truncated);
        assert_eq!(plain(&content.output)[0]["content"], "abca");
    }
}

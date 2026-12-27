//! What the three APIs call the same things.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::{
    native, Asked, Ran, Talk, LISTED, RAN_CHAT, RAN_MESSAGES, SEARCHED_MESSAGES, SEARCHED_RESPONSES,
};
use crate::gateway::config::Api;

/// One answer of the model.
#[derive(Debug, Default)]
pub struct Round {
    /// What goes back to the model with the next request.
    pub said: Vec<Value>,
    pub calls: Vec<Asked>,
    /// Whether it ended on its own, so that its calls are complete.
    pub whole: bool,
    pub usage: Value,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn without_nulls(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    value
}

impl Round {
    pub fn read(api: Api, answer: &Value) -> Self {
        let list = |name: &str| answer[name].as_array().cloned().unwrap_or_default();
        match api {
            Api::Responses => Self::new(
                api,
                list("output"),
                answer["status"] == "completed",
                answer["usage"].clone(),
            ),
            Api::Messages => Self::new(
                api,
                list("content"),
                answer["stop_reason"] == "tool_use",
                answer["usage"].clone(),
            ),
            _ => {
                let choice = &answer["choices"][0];
                let said = vec![without_nulls(&choice["message"])];
                let whole = is_whole(&choice["finish_reason"]);
                Self::new(api, said, whole, answer["usage"].clone())
            }
        }
    }

    pub fn new(api: Api, mut said: Vec<Value>, whole: bool, usage: Value) -> Self {
        let calls = calls(api, &said);
        if api == Api::Messages {
            // Broken arguments are explained in the result. The provider takes only an object.
            for block in &mut said {
                if block["type"] == "tool_use" && !block["input"].is_object() {
                    block["input"] = json!({});
                }
            }
        }
        Self {
            calls,
            said,
            whole,
            usage,
        }
    }
}

/// Whether a chat completion ended on its own.
pub fn is_whole(reason: &Value) -> bool {
    reason != "length" && reason != "content_filter"
}

/// What an empty result says to those that don't take an empty text.
const NOTHING: &str = "The tool returned nothing.";

fn or_nothing(text: String) -> String {
    match text.trim().is_empty() {
        true => NOTHING.to_owned(),
        false => text,
    }
}

/// The calls in what a model said.
fn calls(api: Api, said: &[Value]) -> Vec<Asked> {
    match api {
        Api::Responses => said
            .iter()
            .filter(|item| item["type"] == "function_call")
            .map(|item| Asked {
                id: text(&item["call_id"]),
                name: text(&item["name"]),
                arguments: text(&item["arguments"]),
            })
            .collect(),
        Api::Messages => said
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .map(|block| Asked {
                id: text(&block["id"]),
                name: text(&block["name"]),
                arguments: match &block["input"] {
                    Value::String(broken) => broken.clone(),
                    input => input.to_string(),
                },
            })
            .collect(),
        _ => said
            .iter()
            .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
            .map(|call| Asked {
                id: text(&call["id"]),
                name: text(&call["function"]["name"]),
                arguments: text(&call["function"]["arguments"]),
            })
            .collect(),
    }
}

impl Ran {
    /// The result as text, for APIs that take nothing else.
    pub fn text(&self) -> String {
        let parts: Vec<String> = self.content.iter().map(readable).collect();
        parts.join("\n")
    }

    /// The same with a word about failure, for APIs that have no field for it.
    fn told(&self) -> String {
        let text = self.text();
        match self.failed {
            true => format!("Error: {text}"),
            false => text,
        }
    }

    /// The content of a result in Anthropic's API, which can show pictures.
    fn blocks(&self) -> Value {
        const PICTURES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];
        let is_shown = |part: &Value| {
            part["type"] == "image" && PICTURES.iter().any(|kind| part["mimeType"] == *kind)
        };
        if !self.content.iter().any(is_shown) {
            return json!([{"type":"text","text":or_nothing(self.text())}]);
        }
        self.content
            .iter()
            .filter(|part| is_shown(part) || !readable(part).trim().is_empty())
            .map(|part| match is_shown(part) {
                true => json!({"type":"image","source":{"type":"base64",
                    "media_type":part["mimeType"],"data":part["data"]}}),
                false => json!({"type":"text","text":readable(part)}),
            })
            .collect()
    }

    /// The items with which a client sees that the gateway ran a tool.
    pub fn shown(&self, api: Api) -> Vec<Value> {
        let Self {
            asked, server, own, ..
        } = self;
        // Chat completions have no form of their own for a search.
        if let Some(pages) = self.pages.as_ref().filter(|_| api != Api::Chat) {
            return native::shown(api, self, pages);
        }
        match api {
            Api::Responses => {
                let output = Value::String(self.text());
                let (output, error) = match self.failed {
                    true => (Value::Null, output),
                    false => (output, Value::Null),
                };
                vec![json!({
                    "id": format!("{RAN_CHAT}{}", asked.id),
                    "type": "mcp_call",
                    "status": if self.failed { "failed" } else { "completed" },
                    "approval_request_id": null,
                    "arguments": asked.arguments,
                    "error": error,
                    "name": own,
                    "output": output,
                    "server_label": server,
                })]
            }
            Api::Messages => {
                let id = format!("{RAN_MESSAGES}{}", asked.id);
                let input = serde_json::from_str(&asked.arguments).ok();
                let input = input.filter(Value::is_object).unwrap_or(json!({}));
                vec![
                    json!({"type":"mcp_tool_use","id":id,"name":own,"server_name":server,
                        "input":input}),
                    json!({"type":"mcp_tool_result","tool_use_id":id,"is_error":self.failed,
                        "content":[{"type":"text","text":or_nothing(self.text())}]}),
                ]
            }
            _ => vec![json!({
                "id": asked.id,
                "server": server,
                "name": own,
                "arguments": asked.arguments,
                "output": self.text(),
                "is_error": self.failed,
            })],
        }
    }
}

/// One part of a tool's result, as text.
fn readable(part: &Value) -> String {
    match part["type"].as_str().unwrap_or_default() {
        "text" => text(&part["text"]),
        "resource_link" => text(&part["uri"]),
        "resource" => match part["resource"]["text"].as_str() {
            Some(inside) => inside.to_owned(),
            None => format!("[{}]", text(&part["resource"]["uri"])),
        },
        kind => format!("[The tool returned something of the type {kind}.]"),
    }
}

/// Adds a round to the next request.
pub fn go_on(api: Api, request: &mut Value, mut said: Vec<Value>, ran: &[Ran]) {
    match api {
        Api::Responses => {
            let results = ran.iter().map(|ran| {
                json!({"type":"function_call_output","call_id":ran.asked.id,"output":ran.told()})
            });
            // A conversation has the rest already, on the provider's side.
            if !request["conversation"].is_null() {
                request["input"] = results.collect();
                return;
            }
            if request["store"] == false {
                // The provider can't look these up, and they say nothing by themselves.
                said.retain(|item| {
                    item["type"] != "reasoning" || item["encrypted_content"].is_string()
                });
            }
            let mut input = match request["input"].take() {
                Value::Array(items) => items,
                Value::Null => Vec::new(),
                text => vec![json!({"role":"user","content":text})],
            };
            input.extend(said);
            input.extend(results);
            request["input"] = input.into();
        }
        Api::Messages => {
            let results: Value = ran
                .iter()
                .map(|ran| {
                    json!({"type":"tool_result","tool_use_id":ran.asked.id,
                        "is_error":ran.failed,"content":ran.blocks()})
                })
                .collect();
            if let Some(messages) = request["messages"].as_array_mut() {
                messages.push(json!({"role":"assistant","content":said}));
                messages.push(json!({"role":"user","content":results}));
            }
        }
        _ => {
            if let Some(messages) = request["messages"].as_array_mut() {
                messages.extend(said);
                messages.extend(ran.iter().map(
                    |ran| json!({"role":"tool","tool_call_id":ran.asked.id,"content":ran.told()}),
                ));
            }
        }
    }
}

/// Adds up numbers, and keeps the latest of everything else.
pub fn add_usage(sum: &mut Value, more: &Value) {
    match (sum, more) {
        (_, Value::Null) => {}
        (Value::Object(sum), Value::Object(more)) => {
            for (name, value) in more {
                add_usage(sum.entry(name.clone()).or_insert(Value::Null), value);
            }
        }
        (sum, Value::Number(more)) if sum.is_number() => {
            *sum = match (sum.as_i64(), more.as_i64()) {
                (Some(sum), Some(more)) => sum.saturating_add(more).into(),
                _ => (sum.as_f64().unwrap_or(0.0) + more.as_f64().unwrap_or(0.0)).into(),
            };
        }
        (sum, more) => *sum = more.clone(),
    }
}

/// Collects what a client gets to see of a round before the last.
pub fn show(api: Api, answer: &Value, ran: &[Ran], shown: &mut Vec<Value>) {
    let said = match api {
        Api::Responses => &answer["output"],
        Api::Messages => &answer["content"],
        // Chat completions have one message, which is the last.
        _ => &Value::Null,
    };
    let said = said.as_array().into_iter().flatten();
    let said = said.filter(|it| it["type"] != "function_call" && it["type"] != "tool_use");
    shown.extend(said.cloned());
    shown.extend(ran.iter().flat_map(|ran| ran.shown(api)));
}

/// The items that say which tools there were.
pub fn lists(talk: &Talk) -> Vec<Value> {
    let lists = talk.lists.iter().enumerate();
    lists
        .map(|(place, (label, tools))| {
            json!({"id":format!("{LISTED}{place}"),"type":"mcp_list_tools",
                "server_label":label,"tools":tools})
        })
        .collect()
}

pub fn put_in_front(talk: &Talk, answer: &mut Value, shown: Vec<Value>) {
    let (field, mut all) = match talk.api {
        Api::Responses => ("output", lists(talk)),
        Api::Messages => ("content", Vec::new()),
        _ => {
            if !shown.is_empty() {
                answer["choices"][0]["message"]["mcp_calls"] = shown.into();
            }
            return;
        }
    };
    all.extend(shown);
    if let Value::Array(last) = answer[field].take() {
        all.extend(last);
    }
    answer[field] = all.into();
}

/// Takes calls out of an answer that the client can do nothing with.
pub fn drop_calls(api: Api, answer: &mut Value, dropped: &BTreeSet<String>) {
    if dropped.is_empty() {
        return;
    }
    let is_dropped = |id: &Value| id.as_str().is_some_and(|id| dropped.contains(id));
    match api {
        Api::Responses => {
            if let Some(output) = answer["output"].as_array_mut() {
                output.retain(|item| {
                    item["type"] != "function_call" || !is_dropped(&item["call_id"])
                });
            }
        }
        Api::Messages => {
            let Some(content) = answer["content"].as_array_mut() else {
                return;
            };
            content.retain(|block| block["type"] != "tool_use" || !is_dropped(&block["id"]));
            let more = content.iter().any(|block| block["type"] == "tool_use");
            if !more && answer["stop_reason"] == "tool_use" {
                answer["stop_reason"] = "end_turn".into();
            }
        }
        _ => {
            let choice = &mut answer["choices"][0];
            let Some(calls) = choice["message"]["tool_calls"].as_array_mut() else {
                return;
            };
            calls.retain(|call| !is_dropped(&call["id"]));
            if calls.is_empty() {
                if let Some(message) = choice["message"].as_object_mut() {
                    message.shift_remove("tool_calls");
                }
                if choice["finish_reason"] == "tool_calls" {
                    choice["finish_reason"] = "stop".into();
                }
            }
        }
    }
}

/// Calls that the gateway ran come back with a conversation's next request. Providers know them
/// only as calls of ordinary tools.
pub mod history {
    use super::*;
    use crate::gateway::mcp::{rounds::shown_as, settings::SEPARATOR};

    fn ran<'a>(value: &'a Value, start: &str) -> Option<&'a str> {
        value.as_str()?.strip_prefix(start)
    }

    /// The model's own ID of a call that the gateway ran.
    fn called(id: &Value) -> Option<&str> {
        ran(id, RAN_MESSAGES).or(ran(id, SEARCHED_MESSAGES))
    }

    fn has_calls(message: &Value) -> bool {
        let blocks = message["content"].as_array().into_iter().flatten();
        blocks
            .into_iter()
            .any(|block| called(&block["id"]).is_some())
    }

    pub fn has_ours(api: Api, request: &Value) -> bool {
        let list = |name: &str| request[name].as_array().into_iter().flatten();
        match api {
            Api::Responses => list("input").any(|item| {
                let starts = [RAN_CHAT, LISTED, SEARCHED_RESPONSES];
                starts.iter().any(|start| ran(&item["id"], start).is_some())
            }),
            Api::Messages => list("messages").any(has_calls),
            Api::Chat => list("messages").any(|message| message.get("mcp_calls").is_some()),
            _ => false,
        }
    }

    fn name(server: &Value, own: &Value) -> String {
        let (server, own) = (text(server), text(own));
        let name = match server.as_str() {
            // A search in the API's own way names no server.
            "relayorb" | "" => own,
            _ => format!("{server}{SEPARATOR}{own}"),
        };
        shown_as(&name, &mut BTreeSet::new())
    }

    /// `with_tools` says whether the request offers any tools. Without them, some providers take
    /// no calls either.
    pub fn restore(api: Api, request: &mut Value, with_tools: bool) {
        let field = match api {
            Api::Responses => "input",
            Api::Messages | Api::Chat => "messages",
            _ => return,
        };
        if !has_ours(api, request) {
            return;
        }
        let Some(items) = request[field].as_array_mut() else {
            return;
        };
        for item in std::mem::take(items) {
            match api {
                Api::Messages => restore_message(item, items),
                Api::Chat => restore_chat(item, items, with_tools),
                _ => restore_item(item, items),
            }
        }
    }

    fn restore_item(item: Value, items: &mut Vec<Value>) {
        // What a search found isn't in it. The answer that came of it follows.
        if ran(&item["id"], LISTED)
            .or(ran(&item["id"], SEARCHED_RESPONSES))
            .is_some()
        {
            return;
        }
        let Some(id) = ran(&item["id"], RAN_CHAT) else {
            items.push(item);
            return;
        };
        let output = match item["error"].as_str() {
            Some(error) => format!("Error: {error}"),
            None => text(&item["output"]),
        };
        items.push(json!({"type":"function_call","call_id":id,
            "name":name(&item["server_label"], &item["name"]),"arguments":item["arguments"]}));
        items.push(json!({"type":"function_call_output","call_id":id,"output":output}));
    }

    /// Puts the calls in front of the answer that came of them.
    fn restore_chat(mut message: Value, messages: &mut Vec<Value>, with_tools: bool) {
        let calls = message
            .as_object_mut()
            .and_then(|message| message.shift_remove("mcp_calls"));
        let calls = calls.as_ref().and_then(Value::as_array);
        for call in calls.into_iter().flatten().filter(|_| with_tools) {
            let mut output = or_nothing(text(&call["output"]));
            if call["is_error"] == true {
                output = format!("Error: {output}");
            }
            // One at a time, because rounds can use the same IDs again.
            messages.push(json!({"role":"assistant","content":null,"tool_calls":[
                {"id":call["id"],"type":"function","function":{
                    "name":name(&call["server"], &call["name"]),"arguments":call["arguments"]}}]}));
            messages.push(json!({"role":"tool","tool_call_id":call["id"],"content":output}));
        }
        messages.push(message);
    }

    /// Splits a message at each place where the gateway ran tools.
    fn restore_message(message: Value, messages: &mut Vec<Value>) {
        if !has_calls(&message) {
            messages.push(message);
            return;
        }
        let blocks = message["content"].as_array().cloned().unwrap_or_default();
        let (mut said, mut results) = (Vec::new(), Vec::new());
        let mut flush = |said: &mut Vec<Value>, results: &mut Vec<Value>| {
            for (role, content) in [("assistant", said), ("user", results)] {
                if !content.is_empty() {
                    messages.push(json!({"role":role,"content":std::mem::take(content)}));
                }
            }
        };
        for block in blocks {
            if let Some(id) = ran(&block["tool_use_id"], SEARCHED_MESSAGES) {
                let text = or_nothing(native::restore(&block["content"]));
                results.push(json!({"type":"tool_result","tool_use_id":id,
                    "is_error":!block["content"].is_array(),
                    "content":[{"type":"text","text":text}]}));
                continue;
            }
            if let Some(id) = ran(&block["tool_use_id"], RAN_MESSAGES) {
                results.push(json!({"type":"tool_result","tool_use_id":id,
                    "is_error":block["is_error"] == true,"content":block["content"]}));
                continue;
            }
            // Something new after results begins the next message.
            if !results.is_empty() {
                flush(&mut said, &mut results);
            }
            said.push(match called(&block["id"]) {
                Some(id) => json!({"type":"tool_use","id":id,
                    "name":name(&block["server_name"], &block["name"]),"input":block["input"]}),
                None => block,
            });
        }
        flush(&mut said, &mut results);
    }
}

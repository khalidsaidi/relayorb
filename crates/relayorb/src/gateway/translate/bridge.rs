//! Sends a chat completion to OpenAI's Responses API, and turns the answer back into one.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{new_id, Reasoning, Translation};
use crate::gateway::{
    config::{Api, Route, Usage},
    provider::{self, Request},
};

/// Whether this is OpenAI's refusal of tools for a model that reasons.
pub fn tools_conflict(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("function tools") && message.contains("reasoning_effort")
}

/// Whether the Responses API can express this chat completion.
pub fn can_bridge(body: &Value) -> bool {
    let mut parts = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten();
    let absent = |field: &str| {
        let value = &body[field];
        value.is_null() || value == false || value.as_f64() == Some(0.0)
    };
    [
        "stop",
        "seed",
        "frequency_penalty",
        "presence_penalty",
        "logit_bias",
        "logprobs",
        "prediction",
    ]
    .into_iter()
    .all(absent)
        && (body["n"].is_null() || body["n"] == 1)
        && parts.all(|part| {
            ["text", "image_url", "file"]
                .iter()
                .any(|kind| part["type"] == *kind)
        })
}

pub fn prepare(mut body: Value, route: &Route, translation: Translation) -> Result<Request> {
    let search = match body.as_object_mut() {
        Some(fields)
            if fields
                .get("web_search_options")
                .is_some_and(Value::is_object) =>
        {
            fields.remove("web_search_options")
        }
        _ => None,
    };
    let chat = provider::prepare_for(Api::Chat, body, route)?;
    let keeps_reasoning = translation.reasoning != Reasoning::Unwanted;
    let mut response = to_response(&chat.body, keeps_reasoning);
    if let Some(options) = search {
        let mut tool = json!({"type":"web_search"});
        if options["search_context_size"].is_string() {
            tool["search_context_size"] = options["search_context_size"].clone();
        }
        if let Some(place) = provider::place(&options) {
            tool["user_location"] = place;
        }
        match response["tools"].as_array_mut() {
            Some(tools) => tools.push(tool),
            None => response["tools"] = json!([tool]),
        }
    }
    let mut request = provider::prepare_for(Api::Responses, response, route)?;
    request.include_usage = chat.include_usage;
    request.translation = Some(translation);
    request.default_limit = chat.default_limit.map(|_| "max_output_tokens");
    Ok(request)
}

/// OpenAI's limit for the ID of a call is 64 characters, and other providers have longer ones.
fn call_id(id: &Value) -> Value {
    match id.as_str() {
        Some(long) if long.len() > 64 => {
            json!(format!("call_{}", hex::encode(&Sha256::digest(long)[..16])))
        }
        _ => id.clone(),
    }
}

fn to_response(chat: &Value, keeps_reasoning: bool) -> Value {
    let mut input: Vec<Value> = Vec::new();
    for message in chat["messages"].as_array().into_iter().flatten() {
        if message["role"] == "tool" {
            let output = plain_text(&message["content"]);
            let id = call_id(&message["tool_call_id"]);
            input.push(json!({"type":"function_call_output","call_id":id,"output":output}));
            continue;
        }
        if let Some(items) = message["reasoning_details"].as_array() {
            let own = items.iter().filter(|item| item["type"] == "reasoning");
            input.extend(own.cloned());
        }
        let content = match &message["content"] {
            Value::Array(parts) if message["role"] == "user" => parts.iter().map(part).collect(),
            Value::Null => Value::Null,
            content => json!(plain_text(content)),
        };
        if !content.is_null() && content != "" {
            input.push(json!({"role":message["role"],"content":content}));
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let function = &call["function"];
            input.push(
                json!({"type":"function_call","call_id":call_id(&call["id"]),
                "name":function["name"],"arguments":function["arguments"]}),
            );
        }
    }
    let mut body = Map::new();
    body.insert("input".into(), json!(input));
    body.insert("store".into(), json!(false));
    for field in [
        "stream",
        "temperature",
        "top_p",
        "parallel_tool_calls",
        "service_tier",
        "user",
    ] {
        if !chat[field].is_null() {
            body.insert(field.into(), chat[field].clone());
        }
    }
    if let Some(limit) = chat["max_completion_tokens"].as_u64() {
        // The Responses API refuses less.
        body.insert("max_output_tokens".into(), json!(limit.max(16)));
    }
    if !chat["reasoning_effort"].is_null() {
        body.insert(
            "reasoning".into(),
            json!({"effort":chat["reasoning_effort"]}),
        );
    }
    if keeps_reasoning {
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    let format = &chat["response_format"];
    if format["type"] == "json_schema" {
        let mut flat = format["json_schema"].clone();
        flat["type"] = json!("json_schema");
        body.insert("text".into(), json!({"format":flat}));
    } else if !format.is_null() {
        body.insert("text".into(), json!({"format":format}));
    }
    if let Some(tools) = chat["tools"].as_array() {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut function = tool["function"].clone();
                function["type"] = json!("function");
                // Here a tool is strict unless it says otherwise.
                function["strict"] = json!(function["strict"] == true);
                function
            })
            .collect();
        body.insert("tools".into(), json!(tools));
    }
    let choice = &chat["tool_choice"];
    if choice["type"] == "function" {
        let name = &choice["function"]["name"];
        body.insert("tool_choice".into(), json!({"type":"function","name":name}));
    } else if !choice.is_null() {
        body.insert("tool_choice".into(), choice.clone());
    }
    Value::Object(body)
}

fn plain_text(content: &Value) -> String {
    match content {
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect(),
        content => content.as_str().unwrap_or_default().to_owned(),
    }
}

fn part(part: &Value) -> Value {
    if part["type"] == "image_url" {
        let image = &part["image_url"];
        let mut input = json!({"type":"input_image","image_url":image["url"]});
        if !image["detail"].is_null() {
            input["detail"] = image["detail"].clone();
        }
        input
    } else if part["type"] == "file" {
        let mut input = part["file"].clone();
        input["type"] = json!("input_file");
        input
    } else {
        json!({"type":"input_text","text":part["text"]})
    }
}

fn finish_reason(response: &Value, has_calls: bool) -> &'static str {
    match response["incomplete_details"]["reason"].as_str() {
        Some("content_filter") => "content_filter",
        Some(_) => "length",
        None if has_calls => "tool_calls",
        None => "stop",
    }
}

/// Goes between two texts of one answer.
const BETWEEN: &str = "\n\n";

/// A source as chat completions show it. `before` is the text of the answer before this part.
fn annotation(source: &Value, before: usize) -> Option<Value> {
    if source["type"] != "url_citation" {
        return None;
    }
    let place = |field: &str| {
        let place = source[field].as_u64()?;
        Some(before + usize::try_from(place).ok()?)
    };
    Some(provider::cited(
        source,
        place("start_index")?,
        place("end_index")?,
    ))
}

/// Puts a complete response into the form of a chat completion.
pub fn completion(response: &Value, usage: Option<Usage>, keeps_reasoning: bool) -> Option<Value> {
    if response["status"] == "failed" {
        return None;
    }
    let (mut texts, mut refusal) = (Vec::new(), Value::Null);
    let (mut calls, mut reasoning) = (Vec::new(), Vec::new());
    let (mut annotations, mut written) = (Vec::new(), 0);
    for item in response["output"].as_array()? {
        match item["type"].as_str() {
            Some("message") => {
                let text = plain_text(&item["content"]);
                let length = text.chars().count();
                texts.push(text);
                let mut start = written;
                for part in item["content"].as_array().into_iter().flatten() {
                    let sources = part["annotations"].as_array().into_iter().flatten();
                    annotations.extend(sources.filter_map(|source| annotation(source, start)));
                    start += part["text"].as_str().map_or(0, |text| text.chars().count());
                    if part["refusal"].is_string() {
                        refusal = part["refusal"].clone();
                    }
                }
                if length > 0 {
                    written += length + BETWEEN.len();
                }
            }
            Some("function_call") => calls.push(json!({"id":item["call_id"],"type":"function",
                "function":{"name":item["name"],"arguments":item["arguments"]}})),
            Some("reasoning") => reasoning.push(item.clone()),
            _ => {}
        }
    }
    texts.retain(|text| !text.is_empty());
    let reason = finish_reason(response, !calls.is_empty());
    let mut message = json!({"role":"assistant","content":null,"refusal":refusal});
    if !texts.is_empty() || calls.is_empty() {
        message["content"] = json!(texts.join(BETWEEN));
    }
    if !annotations.is_empty() {
        message["annotations"] = json!(annotations);
    }
    if !calls.is_empty() {
        message["tool_calls"] = json!(calls);
    }
    if keeps_reasoning && !reasoning.is_empty() {
        message["reasoning_details"] = json!(reasoning);
    }
    let mut usage = usage.map(provider::client_usage);
    if let Some(usage) = &mut usage {
        usage["completion_tokens_details"] = response["usage"]["output_tokens_details"].clone();
    }
    Some(json!({"id":new_id("chatcmpl"),"object":"chat.completion",
        "created":crate::store::now_ms()/1000,"model":response["model"],
        "choices":[{"index":0,"message":message,"finish_reason":reason}],"usage":usage}))
}

/// Turns the events of a response into chat completion chunks.
pub struct Reader {
    id: String,
    created: i64,
    model: Value,
    keeps_reasoning: bool,
    /// The place of each tool call, by its place in the output.
    calls: BTreeMap<u64, usize>,
    has_text: bool,
    /// Characters of the answer so far, and those before the current text.
    written: usize,
    text_start: usize,
    reasoning_tokens: Value,
}

impl Reader {
    pub fn new(keeps_reasoning: bool) -> Self {
        Self {
            id: new_id("chatcmpl"),
            created: crate::store::now_ms() / 1000,
            model: Value::Null,
            keeps_reasoning,
            calls: BTreeMap::new(),
            has_text: false,
            written: 0,
            text_start: 0,
            reasoning_tokens: Value::Null,
        }
    }

    fn envelope(&self, choices: &Value) -> Value {
        json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,
            "model":self.model,"choices":choices})
    }

    fn chunk(&self, delta: &Value, reason: &Value) -> Value {
        self.envelope(&json!([{"index":0,"delta":delta,"finish_reason":reason}]))
    }

    pub fn usage(&self, usage: Usage) -> Value {
        let mut chunk = self.envelope(&json!([]));
        chunk["usage"] = provider::client_usage(usage);
        chunk["usage"]["completion_tokens_details"] = self.reasoning_tokens.clone();
        chunk
    }

    pub fn read(&mut self, event: &Value) -> Option<Value> {
        let place = event["output_index"].as_u64().unwrap_or(0);
        let item = &event["item"];
        let delta = match event["type"].as_str()? {
            "response.created" => {
                self.model = event["response"]["model"].clone();
                json!({"role":"assistant","content":""})
            }
            "response.output_text.delta" => {
                let text = event["delta"].as_str().unwrap_or_default();
                self.written += text.chars().count();
                json!({"content":text})
            }
            "response.output_text.annotation.added" => {
                let source = annotation(&event["annotation"], self.text_start)?;
                json!({"annotations":[source]})
            }
            "response.refusal.delta" => json!({"refusal":event["delta"]}),
            "response.output_item.added" if item["type"] == "message" => {
                if !std::mem::replace(&mut self.has_text, true) {
                    return None;
                }
                self.written += BETWEEN.len();
                self.text_start = self.written;
                json!({"content":BETWEEN})
            }
            "response.output_item.added" if item["type"] == "function_call" => {
                let index = self.calls.len();
                self.calls.insert(place, index);
                json!({"tool_calls":[{"index":index,"id":item["call_id"],"type":"function",
                    "function":{"name":item["name"],"arguments":""}}]})
            }
            "response.function_call_arguments.delta" => {
                let index = self.calls.get(&place)?;
                json!({"tool_calls":[{"index":index,"function":{"arguments":event["delta"]}}]})
            }
            "response.output_item.done" if item["type"] == "reasoning" && self.keeps_reasoning => {
                json!({"reasoning_details":[item]})
            }
            "response.completed" | "response.incomplete" => {
                let response = &event["response"];
                self.reasoning_tokens = response["usage"]["output_tokens_details"].clone();
                let reason = finish_reason(response, !self.calls.is_empty());
                return Some(self.chunk(&json!({}), &json!(reason)));
            }
            _ => return None,
        };
        Some(self.chunk(&delta, &Value::Null))
    }
}

//! Builds the messages, tools and settings of a chat completion.

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{is_openai, model_name, openai_version, Sealed, Tool};
use crate::gateway::config::{Provider, Route, Wire};

/// The field of a function that stands for a tool with plain text input.
pub const TEXT_FIELD: &str = "input";
/// What Google documents for tool calls that another model made.
const NO_THOUGHT: &str = "skip_thought_signature_validator";
/// OpenAI's limit.
const LONGEST_NAME: usize = 64;

/// The name that a provider sees for a tool. It's the same in every request.
pub fn short_name(name: &str) -> String {
    if name.len() <= LONGEST_NAME {
        return name.to_owned();
    }
    let hash = hex::encode(&Sha256::digest(name)[..4]);
    let mut end = LONGEST_NAME - 9;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}_{hash}", &name[..end])
}

pub fn namespaced(namespace: Option<&str>, name: &str) -> String {
    match namespace.map(|space| space.trim_end_matches('_')) {
        Some(space) if !space.is_empty() => short_name(&format!("{space}__{name}")),
        _ => short_name(name),
    }
}

#[derive(Default)]
pub struct Tools {
    pub known: BTreeMap<String, Tool>,
    list: Vec<Value>,
}

impl Tools {
    /// Adds a function. A later one with the same name replaces it.
    pub fn add(&mut self, tool: Tool, definition: &Value, schema: &Value) {
        let name = namespaced(tool.namespace.as_deref(), &tool.name);
        let mut function = json!({"name":name});
        if definition["description"].is_string() {
            function["description"] = definition["description"].clone();
        }
        function["parameters"] = if schema.is_object() {
            schema.clone()
        } else {
            json!({"type":"object","properties":{}})
        };
        if definition["strict"] == true && is_strict(schema) {
            function["strict"] = json!(true);
        }
        self.remove(&name);
        self.known.insert(name, tool);
        self.list
            .push(json!({"type":"function","function":function}));
    }

    pub fn remove(&mut self, name: &str) {
        self.list.retain(|tool| tool["function"]["name"] != name);
    }

    pub fn keep_only(&mut self, names: &[String]) {
        self.list.retain(|tool| {
            names
                .iter()
                .any(|name| tool["function"]["name"] == name.as_str())
        });
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn has(&self, name: &str) -> bool {
        self.list
            .iter()
            .any(|tool| tool["function"]["name"] == name)
    }

    pub fn into_list(self) -> Value {
        Value::Array(self.list)
    }
}

/// Whether OpenAI can guarantee this schema: every object lists all of its fields as required and
/// allows no others.
pub fn is_strict(schema: &Value) -> bool {
    match schema {
        Value::Array(items) => items.iter().all(is_strict),
        Value::Object(fields) => {
            let is_closed = match fields.get("properties").and_then(Value::as_object) {
                Some(properties) => {
                    let required = schema["required"].as_array();
                    schema["additionalProperties"] == false
                        && properties
                            .keys()
                            .all(|name| required.is_some_and(|all| all.contains(&json!(name))))
                }
                None => schema["type"] != "object",
            };
            is_closed && fields.values().all(is_strict)
        }
        _ => true,
    }
}

pub fn text_part(text: &str) -> Value {
    json!({"type":"text","text":text})
}

pub fn image_part(url: &str) -> Value {
    json!({"type":"image_url","image_url":{"url":url}})
}

/// A PDF, as `file_data` with a data URL or as `file_url`.
pub fn file_part(field: &str, value: &str, name: Option<&str>) -> Value {
    let name = name.unwrap_or("document.pdf");
    json!({"type":"file","file":{"filename":name,field:value}})
}

/// The conversation so far, as chat messages.
pub struct Conversation<'a> {
    route: &'a Route,
    messages: Vec<Value>,
    /// Chat completions take only text from a tool, so its images follow all the results.
    images: Vec<Value>,
    thought: Option<Sealed>,
}

impl<'a> Conversation<'a> {
    pub fn new(route: &'a Route) -> Self {
        Self {
            route,
            messages: Vec::new(),
            images: Vec::new(),
            thought: None,
        }
    }

    fn flush_images(&mut self) {
        if !self.images.is_empty() {
            let images = std::mem::take(&mut self.images);
            self.messages.push(json!({"role":"user","content":images}));
        }
    }

    /// Adds instructions. Only OpenAI's own models are sure to take them later on, so others get
    /// those from the user, marked.
    pub fn system(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.flush_images();
        self.thought = None;
        match self.messages.last_mut() {
            Some(first) if first["role"] == "system" => {
                let joined = format!("{}\n\n{text}", first["content"].as_str().unwrap_or(""));
                first["content"] = json!(joined);
            }
            None => self.messages.push(json!({"role":"system","content":text})),
            Some(_) if is_openai(self.route) => {
                self.messages.push(json!({"role":"system","content":text}));
            }
            Some(_) => {
                let text = format!("<system-reminder>\n{text}\n</system-reminder>");
                self.messages.push(json!({"role":"user","content":text}));
            }
        }
    }

    pub fn user(&mut self, parts: Vec<Value>) {
        if parts.is_empty() {
            return;
        }
        self.flush_images();
        self.thought = None;
        // Not every server takes a list when there is only text.
        let texts: Option<Vec<&str>> = parts.iter().map(|part| part["text"].as_str()).collect();
        let content = match texts {
            Some(texts) => json!(texts.join("\n")),
            None => Value::Array(parts),
        };
        self.messages.push(json!({"role":"user","content":content}));
    }

    /// Keeps what the model thought for its next message.
    pub fn thought(&mut self, value: &Value) {
        if let Some(mut sealed) = Sealed::open(value, &model_name(self.route)) {
            if let Some(earlier) = self.thought.take() {
                sealed.text.insert_str(0, &earlier.text);
                sealed.items.splice(0..0, earlier.items);
                sealed.thought = sealed.thought.or(earlier.thought);
            }
            self.thought = Some(sealed);
        }
    }

    fn assistant(&mut self) -> &mut Value {
        self.flush_images();
        if self
            .messages
            .last()
            .is_none_or(|message| message["role"] != "assistant")
        {
            self.messages
                .push(json!({"role":"assistant","content":null}));
        }
        let message = self.messages.last_mut().expect("a message was just added");
        if let Some(sealed) = &self.thought {
            if !sealed.text.is_empty() {
                message[&sealed.field] = json!(sealed.text);
            }
            if !sealed.items.is_empty() {
                message["reasoning_details"] = json!(sealed.items);
            }
        }
        message
    }

    pub fn answer(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let content = &mut self.assistant()["content"];
        *content = json!(format!("{}{text}", content.as_str().unwrap_or("")));
    }

    pub fn call(&mut self, id: &str, name: &str, arguments: &Value) {
        let mut call = json!({"id":id,"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}});
        let signature = self
            .thought
            .as_mut()
            .and_then(|sealed| sealed.thought.take());
        if let Some(signature) = signature.filter(|_| self.is_gemini()) {
            call["extra_content"] = json!({"google":{"thought_signature":signature}});
        }
        let message = self.assistant();
        match message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            Some(calls) => calls.push(call),
            None => message["tool_calls"] = json!([call]),
        }
    }

    pub fn result(&mut self, id: &str, text: &str, images: Vec<Value>) {
        self.thought = None;
        let mut text = text.to_owned();
        if !images.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text += "[Its images follow in the next user message.]";
        }
        self.images.extend(images);
        self.messages
            .push(json!({"role":"tool","tool_call_id":id,"content":text}));
    }

    fn is_gemini(&self) -> bool {
        self.route.wire() == Wire::Openai
            && (self.route.provider == Provider::Vertex
                || self
                    .route
                    .named()
                    .is_some_and(|named| named.name == "gemini"))
    }

    pub fn finish(mut self) -> Result<Vec<Value>> {
        self.flush_images();
        let provider = self.route.named().map(|named| named.name);
        let is_gemini = self.is_gemini();
        for message in &mut self.messages {
            let Some(first) = message
                .get_mut("tool_calls")
                .and_then(|calls| calls.get_mut(0))
            else {
                continue;
            };
            if is_gemini && first["extra_content"].is_null() {
                first["extra_content"] = json!({"google":{"thought_signature":NO_THOUGHT}});
            }
            // These refuse a tool call without it, even when another model made the call.
            if matches!(provider, Some("deepseek" | "moonshot"))
                && message["reasoning_content"].is_null()
            {
                message["reasoning_content"] = json!("");
            }
        }
        ensure!(
            self.messages
                .iter()
                .any(|message| message["role"] != "system"),
            "send at least one message from the user"
        );
        Ok(self.messages)
    }
}

/// Settings that both APIs share.
pub fn settings(chat: &mut Map<String, Value>, body: &Value, route: &Route) -> Result<()> {
    if body["stream"] == true {
        chat.insert("stream".into(), json!(true));
    }
    // OpenAI's reasoning models accept only the defaults.
    if openai_version(route).is_none() {
        for field in ["temperature", "top_p"] {
            if !body[field].is_null() {
                chat.insert(field.into(), body[field].clone());
            }
        }
    }
    Ok(())
}

pub fn response_format(name: &str, schema: &Value, strict: bool) -> Result<Value> {
    schema
        .as_object()
        .context("the format needs a JSON schema")?;
    let mut format = json!({"name":name,"schema":schema});
    if strict && is_strict(schema) {
        format["strict"] = json!(true);
    }
    Ok(json!({"type":"json_schema","json_schema":format}))
}

/// Asks for one tool call at a time. The answer is cut to one anyway.
pub fn one_call(chat: &mut Map<String, Value>, route: &Route) {
    // Cohere refuses the field.
    if route.named().is_none_or(|named| named.name != "cohere") {
        chat.insert("parallel_tool_calls".into(), json!(false));
    }
}

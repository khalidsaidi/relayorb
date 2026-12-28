//! Google's Gemini API, which Gemini CLI and Google's SDKs speak.

use std::collections::VecDeque;

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};

use super::{
    chat::{self, file_part, image_part, short_name, text_part, Conversation, Tools},
    effort, new_id, Block, End, Reasoning, Tool, Translation,
};
use crate::gateway::config::{Api, Route, Usage, Wire};

/// A field, which Google takes in either spelling.
fn field<'a>(value: &'a Value, name: &str) -> &'a Value {
    if !value[name].is_null() {
        return &value[name];
    }
    let mut snake = String::new();
    for letter in name.chars() {
        if letter.is_ascii_uppercase() {
            snake.push('_');
        }
        snake.push(letter.to_ascii_lowercase());
    }
    &value[&snake]
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

pub fn to_chat(body: &Value, route: &Route) -> Result<(Value, Translation)> {
    ensure!(
        field(body, "cachedContent").is_null(),
        "cachedContent needs what Google stores. Send the whole conversation in contents"
    );
    let mut translation = Translation::new(Api::Gemini, route);
    let settings = field(body, "generationConfig");
    let thinking = field(settings, "thinkingConfig");
    translation.reasoning = if field(thinking, "includeThoughts") == true {
        Reasoning::Shown
    } else {
        Reasoning::Sealed
    };

    let mut talk = Conversation::new(route);
    talk.system(&system(field(body, "systemInstruction")));
    let contents = match &body["contents"] {
        Value::Array(contents) if !contents.is_empty() => contents.iter().collect(),
        content @ Value::Object(_) => vec![content],
        _ => bail!("contents must be a nonempty list"),
    };
    let mut calls = Calls::default();
    for content in contents {
        add_content(&mut talk, &mut calls, content)?;
    }

    let mut chat = Map::new();
    chat.insert("model".into(), body["model"].clone());
    chat.insert("messages".into(), json!(talk.finish()?));
    let shared = json!({"stream":body["stream"],"temperature":settings["temperature"],
        "top_p":field(settings, "topP")});
    chat::settings(&mut chat, &shared, route)?;
    ensure!(
        field(settings, "candidateCount")
            .as_u64()
            .is_none_or(|count| count == 1),
        "ask for one candidate at a time"
    );
    ensure!(
        list(field(settings, "responseModalities")).all(|kind| kind
            .as_str()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("text"))),
        "only text can be made here"
    );
    let limit = field(settings, "maxOutputTokens");
    if !limit.is_null() {
        // The caller applies the route's own limit.
        chat.insert("max_completion_tokens".into(), limit.clone());
    }
    let budget = field(thinking, "thinkingBudget").as_i64();
    let level = field(thinking, "thinkingLevel")
        .as_str()
        .map(str::to_ascii_lowercase);
    let wanted = match (level.as_deref(), budget) {
        (Some(level), _) => Some(level),
        (None, Some(0)) => Some("none"),
        (None, Some(1..4_096)) => Some("low"),
        (None, Some(4_096..16_384)) => Some("medium"),
        (None, Some(16_384..)) => Some("high"),
        // The model decides.
        (None, _) => None,
    };
    if let Some(effort) = wanted.and_then(|_| effort(route, wanted)) {
        chat.insert("reasoning_effort".into(), json!(effort));
    }
    // The answer is cut here, as for Claude's clients.
    for stop in list(field(settings, "stopSequences")) {
        let stop = stop.as_str().context("invalid stop sequence")?;
        if !stop.is_empty() {
            translation.stops.push(stop.to_owned());
        }
    }
    if let Some(format) = format(settings, route)? {
        chat.insert("response_format".into(), format);
    }
    add_tools(&mut chat, &mut translation, body)?;
    Ok((Value::Object(chat), translation))
}

/// Instructions, which come as one or more parts, or as text.
fn system(value: &Value) -> String {
    let texts: Vec<&str> = match value {
        Value::String(text) => vec![text],
        value => list(&value["parts"])
            .chain(Some(&value["parts"]).filter(|parts| parts.is_object()))
            .filter_map(|part| part["text"].as_str())
            .collect(),
    };
    texts.join("\n\n")
}

/// Pairs calls with their results. Older models and clients give no IDs.
#[derive(Default)]
struct Calls {
    made: usize,
    open: VecDeque<(String, String)>,
}

impl Calls {
    fn make(&mut self, name: &str, id: Option<&str>) -> String {
        self.made += 1;
        let id = id.map_or_else(|| format!("call_{}", self.made), super::call_id);
        self.open.push_back((name.to_owned(), id.clone()));
        id
    }

    fn answer(&mut self, name: &str, id: Option<&str>) -> Result<String> {
        let id = id.map(super::call_id);
        let found = self.open.iter().position(|(open, open_id)| match &id {
            Some(id) => open_id == id,
            None => open == name,
        });
        let call = found.and_then(|index| self.open.remove(index));
        call.map(|(_, id)| id)
            .with_context(|| format!("there is a result of {name}, which nobody called"))
    }
}

fn add_content(talk: &mut Conversation, calls: &mut Calls, content: &Value) -> Result<()> {
    let is_model = match content["role"].as_str() {
        None | Some("user" | "function" | "tool") => false,
        Some("model") => true,
        Some(role) => bail!("the role {role} isn't user or model"),
    };
    let mut parts = Vec::new();
    for part in list(&content["parts"]) {
        let (call, result) = (field(part, "functionCall"), field(part, "functionResponse"));
        if is_model {
            if let Some(sealed) = unseal(field(part, "thoughtSignature")) {
                talk.thought(&json!(sealed));
            }
        }
        if part["thought"] == true {
            continue;
        }
        if call.is_object() {
            let name = call["name"]
                .as_str()
                .context("a functionCall has no name")?;
            let arguments = match &call["args"] {
                Value::Null => json!({}),
                arguments => arguments.clone(),
            };
            let id = calls.make(name, call["id"].as_str());
            talk.call(&id, &short_name(name), &arguments);
        } else if result.is_object() {
            let name = result["name"].as_str().unwrap_or_default();
            let id = calls.answer(name, result["id"].as_str())?;
            let images = list(&result["parts"]).map(image).collect::<Result<_>>()?;
            talk.result(&id, &result_text(&result["response"]), images);
        } else if let Some(text) = part["text"].as_str() {
            if is_model {
                talk.answer(text);
            } else if !text.is_empty() {
                parts.push(text_part(text));
            }
        } else if !is_model {
            parts.push(image(part)?);
        }
    }
    talk.user(parts);
    Ok(())
}

/// Most tools answer with one field of text.
fn result_text(response: &Value) -> String {
    let only = response
        .as_object()
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| fields.values().next()?.as_str());
    match only {
        Some(text) if response["error"].is_null() => text.to_owned(),
        _ => response.to_string(),
    }
}

fn image(part: &Value) -> Result<Value> {
    let data = field(part, "inlineData");
    if let (Some(kind), Some(bytes)) = (field(data, "mimeType").as_str(), data["data"].as_str()) {
        if kind.starts_with("image/") {
            return Ok(image_part(&format!("data:{kind};base64,{bytes}")));
        }
        if kind == "application/pdf" {
            let data = format!("data:{kind};base64,{bytes}");
            return Ok(file_part("file_data", &data, None));
        }
        bail!("{kind} can't be sent to this model here. Send text, images or PDFs");
    }
    let file = field(part, "fileData");
    let kind = field(file, "mimeType").as_str().unwrap_or("image/");
    match field(file, "fileUri").as_str() {
        Some(url) if url.starts_with("https://") && kind == "application/pdf" => {
            Ok(file_part("file_url", url, None))
        }
        Some(url) if url.starts_with("https://") && kind.starts_with("image/") => {
            Ok(image_part(url))
        }
        Some(_) => bail!("send files as inlineData, because this model can't read Google's"),
        None => {
            let name = part.as_object().and_then(|fields| fields.keys().next());
            let name = name.map_or("empty", String::as_str);
            bail!("{name} parts aren't supported here")
        }
    }
}

fn format(settings: &Value, route: &Route) -> Result<Option<Value>> {
    let kind = field(settings, "responseMimeType").as_str();
    ensure!(
        matches!(kind, None | Some("text/plain" | "application/json")),
        "responseMimeType must be text/plain or application/json"
    );
    let schema = ["responseJsonSchema", "responseSchema"]
        .iter()
        .map(|name| field(settings, name))
        .find(|schema| schema.is_object());
    if let Some(schema) = schema {
        return chat::response_format("answer", &json_schema(schema), true).map(Some);
    }
    // Claude has no such mode, and follows the instructions that go with it.
    let is_json = kind == Some("application/json") && route.wire() != Wire::Anthropic;
    Ok(is_json.then(|| json!({"type":"json_object"})))
}

/// Google's schemas are JSON schemas with a few names of their own.
fn json_schema(schema: &Value) -> Value {
    let Some(fields) = schema.as_object() else {
        return schema.clone();
    };
    let mut plain = Map::new();
    for (name, value) in fields {
        match name.as_str() {
            "type" if value.is_string() => {
                let kind = value.as_str().unwrap_or_default().to_ascii_lowercase();
                let nullable = schema["nullable"] == true;
                let kind = if nullable {
                    json!([kind, "null"])
                } else {
                    json!(kind)
                };
                plain.insert(name.clone(), kind);
            }
            "nullable" | "propertyOrdering" | "property_ordering" => {}
            // The names here are the client's own.
            "properties" | "$defs" | "defs" => {
                let named = value.as_object().into_iter().flatten();
                let named: Map<String, Value> = named
                    .map(|(name, schema)| (name.clone(), json_schema(schema)))
                    .collect();
                plain.insert(name.clone(), Value::Object(named));
            }
            "items" | "additionalProperties" => {
                plain.insert(name.clone(), json_schema(value));
            }
            "anyOf" | "any_of" => {
                plain.insert("anyOf".into(), list(value).map(json_schema).collect());
            }
            // Sizes come as text, as Google writes large numbers.
            "minItems" | "maxItems" | "minLength" | "maxLength" | "minProperties"
            | "maxProperties"
                if value.is_string() =>
            {
                let number = value.as_str().and_then(|text| text.parse::<u64>().ok());
                plain.insert(name.clone(), json!(number));
            }
            _ => {
                plain.insert(name.clone(), value.clone());
            }
        }
    }
    Value::Object(plain)
}

fn add_tools(
    chat: &mut Map<String, Value>,
    translation: &mut Translation,
    body: &Value,
) -> Result<()> {
    let mut tools = Tools::default();
    let mut hosted = None;
    for tool in list(&body["tools"]) {
        for function in list(field(tool, "functionDeclarations")) {
            let name = function["name"]
                .as_str()
                .context("a function has no name")?;
            let known = Tool {
                name: name.to_owned(),
                namespace: None,
                custom: false,
            };
            let schema = match field(function, "parametersJsonSchema") {
                Value::Null => json_schema(&function["parameters"]),
                schema => schema.clone(),
            };
            tools.add(known, function, &schema);
        }
        let other = tool.as_object().into_iter().flatten().find(|(name, _)| {
            !["functionDeclarations", "function_declarations"].contains(&name.as_str())
        });
        hosted = hosted.or(other.map(|(name, _)| name));
    }
    if let Some(kind) = hosted {
        bail!(
            "{kind} runs on Google's servers, which this gateway can't price. Give the model a \
             function that does the same"
        );
    }
    if tools.is_empty() {
        return Ok(());
    }
    let choice = field(field(body, "toolConfig"), "functionCallingConfig");
    let names: Vec<String> = list(field(choice, "allowedFunctionNames"))
        .filter_map(|name| name.as_str().map(short_name))
        .collect();
    if !names.is_empty() {
        tools.keep_only(&names);
        ensure!(
            !tools.is_empty(),
            "allowedFunctionNames has no function that is in tools"
        );
    }
    let mode = choice["mode"].as_str().unwrap_or("AUTO");
    match mode.to_ascii_uppercase().as_str() {
        "ANY" => chat.insert("tool_choice".into(), json!("required")),
        "NONE" => chat.insert("tool_choice".into(), json!("none")),
        _ => None,
    };
    translation.tools.clone_from(&tools.known);
    chat.insert("tools".into(), tools.into_list());
    Ok(())
}

/// Google's SDKs read a signature as base64.
fn seal(sealed: &str) -> String {
    STANDARD.encode(sealed)
}

fn unseal(value: &Value) -> Option<String> {
    String::from_utf8(STANDARD.decode(value.as_str()?).ok()?).ok()
}

/// A high estimate of a prompt's tokens.
pub fn count_tokens(body: &Value) -> u64 {
    fn bytes(value: &Value) -> u64 {
        const IMAGE_BYTES: u64 = 3 * 1_600;
        match value {
            Value::Object(_) if !field(value, "inlineData").is_null() => IMAGE_BYTES,
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| name.len() as u64 + 4 + bytes(value))
                .sum(),
            Value::Array(items) => items.iter().map(|item| 1 + bytes(item)).sum(),
            value => value.to_string().len() as u64,
        }
    }
    let request = match field(body, "generateContentRequest") {
        Value::Null => body,
        request => request,
    };
    let parts = [
        &request["contents"],
        &request["tools"],
        field(request, "systemInstruction"),
    ];
    parts.into_iter().map(bytes).sum::<u64>().div_ceil(3).max(1)
}

/// Writes answers as Gemini does.
pub struct Writer {
    id: String,
    model: String,
    /// What the model thought, which goes with the next part.
    sealed: Option<String>,
}

impl Writer {
    pub fn new(translation: &Translation) -> Self {
        Self {
            id: new_id("resp"),
            model: translation.model.clone(),
            sealed: None,
        }
    }

    fn chunk(&self, parts: Vec<Value>) -> Value {
        json!({"candidates":[{"content":{"role":"model","parts":parts},"index":0}],
            "modelVersion":self.model,"responseId":self.id})
    }

    fn ended(&self, parts: Vec<Value>, end: &End, used: Option<Usage>) -> Value {
        let mut chunk = self.chunk(parts);
        chunk["candidates"][0]["finishReason"] = json!(match end {
            End::Length => "MAX_TOKENS",
            End::Refusal => "SAFETY",
            End::Turn | End::Tools | End::Stop(_) => "STOP",
        });
        let usage = used.unwrap_or_default();
        let input = usage.total_input();
        chunk["usageMetadata"] = json!({"promptTokenCount":input,
            "candidatesTokenCount":usage.output,
            "totalTokenCount":input.saturating_add(usage.output),
            "cachedContentTokenCount":usage.cache_read});
        chunk
    }
}

/// A part of an answer, with what the model thought before it.
fn part(block: &Block, sealed: Option<String>) -> Option<Value> {
    let mut part = match block {
        Block::Reasoning { text, .. } if text.is_empty() => return None,
        Block::Reasoning { text, .. } => return Some(json!({"text":text,"thought":true})),
        Block::Text(text) => json!({"text":text}),
        Block::Call(call) => {
            json!({"functionCall":{"id":call.id,"name":call.tool.name,"args":call.input()}})
        }
    };
    if let Some(sealed) = sealed {
        part["thoughtSignature"] = json!(seal(&sealed));
    }
    Some(part)
}

impl super::Writer for Writer {
    fn start(&mut self, model: &str) -> Vec<Value> {
        model.clone_into(&mut self.model);
        Vec::new()
    }

    fn open(&mut self, _: usize, _: &Block) -> Vec<Value> {
        Vec::new()
    }

    fn delta(&mut self, _: usize, block: &Block, more: &str) -> Vec<Value> {
        let part = match block {
            Block::Reasoning { .. } => json!({"text":more,"thought":true}),
            Block::Text(_) => match self.sealed.take() {
                Some(sealed) => json!({"text":more,"thoughtSignature":seal(&sealed)}),
                None => json!({"text":more}),
            },
            // Clients expect a call in one piece.
            Block::Call(_) => return Vec::new(),
        };
        vec![self.chunk(vec![part])]
    }

    fn close(&mut self, _: usize, block: &Block) -> Vec<Value> {
        match block {
            Block::Reasoning { sealed, .. } => {
                self.sealed = Some(sealed.clone());
                Vec::new()
            }
            Block::Text(_) => Vec::new(),
            Block::Call(_) => {
                let part = part(block, self.sealed.take());
                vec![self.chunk(part.into_iter().collect())]
            }
        }
    }

    fn finish(&mut self, _: &[Block], end: &End, used: Option<Usage>) -> Vec<Value> {
        vec![self.ended(vec![json!({"text":""})], end, used)]
    }

    fn fail(&mut self, _: &[Block], message: &str, too_long: bool) -> Value {
        let (code, status) = if too_long {
            (400, "INVALID_ARGUMENT")
        } else {
            (500, "INTERNAL")
        };
        json!({"error":{"code":code,"message":message,"status":status}})
    }

    fn whole(&self, blocks: &[Block], end: &End, used: Option<Usage>) -> Value {
        let mut sealed = None;
        let mut parts = Vec::new();
        for block in blocks {
            if let Block::Reasoning { sealed: own, .. } = block {
                parts.extend(part(block, None));
                sealed = Some(own.clone());
            } else {
                parts.extend(part(block, sealed.take()));
            }
        }
        self.ended(parts, end, used)
    }
}

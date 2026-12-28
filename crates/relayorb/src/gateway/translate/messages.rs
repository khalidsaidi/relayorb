//! Anthropic's Messages API.

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};

use super::{
    chat::{self, file_part, image_part, short_name, text_part, Conversation, Tools},
    effort, new_id, Block, End, Reasoning, Tool, Translation,
};
use crate::gateway::config::{Api, Route, Usage};

/// What Claude Code puts first in its system prompt for Anthropic's own accounting.
const BILLING: &str = "x-anthropic-billing-header:";

pub fn to_chat(body: &Value, route: &Route) -> Result<(Value, Translation)> {
    for field in ["container", "mcp_servers"] {
        let value = &body[field];
        ensure!(
            value.is_null() || value.as_array().is_some_and(Vec::is_empty),
            "{field} works only with Claude models. Remove it, or choose a Claude model"
        );
    }
    let mut translation = Translation::new(Api::Messages, route);
    let messages = body["messages"]
        .as_array()
        .filter(|messages| !messages.is_empty())
        .context("messages must be a nonempty array")?;
    let mut request = Reader {
        talk: Conversation::new(route),
        tools: Tools::default(),
        deferred: Vec::new(),
        effort: &body["output_config"]["effort"],
    };
    let mut server_tool = None;
    for tool in body["tools"].as_array().into_iter().flatten() {
        if !request.tool(tool)? {
            server_tool = server_tool.or(tool["type"].as_str());
        }
    }
    let searches = |tool: &Value| {
        let kind = tool["type"].as_str();
        kind.is_some_and(|kind| kind.starts_with("tool_search_"))
    };
    if body["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(searches))
    {
        // Anthropic would run the search. Without it, the model gets all the tools at once.
        for tool in request.deferred.clone() {
            request.offer(tool);
        }
    }
    request.system(&body["system"])?;
    for message in messages {
        request.message(message)?;
    }
    let Reader {
        talk,
        tools,
        effort: wanted,
        ..
    } = request;
    // Claude Code searches with a request of its own, which has only this tool.
    if let Some(kind) = server_tool {
        bail!(
            "{} can't run Anthropic's {kind} tool. Use a Claude model for it, or a client-side \
             tool instead. In Claude Code, turn it off with --disallowedTools WebSearch and add a \
             search MCP server",
            route.model
        );
    }

    let mut chat = Map::new();
    chat.insert("model".into(), body["model"].clone());
    chat.insert("messages".into(), json!(talk.finish()?));
    chat::settings(&mut chat, body, route)?;
    let thinking = &body["thinking"];
    let wanted = match (thinking["type"].as_str(), wanted.as_str()) {
        (Some("disabled"), _) => Some("none"),
        (_, Some(effort)) => Some(effort),
        (Some("enabled"), None) => match thinking["budget_tokens"].as_u64() {
            Some(..4_096) => Some("low"),
            Some(..16_384) => Some("medium"),
            _ => Some("high"),
        },
        (Some(_), None) => Some("high"),
        (None, None) => None,
    };
    if let Some(effort) = effort(route, wanted) {
        chat.insert("reasoning_effort".into(), json!(effort));
    }
    if matches!(thinking["type"].as_str(), Some("enabled" | "adaptive")) {
        translation.reasoning = if thinking["display"] == "omitted" {
            Reasoning::Sealed
        } else {
            Reasoning::Shown
        };
    }
    // The answer is cut at these here. Some providers refuse them, some look for them in the
    // reasoning too, and none say which one they met.
    for stop in body["stop_sequences"].as_array().into_iter().flatten() {
        let stop = stop.as_str().context("invalid stop sequence")?;
        if !stop.is_empty() {
            translation.stops.push(stop.to_owned());
        }
    }
    let format = [&body["output_config"]["format"], &body["output_format"]]
        .into_iter()
        .find(|format| !format.is_null());
    if let Some(format) = format {
        ensure!(
            format["type"] == "json_schema",
            "the output format must be a json_schema"
        );
        let format = chat::response_format("answer", &format["schema"], true)?;
        chat.insert("response_format".into(), format);
    }
    if !tools.is_empty() {
        let choice = &body["tool_choice"];
        let choose = match choice["type"].as_str() {
            Some("any") => json!("required"),
            Some("none") => json!("none"),
            Some("tool") => {
                let name = choice["name"]
                    .as_str()
                    .context("tool_choice needs a name")?;
                json!({"type":"function","function":{"name":short_name(name)}})
            }
            _ => json!("auto"),
        };
        if !choice.is_null() {
            chat.insert("tool_choice".into(), choose);
        }
        if choice["disable_parallel_tool_use"] == true {
            translation.one_call = true;
            chat::one_call(&mut chat, route);
        }
        translation.tools.clone_from(&tools.known);
        chat.insert("tools".into(), tools.into_list());
    }
    Ok((Value::Object(chat), translation))
}

/// Reads a request into a conversation and the tools that are offered at its end.
struct Reader<'a> {
    talk: Conversation<'a>,
    tools: Tools,
    /// Tools that only a later message offers.
    deferred: Vec<&'a Value>,
    effort: &'a Value,
}

impl<'a> Reader<'a> {
    /// Adds a tool, or says that only Anthropic can run it.
    fn tool(&mut self, tool: &'a Value) -> Result<bool> {
        let name = tool["name"].as_str().unwrap_or_default();
        match tool["type"].as_str() {
            None | Some("custom") => {}
            // Claude knows these without a description, and the client runs them.
            Some(kind)
                if ["bash_", "text_editor_", "memory_", "computer_"]
                    .iter()
                    .any(|start| kind.starts_with(start)) =>
            {
                bail!(
                    "only Claude models know the {kind} tool. Define it as a custom tool with an \
                     input_schema, or choose a Claude model"
                )
            }
            Some(kind) if kind.starts_with("tool_search_") => return Ok(true),
            Some(_) => return Ok(false),
        }
        ensure!(!name.is_empty(), "a tool has no name");
        if tool["defer_loading"] == true {
            self.deferred.push(tool);
        } else {
            self.offer(tool);
        }
        Ok(true)
    }

    fn offer(&mut self, definition: &Value) {
        let name = definition["name"].as_str().unwrap_or_default().to_owned();
        let tool = Tool {
            name,
            namespace: None,
            custom: false,
        };
        self.tools
            .add(tool, definition, &definition["input_schema"]);
    }

    fn offer_deferred(&mut self, reference: &Value) {
        let name = [&reference["tool_name"], &reference["name"]]
            .into_iter()
            .find(|name| name.is_string());
        let found = name.and_then(|name| self.deferred.iter().find(|tool| tool["name"] == *name));
        if let Some(tool) = found.copied() {
            self.offer(tool);
        }
    }

    fn system(&mut self, system: &Value) -> Result<()> {
        let mut texts = Vec::new();
        match system {
            Value::String(text) => texts.push(text.as_str()),
            Value::Array(blocks) => {
                for block in blocks {
                    texts.push(block["text"].as_str().context("system takes only text")?);
                }
            }
            Value::Null => {}
            _ => bail!("system must be text"),
        }
        texts.retain(|text| !text.is_empty() && !text.starts_with(BILLING));
        self.talk.system(&texts.join("\n\n"));
        Ok(())
    }

    fn message(&mut self, message: &'a Value) -> Result<()> {
        let blocks = match &message["content"] {
            Value::String(text) => vec![text_part(text)],
            Value::Array(blocks) => blocks.clone(),
            _ => bail!("message content must be text or a list of blocks"),
        };
        match message["role"].as_str() {
            Some("user") => self.user(&blocks),
            Some("assistant") => self.assistant(&blocks),
            Some("system") => {
                if message["output_config"]["effort"].is_string() {
                    self.effort = &message["output_config"]["effort"];
                }
                self.change(&blocks);
                Ok(())
            }
            _ => bail!("a message must be from the user or the assistant"),
        }
    }

    /// New instructions and tools partway through a conversation.
    fn change(&mut self, blocks: &[Value]) {
        let mut texts = Vec::new();
        for block in blocks {
            let tool = &block["tool"];
            match block["type"].as_str() {
                Some("tool_addition") if tool["type"] == "tool_definition" => {
                    self.offer(&tool["definition"]);
                }
                Some("tool_addition") => self.offer_deferred(tool),
                Some("tool_removal") => {
                    let name = tool["name"].as_str().unwrap_or_default();
                    self.tools.remove(&short_name(name));
                }
                _ => texts.extend(block["text"].as_str()),
            }
        }
        self.talk.system(&texts.join("\n\n"));
    }

    fn user(&mut self, blocks: &[Value]) -> Result<()> {
        for block in blocks {
            if block["type"] == "tool_result" {
                self.result(block)?;
            }
        }
        let mut parts = Vec::new();
        for block in blocks {
            match block["type"].as_str() {
                Some("tool_result") => {}
                Some("text") => {
                    let text = block["text"].as_str().context("invalid text block")?;
                    if !text.is_empty() {
                        parts.push(text_part(text));
                    }
                }
                Some("image") => parts.push(image(block)?),
                Some("document") if document(block).is_none() => parts.push(pdf(block)?),
                Some(kind) => match other_text(block) {
                    Some(text) => parts.push(text_part(&text)),
                    None => bail!("{kind} blocks work only with Claude models"),
                },
                None => bail!("a content block has no type"),
            }
        }
        self.talk.user(parts);
        Ok(())
    }

    fn result(&mut self, block: &Value) -> Result<()> {
        let id = block["tool_use_id"]
            .as_str()
            .context("a tool_result has no tool_use_id")?;
        let (mut texts, mut images) = (Vec::new(), Vec::new());
        match &block["content"] {
            Value::String(text) => texts.push(text.clone()),
            Value::Array(parts) => {
                for part in parts {
                    match part["type"].as_str() {
                        Some("text") => texts.extend(part["text"].as_str().map(str::to_owned)),
                        Some("image") => images.push(image(part)?),
                        Some("tool_reference") => {
                            self.offer_deferred(part);
                            let name = part["tool_name"].as_str().unwrap_or_default();
                            texts.push(format!("The tool {name} is available now."));
                        }
                        // To refuse it would end the conversation, which can't lose it again.
                        kind => texts.push(other_text(part).unwrap_or_else(|| {
                            format!(
                                "[This model can't read the {} here.]",
                                kind.unwrap_or("part")
                            )
                        })),
                    }
                }
            }
            _ => {}
        }
        let mut text = texts.join("\n");
        if block["is_error"] == true && !text.starts_with("Error") {
            text.insert_str(0, "Error: ");
        }
        self.talk.result(id, &text, images);
        Ok(())
    }

    fn assistant(&mut self, blocks: &[Value]) -> Result<()> {
        for block in blocks {
            match block["type"].as_str() {
                Some("text") => {
                    self.talk
                        .answer(block["text"].as_str().context("invalid text block")?);
                }
                // Claude's own reasoning means nothing to another model.
                Some("thinking") => self.talk.thought(&block["signature"]),
                Some("tool_use") => {
                    let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str())
                    else {
                        bail!("a tool_use block needs an id and a name");
                    };
                    let input = match &block["input"] {
                        Value::Null => json!({}),
                        input => input.clone(),
                    };
                    self.talk.call(id, &short_name(name), &input);
                }
                // What Anthropic's servers did is in the text that follows.
                _ => {}
            }
        }
        Ok(())
    }
}

fn image(block: &Value) -> Result<Value> {
    let source = &block["source"];
    match source["type"].as_str() {
        Some("base64") => {
            let (Some(kind), Some(data)) = (source["media_type"].as_str(), source["data"].as_str())
            else {
                bail!("an image needs a media_type and data");
            };
            Ok(image_part(&format!("data:{kind};base64,{data}")))
        }
        Some("url") => Ok(image_part(
            source["url"].as_str().context("an image has no URL")?,
        )),
        _ => bail!("send images as base64 or a URL. Uploaded files work only with Claude models"),
    }
}

fn pdf(block: &Value) -> Result<Value> {
    let source = &block["source"];
    let name = block["title"].as_str();
    match (
        source["type"].as_str(),
        source["data"].as_str(),
        source["url"].as_str(),
    ) {
        (Some("base64"), Some(data), _) => {
            let kind = source["media_type"].as_str().unwrap_or("application/pdf");
            let data = format!("data:{kind};base64,{data}");
            // OpenAI tells the kind of a file by its name.
            let name = name.filter(|name| !name.trim().is_empty()).map(|name| {
                match name.to_ascii_lowercase().ends_with(".pdf") {
                    true => name.to_owned(),
                    false => format!("{name}.pdf"),
                }
            });
            Ok(file_part("file_data", &data, name.as_deref()))
        }
        (Some("url"), _, Some(url)) => Ok(file_part("file_url", url, name)),
        _ => bail!("send documents as base64, a URL or text. Uploaded files work only with Claude"),
    }
}

/// The text of a document, if it is text.
fn document(block: &Value) -> Option<String> {
    let source = &block["source"];
    let text = match source["type"].as_str()? {
        "text" => source["data"].as_str()?.to_owned(),
        "content" => match &source["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => {
                let texts: Option<Vec<&str>> =
                    parts.iter().map(|part| part["text"].as_str()).collect();
                texts?.join("\n")
            }
            _ => return None,
        },
        _ => return None,
    };
    let title = block["title"].as_str().unwrap_or("Document");
    Some(format!("{title}:\n{text}"))
}

/// The text of a block that chat completions don't have.
fn other_text(block: &Value) -> Option<String> {
    match block["type"].as_str()? {
        "document" => document(block),
        "search_result" => {
            let parts = block["content"].as_array()?;
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect();
            let (title, source) = (block["title"].as_str()?, block["source"].as_str()?);
            Some(format!("{title} ({source}):\n{}", texts.join("\n")))
        }
        _ => None,
    }
}

/// A high estimate of a prompt's tokens. Text and code have three to four bytes per token.
pub fn count_tokens(body: &Value) -> u64 {
    const IMAGE_TOKENS: u64 = 1_600;
    fn bytes(value: &Value, files: &mut u64) -> u64 {
        match value {
            Value::Object(fields) if value["source"]["type"].is_string() => {
                *files += 1;
                // Text in a document counts in full.
                let is_data = value["source"]["type"] == "base64";
                let rest = fields
                    .iter()
                    .filter(|(name, _)| !(is_data && *name == "source"));
                rest.map(|(_, value)| bytes(value, files)).sum()
            }
            Value::Object(fields) => fields
                .iter()
                .filter(|(name, _)| *name != "cache_control" && *name != "signature")
                .map(|(name, value)| name.len() as u64 + 4 + bytes(value, files))
                .sum(),
            Value::Array(items) => items.iter().map(|item| 1 + bytes(item, files)).sum(),
            value => value.to_string().len() as u64,
        }
    }
    let mut files = 0;
    let total: u64 = ["system", "messages", "tools", "input", "instructions"]
        .iter()
        .map(|field| bytes(&body[*field], &mut files))
        .sum();
    (total.div_ceil(3) + files * IMAGE_TOKENS).max(1)
}

/// Writes answers as Claude does.
pub struct Writer {
    id: String,
    model: String,
}

impl Writer {
    pub fn new(translation: &Translation) -> Self {
        Self {
            id: new_id("msg"),
            model: translation.model.clone(),
        }
    }

    fn message(&self, content: Vec<Value>) -> Value {
        json!({"id":self.id,"type":"message","role":"assistant","model":self.model,
            "content":content,"stop_reason":null,"stop_sequence":null,"usage":usage(None)})
    }
}

fn usage(usage: Option<Usage>) -> Value {
    let usage = usage.unwrap_or_default();
    json!({"input_tokens":usage.input,
        "cache_creation_input_tokens":usage.cache_write + usage.cache_write_1h,
        "cache_read_input_tokens":usage.cache_read,"output_tokens":usage.output})
}

fn stop(end: &End) -> (&'static str, Value) {
    match end {
        End::Turn => ("end_turn", Value::Null),
        End::Tools => ("tool_use", Value::Null),
        End::Length => ("max_tokens", Value::Null),
        End::Refusal => ("refusal", Value::Null),
        End::Stop(text) => ("stop_sequence", json!(text)),
    }
}

impl super::Writer for Writer {
    fn start(&mut self, model: &str) -> Vec<Value> {
        model.clone_into(&mut self.model);
        vec![json!({"type":"message_start","message":self.message(Vec::new())})]
    }

    fn open(&mut self, index: usize, block: &Block) -> Vec<Value> {
        let block = match block {
            Block::Reasoning { .. } => json!({"type":"thinking","thinking":"","signature":""}),
            Block::Text(_) => json!({"type":"text","text":""}),
            Block::Call(call) => {
                json!({"type":"tool_use","id":call.id,"name":call.tool.name,"input":{}})
            }
        };
        vec![json!({"type":"content_block_start","index":index,"content_block":block})]
    }

    fn delta(&mut self, index: usize, block: &Block, more: &str) -> Vec<Value> {
        let delta = match block {
            Block::Reasoning { .. } => json!({"type":"thinking_delta","thinking":more}),
            Block::Text(_) => json!({"type":"text_delta","text":more}),
            Block::Call(_) => json!({"type":"input_json_delta","partial_json":more}),
        };
        vec![json!({"type":"content_block_delta","index":index,"delta":delta})]
    }

    fn close(&mut self, index: usize, block: &Block) -> Vec<Value> {
        let mut events = Vec::new();
        if let Block::Reasoning { sealed, .. } = block {
            events.push(json!({"type":"content_block_delta","index":index,
                "delta":{"type":"signature_delta","signature":sealed}}));
        }
        events.push(json!({"type":"content_block_stop","index":index}));
        events
    }

    fn finish(&mut self, _: &[Block], end: &End, used: Option<Usage>) -> Vec<Value> {
        let (reason, sequence) = stop(end);
        vec![
            json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":sequence},
                "usage":usage(used)}),
            json!({"type":"message_stop"}),
        ]
    }

    fn fail(&mut self, _: &[Block], message: &str, too_long: bool) -> Value {
        let kind = if too_long {
            "invalid_request_error"
        } else {
            "api_error"
        };
        json!({"type":"error","error":{"type":kind,"message":message}})
    }

    fn whole(&self, blocks: &[Block], end: &End, used: Option<Usage>) -> Value {
        let content = blocks
            .iter()
            .map(|block| match block {
                Block::Reasoning { text, sealed } => {
                    json!({"type":"thinking","thinking":text,"signature":sealed})
                }
                Block::Text(text) => json!({"type":"text","text":text}),
                Block::Call(call) => json!({"type":"tool_use","id":call.id,
                    "name":call.tool.name,"input":call.input()}),
            })
            .collect();
        let (reason, sequence) = stop(end);
        let mut message = self.message(content);
        message["stop_reason"] = json!(reason);
        message["stop_sequence"] = sequence;
        message["usage"] = usage(used);
        message
    }
}

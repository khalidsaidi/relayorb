//! OpenAI's Responses API.

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};

use super::{
    arguments_object,
    chat::{self, file_part, image_part, namespaced, text_part, Conversation, Tools, TEXT_FIELD},
    effort, new_id, Block, Call, End, Reasoning, Tool, Translation,
};
use crate::gateway::config::{Api, Route, Usage};

pub fn to_chat(body: &Value, route: &Route) -> Result<(Value, Translation)> {
    for field in ["previous_response_id", "conversation", "prompt"] {
        ensure!(
            body[field].is_null(),
            "{field} needs what OpenAI stores, and {} runs elsewhere. Send the whole conversation \
             in input, or choose an OpenAI model. An admin can turn on stored_responses to go on \
             from responses of all models",
            route.model
        );
    }
    ensure!(
        body["background"] != true,
        "background needs stored_responses, which an admin can turn on in the config, and can't \
         have store turned off. Or stream the response"
    );
    let mut translation = Translation::new(Api::Responses, route);
    translation.reasoning = if body["reasoning"]["summary"].is_string() {
        Reasoning::Shown
    } else {
        Reasoning::Sealed
    };
    let mut tools = Tools::default();
    let mut hosted = None;
    add_tools(&mut tools, &body["tools"], None, &mut hosted)?;
    let mut talk = Conversation::new(route);
    talk.system(body["instructions"].as_str().unwrap_or_default());
    match &body["input"] {
        Value::String(text) => talk.user(vec![text_part(text)]),
        Value::Array(items) => {
            for item in items {
                // Items can bring tools of their own.
                add_tools(&mut tools, &item["tools"], None, &mut hosted)?;
                add_item(&mut talk, item)?;
            }
        }
        _ => bail!("input must be text or a list of items"),
    }
    let choice = &body["tool_choice"];
    let chosen = choice["type"].as_str().unwrap_or_default();
    // Codex offers a hosted search in every request, and works without it.
    if let Some(kind) = hosted {
        ensure!(
            !tools.is_empty() && !kind.starts_with(chosen_hosted(chosen)),
            "{} can't run OpenAI's {kind} tool. Choose an OpenAI model for it, or give the model \
             a function that does the same",
            route.model
        );
    }

    let mut chat = Map::new();
    chat.insert("model".into(), body["model"].clone());
    chat.insert("messages".into(), json!(talk.finish()?));
    chat::settings(&mut chat, body, route)?;
    let wanted = body["reasoning"]["effort"].as_str();
    if let Some(effort) = wanted.and_then(|_| effort(route, wanted)) {
        chat.insert("reasoning_effort".into(), json!(effort));
    }
    let format = &body["text"]["format"];
    match format["type"].as_str() {
        None | Some("text") => {}
        Some("json_schema") => {
            let name = format["name"].as_str().unwrap_or("answer");
            let format = chat::response_format(name, &format["schema"], format["strict"] == true)?;
            chat.insert("response_format".into(), format);
        }
        Some(_) => {
            chat.insert("response_format".into(), format.clone());
        }
    }
    if chosen == "allowed_tools" {
        let allowed = choice["tools"]
            .as_array()
            .context("invalid allowed_tools")?;
        let names: Vec<String> = allowed.iter().map(named).collect();
        tools.keep_only(&names);
    }
    if !tools.is_empty() {
        let choose = match (choice.as_str(), chosen) {
            (Some(mode), _) => json!(mode),
            (None, "allowed_tools") => match choice["mode"].as_str() {
                Some(mode) => json!(mode),
                None => json!("auto"),
            },
            (None, "function" | "custom") => {
                let name = named(choice);
                ensure!(
                    tools.has(&name),
                    "tool_choice names a tool that isn't in tools"
                );
                json!({"type":"function","function":{"name":name}})
            }
            _ => json!("auto"),
        };
        if !choice.is_null() {
            chat.insert("tool_choice".into(), choose);
        }
        if body["parallel_tool_calls"] == false {
            translation.one_call = true;
            chat::one_call(&mut chat, route);
        }
        translation.tools.clone_from(&tools.known);
        chat.insert("tools".into(), tools.into_list());
    }
    Ok((Value::Object(chat), translation))
}

/// The start of the hosted tools that a choice insists on.
fn chosen_hosted(choice: &str) -> &str {
    match choice {
        "" | "allowed_tools" | "function" | "custom" => "\0",
        hosted => hosted,
    }
}

fn named(tool: &Value) -> String {
    namespaced(
        tool["namespace"].as_str(),
        tool["name"].as_str().unwrap_or_default(),
    )
}

fn add_tools<'a>(
    tools: &mut Tools,
    list: &'a Value,
    namespace: Option<&str>,
    hosted: &mut Option<&'a str>,
) -> Result<()> {
    for tool in list.as_array().into_iter().flatten() {
        let name = tool["name"].as_str().unwrap_or_default();
        let known = |custom| Tool {
            name: name.to_owned(),
            namespace: namespace.map(str::to_owned),
            custom,
        };
        let kind = tool["type"].as_str().context("a tool has no type")?;
        match kind {
            "function" | "custom" | "namespace" => {
                ensure!(!name.is_empty(), "a tool has no name");
            }
            _ => {}
        }
        match kind {
            "function" => tools.add(known(false), tool, &tool["parameters"]),
            "custom" => {
                let mut text = tool["description"].as_str().unwrap_or_default().to_owned();
                if let Some(definition) = tool["format"]["definition"].as_str() {
                    let syntax = tool["format"]["syntax"].as_str().unwrap_or("this");
                    text += &format!(
                        "\n\nThe {TEXT_FIELD} must follow this {syntax} grammar:\n{definition}"
                    );
                }
                let schema = json!({"type":"object","properties":{TEXT_FIELD:{"type":"string",
                    "description":"The whole input of the tool, as plain text"}},
                    "required":[TEXT_FIELD],"additionalProperties":false});
                tools.add(known(true), &json!({"description":text}), &schema);
            }
            "namespace" => add_tools(tools, &tool["tools"], Some(name), hosted)?,
            "local_shell" | "shell" | "apply_patch" => bail!(
                "only OpenAI's models know the {kind} tool. Define it as a function, or choose an \
                 OpenAI model"
            ),
            hosted_kind => *hosted = hosted.or(Some(hosted_kind)),
        }
    }
    Ok(())
}

fn add_item(talk: &mut Conversation, item: &Value) -> Result<()> {
    let id = || {
        item["call_id"]
            .as_str()
            .context("a tool call has no call_id")
    };
    match item["type"].as_str().unwrap_or("message") {
        "message" => {
            let (texts, images) = parts(&item["content"])?;
            match item["role"].as_str() {
                Some("user") => {
                    let mut all: Vec<Value> = texts.iter().map(|text| text_part(text)).collect();
                    all.extend(images);
                    talk.user(all);
                }
                Some("assistant") => talk.answer(&texts.concat()),
                Some("system" | "developer") => talk.system(&texts.join("\n\n")),
                _ => bail!("a message has an unknown role"),
            }
        }
        "function_call" => {
            let arguments = arguments_object(item["arguments"].as_str().unwrap_or_default());
            talk.call(id()?, &named(item), &arguments);
        }
        "custom_tool_call" => {
            let input = json!({TEXT_FIELD:item["input"]});
            talk.call(id()?, &named(item), &input);
        }
        "function_call_output" | "custom_tool_call_output" => {
            let (texts, images) = parts(&item["output"])?;
            talk.result(id()?, &texts.join("\n"), images);
        }
        "reasoning" => talk.thought(&item["encrypted_content"]),
        // What a hosted tool did is in the text that follows.
        "web_search_call"
        | "file_search_call"
        | "code_interpreter_call"
        | "image_generation_call"
        | "additional_tools" => {}
        kind => bail!(
            "only OpenAI can read {kind} items. Remove them from input, or choose an OpenAI model"
        ),
    }
    Ok(())
}

/// The texts and images in a message or a tool's output.
fn parts(content: &Value) -> Result<(Vec<String>, Vec<Value>)> {
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    match content {
        Value::String(text) => texts.push(text.clone()),
        Value::Array(parts) => {
            for part in parts {
                match part["type"].as_str() {
                    Some("input_text" | "output_text" | "text") => {
                        texts.extend(part["text"].as_str().map(str::to_owned));
                    }
                    Some("refusal") => texts.extend(part["refusal"].as_str().map(str::to_owned)),
                    Some("input_image") => {
                        let url = part["image_url"].as_str().context(
                            "send images as image_url. Uploaded files work only with OpenAI models",
                        )?;
                        images.push(image_part(url));
                    }
                    Some("input_file") => {
                        let name = part["filename"].as_str();
                        let field = ["file_data", "file_url"]
                            .into_iter()
                            .find(|field| part[*field].is_string())
                            .context(
                                "send files as file_data or file_url. Uploaded files work only \
                                 with OpenAI models",
                            )?;
                        let value = part[field].as_str().unwrap_or_default();
                        images.push(file_part(field, value, name));
                    }
                    kind => bail!(
                        "{} works only with OpenAI models. Send text, images or files",
                        kind.unwrap_or("a part without a type")
                    ),
                }
            }
        }
        Value::Null => {}
        _ => bail!("content must be text or a list of parts"),
    }
    Ok((texts, images))
}

/// Writes answers as OpenAI does.
pub struct Writer {
    id: String,
    created: i64,
    model: String,
    sequence: u64,
    /// The ID of each item so far.
    items: Vec<String>,
}

impl Writer {
    pub fn new(translation: &Translation) -> Self {
        Self {
            id: new_id("resp"),
            created: crate::store::now_ms() / 1000,
            model: translation.model.clone(),
            sequence: 0,
            items: Vec::new(),
        }
    }

    fn event(&mut self, kind: &str, fields: Value) -> Value {
        let mut event = json!({"type":kind,"sequence_number":self.sequence});
        self.sequence += 1;
        if let (Some(event), Value::Object(fields)) = (event.as_object_mut(), fields) {
            event.extend(fields);
        }
        event
    }

    fn id(&self, index: usize, block: &Block) -> String {
        self.items
            .get(index)
            .cloned()
            .unwrap_or_else(|| new_id(prefix(block)))
    }

    fn response(&self, status: &str, output: &[Value], used: Option<Usage>) -> Value {
        let usage = used.map(|used| {
            json!({"input_tokens":used.total_input(),
                "input_tokens_details":{"cached_tokens":used.cache_read,
                    "cache_write_tokens":used.cache_write + used.cache_write_1h},
                "output_tokens":used.output,"output_tokens_details":{"reasoning_tokens":0},
                "total_tokens":used.total_tokens()})
        });
        json!({"id":self.id,"object":"response","created_at":self.created,"status":status,
            "background":false,"error":null,"incomplete_details":null,"instructions":null,
            "max_output_tokens":null,"metadata":{},"model":self.model,"output":output,
            "parallel_tool_calls":true,"previous_response_id":null,
            "reasoning":{"effort":null,"summary":null},"store":false,"temperature":null,
            "text":{"format":{"type":"text"}},"tool_choice":"auto","tools":[],"top_p":null,
            "truncation":"disabled","usage":usage,"user":null})
    }

    fn ended(&self, blocks: &[Block], end: &End, used: Option<Usage>) -> Value {
        let output: Vec<Value> = blocks
            .iter()
            .enumerate()
            .map(|(index, block)| item(&self.id(index, block), block, true))
            .collect();
        let reason = match end {
            End::Length => "max_output_tokens",
            End::Refusal => "content_filter",
            _ => return self.response("completed", &output, used),
        };
        let mut response = self.response("incomplete", &output, used);
        response["incomplete_details"] = json!({"reason":reason});
        response
    }
}

fn prefix(block: &Block) -> &'static str {
    match block {
        Block::Reasoning { .. } => "rs",
        Block::Text(_) => "msg",
        Block::Call(call) if call.tool.custom => "ctc",
        Block::Call(_) => "fc",
    }
}

fn text_content(text: &str) -> Value {
    json!({"type":"output_text","text":text,"annotations":[],"logprobs":[]})
}

fn summary_part(text: &str) -> Value {
    json!({"type":"summary_text","text":text})
}

/// A function's arguments must be JSON, and some models send nothing for a tool without any.
fn arguments(call: &Call) -> &str {
    if call.arguments.trim().is_empty() {
        "{}"
    } else {
        &call.arguments
    }
}

fn item(id: &str, block: &Block, is_done: bool) -> Value {
    let status = if is_done { "completed" } else { "in_progress" };
    match block {
        Block::Reasoning { text, sealed } => {
            let summary: Vec<Value> = (is_done && !text.is_empty())
                .then(|| summary_part(text))
                .into_iter()
                .collect();
            let sealed = is_done.then_some(sealed);
            json!({"id":id,"type":"reasoning","summary":summary,"encrypted_content":sealed})
        }
        Block::Text(text) => {
            let content: Vec<Value> = is_done.then(|| text_content(text)).into_iter().collect();
            json!({"id":id,"type":"message","status":status,"role":"assistant","content":content})
        }
        Block::Call(call) => {
            let mut item = json!({"id":id,"type":"function_call","status":status,
                "call_id":call.id,"name":call.tool.name});
            if let Some(namespace) = &call.tool.namespace {
                item["namespace"] = json!(namespace);
            }
            if call.tool.custom {
                item["type"] = json!("custom_tool_call");
                item["input"] = json!(if is_done { call.text() } else { String::new() });
            } else {
                item["arguments"] = json!(if is_done { arguments(call) } else { "" });
            }
            item
        }
    }
}

impl super::Writer for Writer {
    fn start(&mut self, model: &str) -> Vec<Value> {
        model.clone_into(&mut self.model);
        let response = self.response("in_progress", &[], None);
        vec![
            self.event("response.created", json!({"response":response})),
            self.event("response.in_progress", json!({"response":response})),
        ]
    }

    fn open(&mut self, index: usize, block: &Block) -> Vec<Value> {
        let id = new_id(prefix(block));
        self.items.push(id.clone());
        let added = json!({"output_index":index,"item":item(&id, block, false)});
        let mut events = vec![self.event("response.output_item.added", added)];
        if matches!(block, Block::Text(_)) {
            let part = json!({"item_id":id,"output_index":index,"content_index":0,
                "part":text_content("")});
            events.push(self.event("response.content_part.added", part));
        }
        events
    }

    fn delta(&mut self, index: usize, block: &Block, more: &str) -> Vec<Value> {
        let id = self.id(index, block);
        match block {
            Block::Reasoning { text, .. } => {
                let mut events = Vec::new();
                if text.len() == more.len() {
                    let part = json!({"item_id":id,"output_index":index,"summary_index":0,
                        "part":summary_part("")});
                    events.push(self.event("response.reasoning_summary_part.added", part));
                }
                let delta = json!({"item_id":id,"output_index":index,"summary_index":0,
                    "delta":more});
                events.push(self.event("response.reasoning_summary_text.delta", delta));
                events
            }
            Block::Text(_) => {
                let delta = json!({"item_id":id,"output_index":index,"content_index":0,
                    "delta":more,"logprobs":[]});
                vec![self.event("response.output_text.delta", delta)]
            }
            // The text is inside JSON that isn't complete yet.
            Block::Call(call) if call.tool.custom => Vec::new(),
            Block::Call(_) => {
                let delta = json!({"item_id":id,"output_index":index,"delta":more});
                vec![self.event("response.function_call_arguments.delta", delta)]
            }
        }
    }

    fn close(&mut self, index: usize, block: &Block) -> Vec<Value> {
        let id = self.id(index, block);
        let mut events = Vec::new();
        match block {
            Block::Reasoning { text, .. } if text.is_empty() => {}
            Block::Reasoning { text, .. } => {
                let done = json!({"item_id":id,"output_index":index,"summary_index":0,
                    "text":text});
                events.push(self.event("response.reasoning_summary_text.done", done));
                let done = json!({"item_id":id,"output_index":index,"summary_index":0,
                    "part":summary_part(text)});
                events.push(self.event("response.reasoning_summary_part.done", done));
            }
            Block::Text(text) => {
                let done = json!({"item_id":id,"output_index":index,"content_index":0,
                    "text":text,"logprobs":[]});
                events.push(self.event("response.output_text.done", done));
                let done = json!({"item_id":id,"output_index":index,"content_index":0,
                    "part":text_content(text)});
                events.push(self.event("response.content_part.done", done));
            }
            Block::Call(call) if call.tool.custom => {
                let text = call.text();
                let delta = json!({"item_id":id,"output_index":index,"delta":text});
                events.push(self.event("response.custom_tool_call_input.delta", delta));
                let done = json!({"item_id":id,"output_index":index,"input":text});
                events.push(self.event("response.custom_tool_call_input.done", done));
            }
            Block::Call(call) => {
                let done = json!({"item_id":id,"output_index":index,"name":call.tool.name,
                    "arguments":arguments(call)});
                events.push(self.event("response.function_call_arguments.done", done));
            }
        }
        let done = json!({"output_index":index,"item":item(&id, block, true)});
        events.push(self.event("response.output_item.done", done));
        events
    }

    fn finish(&mut self, blocks: &[Block], end: &End, used: Option<Usage>) -> Vec<Value> {
        let response = self.ended(blocks, end, used);
        let kind = if response["status"] == "completed" {
            "response.completed"
        } else {
            "response.incomplete"
        };
        vec![self.event(kind, json!({"response":response}))]
    }

    fn fail(&mut self, blocks: &[Block], message: &str, too_long: bool) -> Value {
        let mut response = self.ended(blocks, &End::Turn, None);
        response["status"] = json!("failed");
        let code = if too_long {
            "context_length_exceeded"
        } else {
            "server_error"
        };
        response["error"] = json!({"code":code,"message":message});
        self.event("response.failed", json!({"response":response}))
    }

    fn whole(&self, blocks: &[Block], end: &End, used: Option<Usage>) -> Value {
        self.ended(blocks, end, used)
    }
}

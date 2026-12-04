use std::collections::BTreeMap;

use super::config::{Provider, Route, Usage};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Map, Value};

pub struct Request {
    pub body: Value,
    pub stream: bool,
    pub include_usage: bool,
    pub max_output: u32,
}

pub fn prepare(mut body: Value, route: &Route) -> Result<Request> {
    let data = body.as_object_mut().context("expected a JSON object")?;
    let allowed = [
        "model",
        "messages",
        "stream",
        "stream_options",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "stop",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "n",
    ];
    ensure!(
        data.keys().all(|key| allowed.contains(&key.as_str())),
        "unsupported request field for priced chat completions"
    );
    let stream = optional_bool(data.get("stream"), false)?;
    let include_usage = match data.remove("stream_options") {
        Some(Value::Object(options)) => {
            ensure!(
                stream && options.keys().all(|key| key == "include_usage"),
                "unsupported stream options"
            );
            optional_bool(options.get("include_usage"), false)?
        }
        Some(Value::Null) | None => false,
        _ => bail!("invalid stream options"),
    };
    let limit = data.remove("max_completion_tokens");
    let legacy_limit = data.remove("max_tokens");
    ensure!(
        limit.is_none() || legacy_limit.is_none(),
        "send only one output limit"
    );
    let limit = limit.or(legacy_limit).filter(|value| !value.is_null());
    let max_output = if let Some(value) = limit {
        value
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .filter(|tokens| *tokens > 0 && *tokens <= route.max_output_tokens)
            .context("output limit is outside the configured route range")?
    } else {
        route.max_output_tokens
    };
    ensure!(
        data.remove("n")
            .is_none_or(|n| n.is_null() || n.as_u64() == Some(1)),
        "only one completion is supported"
    );
    let messages = data
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| !messages.is_empty())
        .context("messages must be a nonempty array")?;
    for message in messages {
        let fields = message.as_object().context("invalid message")?;
        ensure!(
            fields.keys().all(
                |key| ["role", "content", "name", "tool_calls", "tool_call_id"]
                    .contains(&key.as_str())
            ),
            "unsupported message field"
        );
        let role = message["role"]
            .as_str()
            .context("message role is required")?;
        ensure!(
            ["system", "developer", "user", "assistant", "tool"].contains(&role),
            "unsupported message role"
        );
        if message["content"].is_null() {
            ensure!(
                role == "assistant" && !message["tool_calls"].is_null(),
                "message content is required"
            );
        } else {
            text(&message["content"])?;
        }
        if let Some(calls) = fields.get("tool_calls").filter(|calls| !calls.is_null()) {
            ensure!(
                role == "assistant",
                "only assistant messages can contain tool calls"
            );
            for call in calls.as_array().context("invalid tool calls")? {
                to_claude_tool_use(call)?;
            }
        }
        if role == "tool" {
            string(&message["tool_call_id"], "tool_call_id")?;
        }
        if route.provider == Provider::Anthropic {
            ensure!(
                message["name"].is_null(),
                "named messages are unsupported on Claude routes"
            );
        }
    }
    if let Some(tools) = data.get("tools").filter(|value| !value.is_null()) {
        for tool in tools.as_array().context("invalid tools")? {
            ensure!(
                tool["type"] == "function",
                "only client-side function tools are supported"
            );
            string(&tool["function"]["name"], "function name")?;
        }
    }
    for field in ["temperature", "top_p"] {
        if let Some(value) = data.get(field).filter(|value| !value.is_null()) {
            ensure!(value.as_f64().is_some(), "invalid sampling setting");
        }
    }
    optional_bool(data.get("parallel_tool_calls"), true)?;

    let wire = match route.provider {
        Provider::Openai => {
            data.insert("model".into(), json!(route.model));
            data.insert("max_completion_tokens".into(), json!(max_output));
            data.insert("service_tier".into(), json!("default"));
            if stream {
                data.insert("stream_options".into(), json!({"include_usage": true}));
            }
            body
        }
        Provider::Anthropic => claude_body(data, route, max_output, stream)?,
    };
    Ok(Request {
        body: wire,
        stream,
        include_usage,
        max_output,
    })
}

fn optional_bool(value: Option<&Value>, default: bool) -> Result<bool> {
    value
        .filter(|value| !value.is_null())
        .map_or(Ok(default), |value| {
            value.as_bool().context("expected a boolean request option")
        })
}

fn string<'a>(value: &'a Value, label: &str) -> Result<&'a str> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .with_context(|| format!("missing or invalid {label}"))
}

fn text(value: &Value) -> Result<String> {
    if let Some(text) = value.as_str() {
        return Ok(text.to_owned());
    }
    let mut joined = String::new();
    for part in value
        .as_array()
        .context("only text message content is supported")?
    {
        ensure!(
            part["type"] == "text",
            "only text message content is supported"
        );
        joined.push_str(
            part["text"]
                .as_str()
                .context("invalid text content block")?,
        );
    }
    Ok(joined)
}

fn to_claude_tool_use(call: &Value) -> Result<Value> {
    ensure!(call["type"] == "function", "unsupported tool call type");
    let function = &call["function"];
    let arguments = string(&function["arguments"], "tool arguments")?;
    let input: Value =
        serde_json::from_str(arguments).map_err(|_| anyhow!("tool arguments must contain JSON"))?;
    ensure!(input.is_object(), "tool arguments must be a JSON object");
    Ok(
        json!({"type":"tool_use","id":string(&call["id"],"tool call ID")?,
        "name":string(&function["name"],"function name")?,"input":input}),
    )
}

fn claude_body(
    data: &Map<String, Value>,
    route: &Route,
    limit: u32,
    stream: bool,
) -> Result<Value> {
    let mut messages: Vec<Value> = Vec::new();
    let mut system: Vec<Value> = Vec::new();
    let input = data["messages"]
        .as_array()
        .context("messages must be an array")?;
    for message in input {
        let role = message["role"]
            .as_str()
            .context("message role is required")?;
        let content = &message["content"];
        if ["system", "developer"].contains(&role) {
            ensure!(
                messages.is_empty(),
                "Claude requires system messages before the conversation"
            );
            system.push(json!({"type":"text","text":text(content)?}));
            continue;
        }
        let mut blocks = Vec::new();
        let target_role = if role == "tool" {
            blocks.push(json!({"type":"tool_result","tool_use_id":message["tool_call_id"],"content":text(content)?}));
            "user"
        } else {
            if !content.is_null() {
                let value = text(content)?;
                if !value.is_empty() {
                    blocks.push(json!({"type":"text","text":value}));
                }
            }
            if let Some(calls) = message["tool_calls"].as_array() {
                for call in calls {
                    blocks.push(to_claude_tool_use(call)?);
                }
            }
            role
        };
        ensure!(!blocks.is_empty(), "Claude message content cannot be empty");
        if let Some(previous) = messages
            .last_mut()
            .filter(|previous| previous["role"] == target_role)
        {
            previous["content"]
                .as_array_mut()
                .expect("message contains content blocks")
                .extend(blocks);
        } else {
            messages.push(json!({"role":target_role,"content":blocks}));
        }
    }
    let mut body =
        json!({"model":route.model,"messages":messages,"max_tokens":limit,"stream":stream});
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if route.cache_prompt {
        body["cache_control"] = json!({"type":"ephemeral"});
    }
    for key in ["temperature", "top_p"] {
        if let Some(setting) = data.get(key).filter(|value| !value.is_null()) {
            body[key] = setting.clone();
        }
    }
    if let Some(stop) = data.get("stop").filter(|value| !value.is_null()) {
        body["stop_sequences"] = if stop.is_string() {
            json!([stop])
        } else {
            stop.clone()
        };
    }
    if let Some(tools) = data
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
    {
        let converted: Vec<_> = tools
            .iter()
            .map(|tool| {
                let function = &tool["function"];
                let mut definition =
                    json!({"name":function["name"],"input_schema":{"type":"object"}});
                if !function["parameters"].is_null() {
                    definition["input_schema"] = function["parameters"].clone();
                }
                if !function["description"].is_null() {
                    definition["description"] = function["description"].clone();
                }
                if !function["strict"].is_null() {
                    definition["strict"] = function["strict"].clone();
                }
                definition
            })
            .collect();
        body["tools"] = json!(converted);
        let choice = data.get("tool_choice").unwrap_or(&Value::Null);
        let mut choice = match choice.as_str() {
            Some("auto") | None if choice.is_null() || choice == "auto" => json!({"type":"auto"}),
            Some("required") => json!({"type":"any"}),
            Some("none") => json!({"type":"none"}),
            None if choice["type"] == "function" => {
                json!({"type":"tool","name":string(&choice["function"]["name"],"function name")?})
            }
            _ => bail!("invalid tool choice for Claude"),
        };
        if choice["type"] != "none"
            && data.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false)
        {
            choice["disable_parallel_tool_use"] = json!(true);
        }
        body["tool_choice"] = choice;
    } else {
        ensure!(
            data.get("tool_choice")
                .is_none_or(|value| value.is_null() || value == "none"),
            "tool_choice requires tools"
        );
    }
    Ok(body)
}

pub fn reported_usage(provider: Provider, raw: &Value) -> Option<Usage> {
    match provider {
        Provider::Openai => {
            let cached = raw["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0);
            let written = raw["prompt_tokens_details"]["cache_write_tokens"]
                .as_u64()
                .unwrap_or(0);
            Some(Usage {
                input: raw["prompt_tokens"]
                    .as_u64()?
                    .checked_sub(cached)?
                    .checked_sub(written)?,
                cache_read: cached,
                cache_write: written,
                output: raw["completion_tokens"].as_u64()?,
            })
        }
        Provider::Anthropic => Some(Usage {
            input: raw["input_tokens"].as_u64()?,
            cache_read: raw["cache_read_input_tokens"].as_u64().unwrap_or(0),
            cache_write: raw["cache_creation_input_tokens"].as_u64().unwrap_or(0),
            output: raw["output_tokens"].as_u64()?,
        }),
    }
}

fn client_usage(usage: Usage) -> Value {
    let input = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    json!({"prompt_tokens":input,"completion_tokens":usage.output,
        "total_tokens":input.saturating_add(usage.output),
        "prompt_tokens_details":{"cached_tokens":usage.cache_read}})
}

fn finish_reason(reason: &Value) -> Value {
    match reason.as_str() {
        Some("max_tokens" | "model_context_window_exceeded") => json!("length"),
        Some("tool_use") => json!("tool_calls"),
        Some("refusal") => json!("content_filter"),
        Some(_) => json!("stop"),
        None => Value::Null,
    }
}

pub fn claude_completion(value: &Value, usage: Option<Usage>) -> Result<Value> {
    let mut content = String::new();
    let mut tools = Vec::new();
    let parts = value["content"]
        .as_array()
        .context("missing Claude content")?;
    for part in parts {
        match part["type"].as_str() {
            Some("text") => content.push_str(part["text"].as_str().context("missing Claude text")?),
            Some("tool_use") => tools.push(json!({"id":part["id"],"type":"function",
                "function":{"name":part["name"],"arguments":part["input"].to_string()}})),
            _ => {}
        }
    }
    let mut message = json!({"role":"assistant","content":content});
    if !tools.is_empty() {
        if content.is_empty() {
            message["content"] = Value::Null;
        }
        message["tool_calls"] = json!(tools);
    }
    Ok(json!({
        "id":value["id"],"object":"chat.completion","created":crate::store::now_ms()/1000,
        "model":value["model"],"choices":[{"index":0,"message":message,"finish_reason":finish_reason(&value["stop_reason"])}],
        "usage":usage.map(client_usage)
    }))
}

pub enum Step {
    Data(Vec<String>),
    Done(Vec<String>),
    UpstreamError(String),
}

pub struct Stream {
    provider: Provider,
    include_usage: bool,
    usage: Option<Usage>,
    claude_usage: Map<String, Value>,
    claude_id: Value,
    claude_model: Value,
    created: i64,
    tools: BTreeMap<u64, usize>,
    saw_final: bool,
}

impl Stream {
    pub fn new(provider: Provider, include_usage: bool) -> Self {
        Self {
            provider,
            include_usage,
            usage: None,
            claude_usage: Map::new(),
            claude_id: Value::Null,
            claude_model: Value::Null,
            created: crate::store::now_ms() / 1000,
            tools: BTreeMap::new(),
            saw_final: false,
        }
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    pub fn read(&mut self, data: String) -> Result<Step> {
        if self.provider == Provider::Openai && data == "[DONE]" {
            return Ok(Step::Done(vec![data]));
        }
        let value: Value =
            serde_json::from_str(&data).map_err(|_| anyhow!("invalid upstream SSE payload"))?;
        if !value["error"].is_null() {
            return Ok(Step::UpstreamError(data));
        }
        if self.provider == Provider::Openai {
            if let Some(usage) = reported_usage(self.provider, &value["usage"]) {
                self.usage = Some(usage);
                if !self.include_usage && value["choices"].as_array().is_some_and(Vec::is_empty) {
                    return Ok(Step::Data(Vec::new()));
                }
            }
            return Ok(Step::Data(vec![data]));
        }

        let mut output = Vec::new();
        match value["type"].as_str() {
            Some("message_start") => {
                self.claude_id = value["message"]["id"].clone();
                self.claude_model = value["message"]["model"].clone();
                self.merge_usage(&value["message"]["usage"]);
                output.push(self.chunk(json!({"role":"assistant","content":""}), Value::Null));
            }
            Some("content_block_start") => {
                let block = &value["content_block"];
                if block["type"] == "tool_use" {
                    let index = value["index"]
                        .as_u64()
                        .context("missing Claude tool block index")?;
                    let tool_index = self.tools.len();
                    self.tools.insert(index, tool_index);
                    output.push(self.chunk(json!({"tool_calls":[{"index":tool_index,
                        "id":block["id"],"type":"function","function":{"name":block["name"],"arguments":""}}]}), Value::Null));
                } else if let Some(text) = block["text"].as_str().filter(|text| !text.is_empty()) {
                    output.push(self.chunk(json!({"content":text}), Value::Null));
                }
            }
            Some("content_block_delta") => {
                let delta = &value["delta"];
                if let Some(text) = delta["text"].as_str() {
                    output.push(self.chunk(json!({"content":text}), Value::Null));
                } else if let Some(arguments) = delta["partial_json"].as_str() {
                    let index = value["index"]
                        .as_u64()
                        .and_then(|index| self.tools.get(&index))
                        .context("unknown Claude tool block")?;
                    output.push(self.chunk(
                        json!({"tool_calls":[{"index":index,"function":{"arguments":arguments}}]}),
                        Value::Null,
                    ));
                }
            }
            Some("message_delta") => {
                self.merge_usage(&value["usage"]);
                let reason = finish_reason(&value["delta"]["stop_reason"]);
                if !reason.is_null() {
                    self.saw_final = value["usage"]["output_tokens"].is_u64();
                    output.push(self.chunk(json!({}), reason));
                }
                if self.saw_final {
                    self.usage = reported_usage(self.provider, &json!(self.claude_usage));
                }
            }
            Some("message_stop") => {
                if let Some(usage) = self.usage.filter(|_| self.include_usage) {
                    let mut chunk = self.envelope();
                    chunk["usage"] = client_usage(usage);
                    output.push(chunk.to_string());
                }
                output.push("[DONE]".into());
                return Ok(Step::Done(output));
            }
            _ => {}
        }
        Ok(Step::Data(output))
    }

    fn merge_usage(&mut self, usage: &Value) {
        if let Some(values) = usage.as_object() {
            self.claude_usage.extend(
                values
                    .iter()
                    .filter(|(_, value)| !value.is_null())
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }
    }

    fn envelope(&self) -> Value {
        json!({"id":self.claude_id,"object":"chat.completion.chunk","created":self.created,
            "model":self.claude_model,"choices":[]})
    }

    fn chunk(&self, delta: Value, reason: Value) -> String {
        let mut chunk = self.envelope();
        chunk["choices"] = json!([{"index":0,"delta":delta,"finish_reason":reason}]);
        if self.include_usage {
            chunk["usage"] = Value::Null;
        }
        chunk.to_string()
    }
}

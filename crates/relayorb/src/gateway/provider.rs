use std::collections::BTreeMap;

use super::config::{Api, CacheWrites, Provider, Route, Usage};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Map, Value};

pub struct Request {
    pub body: Value,
    pub stream: bool,
    pub include_usage: bool,
    pub max_output: u32,
    /// High estimate of the input tokens this request can use.
    pub input_ceiling: u32,
    pub cache: CacheWrites,
}

const IGNORED_WHEN_EMPTY: [&str; 4] = ["refusal", "annotations", "audio", "function_call"];
const REASONING_FIELDS: [&str; 3] = ["reasoning", "reasoning_content", "reasoning_details"];

/// Bounds input tokens by the size of the JSON sent upstream. A text token covers at least one
/// byte, and the allowances cover the prompt text providers add for tools. Media whose token
/// count isn't bounded that way reserves the whole context window.
fn input_ceiling(body: &Value, route: &Route) -> u32 {
    const REQUEST_ALLOWANCE: u64 = 2_048;
    const BUILT_IN_TOOLS_ALLOWANCE: u64 = 8_192;
    const CLAUDE_IMAGE_TOKENS: u64 = 4_784;

    fn media(value: &Value, images: &mut u64, unbounded: &mut bool) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| media(item, images, unbounded)),
            Value::Object(fields) => {
                match fields.get("type").and_then(Value::as_str) {
                    Some("image") => *images += 1,
                    Some(
                        "image_url" | "document" | "file" | "container_upload" | "input_image"
                        | "input_file" | "input_audio" | "input_video" | "item_reference",
                    ) => {
                        *unbounded = true;
                    }
                    _ => {}
                }
                fields
                    .values()
                    .for_each(|item| media(item, images, unbounded));
            }
            _ => {}
        }
    }

    let (mut images, mut unbounded) = (0, false);
    media(&body["messages"], &mut images, &mut unbounded);
    media(&body["system"], &mut images, &mut unbounded);
    media(&body["input"], &mut images, &mut unbounded);
    // These add stored context whose size isn't visible in the request.
    unbounded |= ["previous_response_id", "conversation", "prompt"]
        .iter()
        .any(|field| !body[*field].is_null());
    let claude_api = route.provider == Provider::Anthropic && route.base_url.is_none();
    if unbounded || (images > 0 && !claude_api) {
        return route.context_tokens;
    }
    let built_in = body["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| !matches!(tool["type"].as_str(), None | Some("custom" | "function")))
    });
    let bound = body.to_string().len() as u64
        + REQUEST_ALLOWANCE
        + images * CLAUDE_IMAGE_TOKENS
        + if built_in {
            BUILT_IN_TOOLS_ALLOWANCE
        } else {
            0
        };
    u32::try_from(bound)
        .unwrap_or(u32::MAX)
        .min(route.context_tokens)
}

/// The longest cache lifetime requested anywhere in the body.
fn cache_writes(value: &Value) -> CacheWrites {
    let nested = |values: &mut dyn Iterator<Item = &Value>| {
        let mut found = CacheWrites::Unspecified;
        for value in values {
            match cache_writes(value) {
                CacheWrites::OneHour => return CacheWrites::OneHour,
                CacheWrites::FiveMinutes => found = CacheWrites::FiveMinutes,
                CacheWrites::Unspecified => {}
            }
        }
        found
    };
    match value {
        Value::Array(items) => nested(&mut items.iter()),
        Value::Object(fields) => {
            let own = match fields.get("cache_control") {
                Some(control) if control["ttl"] == "1h" => return CacheWrites::OneHour,
                Some(Value::Object(_)) => CacheWrites::FiveMinutes,
                _ => CacheWrites::Unspecified,
            };
            match nested(&mut fields.values()) {
                CacheWrites::Unspecified => own,
                found => found,
            }
        }
        _ => CacheWrites::Unspecified,
    }
}

/// OpenAI's current models can write to the prompt cache without being asked.
fn openai_cache(route: &Route) -> CacheWrites {
    if route.base_url.is_none() {
        CacheWrites::FiveMinutes
    } else {
        CacheWrites::Unspecified
    }
}

pub fn prepare_for(api: Api, body: Value, route: &Route) -> Result<Request> {
    match api {
        Api::Chat => prepare(body, route),
        Api::Responses => prepare_responses(body, route),
        Api::Embeddings => prepare_embeddings(body, route),
        Api::Messages => prepare_messages(body, route),
    }
}

/// Prepares an OpenAI Responses request. Like native Anthropic requests, fields pass through
/// unless they would add charges that token prices don't cover.
fn prepare_responses(mut body: Value, route: &Route) -> Result<Request> {
    ensure!(
        route.provider == Provider::Openai,
        "/v1/responses requires a route with the openai provider"
    );
    let data = body.as_object_mut().context("expected a JSON object")?;
    let stream = optional_bool(data.get("stream"), false)?;
    ensure!(
        !optional_bool(data.get("background"), false)?,
        "background responses can't be settled by this gateway"
    );
    for field in ["background_options", "context_management"] {
        ensure!(
            data.get(field)
                .is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty)),
            "{field} is not priced by this gateway"
        );
    }
    ensure!(
        data.get("prompt_cache_options")
            .is_none_or(|options| options["ttl"].is_null() || options["ttl"] == "30m"),
        "that prompt cache lifetime is not priced by this gateway"
    );
    if let Some(tools) = data.get("tools").filter(|value| !value.is_null()) {
        priced_tools(tools)?;
    }
    let max_output = match data
        .get("max_output_tokens")
        .filter(|value| !value.is_null())
    {
        Some(value) => value
            .as_u64()
            .filter(|tokens| *tokens > 0)
            .context("invalid max_output_tokens")?
            .min(route.max_output_tokens.into()),
        None => route.max_output_tokens.into(),
    };
    data.insert("max_output_tokens".into(), json!(max_output));
    data.insert("model".into(), json!(route.model));
    if route.base_url.is_none() {
        data.insert("service_tier".into(), json!("default"));
    }
    Ok(Request {
        input_ceiling: input_ceiling(&body, route),
        cache: openai_cache(route),
        body,
        stream,
        include_usage: false,
        max_output: u32::try_from(max_output).context("max_output_tokens is out of range")?,
    })
}

/// Accepts tools the client runs. Hosted tools carry per-call or per-session fees.
fn priced_tools(tools: &Value) -> Result<()> {
    for tool in tools.as_array().context("invalid tools")? {
        let kind = tool["type"].as_str().context("tool type is required")?;
        let client_side = match kind {
            "function" | "custom" | "apply_patch" | "local_shell" | "tool_search" => true,
            "shell" => tool["environment"]["type"] == "local",
            "namespace" => {
                priced_tools(&tool["tools"])?;
                true
            }
            _ => false,
        };
        ensure!(
            client_side,
            "the {kind} hosted tool is not priced by this gateway"
        );
    }
    Ok(())
}

fn prepare_embeddings(mut body: Value, route: &Route) -> Result<Request> {
    ensure!(
        route.provider == Provider::Openai,
        "/v1/embeddings requires a route with the openai provider"
    );
    let data = body.as_object_mut().context("expected a JSON object")?;
    ensure!(
        data.keys().all(
            |key| ["input", "model", "dimensions", "encoding_format", "user"]
                .contains(&key.as_str())
        ),
        "unsupported request field for embeddings"
    );
    let batch = match data.get("input") {
        Some(Value::String(text)) if !text.is_empty() => 1,
        Some(Value::Array(items)) if !items.is_empty() => items.len() as u64,
        _ => bail!("input must be a nonempty string or array"),
    };
    data.insert("model".into(), json!(route.model));
    // context_tokens limits one input, and a request can carry many.
    let bytes = body["input"].to_string().len() as u64;
    let ceiling = bytes + batch * 8;
    Ok(Request {
        input_ceiling: u32::try_from(ceiling).context("input is too large")?,
        cache: CacheWrites::Unspecified,
        body,
        stream: false,
        include_usage: false,
        max_output: 0,
    })
}

/// Prepares a native Anthropic request. Fields pass through unchanged unless they would add
/// charges that the route's token prices don't cover.
pub fn prepare_messages(mut body: Value, route: &Route) -> Result<Request> {
    ensure!(
        route.provider == Provider::Anthropic,
        "/v1/messages requires a route with the anthropic provider"
    );
    target_messages(&mut body, route)?;
    let data = body.as_object_mut().context("expected a JSON object")?;
    let stream = optional_bool(data.get("stream"), false)?;
    // Agents ask for their model's full output limit, so apply the route's cap instead of
    // refusing. The response then ends with the usual max_tokens stop reason.
    let max_output = data
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
        .context("max_tokens is required")?
        .min(route.max_output_tokens.into());
    let max_output = u32::try_from(max_output).context("max_tokens is out of range")?;
    ensure!(
        data.get("thinking")
            .and_then(|thinking| thinking["budget_tokens"].as_u64())
            .is_none_or(|budget| budget < max_output.into()),
        "the thinking budget must be below this route's max_output_tokens of {}",
        route.max_output_tokens
    );
    data.insert("max_tokens".into(), json!(max_output));
    ensure!(
        data.get("speed")
            .is_none_or(|speed| speed.is_null() || speed == "standard"),
        "fast mode is not priced by this gateway"
    );
    ensure!(
        data.get("inference_geo")
            .is_none_or(|geo| geo.is_null() || geo == "global"),
        "regional inference is not priced by this gateway"
    );
    for field in ["container", "mcp_servers", "fallbacks"] {
        ensure!(
            data.get(field)
                .is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty)),
            "{field} is not priced by this gateway"
        );
    }
    ensure!(
        !data["messages"].is_null(),
        "messages must be a nonempty array"
    );
    if let Some(edits) = data
        .get("context_management")
        .and_then(|value| value["edits"].as_array())
    {
        ensure!(
            !edits.iter().any(|edit| edit["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("compact"))),
            "server-side compaction is not priced by this gateway"
        );
    }
    if let Some(tools) = data.get("tools").and_then(Value::as_array) {
        for tool in tools {
            let kind = tool["type"].as_str().unwrap_or("custom");
            ensure!(
                ![
                    "web_search",
                    "web_fetch",
                    "code_execution",
                    "advisor",
                    "mcp_toolset"
                ]
                .iter()
                .any(|prefix| kind.starts_with(prefix)),
                "the {kind} server tool is not priced by this gateway"
            );
        }
    }
    if route.base_url.is_none() {
        data.insert("service_tier".into(), json!("standard_only"));
    }
    if route.cache_prompt && !data.contains_key("cache_control") {
        data.insert("cache_control".into(), json!({"type":"ephemeral"}));
    }
    Ok(Request {
        input_ceiling: input_ceiling(&body, route),
        cache: cache_writes(&body),
        body,
        stream,
        include_usage: false,
        max_output,
    })
}

/// Points a native request at the route's model.
pub fn target_messages(body: &mut Value, route: &Route) -> Result<()> {
    body.as_object_mut()
        .context("expected a JSON object")?
        .insert("model".into(), json!(route.model));
    Ok(())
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
        "response_format",
        "reasoning_effort",
        "frequency_penalty",
        "presence_penalty",
        "seed",
        "user",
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
    for message in data
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        // SDKs echo assistant messages back with these keys present but empty.
        message.retain(|key, value| {
            let empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
            !(empty && IGNORED_WHEN_EMPTY.contains(&key.as_str())
                || route.provider == Provider::Anthropic
                    && REASONING_FIELDS.contains(&key.as_str()))
        });
    }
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
                    || REASONING_FIELDS.contains(&key.as_str())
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
        } else if role == "user" {
            user_content(&message["content"])?;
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
            if route.base_url.is_none() {
                data.insert("max_completion_tokens".into(), json!(max_output));
                data.insert("service_tier".into(), json!("default"));
            } else {
                // Compatible servers widely accept only the original name for the output limit.
                data.insert("max_tokens".into(), json!(max_output));
            }
            if stream {
                data.insert("stream_options".into(), json!({"include_usage": true}));
            }
            body
        }
        Provider::Anthropic => claude_body(data, route, max_output, stream)?,
    };
    Ok(Request {
        input_ceiling: input_ceiling(&wire, route),
        cache: match route.provider {
            Provider::Openai => openai_cache(route),
            Provider::Anthropic => cache_writes(&wire),
        },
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

/// Converts user content to Claude blocks, which also validates it for either provider.
fn user_content(value: &Value) -> Result<Vec<Value>> {
    let Some(parts) = value.as_array() else {
        let text = text(value)?;
        return Ok(if text.is_empty() {
            Vec::new()
        } else {
            vec![json!({"type":"text","text":text})]
        });
    };
    let mut blocks = Vec::new();
    for part in parts {
        match part["type"].as_str() {
            Some("text") => {
                let text = part["text"]
                    .as_str()
                    .context("invalid text content block")?;
                if !text.is_empty() {
                    blocks.push(json!({"type":"text","text":text}));
                }
            }
            Some("image_url") => {
                let url = string(&part["image_url"]["url"], "image URL")?;
                let source = if let Some(data) = url.strip_prefix("data:") {
                    let (media_type, data) = data
                        .split_once(";base64,")
                        .context("image data URLs must use base64")?;
                    json!({"type":"base64","media_type":media_type,"data":data})
                } else {
                    ensure!(url.starts_with("https://"), "image URLs must use https");
                    json!({"type":"url","url":url})
                };
                blocks.push(json!({"type":"image","source":source}));
            }
            _ => bail!("only text and image content is supported"),
        }
    }
    Ok(blocks)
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
            if role == "user" {
                blocks = user_content(content)?;
            } else if !content.is_null() {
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
    for key in ["frequency_penalty", "presence_penalty", "seed"] {
        ensure!(
            data.get(key).is_none_or(
                |value| value.is_null() || (key != "seed" && value.as_f64() == Some(0.0))
            ),
            "{key} is unsupported on Claude routes"
        );
    }
    if let Some(user) = data.get("user").filter(|value| !value.is_null()) {
        body["metadata"] = json!({"user_id":string(user, "user")?});
    }
    let mut output = Map::new();
    if let Some(effort) = data
        .get("reasoning_effort")
        .filter(|value| !value.is_null())
    {
        ensure!(
            ["low", "medium", "high", "xhigh", "max"].contains(&effort.as_str().unwrap_or("")),
            "that reasoning_effort is unsupported on Claude routes"
        );
        output.insert("effort".into(), effort.clone());
    }
    if let Some(format) = data.get("response_format").filter(|value| !value.is_null()) {
        match format["type"].as_str() {
            Some("text") => {}
            Some("json_schema") => {
                let schema = &format["json_schema"]["schema"];
                ensure!(schema.is_object(), "response_format needs a JSON schema");
                output.insert(
                    "format".into(),
                    json!({"type":"json_schema","schema":schema}),
                );
            }
            _ => bail!("Claude routes support response_format with a json_schema"),
        }
    }
    if !output.is_empty() {
        body["output_config"] = Value::Object(output);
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

pub fn reported_usage(provider: Provider, api: Api, raw: &Value) -> Option<Usage> {
    match provider {
        Provider::Openai => {
            let (input, output, details) = if api == Api::Responses {
                ("input_tokens", "output_tokens", "input_tokens_details")
            } else {
                (
                    "prompt_tokens",
                    "completion_tokens",
                    "prompt_tokens_details",
                )
            };
            let cached = raw[details]["cached_tokens"].as_u64().unwrap_or(0);
            let written = raw[details]["cache_write_tokens"].as_u64().unwrap_or(0);
            Some(Usage {
                input: raw[input]
                    .as_u64()?
                    .checked_sub(cached)?
                    .checked_sub(written)?,
                cache_read: cached,
                cache_write: written,
                cache_write_1h: 0,
                output: match raw[output].as_u64() {
                    None if api == Api::Embeddings => 0,
                    output => output?,
                },
            })
        }
        Provider::Anthropic => {
            let written = raw["cache_creation_input_tokens"].as_u64().unwrap_or(0);
            let one_hour = raw["cache_creation"]["ephemeral_1h_input_tokens"]
                .as_u64()
                .unwrap_or(0);
            Some(Usage {
                input: raw["input_tokens"].as_u64()?,
                cache_read: raw["cache_read_input_tokens"].as_u64().unwrap_or(0),
                cache_write: written.checked_sub(one_hour)?,
                cache_write_1h: one_hour,
                output: raw["output_tokens"].as_u64()?,
            })
        }
    }
}

fn client_usage(usage: Usage) -> Value {
    let input = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write)
        .saturating_add(usage.cache_write_1h);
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
    api: Api,
    received_bytes: u64,
    unseen_thinking: bool,
}

impl Stream {
    pub fn new(provider: Provider, include_usage: bool, api: Api) -> Self {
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
            api,
            received_bytes: 0,
            unseen_thinking: false,
        }
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// Estimates usage for a Claude stream that stopped early. Claude reports input up front,
    /// and every received byte counts as an output token. Returns nothing while a thinking
    /// block is open, because its text can be withheld until the block ends.
    pub fn estimate(&self) -> Option<Usage> {
        if self.provider != Provider::Anthropic || self.unseen_thinking {
            return None;
        }
        let mut usage = reported_usage(self.provider, self.api, &json!(self.claude_usage))?;
        usage.output = usage.output.max(self.received_bytes);
        Some(usage)
    }

    fn track_output(&mut self, event: &Value) {
        let size = |value: &Value| value.as_str().map_or(0, |text| text.len() as u64);
        match event["type"].as_str() {
            Some("content_block_start") => {
                let block = &event["content_block"];
                self.unseen_thinking = block["type"] == "thinking";
                self.received_bytes +=
                    size(&block["text"]) + size(&block["data"]) + size(&block["name"]);
            }
            Some("content_block_delta") => {
                for field in ["text", "partial_json", "thinking", "signature"] {
                    self.received_bytes += size(&event["delta"][field]);
                }
            }
            Some("content_block_stop") => self.unseen_thinking = false,
            _ => {}
        }
    }

    pub fn read(&mut self, data: String) -> Result<Step> {
        if self.provider == Provider::Openai && data == "[DONE]" {
            return Ok(Step::Done(vec![data]));
        }
        let value: Value =
            serde_json::from_str(&data).map_err(|_| anyhow!("invalid upstream SSE payload"))?;
        if self.api == Api::Responses {
            if let Some(usage) =
                reported_usage(self.provider, self.api, &value["response"]["usage"])
            {
                self.usage = Some(usage);
            }
            return Ok(match value["type"].as_str() {
                Some("response.completed" | "response.incomplete") => Step::Done(vec![data]),
                Some("response.failed" | "error") => Step::UpstreamError(data),
                _ => Step::Data(vec![data]),
            });
        }
        if !value["error"].is_null() {
            return Ok(Step::UpstreamError(data));
        }
        if self.provider == Provider::Openai {
            if let Some(usage) = reported_usage(self.provider, self.api, &value["usage"]) {
                self.usage = Some(usage);
                if !self.include_usage && value["choices"].as_array().is_some_and(Vec::is_empty) {
                    return Ok(Step::Data(Vec::new()));
                }
            }
            return Ok(Step::Data(vec![data]));
        }

        self.track_output(&value);
        if self.api == Api::Messages {
            match value["type"].as_str() {
                Some("message_start") => self.merge_usage(&value["message"]["usage"]),
                Some("message_delta") => {
                    self.merge_usage(&value["usage"]);
                    if value["usage"]["output_tokens"].is_u64() {
                        self.usage =
                            reported_usage(self.provider, self.api, &json!(self.claude_usage));
                    }
                }
                Some("message_stop") => return Ok(Step::Done(vec![data])),
                _ => {}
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
                    self.usage = reported_usage(self.provider, self.api, &json!(self.claude_usage));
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

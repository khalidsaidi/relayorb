//! What a route adds to the requests that go through it: default settings, headers, and fields
//! that only its provider knows.

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Map, Value};

use super::{
    config::{includes, Api, Route, RouteSettings, Wire},
    mcp::settings::{fill, variables},
    provider, translate,
};

/// Settings that can have a default. `system` is the text of a system prompt.
pub const SETTINGS: [&str; 14] = [
    "system",
    "temperature",
    "top_p",
    "max_tokens",
    "reasoning_effort",
    "verbosity",
    "stop",
    "seed",
    "frequency_penalty",
    "presence_penalty",
    "parallel_tool_calls",
    "response_format",
    "service_tier",
    "user",
];

/// Fields that decide what a request costs, by the names that providers and servers give them.
/// They never pass unread.
const COSTLY: [&str; 38] = [
    "audio",
    "background",
    "best_of",
    "container",
    "enable_search",
    "extra_body",
    "fallbacks",
    "image_size",
    "inference_geo",
    "max_completion_tokens",
    "max_length",
    "max_new_tokens",
    "max_output_tokens",
    "max_tokens",
    "max_tokens_to_sample",
    "mcp_servers",
    "messages",
    "modalities",
    "model",
    "models",
    "n",
    "num_images",
    "num_predict",
    "num_return_sequences",
    "options",
    "plugins",
    "prediction",
    "provider",
    "providers",
    "route",
    "search_parameters",
    "service_tier",
    "speed",
    "stream",
    "stream_options",
    "tools",
    "web_search",
    "web_search_options",
];

/// Headers that belong to one connection, or that RelayOrb writes itself.
const OWN_HEADERS: [&str; 11] = [
    "accept-encoding",
    "connection",
    "content-length",
    "content-type",
    "expect",
    "host",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Headers that hold a client's own secrets.
const SECRET_HEADERS: [&str; 7] = [
    "api-key",
    "authorization",
    "cookie",
    "proxy-authorization",
    "x-api-key",
    "x-goog-api-key",
    "x-litellm-api-key",
];

/// Whether a client may send this field, which the gateway itself doesn't know.
pub fn passes(route: &RouteSettings, field: &str) -> bool {
    !COSTLY.contains(&field)
        && route
            .extra_fields
            .iter()
            .any(|name| name == field || name == "*")
}

/// Checks these settings of a route.
pub fn validate(route: &RouteSettings) -> Result<()> {
    for field in &route.extra_fields {
        ensure!(
            !field.is_empty() && !COSTLY.contains(&field.as_str()),
            "extra_fields can't have {field:?}, which decides what a request costs"
        );
    }
    if route.extra_fields.iter().any(|field| field == "*") {
        let custom = route.other_url().is_some() || route.named().is_some();
        ensure!(
            custom && !route.on_openrouter() && (route.prices.is_some() || route.is_local()),
            "extra_fields can be \"*\" only for a server with prices set by hand. Name the fields \
             instead"
        );
    }
    for (name, value) in &route.defaults {
        ensure!(
            SETTINGS.contains(&name.as_str()) || passes(route, name),
            "defaults can't have {name}. It can have {}, and what extra_fields names",
            SETTINGS.join(", ")
        );
        ensure!(!value.is_null(), "the default for {name} is empty");
        ensure!(
            name != "system" || value.as_str().is_some_and(|text| !text.is_empty()),
            "the default for system must be text"
        );
        ensure!(
            name != "max_tokens" || value.as_u64().is_some_and(|most| most > 0),
            "the default for max_tokens must be a whole number"
        );
    }
    check_headers(&route.headers)?;
    check_forwarded(&route.forward_headers)
}

/// Checks the names of headers that clients may send on.
pub fn check_forwarded(names: &[String]) -> Result<()> {
    for name in names {
        let name = name.to_ascii_lowercase();
        ensure!(
            !name.trim_end_matches('*').is_empty()
                && !OWN_HEADERS.contains(&name.as_str())
                && !SECRET_HEADERS.contains(&name.as_str()),
            "forward_headers can't have {name:?}"
        );
    }
    Ok(())
}

/// Checks headers that the config sends to a server.
pub fn check_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    for (name, value) in headers {
        let parsed: Result<HeaderName, _> = name.parse();
        ensure!(
            parsed.is_ok_and(|name| !OWN_HEADERS.contains(&name.as_str())),
            "headers can't have {name:?}"
        );
        // The text itself could be a secret, so it isn't repeated here.
        variables(value).with_context(|| format!("header {name}"))?;
    }
    Ok(())
}

/// The variables that a route's headers use.
pub fn header_variables(route: &RouteSettings) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for value in route.headers.values() {
        names.extend(variables(value)?);
    }
    Ok(names)
}

/// Writes the configured headers, with variables in their places. They win over others.
pub fn add_headers(templates: &BTreeMap<String, String>, headers: &mut HeaderMap) -> Result<()> {
    for (name, template) in templates {
        let mut value = HeaderValue::from_str(&fill(template)?)
            .with_context(|| format!("the header {name} has a value that can't be sent"))?;
        value.set_sensitive(true);
        headers.insert(name.parse::<HeaderName>()?, value);
    }
    Ok(())
}

/// Copies what the client sent and the route lets through.
pub fn forward_headers(allowed: &[String], client: &HeaderMap, headers: &mut HeaderMap) {
    if allowed.is_empty() {
        return;
    }
    let allowed: Vec<String> = allowed
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let mut passed = HeaderMap::new();
    for (name, value) in client {
        let text = name.as_str();
        if includes(&allowed, text)
            && !OWN_HEADERS.contains(&text)
            && !SECRET_HEADERS.contains(&text)
            && !text.starts_with("x-relayorb-")
            // They describe the SDK of whoever sends a request, and the gateway sends this one.
            && !text.starts_with("x-stainless-")
            && !headers.contains_key(name)
        {
            passed.append(name, value.clone());
        }
    }
    headers.extend(passed);
}

/// Puts a route's defaults into a request, where the client chose nothing itself. A request that
/// gets translated takes them afterwards, as a chat completion.
pub fn apply_defaults(api: Api, body: &mut Value, route: &Route) {
    if route.defaults.is_empty() || translate::needed(api, route) {
        return;
    }
    let Some(fields) = body.as_object_mut() else {
        return;
    };
    // With thinking, Claude refuses any other than its own.
    let thinks = fields
        .get("thinking")
        .is_some_and(|thinking| !thinking.is_null() && thinking["type"] != "disabled");
    let samples = match api {
        Api::Messages => !thinks && provider::claude_takes_sampling(&route.model),
        Api::Responses => translate::takes_sampling(route),
        _ => true,
    };
    for (name, value) in &route.defaults {
        if !samples && translate::SAMPLING.contains(&name.as_str()) {
            continue;
        }
        let most = route.max_output_tokens;
        if name == "max_tokens" {
            let own = value.as_u64().unwrap_or(1).min(most.into());
            set(api, fields, name, &json!(own), false);
        } else {
            set(api, fields, name, value, passes(route, name));
        }
    }
}

/// Puts in a setting that has the name chat completions have for it, unless the request has one.
/// Every API has its own names for them.
pub fn set(api: Api, fields: &mut Map<String, Value>, name: &str, value: &Value, passes: bool) {
    match (api, name) {
        (Api::Chat | Api::Messages | Api::Responses, "system") => system(api, fields, value),
        (_, "max_tokens" | "max_completion_tokens") => {
            let (field, other) = match api {
                Api::Responses => ("max_output_tokens", "max_output_tokens"),
                Api::Messages => ("max_tokens", "max_tokens"),
                Api::Chat if name == "max_tokens" => (name, "max_completion_tokens"),
                Api::Chat => (name, "max_tokens"),
                _ => return,
            };
            if is_unset(fields, other) {
                fill_in(fields, field, value.clone());
            }
        }
        (Api::Chat, _) => fill_in(fields, name, value.clone()),
        (Api::Responses, "reasoning_effort") => within(fields, "reasoning", "effort", value),
        (Api::Responses, "verbosity") => within(fields, "text", "verbosity", value),
        (Api::Messages, "reasoning_effort") => within(fields, "output_config", "effort", value),
        (Api::Responses, "response_format") => {
            let mut format = value.clone();
            // The schema and its name are next to the type there.
            let schema = format
                .as_object_mut()
                .and_then(|it| it.remove("json_schema"));
            if let (Some(format), Some(Value::Object(schema))) = (format.as_object_mut(), schema) {
                format.extend(schema);
            }
            within(fields, "text", "format", &format);
        }
        (Api::Messages, "response_format") => {
            let schema = &value["json_schema"]["schema"];
            if schema.is_object() {
                let format = json!({"type":"json_schema","schema":schema});
                within(fields, "output_config", "format", &format);
            }
        }
        (Api::Messages, "stop") => {
            let list = if value.is_array() {
                value.clone()
            } else {
                json!([value])
            };
            fill_in(fields, "stop_sequences", list);
        }
        (Api::Responses | Api::Messages, "temperature" | "top_p")
        | (Api::Responses, "parallel_tool_calls" | "service_tier" | "user") => {
            fill_in(fields, name, value.clone());
        }
        (Api::Responses | Api::Messages, _) if passes => fill_in(fields, name, value.clone()),
        // The API has nothing like it.
        _ => {}
    }
}

fn is_unset(fields: &Map<String, Value>, name: &str) -> bool {
    fields.get(name).is_none_or(Value::is_null)
}

fn fill_in(fields: &mut Map<String, Value>, name: &str, value: Value) {
    if is_unset(fields, name) {
        fields.insert(name.to_owned(), value);
    }
}

/// Sets a default inside an object, which stays as it is otherwise.
fn within(fields: &mut Map<String, Value>, object: &str, name: &str, value: &Value) {
    fill_in(fields, object, json!({}));
    if let Some(inner) = fields.get_mut(object).and_then(Value::as_object_mut) {
        fill_in(inner, name, value.clone());
    }
}

/// Adds the system prompt to a request that has none.
fn system(api: Api, fields: &mut Map<String, Value>, text: &Value) {
    match api {
        Api::Responses => fill_in(fields, "instructions", text.clone()),
        Api::Messages => fill_in(fields, "system", text.clone()),
        _ => {
            let messages = fields.get_mut("messages").and_then(Value::as_array_mut);
            if let Some(messages) = messages {
                let has_own =
                    |message: &Value| message["role"] == "system" || message["role"] == "developer";
                if !messages.iter().any(has_own) {
                    messages.insert(0, json!({"role":"system","content":text}));
                }
            }
        }
    }
}

/// Fields that the owner of a Claude route let through, for the request that was built for it.
pub fn add_passed(sent: &Map<String, Value>, body: &mut Value, route: &RouteSettings) {
    if route.wire() == Wire::Anthropic {
        for (name, value) in sent.iter().filter(|(name, _)| passes(route, name)) {
            body[name] = value.clone();
        }
    }
}

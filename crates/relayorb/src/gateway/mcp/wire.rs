//! The messages of the Model Context Protocol, in both of its generations.
//!
//! Until 2025-11-25 a client opened a session with `initialize`, and a server could send requests
//! of its own. Since 2026-07-28 every request stands alone, and a server that needs something
//! says so in its result. The gateway speaks both on both of its sides.

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};

pub const MODERN: &str = "2026-07-28";
/// Versions with sessions, newest first.
pub const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";
pub const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
pub const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL: i64 = -32603;
/// For what the gateway itself refuses, from the range that is free for that.
pub const REFUSED: i64 = -32001;
pub const HEADER_MISMATCH: i64 = -32020;
pub const UNSUPPORTED_VERSION: i64 = -32022;

/// The error object of a response.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// What a request led to on the other side.
pub type Answer = Result<Value, RpcError>;

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn json(&self) -> Value {
        let mut error = json!({"code":self.code,"message":self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }

    fn read(error: &Value) -> Self {
        Self {
            code: error["code"].as_i64().unwrap_or(INTERNAL),
            message: error["message"].as_str().unwrap_or("no reason").to_owned(),
            data: error.get("data").filter(|data| !data.is_null()).cloned(),
        }
    }

    /// Whether only a server of the newer generation says this.
    pub fn is_modern(&self) -> bool {
        (-32099..=-32020).contains(&self.code)
    }
}

/// The part of a message that says what it is.
pub enum Kind<'a> {
    Request(&'a str, &'a Value),
    Note(&'a str),
    Response(&'a Value),
    Nonsense,
}

pub fn kind(message: &Value) -> Kind<'_> {
    let id = message
        .get("id")
        .filter(|id| id.is_string() || id.is_number());
    match (message["method"].as_str(), id) {
        (Some(method), Some(id)) => Kind::Request(method, id),
        (Some(method), None) if message.get("id").is_none() => Kind::Note(method),
        (None, Some(id)) if message.get("result").is_some() || message.get("error").is_some() => {
            Kind::Response(id)
        }
        _ => Kind::Nonsense,
    }
}

pub fn request(id: &Value, method: &str, params: Value) -> Value {
    let mut message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    // SDKs ignore a message in which these are null.
    if message["params"].is_null() {
        message.as_object_mut().and_then(|it| it.remove("params"));
    }
    message
}

pub fn note(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":params})
}

pub fn response(id: &Value, answer: &Answer) -> Value {
    match answer {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error.json()}),
    }
}

pub fn answer(message: &Value) -> Answer {
    match message.get("error").filter(|error| !error.is_null()) {
        Some(error) => Err(RpcError::read(error)),
        None => Ok(message["result"].clone()),
    }
}

/// The `_meta` of a message's parameters or result, made if it isn't there.
pub fn meta(object: &mut Value) -> Option<&mut Map<String, Value>> {
    if object.is_null() {
        *object = json!({});
    }
    object
        .as_object_mut()?
        .entry("_meta")
        .or_insert_with(|| json!({}))
        .as_object_mut()
}

/// Removes what belongs to one hop from a request's parameters.
pub fn strip_meta(params: &mut Value) {
    let Some(fields) = params.as_object_mut() else {
        return;
    };
    let empty = match fields.get_mut("_meta").and_then(Value::as_object_mut) {
        Some(meta) => {
            for name in [META_VERSION, META_CLIENT, META_CAPABILITIES] {
                meta.remove(name);
            }
            meta.is_empty()
        }
        None => false,
    };
    if empty {
        fields.remove("_meta");
    }
}

/// A text as a header's value. What a header can't hold is encoded as the protocol says.
pub fn encode_header(text: &str) -> Option<HeaderValue> {
    let plain = text.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        && text.trim() == text
        && !(text.starts_with("=?base64?") && text.ends_with("?="));
    if plain {
        return HeaderValue::from_str(text).ok();
    }
    HeaderValue::from_str(&format!("=?base64?{}?=", STANDARD.encode(text))).ok()
}

pub fn decode_header(value: &HeaderValue) -> Option<String> {
    let text = value.to_str().ok()?;
    let encoded = text
        .strip_prefix("=?base64?")
        .and_then(|text| text.strip_suffix("?="));
    match encoded {
        Some(encoded) => String::from_utf8(STANDARD.decode(encoded).ok()?).ok(),
        None => Some(text.to_owned()),
    }
}

/// What `Mcp-Name` must say about a request.
pub fn named<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    match method {
        "tools/call" | "prompts/get" => params["name"].as_str(),
        "resources/read" => params["uri"].as_str(),
        _ => None,
    }
}

/// The parameters that a tool wants to see in headers, as (header, path to the parameter). None
/// if the tool's definition breaks the rules for them, which makes it unusable over HTTP.
pub fn mirrored(tool: &Value) -> Option<Vec<(HeaderName, Vec<String>)>> {
    fn walk(
        schema: &Value,
        path: &mut Vec<String>,
        found: &mut Vec<(HeaderName, Vec<String>)>,
    ) -> Option<()> {
        for (name, property) in schema["properties"].as_object().into_iter().flatten() {
            path.push(name.clone());
            if let Some(header) = property.get("x-mcp-header") {
                let kind = property["type"].as_str();
                if !matches!(kind, Some("string" | "integer" | "boolean")) {
                    return None;
                }
                let header = header.as_str().filter(|header| !header.is_empty())?;
                let header =
                    HeaderName::from_bytes(format!("mcp-param-{header}").as_bytes()).ok()?;
                if found.iter().any(|(other, _)| *other == header) {
                    return None;
                }
                found.push((header, path.clone()));
            }
            walk(property, path, found)?;
            path.pop();
        }
        Some(())
    }
    fn count(schema: &Value) -> usize {
        match schema {
            Value::Object(fields) => {
                let own = usize::from(fields.get("x-mcp-header").is_some_and(|it| !it.is_object()));
                own + fields.values().map(count).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(count).sum(),
            _ => 0,
        }
    }
    let schema = &tool["inputSchema"];
    let mut found = Vec::new();
    walk(schema, &mut Vec::new(), &mut found)?;
    // One in a place that the walk doesn't reach breaks the rules, too.
    (count(schema) == found.len()).then_some(found)
}

/// The value of a mirrored parameter as a header shows it.
pub fn mirrored_value(arguments: &Value, path: &[String]) -> Option<String> {
    let value = path
        .iter()
        .try_fold(arguments, |value, name| value.get(name))?;
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Checks that a request's headers say the same as its body, as servers must.
pub fn check_headers(headers: &HeaderMap, method: &str, params: &Value) -> Result<(), RpcError> {
    let mismatch = |text: String| Err(RpcError::new(HEADER_MISMATCH, text));
    let seen = |name: &str| headers.get(name).and_then(decode_header);
    match seen("mcp-method") {
        Some(said) if said == method => {}
        Some(said) => {
            return mismatch(format!(
                "Header mismatch: Mcp-Method is '{said}', but the body's method is '{method}'"
            ))
        }
        None => return mismatch("Header mismatch: the Mcp-Method header is missing".into()),
    }
    if let Some(name) = named(method, params) {
        match seen("mcp-name") {
            Some(said) if said == name => {}
            Some(said) => {
                return mismatch(format!(
                    "Header mismatch: Mcp-Name is '{said}', but the body says '{name}'"
                ))
            }
            None => return mismatch("Header mismatch: the Mcp-Name header is missing".into()),
        }
    }
    let version = params["_meta"][META_VERSION].as_str();
    if seen("mcp-protocol-version").as_deref() != version {
        return mismatch(
            "Header mismatch: MCP-Protocol-Version and the version in _meta differ".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_survive_the_trip() {
        for text in [
            "us-west1",
            "Hello, 世界",
            " padded ",
            "line1\nline2",
            "=?base64?literal?=",
        ] {
            let header = encode_header(text).unwrap();
            assert_eq!(decode_header(&header).unwrap(), text);
        }
        // From the specification.
        assert_eq!(
            encode_header(" padded ").unwrap(),
            "=?base64?IHBhZGRlZCA=?="
        );
        assert_eq!(encode_header("us-west1").unwrap(), "us-west1");
    }

    #[test]
    fn mirrored_parameters_follow_the_rules() {
        let tool =
            |properties: Value| json!({"inputSchema":{"type":"object","properties":properties}});
        let good = tool(json!({
            "region":{"type":"string","x-mcp-header":"Region"},
            "deep":{"type":"object","properties":{"n":{"type":"integer","x-mcp-header":"N"}}},
        }));
        let found = mirrored(&good).unwrap();
        assert_eq!(
            found[1],
            (
                "mcp-param-n".parse().unwrap(),
                vec!["deep".into(), "n".into()]
            )
        );
        let arguments = json!({"region":"a","deep":{"n":42}});
        assert_eq!(mirrored_value(&arguments, &found[1].1).unwrap(), "42");
        for bad in [
            json!({"a":{"type":"number","x-mcp-header":"A"}}),
            json!({"a":{"type":"string","x-mcp-header":""}}),
            json!({"a":{"type":"string","x-mcp-header":"a b"}}),
            json!({"a":{"type":"string","x-mcp-header":"A"},"b":{"type":"string","x-mcp-header":"a"}}),
            json!({"a":{"type":"array","items":{"type":"string","x-mcp-header":"A"}}}),
        ] {
            assert!(mirrored(&tool(bad.clone())).is_none(), "{bad}");
        }
        assert!(mirrored(&json!({})).unwrap().is_empty());
    }
}

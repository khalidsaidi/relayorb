//! The card that clients see. It's the agent's own, with the gateway's addresses and the
//! gateway's sign-in, in the form of both versions of the protocol at once.

use serde_json::{json, Map, Value};

use super::upstream::Card;

const SCHEME: &str = "relayorb";
const HOW: &str = "A RelayOrb key";

/// Fields that clients of both versions read the same way.
const SAME: [&str; 4] = ["name", "description", "documentationUrl", "iconUrl"];

/// `address` is where clients reach the agent through the gateway.
pub fn publish(name: &str, card: &Card, address: &str) -> Value {
    let raw = &card.raw;
    let mut all = Map::new();
    for field in SAME {
        if raw[field].is_string() {
            all.insert(field.into(), raw[field].clone());
        }
    }
    // Both versions need these.
    all.entry("name").or_insert_with(|| name.into());
    all.entry("description")
        .or_insert_with(|| format!("The agent {name}").into());
    let version = raw["version"].as_str().unwrap_or("1.0.0");
    all.insert("version".into(), version.into());
    if raw["provider"]["organization"].is_string() {
        all.insert("provider".into(), raw["provider"].clone());
    }
    for field in ["defaultInputModes", "defaultOutputModes"] {
        let modes = raw[field].as_array().filter(|modes| !modes.is_empty());
        let modes = modes.map_or_else(|| json!(["text/plain"]), |modes| json!(modes));
        all.insert(field.into(), modes);
    }
    let mut skills = raw["skills"].as_array().cloned().unwrap_or_default();
    for skill in skills.iter_mut().filter_map(Value::as_object_mut) {
        // They name sign-ins that only the gateway needs.
        skill.shift_remove("security");
        skill.shift_remove("securityRequirements");
        skill.entry("tags").or_insert_with(|| json!([]));
    }
    all.insert("skills".into(), skills.into());

    // What the agent can't do itself, the gateway does for it.
    let mut can = json!({"streaming":true,"pushNotifications":true,
        "extendedAgentCard":card.extended});
    if raw["capabilities"]["extensions"].is_array() {
        can["extensions"] = raw["capabilities"]["extensions"].clone();
    }
    all.insert("capabilities".into(), can);

    let interface = |binding: &str, version: &str| {
        json!({"url":address,"protocolBinding":binding,"protocolVersion":version})
    };
    all.insert(
        "supportedInterfaces".into(),
        json!([
            interface("JSONRPC", "1.0"),
            interface("HTTP+JSON", "1.0"),
            interface("JSONRPC", "0.3")
        ]),
    );
    all.insert("url".into(), address.into());
    all.insert("preferredTransport".into(), "JSONRPC".into());
    all.insert("protocolVersion".into(), "0.3.0".into());
    all.insert(
        "additionalInterfaces".into(),
        json!([{"url":address,"transport":"JSONRPC"}]),
    );
    all.insert(
        "supportsAuthenticatedExtendedCard".into(),
        card.extended.into(),
    );
    all.insert(
        "securitySchemes".into(),
        json!({SCHEME:{"type":"http","scheme":"bearer","description":HOW,
            "httpAuthSecurityScheme":{"scheme":"Bearer","description":HOW}}}),
    );
    all.insert("security".into(), json!([{SCHEME:[]}]));
    all.insert(
        "securityRequirements".into(),
        json!([{"schemes":{SCHEME:{"list":[]}}}]),
    );
    Value::Object(all)
}

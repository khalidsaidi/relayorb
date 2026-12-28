//! The web search of a provider's own API, for models that don't have one. A search service in the
//! config answers instead, and the client sees the same as from the provider.

use std::{collections::BTreeSet, sync::Arc};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};

use super::{shown_as, Ran, Tool, SEARCHED_MESSAGES, SEARCHED_RESPONSES};
use crate::gateway::{
    config::{Api, Wire},
    http::Gateway,
    ledger::Caller,
    mcp::{
        engines::{Desk, TOOL},
        serve,
        settings::Server,
    },
    translate,
};

pub fn is_search(entry: &Value) -> bool {
    entry["type"]
        .as_str()
        .is_some_and(|kind| kind.starts_with(TOOL))
}

/// Whether a request asks for a search in its API's own way.
pub fn asks(api: Api, request: &Value) -> bool {
    match api {
        Api::Chat => request["web_search_options"].is_object(),
        _ => {
            let tools = request["tools"].as_array();
            tools.into_iter().flatten().any(is_search)
        }
    }
}

/// Whether a key can search with a server.
pub fn finds(caller: &Caller, name: &str, server: &Server) -> bool {
    server.search.is_some() && caller.tools.allows(name, server, TOOL)
}

/// The key's first search service.
pub fn engine(state: &Gateway, caller: &Caller) -> Option<(String, Server)> {
    let servers = serve::reachable(state, caller, None).ok()?;
    let mut servers = servers.into_iter();
    servers.find(|(name, server)| finds(caller, name, server))
}

/// Whether the gateway has to search, because a route that can get the request first can't. The
/// provider's own search comes first, because its models know it best.
pub fn is_needed(state: &Arc<Gateway>, caller: &Caller, api: Api, request: &Value) -> bool {
    if engine(state, caller).is_none() {
        return false;
    }
    let live = state.live();
    let name = request["model"].as_str().unwrap_or_default();
    let Some(target) = live.config.target(&caller.app, name) else {
        return false;
    };
    let searches = |name: &str| {
        let route = live
            .priced
            .routes
            .get(name)
            .and_then(|route| route.as_ref().ok());
        route.is_some_and(|route| {
            route.allows_web_search()
                && match api {
                    Api::Messages => route.wire() == Wire::Anthropic,
                    Api::Responses => translate::is_openai(route),
                    Api::Chat => {
                        route.wire() == Wire::Anthropic || translate::searches(request, route)
                    }
                    // Nothing of what it costs would be known.
                    _ => false,
                }
        })
    };
    !target.primary.iter().all(|(name, _)| searches(name))
}

/// Takes out what only the provider's own search understands.
pub fn tidy(api: Api, request: &mut Value, entries: &mut Vec<Value>) {
    let Some(fields) = request.as_object_mut() else {
        return;
    };
    if api == Api::Chat {
        if let Some(mut options) = fields.shift_remove("web_search_options") {
            options["type"] = TOOL.into();
            let place = options.pointer("/user_location/approximate").cloned();
            options["user_location"] = place.unwrap_or_default();
            entries.push(options);
        }
    }
    if let Some(include) = fields.get_mut("include").and_then(Value::as_array_mut) {
        include.retain(|name| {
            !name
                .as_str()
                .is_some_and(|name| name.starts_with("web_search_call."))
        });
    }
}

pub(super) fn tool(
    name: &str,
    server: &Server,
    entry: Value,
    taken: &mut BTreeSet<String>,
) -> Tool {
    let mut definition = match server.search {
        Some(engine) => Desk::tool(engine),
        None => Value::Null,
    };
    if let Some(about) = &server.description {
        let usual = definition["description"].as_str().unwrap_or_default();
        definition["description"] = format!("{usual} {about}").into();
    }
    Tool {
        shown: shown_as(TOOL, taken),
        name: String::new(),
        server: name.to_owned(),
        own: TOOL.to_owned(),
        definition,
        runs: true,
        native: Some(entry),
    }
}

/// Holds a search to what the client allows, whatever the model wants.
pub fn narrow(entry: &Value, arguments: &mut Value) {
    let place = &entry["user_location"]["country"];
    if arguments["country"].is_null() && place.is_string() {
        arguments["country"] = place.clone();
    }
    for name in ["allowed_domains", "blocked_domains"] {
        let own = &entry[name];
        let limits = if own.is_array() {
            own
        } else {
            &entry["filters"][name]
        };
        let Some(limits) = limits.as_array().filter(|limits| !limits.is_empty()) else {
            continue;
        };
        let mut limits = limits.clone();
        if name == "blocked_domains" {
            limits.extend(arguments[name].as_array().cloned().unwrap_or_default());
        }
        arguments[name] = limits.into();
    }
}

/// What the client sees of a search.
pub(super) fn shown(api: Api, ran: &Ran, pages: &[Value]) -> Vec<Value> {
    let input: Value = serde_json::from_str(&ran.asked.arguments).unwrap_or_default();
    let query = input["query"].as_str().unwrap_or_default();
    if api == Api::Responses {
        let sources: Vec<Value> = pages
            .iter()
            .map(|page| json!({"type":"url","url":page["url"]}))
            .collect();
        return vec![json!({"id":format!("{SEARCHED_RESPONSES}{}", ran.asked.id),
            "type":"web_search_call","status":if ran.failed { "failed" } else { "completed" },
            "action":{"type":"search","query":query,"queries":[query],"sources":sources}})];
    }
    let id = format!("{SEARCHED_MESSAGES}{}", ran.asked.id);
    let content: Value = match ran.failed {
        true => json!({"type":"web_search_tool_result_error","error_code":"unavailable"}),
        false => pages
            .iter()
            .map(|page| {
                // Clients send this back unread, and `restore` finds the text in it.
                let text = STANDARD.encode(page["text"].as_str().unwrap_or_default());
                json!({"type":"web_search_result","title":page["title"],"url":page["url"],
                    "encrypted_content":text,"page_age":page["date"]})
            })
            .collect(),
    };
    vec![
        json!({"type":"server_tool_use","id":id,"name":TOOL,"input":{"query":query}}),
        json!({"type":"web_search_tool_result","tool_use_id":id,"content":content}),
    ]
}

/// An earlier search as a text for the model.
pub fn restore(content: &Value) -> String {
    let Some(pages) = content.as_array() else {
        return "The search failed.".to_owned();
    };
    let page = |page: &Value| {
        let part = |name: &str| page[name].as_str().unwrap_or_default().to_owned();
        let text = STANDARD
            .decode(part("encrypted_content"))
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&text).into_owned();
        format!("{}\n{}\n{text}", part("title"), part("url"))
    };
    let pages: Vec<String> = pages.iter().map(page).collect();
    pages.join("\n\n")
}

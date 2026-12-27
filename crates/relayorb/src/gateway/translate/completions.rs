//! OpenAI's first API, which continues a text. The text becomes the message of a user.

use std::collections::BTreeMap;

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};

use super::openai_version;
use crate::gateway::config::Route;

pub fn to_chat(body: &Value, route: &Route) -> Result<Value> {
    let fields = body.as_object().context("expected a JSON object")?;
    let prompt = match &body["prompt"] {
        Value::String(text) => text,
        Value::Array(items) if items.len() == 1 && items[0].is_string() => {
            items[0].as_str().unwrap_or_default()
        }
        Value::Array(items) if items.iter().all(Value::is_string) && !items.is_empty() => {
            bail!("send one prompt at a time")
        }
        _ => bail!("prompt must be text"),
    };
    ensure!(!prompt.is_empty(), "prompt must not be empty");
    let mut chat = Map::new();
    for (name, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
        let ignored = match name.as_str() {
            "prompt" => true,
            "echo" => *value == false,
            "suffix" => *value == "",
            "best_of" => *value == 1 || *value == body["n"],
            // These models refuse the settings, and answer without them.
            "temperature" | "top_p" | "stop" => openai_version(route).is_some(),
            _ => false,
        };
        ensure!(
            ignored || !["echo", "suffix", "best_of", "logprobs"].contains(&name.as_str()),
            "{name} works only with models that continue a text, and this one chats"
        );
        // The chat completion is checked in turn, and refuses what it doesn't know.
        if !ignored {
            chat.insert(name.clone(), value.clone());
        }
    }
    chat.insert("messages".into(), json!([{"role":"user","content":prompt}]));
    Ok(Value::Object(chat))
}

/// The stop sequences that the model wouldn't take, for the gateway to cut at.
pub fn stops(body: &Value, route: &Route) -> Vec<String> {
    if openai_version(route).is_none() {
        return Vec::new();
    }
    let stops = match &body["stop"] {
        Value::Array(stops) => stops.iter().filter_map(Value::as_str).collect(),
        stop => stop.as_str().into_iter().collect::<Vec<_>>(),
    };
    let stops = stops.into_iter().filter(|stop| !stop.is_empty());
    stops.map(str::to_owned).collect()
}

/// Cuts texts at the first stop sequence, also when it arrives in pieces.
pub struct Stops {
    stops: Vec<String>,
    /// For each choice, the end of its text that could become one, or None once it has.
    held: BTreeMap<u64, Option<String>>,
}

impl Stops {
    pub fn new(stops: &[String]) -> Self {
        Self {
            stops: stops.to_vec(),
            held: BTreeMap::new(),
        }
    }

    /// Cuts an answer or a piece of one. Returns whether anything is left to say.
    pub fn cut(&mut self, answer: &mut Value, is_whole: bool) -> bool {
        if self.stops.is_empty() {
            return true;
        }
        let Some(choices) = answer["choices"].as_array_mut() else {
            return true;
        };
        let had_choices = !choices.is_empty();
        choices.retain_mut(|choice| {
            let index = choice["index"].as_u64().unwrap_or(0);
            let held = self
                .held
                .entry(index)
                .or_insert_with(|| Some(String::new()));
            let Some(before) = held else {
                // It has ended already.
                return false;
            };
            let mut text = std::mem::take(before) + choice["text"].as_str().unwrap_or_default();
            let ends = is_whole || !choice["finish_reason"].is_null();
            if let Some(at) = self.stops.iter().filter_map(|stop| text.find(stop)).min() {
                text.truncate(at);
                *held = None;
                choice["finish_reason"] = json!("stop");
            } else if !ends {
                let could_be = |at: &usize| {
                    let end = &text[*at..];
                    self.stops.iter().any(|stop| stop.starts_with(end))
                };
                let at = text.char_indices().map(|(at, _)| at).find(could_be);
                *before = text.split_off(at.unwrap_or(text.len()));
            }
            choice["text"] = json!(text);
            !text.is_empty() || !choice["finish_reason"].is_null()
        });
        !had_choices || !choices.is_empty() || !answer["usage"].is_null()
    }
}

/// Writes a chat completion, or a piece of one, as this API does. A piece without text has
/// nothing to say here.
pub fn from_chat(reply: &Value) -> Option<Value> {
    let choices: Vec<Value> = reply["choices"]
        .as_array()?
        .iter()
        .filter_map(|choice| {
            let message = [&choice["message"], &choice["delta"]]
                .into_iter()
                .find(|message| message.is_object())?;
            let text = message["content"].as_str().unwrap_or_default();
            let is_piece = choice["message"].is_null();
            if is_piece && text.is_empty() && choice["finish_reason"].is_null() {
                return None;
            }
            Some(
                json!({"index":choice["index"].as_u64().unwrap_or(0),"text":text,
                "logprobs":null,"finish_reason":choice["finish_reason"]}),
            )
        })
        .collect();
    if choices.is_empty() && reply["usage"].is_null() {
        return None;
    }
    let mut answer = json!({"id":reply["id"],"object":"text_completion",
        "created":reply["created"],"model":reply["model"],"choices":choices});
    if !reply["usage"].is_null() {
        answer["usage"] = reply["usage"].clone();
    }
    Some(answer)
}

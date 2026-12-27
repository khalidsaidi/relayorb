//! What a request says about where it should go: its session, its tags and how hard its prompt is.

use std::collections::BTreeSet;

use anyhow::{ensure, Result};
use axum::http::HeaderMap;
use serde_json::Value;

use super::config::{Config, Target};

/// Names the conversation that a request belongs to, if anything in it does.
pub fn session(headers: &HeaderMap, body: &Value) -> Option<String> {
    let named = |name: &&str| headers.get(*name).and_then(|value| value.to_str().ok());
    let header = [
        "x-relayorb-session",
        "x-litellm-session-id",
        // Codex, and other coding agents.
        "session_id",
        "session-id",
        "x-session-affinity",
    ]
    .iter()
    .find_map(named);
    let metadata = &body["metadata"];
    // Claude Code writes its session into `user_id`.
    let fields = [
        &body["prompt_cache_key"],
        &metadata["session_id"],
        &metadata["user_id"],
        &body["user"],
    ];
    header
        .or_else(|| fields.into_iter().find_map(Value::as_str))
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Leaves only the routes that suit the tags of the key and of the request. Routes without tags
/// are for everyone, and come second. A pool that has no tags takes no notice of them.
pub fn choose_by_tags(
    target: &mut Target,
    config: &Config,
    of_key: &[String],
    of_request: &BTreeSet<String>,
) -> Result<()> {
    let tags = |route: &str| {
        let route = config.routes.get(route);
        route.map_or(&[][..], |route| route.tags.as_slice())
    };
    if target.pool.is_none()
        || target
            .primary
            .iter()
            .all(|(route, _)| tags(route).is_empty())
    {
        return Ok(());
    }
    let keep = |routes: &mut Vec<(&str, u32)>, wanted: &dyn Fn(&String) -> bool| {
        let suits = |route: &str| tags(route).iter().any(wanted);
        let any = routes.iter().any(|(route, _)| suits(route));
        routes.retain(|(route, _)| {
            if any {
                suits(route)
            } else {
                tags(route).is_empty()
            }
        });
    };
    let of_key: Vec<&String> = of_key.iter().collect();
    if !of_key.is_empty() {
        keep(&mut target.primary, &|tag| of_key.contains(&tag));
        ensure!(
            !target.primary.is_empty(),
            "This key's tags don't match those of any route in that pool."
        );
        target.fallbacks.retain(|route| {
            let own = tags(route);
            own.is_empty() || own.iter().any(|tag| of_key.contains(&tag))
        });
    }
    if !of_request.is_empty() {
        keep(&mut target.primary, &|tag| of_request.contains(tag));
        let asked: Vec<&str> = of_request.iter().map(String::as_str).collect();
        ensure!(
            !target.primary.is_empty(),
            "No route in that pool has the tag {}.",
            asked.join(" or ")
        );
    } else if of_key.is_empty()
        && target
            .primary
            .iter()
            .any(|(route, _)| tags(route).is_empty())
    {
        target.primary.retain(|(route, _)| tags(route).is_empty());
    }
    Ok(())
}

/// How hard a prompt looks, with the reasons. The rules are few enough to foresee.
pub struct Difficulty {
    pub is_hard: bool,
    reasons: Vec<&'static str>,
}

impl Difficulty {
    pub fn describe(&self) -> String {
        let level = if self.is_hard { "hard" } else { "easy" };
        if self.reasons.is_empty() {
            level.to_owned()
        } else {
            format!("{level}: {}", self.reasons.join(", "))
        }
    }
}

/// Words that ask for thinking.
const REASONING: [&str; 18] = [
    "algorithm",
    "analyse",
    "analyze",
    "architecture",
    "compare",
    "debug",
    "derive",
    "edge case",
    "optimise",
    "optimize",
    "proof",
    "prove",
    "refactor",
    "root cause",
    "step by step",
    "trade-off",
    "tradeoff",
    "why does",
];
const CODE: [&str; 9] = [
    "def ",
    "class ",
    "import ",
    "function ",
    "return ",
    "();",
    "=> ",
    "</",
    "select ",
];
/// A long request, in bytes. English has about four to a token.
const LONG_REQUEST: usize = 24_000;
const LONG_QUESTION: usize = 1_000;

/// Counts what makes a prompt hard. Two points are enough.
pub fn difficulty(body: &Value) -> Difficulty {
    let question = last_question(body).to_lowercase();
    let mut reasons = Vec::new();
    let mut points = 0;
    let mut add = |reason, worth| {
        points += worth;
        reasons.push(reason);
    };
    if body.to_string().len() > LONG_REQUEST {
        add("long", 2);
    }
    let effort = [
        &body["reasoning_effort"],
        &body["reasoning"]["effort"],
        &body["output_config"]["effort"],
    ];
    let wants_much = |effort: &&Value| ["high", "xhigh", "max"].map(Value::from).contains(effort);
    if effort.iter().any(wants_much) || body["thinking"]["type"] == "enabled" {
        add("effort", 2);
    }
    if question.contains("```") || CODE.iter().filter(|sign| question.contains(**sign)).count() > 1
    {
        add("code", 1);
    }
    match REASONING
        .iter()
        .filter(|word| has_word(&question, word))
        .count()
    {
        0 => {}
        1 => add("reasoning", 1),
        _ => add("reasoning", 2),
    }
    if question.len() > LONG_QUESTION {
        add("detailed", 1);
    }
    Difficulty {
        is_hard: points >= 2,
        reasons,
    }
}

/// Whether a text has these words, and not only as the end of others, as in `improve`.
fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word)
        .any(|(at, _)| !text[..at].ends_with(char::is_alphabetic))
}

/// The newest text from the user, in any API. The results of tools don't count, so that an
/// agent's work stays with one model.
fn last_question(body: &Value) -> String {
    fn text(content: &Value) -> String {
        let parts = content.as_array().into_iter().flatten();
        let texts: Vec<&str> = parts
            .filter_map(|part| part["text"].as_str())
            .chain(content.as_str())
            .collect();
        texts.join("\n")
    }
    if let Some(prompt) = [&body["input"], &body["prompt"]]
        .into_iter()
        .find_map(Value::as_str)
    {
        return prompt.to_owned();
    }
    let messages = [&body["messages"], &body["input"], &body["contents"]]
        .into_iter()
        .find_map(Value::as_array);
    messages
        .into_iter()
        .flatten()
        .rev()
        .filter(|message| matches!(message["role"].as_str(), Some("user") | None))
        .map(|message| {
            let content = [&message["content"], &message["parts"]];
            content.into_iter().map(text).collect::<String>()
        })
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn sessions_are_found_where_clients_put_them() {
        let none = HeaderMap::new();
        let mut own = HeaderMap::new();
        own.insert("x-litellm-session-id", "s1".parse().unwrap());
        for (headers, body, found) in [
            (&none, json!({}), None),
            (&own, json!({"user":"u"}), Some("s1")),
            (&none, json!({"user":"u","prompt_cache_key":"k"}), Some("k")),
            (
                &none,
                json!({"metadata":{"user_id":"user_1_session_2"}}),
                Some("user_1_session_2"),
            ),
            (&none, json!({"user":""}), None),
        ] {
            assert_eq!(session(headers, &body).as_deref(), found, "{body}");
        }
    }

    #[test]
    fn difficulty_follows_simple_rules() {
        let chat = |text: &str| json!({"messages":[{"role":"user","content":text}]});
        for (body, says) in [
            (chat("What is the capital of France?"), "easy"),
            (chat("Improve this sentence: I are here."), "easy"),
            (chat("Compare tea and coffee."), "easy: reasoning"),
            (chat("Prove it step by step."), "hard: reasoning"),
            (
                chat("Debug this:\n```\nlet a = 1;\n```"),
                "hard: code, reasoning",
            ),
            (chat(&"word ".repeat(6_000)), "hard: long, detailed"),
            (
                json!({"input":"hi","reasoning":{"effort":"high"}}),
                "hard: effort",
            ),
            (json!({"prompt":"hi"}), "easy"),
            (
                json!({"contents":[{"parts":[{"text":"Prove it step by step"}]},
                    {"role":"model","parts":[{"text":"ok"}]}]}),
                "hard: reasoning",
            ),
            // The result of a tool isn't a question.
            (
                json!({"messages":[{"role":"user","content":"Hi"},{"role":"user","content":[
                    {"type":"tool_result","content":"prove step by step"}]}]}),
                "easy",
            ),
        ] {
            assert_eq!(difficulty(&body).describe(), says);
        }
    }
}

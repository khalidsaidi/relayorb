//! What a client says about a request besides the question: which customer it's for, its tags, and
//! how it may use the cache. The names that LiteLLM's clients send work too.

use std::time::Duration;

use axum::http::{header, HeaderMap};
use serde_json::{Map, Value};

use super::{
    a2a::{
        chain::{self, Link},
        MAX_COST_HEADER,
    },
    config::{Api, MOST_TAGS},
    ledger::Caller,
    observe::TraceParent,
};

const CUSTOMER_HEADERS: [&str; 3] = [
    "x-relayorb-customer",
    "x-litellm-end-user-id",
    "x-litellm-customer-id",
];
const TAGS_HEADERS: [&str; 2] = ["x-relayorb-tags", "x-litellm-tags"];
/// Puts requests that belong together in one chain, whose cost can be limited and looked at.
const CHAIN_HEADER: &str = "x-relayorb-chain";
const TTL_HEADER: &str = "x-relayorb-cache-ttl";

/// How long an answer is kept if a request asks for the cache, and neither it nor its key say.
pub const USUAL_TTL: u32 = 600;
/// The longest time that an answer is kept.
pub const LONGEST_TTL: u32 = 86_400;

/// Makes a name that a client chose fit for the ledger. The same text always gives the same name.
fn label(text: &str) -> Option<String> {
    let mut label: String = text.chars().filter(|letter| !letter.is_control()).collect();
    if label.len() > 200 {
        let end = (0..=200).rev().find(|end| label.is_char_boundary(*end));
        label.truncate(end.unwrap_or(0));
    }
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_owned())
}

fn first(headers: &HeaderMap, names: &[&str]) -> Option<String> {
    let mut found = names
        .iter()
        .filter_map(|name| headers.get(*name)?.to_str().ok());
    found.next().map(str::to_owned)
}

fn add_tags<'a>(caller: &mut Caller, tags: impl Iterator<Item = &'a str>) {
    for tag in tags.filter_map(label) {
        if caller.tags.len() < MOST_TAGS && !caller.tags.contains(&tag) {
            caller.tags.push(tag);
        }
    }
}

/// Reads the headers. Every kind of request has them.
pub fn read_headers(headers: &HeaderMap, caller: &mut Caller) {
    if let Some(customer) = first(headers, &CUSTOMER_HEADERS) {
        caller.customer = label(&customer);
    }
    if let Some(tags) = first(headers, &TAGS_HEADERS) {
        add_tags(caller, tags.split(','));
    }
}

/// The chain of calls that a client says a request belongs to, and what it may cost at most.
pub fn chain(headers: &HeaderMap, key: &str) -> Option<Link> {
    let name = label(headers.get(CHAIN_HEADER)?.to_str().ok()?)?;
    let most = headers.get(MAX_COST_HEADER).map(|most| {
        // A limit that can't be read must not become no limit.
        let most = most.to_str().ok().map(chain::dollars);
        most.and_then(Result::ok).unwrap_or(0)
    });
    let trace = TraceParent::read(headers).map(|parent| parent.trace);
    Some(Link::named(key, &name, trace, most))
}

/// The person in Claude Code's `metadata.user_id`, which also names the session. With the session
/// in it, everyone would be somebody new every day.
fn person(id: &str) -> String {
    if let Ok(Value::Object(parts)) = serde_json::from_str(id) {
        let known = ["account_uuid", "device_id", "user_id"].map(|name| parts.get(name));
        let found = known.into_iter().flatten().filter_map(Value::as_str);
        if let Some(person) = found.into_iter().find(|text| !text.is_empty()) {
            return person.to_owned();
        }
    }
    match id.split_once("_session_") {
        Some((person, _)) if id.starts_with("user_") => {
            person.trim_end_matches("_account_").to_owned()
        }
        _ => id.to_owned(),
    }
}

/// Reads the body, and takes out what only RelayOrb and LiteLLM understand.
pub fn read_body(api: Api, body: &mut Value, caller: &mut Caller) {
    let Some(fields) = body.as_object_mut() else {
        return;
    };
    let mut said = None;
    // LiteLLM's own field, for APIs whose `metadata` belongs to the provider.
    if let Some(Value::Object(mut more)) = fields.shift_remove("litellm_metadata") {
        take_tags(&mut more, caller);
        said = ["user", "user_id"]
            .iter()
            .find_map(|name| Some(more.get(*name)?.as_str()?.to_owned()));
    }
    if let Some(Value::Object(metadata)) = fields.get_mut("metadata") {
        take_tags(metadata, caller);
        if api == Api::Messages {
            let id = metadata.get("user_id").and_then(Value::as_str);
            said = said.or(id.map(person));
        }
        if metadata.is_empty() {
            fields.shift_remove("metadata");
        }
    }
    if fields.get("tags").is_some_and(Value::is_array) {
        take_tags(fields, caller);
    }
    for name in ["user", "safety_identifier"] {
        let text = fields.get(name).and_then(Value::as_str);
        said = said.or(text.map(str::to_owned));
    }
    // An agent works for whoever its caller named, or for nobody.
    let is_agent = (caller.link.as_ref()).is_some_and(|link| !link.agents.is_empty());
    if caller.customer.is_none() && !is_agent {
        caller.customer = said.as_deref().and_then(label);
    }
}

fn take_tags(fields: &mut Map<String, Value>, caller: &mut Caller) {
    if let Some(Value::Array(tags)) = fields.get("tags") {
        let tags = tags.clone();
        fields.shift_remove("tags");
        add_tags(caller, tags.iter().filter_map(Value::as_str));
    }
}

/// How long and how often to try, for one request.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Patience {
    pub retries: Option<u32>,
    pub seconds: Option<u32>,
}

/// Takes LiteLLM's `num_retries` and `timeout` out of a request. No provider has such fields.
pub fn read_patience(body: &mut Value) -> Patience {
    let Some(fields) = body.as_object_mut() else {
        return Patience::default();
    };
    // It asks for what happens here anyway.
    if fields.get("drop_params").is_some_and(Value::is_boolean) {
        fields.shift_remove("drop_params");
    }
    // Its names for what belongs together in its logs.
    for name in ["litellm_session_id", "litellm_trace_id"] {
        fields.shift_remove(name);
    }
    let streams = fields.get("stream") == Some(&Value::Bool(true));
    let mut number = |name: &str| {
        let value = fields.shift_remove(name)?;
        value.as_f64().filter(|value| *value >= 0.0)
    };
    fn whole(value: f64, most: f64) -> u32 {
        value.ceil().min(most) as u32
    }
    // The first of these is only about streams.
    let limits = [
        number("stream_timeout").filter(|_| streams),
        number("timeout"),
    ];
    Patience {
        retries: number("num_retries").map(|value| whole(value, 5.0)),
        seconds: limits
            .into_iter()
            .flatten()
            .map(|value| whole(value, 3_600.0).max(1))
            .min(),
    }
}

/// How a request may use the cache.
#[derive(Clone, Debug, PartialEq)]
pub struct Wish {
    /// Whether an earlier answer will do.
    pub read: bool,
    /// Whether to keep the answer.
    pub keep: bool,
    pub ttl: Option<u32>,
    /// Whether it asks for the cache without saying for how long.
    pub asked: bool,
    pub max_age: Option<Duration>,
    /// Keeps answers apart that would otherwise be shared.
    pub namespace: Option<String>,
}

/// Reads `cache-control` and LiteLLM's `cache` field, and takes the field out.
pub fn read_cache(headers: &HeaderMap, body: &mut Value) -> Wish {
    let mut wish = Wish {
        read: true,
        keep: true,
        ttl: None,
        asked: false,
        max_age: None,
        namespace: None,
    };
    let control = headers.get_all(header::CACHE_CONTROL);
    let parts = control
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim);
    for part in parts {
        if part.eq_ignore_ascii_case("no-cache") {
            wish.read = false;
        } else if part.eq_ignore_ascii_case("no-store") {
            wish.read = false;
            wish.keep = false;
        } else if let Some(age) = part.strip_prefix("max-age=") {
            wish.max_age = age.parse().ok().map(Duration::from_secs);
        }
    }
    wish.ttl = first(headers, &[TTL_HEADER]).and_then(|ttl| ttl.trim().parse().ok());
    let Some(fields) = body.as_object_mut() else {
        return wish;
    };
    // LiteLLM's older switch for one request.
    if fields.shift_remove("caching") == Some(Value::Bool(false)) {
        (wish.read, wish.keep) = (false, false);
    }
    if !fields.get("cache").is_some_and(Value::is_object) {
        return wish;
    }
    let asked = fields.shift_remove("cache").unwrap_or_default();
    // People write whole numbers as 600 and as 600.0.
    let seconds = |name: &str| asked[name].as_f64().filter(|seconds| *seconds >= 0.0);
    if asked["no-cache"] == true || asked["use-cache"] == false {
        wish.read = false;
    }
    if asked["no-store"] == true || asked["use-cache"] == false {
        wish.keep = false;
    }
    if let Some(ttl) = seconds("ttl") {
        wish.ttl = Some(ttl as u32);
    }
    wish.asked = asked["use-cache"] == true;
    if let Some(age) = seconds("s-maxage").or(seconds("s-max-age")) {
        wish.max_age = Some(Duration::from_secs(age as u64));
    }
    wish.namespace = asked["namespace"].as_str().map(str::to_owned);
    wish
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use serde_json::json;

    use super::*;

    fn headers(all: &[(&'static str, &'static str)]) -> HeaderMap {
        let all = all.iter();
        all.map(|(name, value)| (name.parse().unwrap(), HeaderValue::from_static(value)))
            .collect()
    }

    fn customer(api: Api, mut body: Value) -> Option<String> {
        let mut caller = Caller::default();
        read_body(api, &mut body, &mut caller);
        caller.customer
    }

    #[test]
    fn the_customer_comes_from_the_header_or_the_field_of_each_api() {
        let same = Some("ada".to_owned());
        assert_eq!(customer(Api::Chat, json!({"user":"ada"})), same);
        assert_eq!(
            customer(Api::Responses, json!({"safety_identifier":"ada"})),
            same
        );
        let claude = json!({"metadata":{"user_id":"ada"}});
        assert_eq!(customer(Api::Messages, claude.clone()), same);
        assert_eq!(customer(Api::Chat, claude), None);
        assert_eq!(customer(Api::Chat, json!({"user":" \u{0}"})), None);
        let mut caller = Caller::default();
        read_headers(&headers(&[("x-relayorb-customer", "bo")]), &mut caller);
        read_body(Api::Chat, &mut json!({"user":"ada"}), &mut caller);
        assert_eq!(caller.customer.as_deref(), Some("bo"));
    }

    #[test]
    fn a_person_in_claude_code_stays_the_same_in_every_session() {
        for (id, expected) in [
            ("user_ab_account_cd_session_1", "user_ab_account_cd"),
            ("user_ab_account__session_2", "user_ab"),
            (
                r#"{"device_id":"d","account_uuid":"a","session_id":"1"}"#,
                "a",
            ),
            (
                r#"{"device_id":"d","account_uuid":"","session_id":"1"}"#,
                "d",
            ),
            ("my_session_1", "my_session_1"),
        ] {
            assert_eq!(person(id), expected);
        }
    }

    #[test]
    fn tags_leave_the_request_and_count_once() {
        let mut caller = Caller::default();
        read_headers(&headers(&[("x-litellm-tags", "one, two")]), &mut caller);
        let mut body = json!({"model":"m","metadata":{"tags":["two","three",4]},
            "litellm_metadata":{"tags":["four"],"user":"ada"}});
        read_body(Api::Chat, &mut body, &mut caller);
        assert_eq!(caller.tags, ["one", "two", "four", "three"]);
        assert_eq!(caller.customer.as_deref(), Some("ada"));
        assert_eq!(body, json!({"model":"m"}));
        // OpenAI keeps other metadata.
        let mut body = json!({"metadata":{"order":"7","tags":["x"]}});
        read_body(Api::Chat, &mut body, &mut caller);
        assert_eq!(body, json!({"metadata":{"order":"7"}}));
        let long = "é".repeat(200);
        assert_eq!(label(&long).unwrap().len(), 200);
    }

    #[test]
    fn a_request_says_how_it_uses_the_cache() {
        let wish = |header: &'static str, cache: Value| {
            let mut body = json!({"model":"m","cache":cache});
            let wish = read_cache(&headers(&[("cache-control", header)]), &mut body);
            assert_eq!(body, json!({"model":"m"}));
            wish
        };
        let usual = wish("", json!({}));
        assert!(usual.read && usual.keep && usual.ttl.is_none());
        let fresh = wish("no-cache", json!({}));
        assert!(!fresh.read && fresh.keep);
        let never = wish("no-store", json!({}));
        assert!(!never.read && !never.keep);
        let asked = wish(
            "max-age=5",
            json!({"ttl":600.0,"s-maxage":60,"namespace":"n"}),
        );
        assert_eq!(
            (asked.ttl, asked.max_age),
            (Some(600), Some(Duration::from_secs(60)))
        );
        assert_eq!(asked.namespace.as_deref(), Some("n"));
        let kept = wish("", json!({"no-store":true}));
        assert!(kept.read && !kept.keep);
    }
}

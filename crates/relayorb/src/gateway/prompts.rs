//! Prompts that live in the gateway. An app names one and sends the parts that differ, so its
//! wording, model and settings can change without a new version of the app.
//!
//! Every change from the dashboard makes a new version. A request gets the active one, or the one
//! it asks for.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
    routing::{get, put},
    Extension, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{
    admin::{change, failure, forbidden, read},
    config::Api,
    db::args,
    extras,
    http::Gateway,
    live::{self, Managed},
    people::{record, Actor},
};
use crate::store::now_ms;

const KIND: &str = "prompt";
/// Older versions than these are dropped, apart from the active one.
const VERSIONS: usize = 100;
const LONGEST: usize = 500_000;
/// Fields that the request or the prompt itself decides.
const NOT_SETTINGS: &[&str] = &[
    "model",
    "messages",
    "input",
    "system",
    "instructions",
    "stream",
    "prompt",
    "prompt_id",
    "prompt_version",
    "prompt_variables",
];

/// What a prompt says. The config file has one of these for each name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prompt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// They come before the messages of the request. `{{name}}` stands for a variable.
    pub messages: Vec<Message>,
    /// Used instead of the model in the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Other fields of a request, such as `temperature`, for those that it leaves out.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub settings: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[serde(alias = "developer")]
    System,
    User,
    Assistant,
}

pub type Prompts = BTreeMap<String, History>;

/// A prompt with its history, as the ledger keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct History {
    pub active: u32,
    pub versions: Vec<Version>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub version: u32,
    pub created_ms: i64,
    pub by: String,
    #[serde(flatten)]
    pub prompt: Prompt,
}

impl History {
    /// The prompt of the config file is the only version of itself.
    pub fn of_file(prompt: &Prompt) -> Self {
        Self {
            active: 1,
            versions: vec![Version {
                version: 1,
                created_ms: 0,
                by: "config file".to_owned(),
                prompt: prompt.clone(),
            }],
        }
    }

    fn get(&self, version: u32) -> Option<&Version> {
        self.versions.iter().find(|it| it.version == version)
    }
}

fn check_name(name: &str) -> Result<()> {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"._-/".contains(&byte);
    ensure!(
        (1..=100).contains(&name.len()) && name.bytes().all(plain),
        "a prompt's name needs 1 to 100 letters, digits, dots, slashes, hyphens or underscores"
    );
    Ok(())
}

impl Prompt {
    pub fn validate(&self, name: &str) -> Result<()> {
        check_name(name)?;
        let length: usize = self.messages.iter().map(|it| it.content.len()).sum();
        ensure!(length > 0, "prompt {name} is empty");
        ensure!(length <= LONGEST, "prompt {name} is longer than 500 KB");
        if let Some(field) = NOT_SETTINGS
            .iter()
            .find(|field| self.settings.contains_key(**field))
        {
            bail!("prompt {name}: {field} can't be one of its settings");
        }
        Ok(())
    }

    /// The variables that a request has to send.
    pub fn variables(&self) -> BTreeSet<&str> {
        let texts = self.messages.iter().map(|it| it.content.as_str());
        texts.flat_map(pieces).filter_map(Result::err).collect()
    }

    /// The messages with their variables filled in.
    fn filled(&self, variables: &Value) -> Result<Vec<(Role, String)>> {
        let fill = |message: &Message| {
            let mut text = String::new();
            for piece in pieces(&message.content) {
                match piece {
                    Ok(same) => text.push_str(same),
                    Err(name) => match &variables[name] {
                        Value::String(value) => text.push_str(value),
                        Value::Null => bail!("needs the variable {name} in prompt_variables"),
                        value @ (Value::Number(_) | Value::Bool(_)) => {
                            text.push_str(&value.to_string());
                        }
                        _ => bail!("needs text for the variable {name}"),
                    },
                }
            }
            Ok((message.role, text))
        };
        self.messages.iter().map(fill).collect()
    }
}

/// Splits a text into what stays (`Ok`) and the names of variables (`Err`). Braces around
/// anything but a name stay, because prompts can be about templates or code.
fn pieces(text: &str) -> Vec<Result<&str, &str>> {
    let mut all = Vec::new();
    let mut rest = text;
    let mut from = 0;
    while let Some(start) = rest[from..].find("{{").map(|at| at + from) {
        let Some(end) = rest[start..].find("}}").map(|at| at + start) else {
            break;
        };
        let name = rest[start + 2..end].trim();
        let plain = |letter: char| letter.is_alphanumeric() || letter == '_' || letter == '-';
        if name.is_empty() || !name.chars().all(plain) {
            from = start + 2;
            continue;
        }
        all.push(Ok(&rest[..start]));
        all.push(Err(name));
        rest = &rest[end + 2..];
        from = 0;
    }
    all.push(Ok(rest));
    all
}

/// A request with its prompt filled in, and which version that was.
pub struct Expanded {
    pub body: Bytes,
    pub used: String,
}

/// Puts the prompt that a request names in its place. None if it names none.
pub fn expand(prompts: &Prompts, api: Api, body: &Bytes) -> Result<Option<Expanded>> {
    if !matches!(api, Api::Chat | Api::Responses | Api::Messages) {
        return Ok(None);
    }
    // Nearly every request has no prompt, and needn't be read twice.
    if !body.windows(7).any(|part| part == b"\"prompt") {
        return Ok(None);
    }
    let Ok(Value::Object(mut fields)) = serde_json::from_slice::<Value>(body) else {
        return Ok(None);
    };
    // OpenAI keeps prompts too, and calls them so in its Responses API.
    let theirs = api == Api::Responses
        && !fields.contains_key("prompt_id")
        && fields
            .get("prompt")
            .and_then(|prompt| prompt["id"].as_str())
            .is_some_and(|id| prompts.contains_key(id));
    let (id, version, variables) = if theirs {
        let mut prompt = fields.remove("prompt").unwrap_or_default();
        (
            prompt["id"].take(),
            prompt["version"].take(),
            prompt["variables"].take(),
        )
    } else {
        let Some(id) = fields.remove("prompt_id").filter(|id| !id.is_null()) else {
            return Ok(None);
        };
        (
            id,
            fields.remove("prompt_version").unwrap_or_default(),
            fields.remove("prompt_variables").unwrap_or_default(),
        )
    };
    let id = id.as_str().context("prompt_id has to be text")?;
    let history = prompts
        .get(id)
        .with_context(|| format!("no prompt is named {id}"))?;
    let version = match &version {
        Value::Null => history.active,
        Value::String(text) => text.trim_start_matches('v').parse().unwrap_or_default(),
        number => number.as_u64().unwrap_or_default().try_into()?,
    };
    let found = history
        .get(version)
        .with_context(|| format!("prompt {id} has no such version"))?;
    let messages = found
        .prompt
        .filled(&variables)
        .with_context(|| format!("prompt {id}"))?;
    join(api, &mut fields, messages)?;
    if let Some(model) = &found.prompt.model {
        fields.insert("model".to_owned(), json!(model));
    }
    for (name, value) in &found.prompt.settings {
        // Their names are those of chat completions, and a field that belongs to the client's own
        // API stays as it is.
        let is_other = !extras::SETTINGS.contains(&name.as_str());
        extras::set(api, &mut fields, name, value, is_other);
    }
    Ok(Some(Expanded {
        body: serde_json::to_vec(&fields)?.into(),
        used: format!("{id}@{version}"),
    }))
}

/// Puts the prompt's messages before the request's own, where each API wants them.
fn join(api: Api, fields: &mut Map<String, Value>, messages: Vec<(Role, String)>) -> Result<()> {
    let (list, instructions) = match api {
        Api::Chat => ("messages", None),
        Api::Messages => ("messages", Some("system")),
        _ => ("input", Some("instructions")),
    };
    let mut first = Vec::new();
    let mut system = Vec::new();
    for (role, content) in messages {
        if role == Role::System && instructions.is_some() {
            system.push(content);
        } else {
            first.push(json!({"role":role,"content":content}));
        }
    }
    match fields.remove(list) {
        None | Some(Value::Null) => {}
        Some(Value::Array(own)) => first.extend(own),
        Some(Value::String(own)) if list == "input" => {
            first.push(json!({"role":"user","content":own}));
        }
        Some(_) => bail!("{list} has to be a list"),
    }
    fields.insert(list.to_owned(), json!(first));
    let Some(place) = instructions.filter(|_| !system.is_empty()) else {
        return Ok(());
    };
    let system = system.join("\n\n");
    let joined = match fields.remove(place) {
        None | Some(Value::Null) => json!(system),
        Some(Value::String(own)) => json!(format!("{system}\n\n{own}")),
        Some(Value::Array(mut own)) => {
            own.insert(0, json!({"type":"text","text":system}));
            json!(own)
        }
        Some(_) => bail!("{place} has to be text"),
    };
    fields.insert(place.to_owned(), joined);
    Ok(())
}

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/admin/api/prompts", get(list))
        .route(
            "/admin/api/prompts/{name}",
            put(save_prompt).delete(remove_prompt),
        )
        .route("/admin/api/prompts/{name}/active", put(choose))
}

async fn list(State(state): State<Arc<Gateway>>, Extension(actor): Extension<Actor>) -> Response {
    read(move || {
        let live = state.live();
        let all: Vec<Value> = live
            .prompts
            .iter()
            .map(|(name, history)| {
                let active = history.get(history.active).map(|it| &it.prompt);
                let variables = active.map(Prompt::variables).unwrap_or_default();
                json!({
                    "name": name,
                    "managed": !state.file.prompts.contains_key(name),
                    "active": history.active,
                    "variables": variables,
                    // Whoever has a key can use a prompt. What it says is for those who run it.
                    "description": active.and_then(|it| it.description.as_ref()),
                    "model": active.and_then(|it| it.model.as_ref()),
                    "versions": actor.sees_everything().then_some(&history.versions),
                })
            })
            .collect();
        Ok(all)
    })
    .await
}

/// Saves a new version, which requests get from then on.
async fn save_prompt(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let prompt: Prompt = match serde_json::from_slice(&body) {
        Ok(prompt) => prompt,
        Err(err) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    change(StatusCode::OK, move || {
        prompt.validate(&name)?;
        if let Some(model) = &prompt.model {
            let known = state.config().unknown_route(std::slice::from_ref(model));
            ensure!(known.is_none(), "no route or pool is named {model}");
        }
        let by = actor.name().to_owned();
        let version = store(&state, &actor, &name, "change", move |history| {
            let version = history.versions.last().map_or(1, |last| last.version + 1);
            history.versions.push(Version {
                version,
                created_ms: now_ms(),
                by,
                prompt,
            });
            history.active = version;
            let extra = history.versions.len().saturating_sub(VERSIONS);
            history.versions.drain(..extra);
            Ok(version)
        })?;
        Ok(json!({"name":name,"version":version}))
    })
    .await
}

#[derive(Deserialize)]
struct Choice {
    version: u32,
}

/// Makes requests get another version, usually an older one after a bad change.
async fn choose(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let Choice { version } = match serde_json::from_slice(&body) {
        Ok(choice) => choice,
        Err(err) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    change(StatusCode::OK, move || {
        let prompt = name.clone();
        store(&state, &actor, &name, "activate", move |history| {
            ensure!(
                history.get(version).is_some(),
                "prompt {prompt} has no version {version}"
            );
            history.active = version;
            Ok(version)
        })?;
        Ok(json!({"name":name,"version":version}))
    })
    .await
}

/// Changes a prompt and records which version came of it.
fn store(
    state: &Gateway,
    actor: &Actor,
    name: &str,
    action: &'static str,
    edit: impl FnOnce(&mut History) -> Result<u32> + Send + 'static,
) -> Result<u32> {
    ensure!(
        !state.file.prompts.contains_key(name),
        "{name} is in the config file, so change it there"
    );
    let name = name.to_owned();
    let version = state.ledger.write_as(actor, move |db, actor| {
        let known = Managed::read(db)?.prompts.remove(&name);
        ensure!(
            known.is_some() || action == "change",
            "no prompt from the dashboard is named {name}"
        );
        let action = if known.is_none() { "add" } else { action };
        let mut history = known.unwrap_or(History {
            active: 0,
            versions: Vec::new(),
        });
        let before = history.active;
        let version = edit(&mut history)?;
        db.execute(
            "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,?4)
             ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings, removed_ms=NULL",
            args![KIND, &name, serde_json::to_string(&history)?, now_ms()],
        )?;
        let detail = json!({"before":before,"version":version,
            "prompt":history.get(version).map(|it| &it.prompt)});
        record(
            db,
            actor.name(),
            &format!("{KIND}.{action}"),
            &name,
            &detail,
        )?;
        Ok(version)
    })?;
    state.reload()?;
    Ok(version)
}

async fn remove_prompt(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    change(StatusCode::OK, move || {
        live::remove(&state.ledger, &actor, KIND, &name)?;
        state.reload()?;
        Ok(json!({"name":name}))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::routing_tests::Harness;

    fn prompt(value: Value) -> Prompt {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn braces_that_name_nothing_stay() {
        let text = "Hi {{ name }}, write {{#if x}} and {{}} for {{topic}}{{";
        let it = prompt(json!({"messages":[{"role":"user","content":text}]}));
        assert_eq!(it.variables(), BTreeSet::from(["name", "topic"]));
        // A value isn't looked at again, so it can't pull in other variables.
        let filled = it.filled(&json!({"name":"{{topic}}","topic":7})).unwrap();
        assert_eq!(
            filled[0].1,
            "Hi {{topic}}, write {{#if x}} and {{}} for 7{{"
        );
        let missing = it.filled(&json!({"name":"x"})).unwrap_err().to_string();
        assert_eq!(missing, "needs the variable topic in prompt_variables");
    }

    #[test]
    fn each_api_gets_the_prompt_where_it_wants_it() {
        let greet = prompt(json!({
            "messages":[{"role":"system","content":"Be {{mood}}."},{"role":"user","content":"Hello"},
                {"role":"assistant","content":"Hi"}],
            "model":"fast","settings":{"temperature":0.2,"max_tokens":9}}));
        let prompts = Prompts::from([("greet".to_owned(), History::of_file(&greet))]);
        let run = |api, body: Value| {
            let done = expand(&prompts, api, &body.to_string().into()).unwrap()?;
            assert_eq!(done.used, "greet@1");
            Some(serde_json::from_slice::<Value>(&done.body).unwrap())
        };
        let named = |more: Value| {
            let mut body =
                json!({"model":"x","prompt_id":"greet","prompt_variables":{"mood":"kind"}});
            body.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            body
        };
        let (hello, hi) = (
            json!({"role":"user","content":"Hello"}),
            json!({"role":"assistant","content":"Hi"}),
        );
        let own = json!({"role":"user","content":"Now"});
        assert_eq!(
            run(Api::Chat, named(json!({"messages":[own],"temperature":1}))).unwrap(),
            json!({"model":"fast","temperature":1,"max_tokens":9,
                "messages":[{"role":"system","content":"Be kind."},hello,hi,own]})
        );
        assert_eq!(
            run(
                Api::Messages,
                named(json!({"messages":[own],"system":"Short."}))
            )
            .unwrap(),
            json!({"model":"fast","temperature":0.2,"max_tokens":9,
                "system":"Be kind.\n\nShort.","messages":[hello,hi,own]})
        );
        let theirs = json!({"model":"x","input":"Now",
            "prompt":{"id":"greet","variables":{"mood":"kind"}}});
        assert_eq!(
            run(Api::Responses, theirs).unwrap(),
            json!({"model":"fast","temperature":0.2,"max_output_tokens":9,
                "instructions":"Be kind.","input":[hello,hi,own]})
        );
        // One that OpenAI keeps goes there.
        assert!(run(Api::Responses, json!({"prompt":{"id":"pmpt_1"}})).is_none());
        assert!(run(
            Api::Chat,
            json!({"messages":[{"role":"user","content":"\"prompt_id\""}]})
        )
        .is_none());
    }

    #[tokio::test]
    async fn versions_can_be_made_chosen_and_removed() {
        let gateway = Harness::start(
            json!({"requests_per_minute":100}),
            &[("main", "openai", "good", json!({}))],
        )
        .await;
        let version =
            |text: &str| json!({"messages":[{"role":"system","content":text}],"model":"main"});
        for (text, number) in [("First {{x}}", 1), ("Second {{x}}", 2)] {
            let (status, answer) = gateway.admin("PUT", "prompts/greet", version(text)).await;
            assert_eq!(status, 200, "{answer}");
            assert_eq!(answer["version"], number);
        }
        let ask = |more: Value| {
            let mut body = json!({"prompt_id":"greet","prompt_variables":{"x":"one"},
                "messages":[{"role":"user","content":"Go"}]});
            body.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            let request = reqwest::Client::new()
                .post(format!("{}/v1/chat/completions", gateway.url))
                .bearer_auth("app-key")
                .json(&body)
                .send();
            async {
                let answer = request.await.unwrap();
                let used = answer.headers().get("x-relayorb-prompt").cloned();
                let used = used.map(|used| used.to_str().unwrap().to_owned());
                (answer.status().as_u16(), used, answer.text().await.unwrap())
            }
        };
        let sent = || {
            let calls = gateway.calls.lock().unwrap();
            calls.last().unwrap().2["messages"][0]["content"].clone()
        };
        assert_eq!(ask(json!({})).await.1.as_deref(), Some("greet@2"));
        assert_eq!(sent(), "Second one");
        ask(json!({"prompt_version":1})).await;
        assert_eq!(sent(), "First one");
        let back = gateway.admin("PUT", "prompts/greet/active", json!({"version":1}));
        assert_eq!(back.await.0, 200);
        assert_eq!(ask(json!({})).await.1.as_deref(), Some("greet@1"));

        let (status, _, said) = ask(json!({"prompt_variables":{}})).await;
        assert!(
            status == 400 && said.contains("prompt greet: needs the variable x"),
            "{said}"
        );
        for wrong in [json!({"prompt_id":"nope"}), json!({"prompt_version":9})] {
            assert_eq!(ask(wrong).await.0, 400);
        }

        let (_, audit) = gateway.admin("GET", "audit", Value::Null).await;
        let actions: Vec<_> = audit
            .as_array()
            .unwrap()
            .iter()
            .map(|row| &row["action"])
            .collect();
        assert_eq!(actions, ["prompt.activate", "prompt.change", "prompt.add"]);
        for bad in [
            json!({"messages":[]}),
            json!({"messages":[{"role":"user","content":"x"}],"model":"nope"}),
            json!({"messages":[{"role":"user","content":"x"}],"settings":{"model":"main"}}),
        ] {
            assert_eq!(gateway.admin("PUT", "prompts/greet", bad).await.0, 400);
        }
        assert_eq!(
            gateway
                .admin("DELETE", "prompts/greet", Value::Null)
                .await
                .0,
            200
        );
        assert_eq!(ask(json!({})).await.0, 400);
    }

    #[test]
    fn settings_get_the_names_that_each_api_has_for_them() {
        let format =
            json!({"type":"json_schema","json_schema":{"name":"n","schema":{"type":"object"}}});
        let one = prompt(
            json!({"messages":[{"role":"user","content":"Hello"}],"settings":{
            "max_tokens":9,"reasoning_effort":"low","stop":"END","response_format":format,
            "store":false}}),
        );
        let prompts = Prompts::from([("p".to_owned(), History::of_file(&one))]);
        let run = |api, more: Value| {
            let mut body = json!({"model":"x","prompt_id":"p"});
            body.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            let done = expand(&prompts, api, &body.to_string().into()).unwrap();
            let mut body = serde_json::from_slice::<Value>(&done.unwrap().body).unwrap();
            for field in ["model", "messages", "input"] {
                body.as_object_mut().unwrap().remove(field);
            }
            body
        };
        assert_eq!(
            run(Api::Responses, json!({})),
            json!({"max_output_tokens":9,"reasoning":{"effort":"low"},"store":false,
                "text":{"format":{"type":"json_schema","name":"n","schema":{"type":"object"}}}})
        );
        assert_eq!(
            run(Api::Messages, json!({"max_tokens":3})),
            json!({"max_tokens":3,"stop_sequences":["END"],"store":false,"output_config":{
                "effort":"low","format":{"type":"json_schema","schema":{"type":"object"}}}})
        );
        let chat = run(Api::Chat, json!({"max_completion_tokens":50}));
        assert_eq!(chat["max_completion_tokens"], 50);
        assert!(chat.get("max_tokens").is_none(), "{chat}");
    }
}

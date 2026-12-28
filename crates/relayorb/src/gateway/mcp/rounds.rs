//! Models that use the gateway's tools: a request names them with `"type": "mcp"`, and the
//! gateway runs what the model calls and asks it again until it has an answer.
//!
//! Each round is a request of its own, with its own place in the budget and in the logs, and with
//! the same guardrails. A client's own tools stay with the client: a round that calls one of them
//! is the last.

mod left;
pub mod native;
mod shape;
mod stream;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use axum::{
    body::{to_bytes, Body, Bytes},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::Response,
};
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use self::shape::{history, Round};
use super::{
    calls,
    hub::Visitor,
    search::search,
    serve::{self, Call},
    settings::Server,
    upstream::Client,
};
use crate::gateway::{
    config::{digest, Api},
    http::{error, one_request, run_request, take_guardrails, Gateway, Input},
    labels,
    ledger::Caller,
    observe::Watch,
};

/// How the server of these tools may be called, as here and in LiteLLM.
const OURS: [&str; 2] = ["relayorb", "litellm_proxy"];
/// The start of the IDs of calls that the gateway ran itself.
const RAN_CHAT: &str = "mcp_rb_";
const RAN_MESSAGES: &str = "mcptoolu_rb_";
const SEARCHED_MESSAGES: &str = "srvtoolu_rb_";
const SEARCHED_RESPONSES: &str = "ws_rb_";
const LISTED: &str = "mcpl_rb_";
/// The longest name that all providers take for a tool.
const LONGEST_NAME: usize = 64;
/// How often a quiet stream says that it's still there.
const QUIET: Duration = Duration::from_secs(15);

/// By its name in a request, what guardrails have to know about a tool of the gateway's.
pub type Aliases = HashMap<String, Alias>;

#[derive(Clone, Debug)]
pub struct Alias {
    /// Its other names. The tool that searches has none, and no rule is about it.
    pub names: Vec<String>,
    /// Whether the gateway runs it, rather than the client.
    pub runs: bool,
}

tokio::task_local! {
    /// Those of the tools that the gateway added to the request that this task works on.
    static ALIASES: Arc<Aliases>;
}

pub fn aliases() -> Arc<Aliases> {
    ALIASES.try_with(Clone::clone).unwrap_or_default()
}

/// A tool as the model knows it.
#[derive(Clone, Debug)]
struct Tool {
    /// Its name for the model.
    shown: String,
    /// Its name here, with the server in front.
    name: String,
    server: String,
    /// Its name at its server.
    own: String,
    /// As its server describes it.
    definition: Value,
    /// Whether the gateway runs it without asking. Otherwise the client gets the call.
    runs: bool,
    /// The client's entry, if it asked for the provider's web search and gets this instead.
    native: Option<Value>,
}

/// Something that the model wants to run.
#[derive(Clone, Debug, PartialEq)]
struct Asked {
    id: String,
    name: String,
    arguments: String,
}

/// What became of it.
#[derive(Clone, Debug)]
struct Ran {
    asked: Asked,
    server: String,
    own: String,
    content: Vec<Value>,
    /// The pages of a web search that the client asked for in its API's own way.
    pages: Option<Vec<Value>>,
    failed: bool,
}

const COST: &str = "x-relayorb-cost-micros";

/// A request whose tools the gateway runs.
struct Talk {
    api: Api,
    headers: HeaderMap,
    call: Call,
    /// What the model is asked next.
    request: Value,
    /// As the client sent them.
    tools: Value,
    choice: Option<Value>,
    known: Vec<Tool>,
    aliases: Arc<Aliases>,
    /// Those that the model can find by searching.
    hidden: Vec<Tool>,
    /// The name of the tool that searches, and how many it finds.
    search: Option<(String, usize)>,
    /// For each entry with `"type": "mcp"`, its label and the tools it stands for.
    lists: Vec<(String, Vec<Value>)>,
    client_has_tools: bool,
    rounds: u32,
    /// How many calls the client allows.
    calls: Option<u64>,
    /// How many web searches.
    searches: Option<u64>,
    usage: Value,
    /// What the model's rounds cost. The tools count for themselves.
    cost: i64,
}

/// A request that may need something before a provider gets it.
pub struct Wanted {
    request: Value,
    /// As it was sent.
    body: Bytes,
    /// Whether it names the gateway's tools, or has calls in its history that the gateway ran.
    has_tools: bool,
    /// Whether it asks for a web search in its API's own way.
    searches: bool,
}

/// Finds requests that name the gateway's tools, or go on from a request that did.
pub fn wanted(state: &Gateway, api: Api, body: &Bytes) -> Option<Wanted> {
    if !matches!(api, Api::Chat | Api::Responses | Api::Messages) {
        return None;
    }
    // Nearly all requests end here, without being read twice.
    let has = |word: &[u8]| body.windows(word.len()).any(|part| part == word);
    let goes_on = || has(b"\"previous_response_id\"") || has(b"\"conversation\"");
    let config = state.config();
    let has_engine = config
        .mcp_servers
        .values()
        .any(|server| server.search.is_some());
    let searched = has(SEARCHED_MESSAGES.as_bytes()) || has(SEARCHED_RESPONSES.as_bytes());
    let searches = has_engine && has(b"\"web_search");
    if !(has(b"\"mcp") || searched || searches || api == Api::Responses && goes_on()) {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let mut tools = value["tools"].as_array().into_iter().flatten();
    let ours = tools.any(|tool| meant(tool, &config.mcp_servers).is_some());
    let has_tools = ours || history::has_ours(api, &value);
    let goes_on = api == Api::Responses && !config.mcp_servers.is_empty() && left::goes_on(&value);
    let searches = searches && native::asks(api, &value);
    (has_tools || goes_on || searches).then(|| Wanted {
        searches,
        request: value,
        body: body.clone(),
        has_tools,
    })
}

/// Which of the gateway's servers an entry means: all, or the named ones. None if it's about
/// somebody else's server.
fn meant(tool: &Value, servers: &BTreeMap<String, Server>) -> Option<Option<String>> {
    if tool["type"] != "mcp" || !tool["connector_id"].is_null() {
        return None;
    }
    let label = tool["server_label"].as_str();
    let labelled = label.filter(|label| servers.contains_key(*label));
    let Some(url) = tool["server_url"].as_str() else {
        return labelled.map(|label| Some(label.to_owned()));
    };
    let rest = OURS.iter().find_map(|name| url.strip_prefix(name))?;
    let named = match rest.trim_end_matches('/') {
        "" | "/mcp" => labelled,
        rest => Some(rest.strip_prefix("/mcp/").or(rest.strip_prefix('/'))?),
    };
    Some(named.map(str::to_owned))
}

fn lists(list: &Value, names: [&str; 2]) -> bool {
    let list = list.as_array().into_iter().flatten();
    list.filter_map(Value::as_str)
        .any(|name| names.contains(&name))
}

/// Whether the client lets the gateway run a tool without asking. Nothing said means no, as with
/// the providers' own MCP support.
fn approved(entry: &Value, names: [&str; 2]) -> bool {
    match &entry["require_approval"] {
        Value::String(word) => word == "never",
        rules => lists(&rules["never"]["tool_names"], names),
    }
}

/// Whether an entry's `allowed_tools` has a tool.
fn allowed(entry: &Value, names: [&str; 2], definition: &Value) -> bool {
    match &entry["allowed_tools"] {
        list @ Value::Array(_) => lists(list, names),
        Value::Object(filter) => {
            filter
                .get("tool_names")
                .is_none_or(|list| lists(list, names))
                && (filter.get("read_only") != Some(&Value::Bool(true))
                    || definition["annotations"]["readOnlyHint"] == true)
        }
        _ => true,
    }
}

/// A name that every provider takes, and that no other tool has.
fn shown_as(name: &str, taken: &mut BTreeSet<String>) -> String {
    let fits = |letter: char| letter.is_ascii_alphanumeric() || "_-".contains(letter);
    let mut wanted: String = name
        .chars()
        .map(|letter| if fits(letter) { letter } else { '_' })
        .collect();
    if wanted.len() > LONGEST_NAME {
        // The end tells apart those that begin alike.
        let end = hex::encode(&digest(name)[..4]);
        wanted.truncate(LONGEST_NAME - end.len() - 1);
        wanted = format!("{wanted}_{end}");
    }
    let mut shown = wanted.clone();
    let mut count = 2;
    while !taken.insert(shown.clone()) {
        let end = format!("_{count}");
        let room = wanted.len().min(LONGEST_NAME - end.len());
        shown = format!("{}{end}", &wanted[..room]);
        count += 1;
    }
    shown
}

/// The definition that a model gets, in the words of its API.
fn define(api: Api, name: &str, about: &Value, schema: &Value) -> Value {
    let mut schema = match schema {
        Value::Object(fields) => fields.clone(),
        _ => Map::new(),
    };
    schema.shift_remove("$schema");
    schema.entry("type").or_insert_with(|| "object".into());
    // Some providers refuse a tool that doesn't say that it takes nothing.
    schema.entry("properties").or_insert_with(|| json!({}));
    let about = about.as_str().unwrap_or_default();
    match api {
        Api::Messages => json!({"name":name,"description":about,"input_schema":schema}),
        Api::Responses => json!({"type":"function","name":name,"description":about,
            "parameters":schema,"strict":false}),
        _ => json!({"type":"function","function":{"name":name,"description":about,
            "parameters":schema}}),
    }
}

impl Tool {
    /// Whether a client's choice means this one.
    fn is_named(&self, name: &str) -> bool {
        self.name == name || self.own == name || self.shown == name
    }

    fn defined(&self, api: Api) -> Value {
        let Self {
            shown, definition, ..
        } = self;
        define(
            api,
            shown,
            &definition["description"],
            &definition["inputSchema"],
        )
    }
}

/// The name in a request's choice of a tool.
fn chosen(choice: &Value) -> Option<&str> {
    choice["name"]
        .as_str()
        .or(choice["function"]["name"].as_str())
}

fn refused(api: Api, status: StatusCode, message: &str) -> Response {
    error(api, status, "invalid_mcp_tools", message)
}

impl Talk {
    async fn new(
        state: &Arc<Gateway>,
        headers: &HeaderMap,
        caller: Caller,
        api: Api,
        mut request: Value,
        searches: bool,
    ) -> Result<Self, Response> {
        let bad = |message: &str| refused(api, StatusCode::BAD_REQUEST, message);
        if request["n"].as_u64().is_some_and(|n| n > 1) {
            return Err(bad("With MCP tools, n has to be 1."));
        }
        if request["background"] == true {
            return Err(bad("With MCP tools, background has to be false."));
        }
        let config = state.config();
        let handling = config.mcp.clone().unwrap_or_default();
        let tools = request["tools"].take();
        let mut entries: Vec<Value> = tools.as_array().cloned().unwrap_or_default();
        if searches {
            native::tidy(api, &mut request, &mut entries);
        }
        // Anthropic's entry for a search has a name, but isn't a tool of the client's.
        let replaced = |entry: &&Value| searches && native::is_search(entry);
        let mut taken: BTreeSet<String> = entries
            .iter()
            .filter(|entry| !replaced(entry))
            .filter_map(|tool| tool["name"].as_str().or(tool["function"]["name"].as_str()))
            .map(str::to_owned)
            .collect();
        let client_has_tools = !taken.is_empty();
        let mut sent = headers.clone();
        for entry in &entries {
            if meant(entry, &config.mcp_servers).is_none() {
                continue;
            }
            // Only those that are for a server behind the gateway.
            for (name, value) in entry["headers"].as_object().into_iter().flatten() {
                let name = HeaderName::try_from(name.to_ascii_lowercase());
                let value = value.as_str().map(HeaderValue::from_str);
                if let (Ok(name), Some(Ok(value))) = (name, value) {
                    if name.as_str().starts_with("x-mcp-") {
                        sent.insert(name, value);
                    }
                }
            }
        }
        let mut call = Call {
            state: state.clone(),
            visitor: Visitor {
                spent: Arc::default(),
                caller,
                client: Client::default(),
                session: String::new(),
                headers: sent,
            },
            servers: BTreeMap::new(),
            single: false,
            modern: false,
        };
        let mut offered = Vec::new();
        let engine = match searches {
            true => native::engine(state, &call.visitor.caller),
            false => None,
        };
        let (mut known, mut all_lists) = (Vec::<Tool>::new(), Vec::new());
        for entry in entries {
            let Some(named) = meant(&entry, &config.mcp_servers) else {
                match engine.as_ref().filter(|_| native::is_search(&entry)) {
                    Some((name, server)) if !known.iter().any(|tool| tool.native.is_some()) => {
                        let mut tool = native::tool(name, server, entry, &mut taken);
                        call.servers.insert(name.clone(), server.clone());
                        // Only one server can leave names without its own in front.
                        tool.name = format!("{name}{}{}", super::settings::SEPARATOR, tool.own);
                        known.push(tool);
                    }
                    // Another way to say the same.
                    Some(_) => {}
                    None => offered.push(entry),
                }
                continue;
            };
            let servers = serve::reachable(state, &call.visitor.caller, named.as_deref())
                .map_err(|message| refused(api, StatusCode::FORBIDDEN, &message))?;
            if servers.is_empty() {
                return Err(refused(
                    api,
                    StatusCode::FORBIDDEN,
                    "This key can't use any MCP server. Give it some with allowed_mcp.",
                ));
            }
            let reached = Call {
                servers: servers.clone(),
                ..call.clone()
            };
            call.servers.extend(servers.clone());
            let all = reached.all_tools().await.unwrap_or_default();
            let mut list = Vec::new();
            for definition in all["tools"].as_array().into_iter().flatten() {
                let name = definition["name"].as_str().unwrap_or_default();
                let Some((server, own)) = serve::split(name, &servers) else {
                    continue;
                };
                if !allowed(&entry, [name, own], definition) {
                    continue;
                }
                list.push(json!({"name":name,"description":definition["description"],
                    "input_schema":definition["inputSchema"],
                    "annotations":definition["annotations"]}));
                if known.iter().any(|tool| tool.name == name) {
                    continue;
                }
                known.push(Tool {
                    shown: shown_as(name, &mut taken),
                    name: name.to_owned(),
                    server: server.to_owned(),
                    own: own.to_owned(),
                    definition: definition.clone(),
                    runs: approved(&entry, [name, own]),
                    native: None,
                });
            }
            let label = entry["server_label"].as_str().unwrap_or("relayorb");
            if list.is_empty() {
                let why = match all["_meta"]["relayorb.com/unavailable"].as_object() {
                    Some(missing) => {
                        let reasons = missing.iter().map(|(name, reason)| {
                            format!("{name}: {}", reason.as_str().unwrap_or_default())
                        });
                        reasons.collect::<Vec<_>>().join("; ")
                    }
                    None => "allowed_tools leaves none of them".to_owned(),
                };
                let message = format!("The MCP entry {label} has no usable tools. {why}.");
                return Err(refused(api, StatusCode::FAILED_DEPENDENCY, &message));
            }
            all_lists.push((label.to_owned(), list));
        }
        let with_tools = !known.is_empty() || !offered.is_empty();
        history::restore(api, &mut request, with_tools);
        let mut calls = None;
        let runs_some = !all_lists.is_empty() || known.iter().any(|tool| tool.native.is_some());
        if let (true, Some(fields)) = (runs_some, request.as_object_mut()) {
            // Providers count only their own tools for this.
            let most = fields.shift_remove("max_tool_calls");
            calls = most.and_then(|most| most.as_u64());
        }
        // Without a second round, nothing could come of a call.
        let can_run = handling.max_rounds > 1 && calls != Some(0);
        let aliases = known.iter().map(|tool| {
            let alias = Alias {
                names: calls::names(&tool.server, &tool.own).to_vec(),
                runs: tool.runs,
            };
            (tool.shown.clone(), alias)
        });
        let mut aliases: Aliases = aliases.collect();
        let mut hidden = Vec::new();
        let mut finder = None;
        // What needs the client's yes can't hide behind a search, because the client has to know
        // what it says yes to.
        let searchable = known
            .iter()
            .filter(|tool| tool.runs && tool.native.is_none())
            .count();
        if let Some(most) = handling.searches(searchable).filter(|_| can_run) {
            let name = shown_as(serve::SEARCH, &mut taken);
            let about = format!(
                "There are {searchable} more tools than you see. This finds them by what they do. \
                 Search with a few words, such as \"create issue\", and then call the tool you need."
            );
            offered.push(define(api, &name, &about.into(), &serve::search_schema()));
            // One that the model has to call can't be hidden from it.
            let chosen = chosen(&request["tool_choice"]).map(str::to_owned);
            let is_chosen = |tool: &Tool| chosen.as_ref().is_some_and(|name| tool.is_named(name));
            (hidden, known) = known
                .into_iter()
                .partition(|tool| tool.runs && tool.native.is_none() && !is_chosen(tool));
            let alias = Alias {
                names: Vec::new(),
                runs: true,
            };
            aliases.insert(name.clone(), alias);
            finder = Some((name, most));
        }
        // The client's tools can still be called when the gateway's can't.
        let others = client_has_tools || known.iter().any(|tool| !tool.runs);
        let shown = known.iter().filter(|tool| can_run || !others || !tool.runs);
        offered.extend(shown.map(|tool| tool.defined(api)));
        if let Some(fields) = request.as_object_mut() {
            if offered.is_empty() {
                fields.shift_remove("tools");
            } else {
                fields.insert("tools".into(), offered.into());
            }
        }
        let most_searches = known
            .iter()
            .find_map(|tool| tool.native.as_ref()?["max_uses"].as_u64());
        let mut talk = Self {
            api,
            headers: headers.clone(),
            choice: request.get("tool_choice").cloned(),
            tools,
            known,
            aliases: Arc::new(aliases),
            hidden,
            search: finder,
            lists: all_lists,
            client_has_tools,
            rounds: handling.max_rounds,
            calls,
            searches: most_searches,
            usage: Value::Null,
            cost: 0,
            call,
            request,
        };
        talk.translate_choice();
        if !can_run && talk.has_tools() {
            let chosen = chosen(&talk.request["tool_choice"]).and_then(|name| talk.tool(name));
            if !others {
                talk.choose("none");
            } else if chosen.is_some_and(|tool| tool.runs)
                || talk.choice.as_ref().is_some_and(|it| it["type"] == "mcp")
            {
                talk.choose("auto");
            }
        }
        Ok(talk)
    }

    /// A choice of one of the gateway's tools, in the words that the provider knows.
    fn translate_choice(&mut self) {
        let Some(mut choice) = self.choice.clone() else {
            return;
        };
        let mut tools = self.known.iter().chain(&self.hidden);
        let found = match native::is_search(&choice) {
            true => tools.find(|tool| tool.native.is_some()),
            false => chosen(&choice).and_then(|name| tools.find(|tool| tool.is_named(name))),
        };
        let shown = found.map(|tool| tool.shown.clone());
        self.request["tool_choice"] = match (self.api, shown) {
            (Api::Responses, Some(name)) => json!({"type":"function","name":name}),
            (Api::Responses, None) if choice["type"] == "mcp" => "required".into(),
            (Api::Messages, Some(name)) => {
                choice["name"] = name.into();
                choice
            }
            (Api::Chat, Some(name)) => json!({"type":"function","function":{"name":name}}),
            _ => return,
        };
    }

    /// Sets `auto` or `none` as the choice of tools.
    fn choose(&mut self, word: &str) {
        self.request["tool_choice"] = match self.api {
            Api::Messages => json!({"type":word}),
            _ => word.into(),
        };
    }

    fn tool(&self, shown: &str) -> Option<&Tool> {
        let mut tools = self.known.iter().chain(&self.hidden);
        tools.find(|tool| tool.shown == shown)
    }

    /// Whether the request had anything for the gateway to run.
    fn has_tools(&self) -> bool {
        !self.lists.is_empty() || self.known.iter().any(|tool| tool.native.is_some())
    }

    fn is_search(&self, shown: &str) -> bool {
        self.search.as_ref().is_some_and(|(name, _)| name == shown)
    }

    /// Whether the gateway runs a tool. A name that nobody has can only be the model's mistake,
    /// which it can put right itself unless the client may know better.
    fn runs(&self, shown: &str) -> bool {
        match self.tool(shown) {
            Some(tool) => tool.runs,
            None => {
                self.is_search(shown)
                    || (self.has_tools()
                        && !self.client_has_tools
                        && self.known.iter().all(|tool| tool.runs))
            }
        }
    }

    /// What to run before the model is asked again. None if this round was the last.
    fn to_run(&self, round: &Round) -> Option<Vec<Asked>> {
        let ours = !round.calls.is_empty() && round.calls.iter().all(|call| self.runs(&call.name));
        (round.whole && ours && self.rounds > 1 && self.calls != Some(0))
            .then(|| round.calls.clone())
    }

    fn is_native(&self, shown: &str) -> bool {
        self.tool(shown).is_some_and(|tool| tool.native.is_some())
    }

    /// Runs what the model called in one round, as far as the client lets it.
    /// What everything has cost so far.
    fn spent(&self) -> i64 {
        self.cost + self.call.visitor.spent.load(Ordering::Relaxed)
    }

    async fn run_all(&self, asked: Vec<Asked>) -> Vec<Ran> {
        let most = self.calls.unwrap_or(u64::MAX);
        let mut searches = self.searches.unwrap_or(u64::MAX);
        let allowed = asked.into_iter().zip(0..).map(|(asked, place)| {
            let is_native = self.is_native(&asked.name);
            let runs = place < most && (!is_native || searches > 0);
            searches -= u64::from(runs && is_native);
            (asked, runs)
        });
        let allowed: Vec<(Asked, bool)> = allowed.collect();
        let running = allowed.into_iter().map(|(asked, runs)| async move {
            if runs {
                return self.run(asked).await;
            }
            let why = "This wasn't run, because the request allows no more tool calls.";
            let tool = self.tool(&asked.name);
            Ran {
                server: tool.map_or("relayorb".to_owned(), |tool| tool.server.clone()),
                own: tool.map_or(asked.name.clone(), |tool| tool.own.clone()),
                pages: self.is_native(&asked.name).then(Vec::new),
                asked,
                content: vec![json!({"type":"text","text":why})],
                failed: true,
            }
        });
        futures_util::future::join_all(running).await
    }

    async fn run(&self, asked: Asked) -> Ran {
        let (server, own) = match self.tool(&asked.name) {
            Some(tool) => (tool.server.clone(), tool.own.clone()),
            None => ("relayorb".to_owned(), asked.name.clone()),
        };
        let native = self.tool(&asked.name).and_then(|tool| tool.native.clone());
        let mut pages = native.is_some().then(Vec::new);
        let done = |asked, content, failed, pages| Ran {
            asked,
            server,
            own,
            content,
            pages,
            failed,
        };
        let words = |text: String| vec![json!({"type":"text","text":text})];
        let arguments = match asked.arguments.trim() {
            "" => Ok(json!({})),
            text => serde_json::from_str::<Value>(text),
        };
        let Ok(mut arguments @ Value::Object(_)) = arguments else {
            let sent: String = asked.arguments.chars().take(500).collect();
            let why = format!("The arguments have to be a JSON object. These were not: {sent}");
            return done(asked, words(why), true, pages);
        };
        if self.is_search(&asked.name) {
            let found: Vec<Value> = self
                .found_by(&asked)
                .iter()
                .map(|tool| json!({"name":tool.shown,"description":tool.definition["description"]}))
                .collect();
            let text = match found.is_empty() {
                true => "No tool fits. Try other words.".to_owned(),
                false => format!("You can call these now: {}", Value::from(found)),
            };
            return done(asked, words(text), false, pages);
        }
        let Some(tool) = self.tool(&asked.name) else {
            let why = format!("There is no tool named {}.", asked.name);
            return done(asked, words(why), true, pages);
        };
        if let Some(entry) = &native {
            native::narrow(entry, &mut arguments);
        }
        // Permissions, guardrails, limits and prices are the same as for any MCP client.
        match self.call.clone().use_tool(&tool.name, arguments).await {
            Ok(result) => {
                let mut content = result["content"].as_array().cloned().unwrap_or_default();
                if content.is_empty() && !result["structuredContent"].is_null() {
                    content = words(result["structuredContent"].to_string());
                }
                if let Some(pages) = &mut pages {
                    let found = result["structuredContent"]["results"].as_array();
                    pages.extend(found.into_iter().flatten().cloned());
                }
                done(asked, content, result["isError"] == true, pages)
            }
            Err(err) => done(asked, words(err.message), true, pages),
        }
    }

    /// The tools that a search finds.
    fn found_by(&self, asked: &Asked) -> Vec<Tool> {
        let Some((_, most)) = &self.search else {
            return Vec::new();
        };
        let arguments: Value = serde_json::from_str(&asked.arguments).unwrap_or_default();
        let question = arguments["query"].as_str().unwrap_or_default();
        let all = self.hidden.iter().chain(&self.known);
        let all: Vec<&Tool> = all.filter(|tool| tool.runs).collect();
        let definitions: Vec<Value> = all.iter().map(|tool| tool.definition.clone()).collect();
        search(&definitions, question, *most)
            .into_iter()
            .filter_map(|found| {
                all.iter()
                    .find(|tool| tool.definition["name"] == found["name"])
            })
            .map(|tool| (*tool).clone())
            .collect()
    }

    /// Puts what the model said and what came of it into the next request.
    fn go_on(&mut self, round: Round, ran: &[Ran]) {
        self.rounds -= 1;
        shape::add_usage(&mut self.usage, &round.usage);
        // Tools that a search found can be called from now on.
        let searches = ran.iter().filter(|done| self.is_search(&done.asked.name));
        let found: Vec<Tool> = searches
            .flat_map(|done| self.found_by(&done.asked))
            .collect();
        for tool in found {
            let place = self.hidden.iter().position(|it| it.shown == tool.shown);
            if let Some(place) = place {
                let tool = self.hidden.remove(place);
                if let Some(offered) = self.request["tools"].as_array_mut() {
                    offered.push(tool.defined(self.api));
                }
                self.known.push(tool);
            }
        }
        let searches = ran.iter().filter(|done| done.pages.is_some()).count() as u64;
        if let Some(left) = &mut self.searches {
            *left = left.saturating_sub(searches);
        }
        let worked = ran
            .iter()
            .filter(|done| done.pages.is_some() && !done.failed)
            .count();
        if self.api == Api::Messages && worked > 0 {
            let more = json!({"server_tool_use":{"web_search_requests":worked}});
            shape::add_usage(&mut self.usage, &more);
        }
        if let Some(calls) = &mut self.calls {
            *calls = calls.saturating_sub(ran.len() as u64);
        }
        shape::go_on(self.api, &mut self.request, round.said, ran);
        // A model that has to call something would never answer.
        let forced = match &self.request["tool_choice"] {
            Value::Null => false,
            Value::String(word) => word != "auto" && word != "none",
            choice => choice["type"] != "auto" && choice["type"] != "none",
        };
        let word = if self.rounds <= 1 || self.calls == Some(0) {
            "none"
        } else if forced {
            "auto"
        } else {
            return;
        };
        self.choose(word);
    }

    /// Asks the model.
    async fn ask(&self, state: &Arc<Gateway>, watch: Option<&Watch>) -> Response {
        let body = self.request.to_string().into();
        let asked = one_request(state, &self.headers, body, self.api, watch);
        ALIASES.scope(self.aliases.clone(), asked).await
    }

    /// The calls that the gateway should run, and that go no further because this is the end.
    fn dropped(&self, round: &Round) -> Vec<String> {
        let ours = round.calls.iter().filter(|call| self.runs(&call.name));
        ours.map(|call| call.id.clone()).collect()
    }

    /// Notes what the provider will miss when the client goes on from this answer.
    async fn keep(&self, state: &Gateway, round: &Round, first: Option<&str>, last: &Value) {
        if self.api == Api::Responses {
            left::keep(state, &self.request, first, last, self.dropped(round)).await;
        }
    }

    /// Responses repeat the request's tools, which should look as the client sent them.
    fn echo(&self, response: &mut Value) {
        if self.api != Api::Responses || !self.has_tools() {
            return;
        }
        if response.get("tools").is_some() {
            response["tools"] = self.tools.clone();
        }
        if let (Some(_), Some(choice)) = (response.get("tool_choice"), &self.choice) {
            response["tool_choice"] = choice.clone();
        }
    }

    /// Turns the last round's answer into the answer to the whole request.
    fn finish(&mut self, answer: &mut Value, round: &Round, shown: Vec<Value>) {
        shape::add_usage(&mut self.usage, &round.usage);
        // Calls of ours that weren't run would only confuse the client.
        let dropped = self.dropped(round).into_iter().collect();
        shape::drop_calls(self.api, answer, &dropped);
        shape::put_in_front(self, answer, shown);
        if !self.usage.is_null() {
            answer["usage"] = self.usage.clone();
        }
        self.echo(answer);
    }
}

/// Answers a request that uses the gateway's tools, or may go on from one that did.
pub async fn answer(
    state: Arc<Gateway>,
    headers: HeaderMap,
    wanted: Wanted,
    api: Api,
    mut client: oneshot::Sender<()>,
    watch: &Watch,
) -> Response {
    let Wanted {
        mut request,
        mut body,
        has_tools,
        searches,
    } = wanted;
    let caller = match state.app(&headers).await {
        Ok(Some(mut caller)) => {
            // The customer, the tags and the guardrails that the request names count for the tools
            // as well. Each round reads them again, so they stay in the request.
            let mut said = request.clone();
            caller.guardrails.extend(take_guardrails(&mut said));
            labels::read_body(api, &mut said, &mut caller);
            caller
        }
        // The usual way says what is wrong.
        _ => return one_request(&state, &headers, body, api, Some(watch)).await,
    };
    let is_restored = api == Api::Responses && left::restore(&state, &mut request).await;
    let searches = searches && native::is_needed(&state, &caller, api, &request);
    if !has_tools && !searches {
        if is_restored {
            body = request.to_string().into();
        }
        let answer = run_request(
            state.clone(),
            headers,
            Input::Json(body),
            api,
            client,
            watch,
        );
        let answer = answer.await;
        if is_restored && answer.status().is_success() {
            left::settle(&state, &request).await;
        }
        return answer;
    }
    let streams = request["stream"] == true;
    let mut talk = match Talk::new(&state, &headers, caller, api, request, searches).await {
        Ok(talk) => talk,
        Err(response) => {
            watch.answered(response.status());
            return response;
        }
    };
    let mut response = talk.ask(&state, Some(watch)).await;
    if is_restored && response.status().is_success() {
        left::settle(&state, &talk.request).await;
    }
    if streams && response.status().is_success() {
        return stream::answer(state, talk, response);
    }
    let mut shown = Vec::new();
    loop {
        let micros = response.headers().get(COST);
        let micros = micros.and_then(|value| value.to_str().ok()?.parse::<i64>().ok());
        talk.cost += micros.unwrap_or(0);
        if micros.is_some() || talk.spent() > 0 {
            response.headers_mut().insert(COST, talk.spent().into());
        }
        if !response.status().is_success() {
            return response;
        }
        let (mut parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
        let Ok(mut answer) = serde_json::from_slice::<Value>(&bytes) else {
            return Response::from_parts(parts, Body::from(bytes));
        };
        let round = Round::read(api, &answer);
        let Some(asked) = talk.to_run(&round) else {
            talk.keep(&state, &round, None, &answer["id"]).await;
            talk.finish(&mut answer, &round, shown);
            parts.headers.remove(header::CONTENT_LENGTH);
            return Response::from_parts(parts, Body::from(answer.to_string()));
        };
        let ran = tokio::select! {
            ran = talk.run_all(asked) => ran,
            // Nobody waits for the answer any more.
            () = client.closed() => return Response::from_parts(parts, Body::from(bytes)),
        };
        shape::show(api, &answer, &ran, &mut shown);
        talk.go_on(round, &ran);
        response = talk.ask(&state, None).await;
    }
}

//! LiteLLM's agents, from its config and its database, and who may use them.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{number, section, simple_name, text, tools::is_on, tools::list, tools::price, whole};
use super::{unused, Converter, Fields, Notes};
use crate::gateway::{
    a2a::{settings::is_plain, Agent},
    mcp::settings::SignIn,
};

/// What an answer is charged for at most. LiteLLM has no such limit, and a budget needs one.
const LONGEST_ANSWER: u32 = 8_192;
/// The namespace in which LangGraph makes the ID of an assistant from the name of its graph.
const LANGGRAPH: Uuid = Uuid::from_u128(0x6ba7_b821_9dad_11d1_80b4_00c0_4fd4_30c8);

/// What the database has about agents besides the rows of keys, teams and users.
#[derive(Default)]
pub(super) struct Rows {
    pub agents: Vec<Fields>,
    /// Groups that keys and teams name by their ID.
    pub groups: Vec<Fields>,
}

/// Agents under the names and IDs that LiteLLM has for them.
#[derive(Clone, Default)]
pub(super) struct Known {
    names: BTreeMap<String, String>,
    groups: BTreeMap<String, Vec<String>>,
    /// Whether keys without a list may use no agent, rather than all of them.
    pub(super) denies: bool,
}

impl Known {
    /// What an agent is called here.
    pub(super) fn named(&self, name: &str) -> Option<&str> {
        self.names.get(name).map(String::as_str)
    }
}

/// What describes only how LiteLLM shows or finds an agent.
const PLAIN: &[&str] = &[
    "created_at",
    "created_by",
    "execution_mode",
    "identity_managed",
    "is_public",
    "make_public",
    "model",
    "object_permission_id",
    "spend",
    "updated_at",
    "updated_by",
];

impl Converter<'_> {
    /// Converts the agents in the config and those in the database.
    pub(super) fn agents(
        &mut self,
        file: &mut Fields,
        settings: &mut Fields,
        general: &mut Fields,
        rows: Rows,
    ) -> Map<String, Value> {
        let mut public: BTreeSet<String> =
            list(settings, "public_agent_groups").into_iter().collect();
        public.extend(list(settings, "public_agents"));
        self.known.agents.denies = is_on(general, "agent_access_default_deny");
        for mut row in rows.groups {
            let members = list(&mut row, "access_agent_ids");
            for name in ["access_group_id", "access_group_name"] {
                if let Some(name) = text(&mut row, name) {
                    (self.known.agents.groups.entry(name).or_default()).extend(members.clone());
                }
            }
        }
        let mut found = Vec::new();
        for name in ["agents", "agent_list"] {
            if let Some(Value::Array(agents)) = file.shift_remove(name) {
                found.extend(agents);
            }
        }
        let of_the_database = rows.agents.len();
        let mut found: Vec<Fields> = (found.into_iter())
            .filter_map(|it| it.as_object().cloned())
            .collect();
        // LiteLLM prefers those in the database when both have the name.
        let known: BTreeSet<String> = (rows.agents.iter())
            .filter_map(|row| Some(row.get("agent_name")?.as_str()?.to_owned()))
            .collect();
        found.retain(|it| {
            let name = it.get("agent_name").and_then(Value::as_str);
            name.is_some_and(|name| !known.contains(name))
        });
        found.extend(rows.agents);
        let mut agents = Map::new();
        for fields in found {
            self.agent(fields, &public, &mut agents);
        }
        if of_the_database > 0 {
            self.notes.add(
                "agents added in LiteLLM's dashboard",
                "",
                "are in the config file now, so change them there",
            );
        }
        agents
    }

    fn agent(
        &mut self,
        mut fields: Fields,
        public: &BTreeSet<String>,
        agents: &mut Map<String, Value>,
    ) {
        let Some(given) = text(&mut fields, "agent_name") else {
            return;
        };
        let place = given.as_str();
        let wanted: String = simple_name(&given)
            .replace('.', "_")
            .chars()
            .take(40)
            .collect();
        let mut taken: BTreeSet<String> = agents.keys().cloned().collect();
        let name = unused(wanted, &mut taken);
        if name != given {
            self.notes.add(
                "agents with other names",
                place,
                format!("is {name} here. Clients can go on with the old name"),
            );
        }
        let hash = hex::encode(Sha256::digest(&given));
        let id = text(&mut fields, "agent_id").unwrap_or(hash);
        let is_public = public.contains(&id) || public.contains(&given);
        for known in [id.clone(), given.clone()] {
            self.known.agents.names.insert(known, name.clone());
        }
        for group in list(&mut fields, "agent_access_groups")
            .into_iter()
            .chain(list(&mut fields, "access_group_ids"))
        {
            let members = self.known.agents.groups.entry(group).or_default();
            members.push(given.clone());
        }

        let mut card = section(&mut fields, "agent_card_params");
        let mut params = section(&mut fields, "litellm_params");
        let provider = text(&mut params, "custom_llm_provider");
        let mut agent = Map::new();
        let others: Vec<&String> = [&given, &id]
            .into_iter()
            .filter(|other| **other != name)
            .collect();
        agent.insert("aliases".into(), json!(others));
        let url = text(&mut card, "url").or_else(|| text(&mut params, "api_base"));
        let url = url.and_then(|url| self.resolve(url)).unwrap_or_default();
        agent.insert("url".into(), json!(url));
        let model = params.get("model").and_then(Value::as_str);
        let graph = model.and_then(|model| Some(model.strip_prefix("langgraph/")?.to_owned()));
        let is_graph = provider.as_deref() == Some("langgraph");
        match provider.as_deref() {
            None | Some("" | "a2a" | "a2a_agent" | "pydantic_ai_agents") => {}
            Some("langgraph") => {
                // LangGraph's server speaks A2A too, at another address.
                let graph = text(&mut params, "assistant_id").or(graph);
                let graph = graph.unwrap_or_else(|| "agent".to_owned());
                let id = Uuid::parse_str(&graph)
                    .unwrap_or_else(|_| Uuid::new_v5(&LANGGRAPH, graph.as_bytes()));
                let base = text(&mut params, "api_base").and_then(|base| self.resolve(base));
                let base = base.unwrap_or(url);
                let base = base.trim_end_matches('/');
                agent.insert("url".into(), json!(format!("{base}/a2a/{id}")));
                let at = format!("{base}/.well-known/agent-card.json?assistant_id={id}");
                agent.insert("card_url".into(), json!(at));
                self.notes.add(
                    "agents on LangGraph",
                    place,
                    "are reached over A2A, which LangGraph's server has since version 0.4.21",
                );
            }
            Some(other) => {
                self.notes.add(
                    "agents that don't speak A2A",
                    place,
                    format!(
                        "were left out. LiteLLM translates for {other}; here, an agent needs an \
                         address that speaks A2A"
                    ),
                );
                return;
            }
        }
        // It counts for agents without a card of their own.
        let version = text(&mut card, "protocolVersion").unwrap_or_default();
        if version.starts_with("0.") {
            agent.insert("protocol".into(), json!("0.3"));
        }
        let mut own = Map::new();
        for field in ["name", "description"] {
            if let Some(text) = text(&mut card, field).filter(|text| *text != given) {
                own.insert(field.into(), json!(text));
            }
        }
        let skills = card.shift_remove("skills").unwrap_or_default();
        let is_real = |skill: &Value| {
            // LiteLLM adds this one to agents without any.
            skill["description"] != "Conversational interaction with the agent."
        };
        if skills
            .as_array()
            .is_some_and(|all| !all.is_empty() && all.iter().all(is_real))
        {
            own.insert("skills".into(), skills);
        }
        // With a card in the config, an agent works without one of its own.
        agent.insert("card".into(), Value::Object(own));

        let usual = format!("AGENT_{}", name.to_ascii_uppercase().replace('-', "_"));
        let mut headers = Map::new();
        for (header, value) in section(&mut fields, "static_headers") {
            let value = match value {
                Value::String(value) => value,
                other => other.to_string(),
            };
            let value = self.header(&header, &value, &format!("{usual}_HEADER"));
            headers.insert(header, json!(value));
        }
        if let Some(key) = text(&mut params, "api_key") {
            let has = headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("authorization"));
            if is_graph {
                let value = self.filled(&key, &format!("{usual}_KEY"));
                headers.insert("X-Api-Key".into(), json!(value));
            } else if !has {
                let value = format!("Bearer {}", self.filled(&key, &format!("{usual}_KEY")));
                headers.insert("Authorization".into(), json!(value));
            }
        }
        if !headers.is_empty() {
            agent.insert("headers".into(), Value::Object(headers));
        }
        let passed = list(&mut fields, "extra_headers");
        if !passed.is_empty() {
            let keys: Vec<&String> = passed.iter().filter(|name| !is_plain(name)).collect();
            if !keys.is_empty() {
                self.notes.add(
                    "agents.extra_headers",
                    place,
                    format!(
                        "clients send {} as x-a2a-{name}-<header> here, because the header itself \
                         can have their key",
                        keys.iter()
                            .map(|key| key.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
            agent.insert("forward_headers".into(), json!(passed));
        }

        let cost = params
            .shift_remove("cost_per_query")
            .as_ref()
            .and_then(price);
        if let Some(price) = cost.filter(|price| *price > 0) {
            agent.insert("call_price_micros".into(), json!(price));
        }
        let mut a_million = |name: &str| {
            let each = number(&mut params, name).unwrap_or_default();
            // Up, because it's a price.
            #[allow(clippy::cast_possible_truncation)]
            let micros = (each.max(0.0) * 1e12).round() as i64;
            micros
        };
        let input = a_million("input_cost_per_token");
        let output = a_million("output_cost_per_token");
        if input > 0 || output > 0 {
            let mut prices = json!({"input_micros_per_million":input,
                "output_micros_per_million":output});
            if output > 0 {
                prices["max_output_tokens"] = LONGEST_ANSWER.into();
                self.notes.add(
                    "agents with prices for tokens",
                    place,
                    format!(
                        "are charged for {LONGEST_ANSWER} tokens of an answer at most, which each \
                         message reserves; max_output_tokens changes it"
                    ),
                );
            }
            agent.insert("token_prices".into(), prices);
        }
        let most = number(&mut params, "max_budget_per_session").filter(|most| *most > 0.0);
        if let Some(price) = most.and_then(|most| price(&json!(most))) {
            agent.insert("max_cost_micros".into(), json!(price.max(1)));
        }
        if let Some(most) = whole(&mut params, "max_iterations").filter(|most| *most > 0) {
            agent.insert("max_calls".into(), json!(most.min(100_000)));
        }
        if agent.contains_key("max_cost_micros") || agent.contains_key("max_calls") {
            self.notes.add(
                "limits on what an agent does in a session",
                place,
                "count for one message and all it leads to. Name what the agent may use in its \
                 models, mcp and agents. Then it gets a pass with each message, in the \
                 x-relayorb-pass header, and what it asks for with that instead of a key counts",
            );
        }
        if is_on(&mut params, "require_trace_id_on_calls_to_agent")
            | is_on(&mut params, "require_trace_id_on_calls_by_agent")
        {
            self.notes.not_needed.insert("require_trace_id".to_owned());
        }
        let limit = whole(&mut fields, "rpm_limit").filter(|most| *most > 0);
        if let Some(most) = limit {
            let most = u32::try_from(most).unwrap_or(u32::MAX);
            agent.insert("limits".into(), json!({"requests_per_minute":most}));
        }
        let rails: Vec<String> = list(&mut params, "guardrails")
            .iter()
            .filter_map(|rail| {
                let ours = self.known.guardrails.get(rail).cloned();
                if ours.is_none() {
                    self.notes.add(
                        "guardrails that don't exist here",
                        place,
                        format!("{rail} doesn't check it any more"),
                    );
                }
                ours
            })
            .collect();
        if !rails.is_empty() {
            agent.insert("guardrails".into(), json!(rails));
        }
        if fields.shift_remove("enabled") == Some(Value::Bool(false)) {
            agent.insert("blocked".into(), json!(true));
        }
        if is_public {
            agent.insert("public_card".into(), json!(true));
        }
        if fields
            .shift_remove("kill_switch")
            .is_some_and(|it| !it.is_null())
        {
            self.notes.add(
                "agents.kill_switch",
                place,
                "calls an address of yours. Blocking an agent here stops all messages to it, and \
                 calls nothing",
            );
        }
        if fields
            .shift_remove("identity")
            .is_some_and(|it| !it.is_null())
        {
            self.notes.add(
                "agents.identity",
                place,
                "has no equivalent here; the agent works with a key or with the pass of each call",
            );
        }
        for field in PLAIN {
            fields.shift_remove(*field);
            params.shift_remove(*field);
        }
        self.notes.leftovers("agents", &fields);
        self.notes.leftovers("agents.litellm_params", &params);

        let agent = Value::Object(agent);
        let checked = serde_json::from_value::<Agent>(agent.clone())
            .map_err(anyhow::Error::from)
            .and_then(|settings| {
                debug_assert!(settings
                    .oauth
                    .as_ref()
                    .is_none_or(|oauth| oauth.sign_in == SignIn::Gateway));
                settings.validate(&name)
            });
        match checked {
            Ok(()) => {
                agents.insert(name, agent);
            }
            Err(err) => {
                self.notes
                    .add("agents", place, format!("was left out: {err:#}"));
            }
        }
    }
}

impl Known {
    /// The agents that a key or team of LiteLLM's may use, as our `allowed_agents`.
    pub(super) fn grants(
        &self,
        row: &Fields,
        permission: Option<&Fields>,
        agents: &BTreeSet<String>,
        place: &str,
        notes: &mut Notes,
    ) -> Option<Vec<String>> {
        let names = |fields: Option<&Fields>, field: &str| -> Vec<String> {
            let items = fields.and_then(|fields| fields.get(field)?.as_array());
            (items.into_iter().flatten())
                .filter_map(|it| Some(it.as_str()?.to_owned()))
                .collect()
        };
        let own = names(permission, "agents");
        let mut groups = names(permission, "agent_access_groups");
        let by_id = names(Some(row), "access_group_ids");
        groups.extend(by_id.into_iter().filter(|id| self.groups.contains_key(id)));
        if own.is_empty() && groups.is_empty() {
            return None;
        }
        let members = groups.iter().filter_map(|group| self.groups.get(group));
        let mut grants = BTreeSet::new();
        for agent in own.iter().chain(members.flatten()) {
            match self.names.get(agent).filter(|name| agents.contains(*name)) {
                Some(name) => {
                    grants.insert(name.clone());
                }
                None => notes.add(
                    "agents that aren't here",
                    place,
                    "were left out of what it may use",
                ),
            }
        }
        // Nothing that it may use exists, which must not turn into everything.
        Some(grants.into_iter().collect())
    }
}

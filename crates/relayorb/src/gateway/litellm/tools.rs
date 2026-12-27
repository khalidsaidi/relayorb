//! The MCP servers and guardrails of a LiteLLM config, and who may use them.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};

use super::*;
use crate::gateway::{
    guard::{outside::hosted::HARMS, settings::Guardrail},
    mcp::{engines::Engine, settings::Server},
};

/// The names that things have here, by those that LiteLLM's database uses.
#[derive(Clone, Default)]
pub(super) struct Names {
    pub(super) agents: super::agents::Known,
    /// By ID, name and alias.
    servers: BTreeMap<String, String>,
    access_groups: BTreeMap<String, Vec<String>>,
    pub(super) guardrails: BTreeMap<String, String>,
}

/// What a filter of LiteLLM's is called here, and which type of guardrail finds it.
const PATTERNS: &[(&str, &str, &str)] = &[
    ("us_ssn", "personal_data", "national_id"),
    ("us_ssn_no_dash", "personal_data", "national_id"),
    ("email", "personal_data", "email"),
    ("us_phone", "personal_data", "phone"),
    ("br_phone_landline", "personal_data", "phone"),
    ("br_phone_mobile", "personal_data", "phone"),
    ("fr_phone", "personal_data", "phone"),
    ("uae_phone", "personal_data", "phone"),
    ("sg_phone", "personal_data", "phone"),
    ("visa", "personal_data", "credit_card"),
    ("mastercard", "personal_data", "credit_card"),
    ("amex", "personal_data", "credit_card"),
    ("discover", "personal_data", "credit_card"),
    ("credit_card", "personal_data", "credit_card"),
    ("iban", "personal_data", "iban"),
    ("eu_iban_enhanced", "personal_data", "iban"),
    ("street_address", "personal_data", "street_address"),
    ("passport_us", "personal_data", "passport"),
    ("passport_uk", "personal_data", "passport"),
    ("passport_germany", "personal_data", "passport"),
    ("passport_france", "personal_data", "passport"),
    ("passport_netherlands", "personal_data", "passport"),
    ("passport_canada", "personal_data", "passport"),
    ("passport_india", "personal_data", "passport"),
    ("passport_australia", "personal_data", "passport"),
    ("passport_china", "personal_data", "passport"),
    ("passport_japan", "personal_data", "passport"),
    ("eu_passport_generic", "personal_data", "passport"),
    ("br_cpf", "personal_data", "national_id"),
    ("br_cpf_unformatted", "personal_data", "national_id"),
    ("nl_bsn_contextual", "personal_data", "national_id"),
    ("fr_nir", "personal_data", "national_id"),
    ("au_tfn", "personal_data", "national_id"),
    ("ipv4", "personal_data", "ip_address"),
    ("ipv6", "personal_data", "ip_address"),
    ("aws_access_key", "secrets", "aws_key"),
    ("aws_secret_key", "secrets", "aws_key"),
    ("github_token", "secrets", "github_token"),
    ("slack_token", "secrets", "slack_token"),
    ("generic_api_key", "secrets", "password"),
    ("openai_api_key", "secrets", "openai_key"),
    ("anthropic_api_key", "secrets", "anthropic_key"),
    ("gemini_api_key", "secrets", "google_key"),
];

/// What Presidio calls the kinds of data that are built in here.
const ENTITIES: &[(&str, &str)] = &[
    ("CREDIT_CARD", "credit_card"),
    ("CRYPTO", "crypto_wallet"),
    ("DATE_TIME", "date_of_birth"),
    ("EMAIL_ADDRESS", "email"),
    ("IBAN_CODE", "iban"),
    ("IP_ADDRESS", "ip_address"),
    ("MAC_ADDRESS", "mac_address"),
    ("PHONE_NUMBER", "phone"),
    ("US_BANK_NUMBER", "bank_account"),
    ("US_DRIVER_LICENSE", "driver_license"),
    ("US_ITIN", "national_id"),
    ("US_PASSPORT", "passport"),
    ("US_SSN", "national_id"),
    ("UK_NHS", "national_id"),
    ("UK_NINO", "national_id"),
    ("ES_NIF", "national_id"),
    ("ES_NIE", "national_id"),
    ("IT_FISCAL_CODE", "national_id"),
    ("PL_PESEL", "national_id"),
    ("SG_NRIC_FIN", "national_id"),
    ("AU_TFN", "national_id"),
    ("IN_AADHAAR", "national_id"),
    ("IN_PAN", "national_id"),
    ("FI_PERSONAL_IDENTITY_CODE", "national_id"),
];

const STRICTER: &str =
    "is one kind with others here that had another action, so the stricter one, block, counts";

pub(super) fn list(fields: &mut Fields, name: &str) -> Vec<String> {
    match fields.shift_remove(name) {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text],
        _ => Vec::new(),
    }
}

pub(super) fn is_on(fields: &mut Fields, name: &str) -> bool {
    match fields.shift_remove(name) {
        Some(Value::Bool(on)) => on,
        Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

pub(super) fn price(value: &Value) -> Option<i64> {
    let dollars = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
    (dollars >= 0.0).then(|| micros(dollars))
}

/// Notes what to do with a kind of data. Several of LiteLLM's kinds can be one here, and then the
/// stricter action counts for all of them.
fn put_action(kinds: &mut Map<String, Value>, kind: &str, action: &str) -> bool {
    let known = kinds.get(kind).and_then(Value::as_str);
    let differs = known.is_some_and(|known| known != action);
    if known != Some("block") {
        kinds.insert(kind.to_owned(), json!(action));
    }
    differs
}

/// A regular expression for a name as a pattern with `*`, if it says no more than that.
fn as_glob(regex: &str) -> Option<String> {
    let inner = regex.strip_prefix('^').unwrap_or(regex);
    let inner = inner.strip_suffix('$').unwrap_or(inner);
    let mut glob = inner.replace(".*", "*").replace(".+", "*");
    // LiteLLM matches from the start to the end, with or without the signs for them.
    glob = glob
        .replace("\\.", ".")
        .replace("\\-", "-")
        .replace("\\_", "_");
    glob.chars()
        .all(|letter| letter.is_alphanumeric() || "_-*/:. ".contains(letter))
        .then_some(glob)
        .filter(|glob| {
            !inner
                .replace(".*", "")
                .replace(".+", "")
                .replace("\\.", "")
                .contains('.')
                && !glob.is_empty()
        })
}

impl Converter<'_> {
    /// A value with each secret in a variable. `os.environ/NAME` becomes `${NAME}`.
    pub(super) fn filled(&mut self, value: &str, usual: &str) -> String {
        if let Some(name) = value.strip_prefix("os.environ/") {
            return format!("${{{name}}}");
        }
        // `${NAME}` means the same in LiteLLM.
        let is_filled = value.contains("${")
            && crate::gateway::mcp::settings::variables(value).is_ok_and(|names| !names.is_empty());
        if is_filled {
            return value.to_owned();
        }
        format!("${{{}}}", self.key_variable(Some(value.to_owned()), usual))
    }

    /// A header or variable, which may or may not hold a secret.
    pub(super) fn header(&mut self, name: &str, value: &str, usual: &str) -> String {
        let lower = name.to_ascii_lowercase();
        let is_secret = [
            "auth",
            "key",
            "token",
            "secret",
            "password",
            "cookie",
            "credential",
        ]
        .iter()
        .any(|word| lower.contains(word));
        if is_secret || value.starts_with("os.environ/") || value.contains('$') {
            self.filled(value, usual)
        } else {
            value.to_owned()
        }
    }

    /// Converts `mcp_servers`, and notes the names that the database has for them.
    pub(super) fn mcp(&mut self, file: &mut Fields, settings: &mut Fields) -> Map<String, Value> {
        let mut aliases: BTreeMap<String, String> = BTreeMap::new();
        for (alias, target) in section(settings, "mcp_aliases") {
            if let Some(target) = target.as_str() {
                aliases.entry(target.to_owned()).or_insert(alias);
            }
        }
        let mut servers = Map::new();
        for (name, value) in section(file, "mcp_servers") {
            if let Value::Object(fields) = value {
                let alias = aliases.get(&name).cloned();
                self.mcp_server(&name, alias, fields, &mut servers);
            }
        }
        self.searches(file, &mut servers);
        servers
    }

    /// Converts `search_tools`, the services that search the web.
    fn searches(&mut self, file: &mut Fields, servers: &mut Map<String, Value>) {
        let Some(Value::Array(tools)) = file.shift_remove("search_tools") else {
            return;
        };
        for tool in tools {
            let Value::Object(mut fields) = tool else {
                continue;
            };
            let given = text(&mut fields, "search_tool_name").unwrap_or_default();
            let mut params = section(&mut fields, "litellm_params");
            let provider = text(&mut params, "search_provider").unwrap_or_default();
            let Some(engine) = Engine::by_name(&provider) else {
                let why = format!("{provider} isn't a search service that RelayOrb knows");
                self.notes.add("search_tools", &given, why);
                continue;
            };
            let wanted: String = simple_name(&given).replace('.', "_");
            let wanted: String = wanted.chars().take(40).collect();
            if servers.contains_key(&wanted) {
                let why = "has the name of another one, so it was left out";
                self.notes.add("search_tools", &given, why);
                continue;
            }
            // Every key could use it.
            let mut server = json!({"search":engine,"everyone":true});
            if let Some(key) = text(&mut params, "api_key") {
                let usual = engine.key_env().unwrap_or("SEARXNG_API_KEY");
                let (header, value) = engine.signed(&self.filled(&key, usual));
                server["headers"] = json!({header:value});
            }
            if let Some(base) = text(&mut params, "api_base") {
                let base = self.resolve(base).unwrap_or_default();
                if engine == Engine::Searxng {
                    server["url"] = json!(match base.trim_end_matches('/') {
                        "" => String::new(),
                        base if base.ends_with("/search") => base.to_owned(),
                        base => format!("{base}/search"),
                    });
                } else {
                    let why = "keeps the service's usual address. Set url if you need another";
                    self.notes.add("search_tools.api_base", &given, why);
                }
            }
            let checked = serde_json::from_value::<Server>(server.clone()).map_err(Into::into);
            if let Err(err) = checked.and_then(|server| server.validate(&wanted)) {
                self.notes.add("search_tools", &given, format!("{err:#}"));
                continue;
            }
            self.known.servers.insert(given, wanted.clone());
            servers.insert(wanted, server);
        }
    }

    /// Converts the search among many tools.
    pub(super) fn tool_search(&mut self, settings: &mut Fields) -> Option<Value> {
        let mut filter = section(settings, "mcp_semantic_tool_filter");
        if !is_on(&mut filter, "enabled") {
            return None;
        }
        let results = number(&mut filter, "top_k").map_or(8.0, |most| most.clamp(1.0, 50.0));
        self.notes.add(
            "mcp_semantic_tool_filter",
            "tool_search",
            "looks for words instead of meaning, and the model asks for the tools itself",
        );
        Some(json!({"tool_search":{"results":results as u64}}))
    }

    fn mcp_server(
        &mut self,
        given: &str,
        alias: Option<String>,
        mut fields: Fields,
        servers: &mut Map<String, Value>,
    ) {
        let alias = text(&mut fields, "alias").or(alias);
        // Its tools have this name in front, which prompts and allow-lists contain.
        let wanted = simple_name(alias.as_deref().unwrap_or(given));
        let wanted: String = wanted.replace('.', "_").chars().take(40).collect();
        let mut taken: BTreeSet<String> = servers.keys().cloned().collect();
        let name = unused(wanted, &mut taken);
        let place = given;
        let raw_url = text(&mut fields, "url").unwrap_or_default();
        let transport = text(&mut fields, "transport").or_else(|| text(&mut fields, "type"));
        let auth = text(&mut fields, "auth_type");
        let usual = format!("MCP_{}", name.to_ascii_uppercase().replace('-', "_"));
        let url = self.resolve(raw_url.clone()).unwrap_or_default();

        let pinned = text(&mut fields, "server_id");
        let id = pinned.unwrap_or_else(|| {
            let hash = Sha256::digest(format!(
                "{given}|{url}|{}|{}|{}",
                transport.as_deref().unwrap_or("http"),
                auth.as_deref().unwrap_or_default(),
                alias.as_deref().unwrap_or_default()
            ));
            hex::encode(hash)[..32].to_owned()
        });
        for known in [Some(id), Some(given.to_owned()), alias]
            .into_iter()
            .flatten()
        {
            self.known.servers.insert(known, name.clone());
        }
        for group in ["access_groups", "mcp_access_groups"] {
            for group in list(&mut fields, group) {
                let members = self.known.access_groups.entry(group).or_default();
                members.push(name.clone());
            }
        }

        let mut server = Map::new();
        let mut headers = Map::new();
        let leave_out = |converter: &mut Self, why: String| {
            converter.notes.add("mcp_servers", place, why);
        };
        if let Some(command) = text(&mut fields, "command") {
            server.insert("command".into(), json!(command));
            server.insert("args".into(), json!(list(&mut fields, "args")));
            let mut variables = Map::new();
            for (variable, value) in section(&mut fields, "env") {
                let value = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                let value = self.header(&variable, &value, &format!("{usual}_{variable}"));
                variables.insert(variable, json!(value));
            }
            server.insert("env".into(), Value::Object(variables));
        } else {
            server.insert("url".into(), json!(url));
        }
        if transport.as_deref() == Some("sse") && server.contains_key("url") {
            server.insert("type".into(), json!("sse"));
        }
        if let Some(path) = text(&mut fields, "spec_path") {
            self.notes.add(
                "mcp_servers.spec_path",
                place,
                "gives tools the names in the file, while LiteLLM writes them in small letters",
            );
            server.insert("openapi".into(), json!(path));
        }

        let value =
            text(&mut fields, "auth_value").or_else(|| text(&mut fields, "authentication_token"));
        let key = format!("{usual}_KEY");
        let own_keys = is_on(&mut fields, "is_byok");
        let help = list(&mut fields, "byok_description").join(" ");
        fields.shift_remove("byok_api_key_help_url");
        match (auth.as_deref().unwrap_or("none"), value) {
            (kind @ ("api_key" | "bearer_token" | "token" | "authorization"), None) if own_keys => {
                let (header, prefix) = match kind {
                    "api_key" => ("X-API-Key", ""),
                    "bearer_token" => ("Authorization", "Bearer "),
                    "token" => ("Authorization", "token "),
                    _ => ("Authorization", ""),
                };
                let mut token = json!({"header":header,"prefix":prefix});
                if !help.is_empty() {
                    token["help"] = json!(help);
                }
                server.insert("user_token".into(), token);
            }
            ("none" | "", _) => {}
            ("api_key", Some(value)) => {
                headers.insert("X-API-Key".into(), json!(self.filled(&value, &key)));
            }
            ("bearer_token", Some(value)) => {
                let value = format!("Bearer {}", self.filled(&value, &key));
                headers.insert("Authorization".into(), json!(value));
            }
            ("token", Some(value)) => {
                let value = format!("token {}", self.filled(&value, &key));
                headers.insert("Authorization".into(), json!(value));
            }
            ("authorization", Some(value)) => {
                headers.insert("Authorization".into(), json!(self.filled(&value, &key)));
            }
            ("basic", Some(value)) => {
                let Some(value) = self.resolve(value) else {
                    return;
                };
                let variable = self.key_variable(Some(STANDARD.encode(value)), &key);
                headers.insert(
                    "Authorization".into(),
                    json!(format!("Basic ${{{variable}}}")),
                );
            }
            ("oauth2", _) => {
                let id = text(&mut fields, "client_id");
                let secret = text(&mut fields, "client_secret");
                let token_url = text(&mut fields, "token_url");
                let authorize_url = text(&mut fields, "authorization_url");
                let as_itself = match text(&mut fields, "oauth2_flow").as_deref() {
                    Some(flow) => flow == "client_credentials",
                    None => {
                        id.is_some()
                            && secret.is_some()
                            && token_url.is_some()
                            && authorize_url.is_none()
                    }
                };
                let mut oauth = Map::new();
                oauth.insert(
                    "sign_in".into(),
                    json!(if as_itself { "gateway" } else { "user" }),
                );
                if let Some(id) = id.and_then(|id| self.resolve(id)) {
                    oauth.insert("client_id".into(), json!(id));
                }
                if let Some(secret) = secret {
                    let variable = self.key_variable(Some(secret), &format!("{usual}_SECRET"));
                    oauth.insert("client_secret_env".into(), json!(variable));
                }
                oauth.insert("scopes".into(), json!(list(&mut fields, "scopes")));
                for (name, url) in [("token_url", token_url), ("authorize_url", authorize_url)] {
                    if let Some(url) = url.and_then(|url| self.resolve(url)) {
                        oauth.insert(name.into(), json!(url));
                    }
                }
                server.insert("oauth".into(), Value::Object(oauth));
            }
            (other, None)
                if matches!(
                    other,
                    "api_key" | "bearer_token" | "token" | "authorization" | "basic"
                ) =>
            {
                // LiteLLM then expects each client to send its own.
                let header = if other == "api_key" {
                    "X-API-Key"
                } else {
                    "Authorization"
                };
                server.insert("forward_headers".into(), json!([header]));
                self.notes.add(
                    "mcp_servers.auth_value",
                    place,
                    format!(
                        "isn't set, so clients send their own as x-mcp-{name}-{}",
                        header.to_ascii_lowercase()
                    ),
                );
            }
            (other, _) => {
                return leave_out(
                    self,
                    format!("was left out, because there is no sign-in of the type {other} here"),
                );
            }
        }
        for (header, value) in section(&mut fields, "static_headers") {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            let value = self.header(&header, &value, &format!("{usual}_HEADER"));
            headers.insert(header, json!(value));
        }
        if !headers.is_empty() {
            server.insert("headers".into(), Value::Object(headers));
        }
        let passed = list(&mut fields, "extra_headers");
        if !passed.is_empty() {
            self.notes.add(
                "mcp_servers.extra_headers",
                place,
                format!("clients send them as x-mcp-{name}-<header> here"),
            );
            server.insert("forward_headers".into(), json!(passed));
        }
        for (theirs, ours) in [
            ("allowed_tools", "allowed_tools"),
            ("disallowed_tools", "blocked_tools"),
        ] {
            // Some write them with the server's name in front.
            let tools = list(&mut fields, theirs);
            let front = format!("{name}-");
            let tools: Vec<&str> = tools
                .iter()
                .map(|tool| tool.strip_prefix(&front).unwrap_or(tool))
                .collect();
            if !tools.is_empty() {
                server.insert(ours.into(), json!(tools));
            }
        }
        if is_on(&mut fields, "allow_all_keys") {
            server.insert("everyone".into(), json!(true));
        }
        let mut info = section(&mut fields, "mcp_info");
        let about = text(&mut fields, "description").or_else(|| text(&mut info, "description"));
        if let Some(about) = about.or_else(|| text(&mut fields, "instructions")) {
            server.insert("description".into(), json!(about));
        }
        if let Some(limit) = number(&mut fields, "timeout").filter(|limit| *limit > 0.0) {
            server.insert("timeout_seconds".into(), json!(seconds(limit)));
        }
        let costs = section(&mut info, "mcp_server_cost_info");
        if let Some(price) = costs
            .get("default_cost_per_query")
            .and_then(price)
            .filter(|price| *price > 0)
        {
            server.insert("call_price_micros".into(), json!(price));
        }
        if let Some(Value::Object(tools)) = costs.get("tool_name_to_cost_per_query") {
            let prices: Map<String, Value> = tools
                .iter()
                .filter_map(|(tool, value)| Some((tool.clone(), json!(price(value)?))))
                .collect();
            server.insert("tool_prices_micros".into(), Value::Object(prices));
        }
        for unneeded in [
            "available_on_public_internet",
            "spec_version",
            "per_server_oauth_discovery",
            "dcr_bridge",
        ] {
            fields.shift_remove(unneeded);
        }
        self.notes.leftovers("mcp_servers", &fields);
        let server = Value::Object(server);
        let checked = serde_json::from_value::<Server>(server.clone())
            .map_err(anyhow::Error::from)
            .and_then(|server| server.validate(&name));
        match checked {
            Ok(()) => {
                servers.insert(name, server);
            }
            Err(err) => leave_out(self, format!("was left out: {err:#}")),
        }
    }

    /// Converts guardrails, wherever LiteLLM's versions keep them.
    pub(super) fn guardrails(
        &mut self,
        file: &mut Fields,
        settings: &mut Fields,
    ) -> Map<String, Value> {
        let mut all = Map::new();
        let mut lists = vec![file.shift_remove("guardrails")];
        lists.push(settings.shift_remove("guardrails"));
        for item in lists.into_iter().flatten() {
            for item in item.as_array().into_iter().flatten() {
                let Value::Object(mut fields) = item.clone() else {
                    continue;
                };
                if let Some(name) = text(&mut fields, "guardrail_name") {
                    let params = section(&mut fields, "litellm_params");
                    self.guardrail(&name, params, &mut all);
                    continue;
                }
                // The oldest form is a name with a list of callbacks.
                for (name, value) in fields {
                    let is_on = value["default_on"] != false;
                    for callback in value["callbacks"].as_array().into_iter().flatten() {
                        let kind = match callback.as_str().unwrap_or_default() {
                            "hide_secrets" => "hide-secrets",
                            "detect_prompt_injection" => "prompt_injection",
                            other => other,
                        };
                        let params = json!({"guardrail":kind,"default_on":is_on});
                        if let Value::Object(params) = params {
                            self.guardrail(&name, params, &mut all);
                        }
                    }
                }
            }
        }
        let callbacks = settings.get_mut("callbacks").and_then(Value::as_array_mut);
        if let Some(callbacks) = callbacks {
            let before = callbacks.len();
            callbacks.retain(|name| name != "detect_prompt_injection");
            if callbacks.len() < before {
                let params = Fields::from_iter([
                    ("guardrail".to_owned(), json!("prompt_injection")),
                    ("default_on".to_owned(), json!(true)),
                ]);
                self.guardrail("prompt-attacks", params, &mut all);
            }
        }
        settings.shift_remove("prompt_injection_params");
        all
    }

    fn guardrail(&mut self, given: &str, mut params: Fields, all: &mut Map<String, Value>) {
        let mut taken: BTreeSet<String> = all.keys().cloned().collect();
        let name = unused(simple_name(given), &mut taken);
        let kind = text(&mut params, "guardrail").unwrap_or_default();
        let always = is_on(&mut params, "default_on");
        let modes = match params.shift_remove("mode") {
            Some(Value::Object(by_tag)) => {
                self.notes
                    .add("guardrails.mode", given, "runs for every tag here");
                by_tag.into_iter().map(|(_, mode)| mode).collect()
            }
            Some(Value::Array(modes)) => modes,
            Some(mode) => vec![mode],
            None => Vec::new(),
        };
        let modes: BTreeSet<&str> = modes
            .iter()
            .flat_map(|mode| match mode {
                Value::Array(modes) => modes.iter().filter_map(Value::as_str).collect(),
                mode => mode.as_str().into_iter().collect::<Vec<_>>(),
            })
            .collect();
        let mut places: Vec<&str> = Vec::new();
        for mode in &modes {
            places.extend(match *mode {
                "pre_call" | "during_call" => &["prompts", "tool_results"][..],
                "post_call" => &["answers", "tool_calls"],
                "pre_mcp_call" | "during_mcp_call" => &["tool_calls"],
                "post_mcp_call" => &["tool_results"],
                _ => &[],
            });
        }
        places.sort_unstable();
        places.dedup();
        let only_logs = !modes.is_empty() && modes.iter().all(|mode| *mode == "logging_only");
        if only_logs {
            self.notes.add(
                "guardrails.mode logging_only",
                given,
                "only takes note of what it finds. Prompts aren't logged here unless you ask for it",
            );
        }
        let base = |kind: &str| {
            let mut rail = Map::from_iter([("type".to_owned(), json!(kind))]);
            if !places.is_empty() && kind != "tools" {
                rail.insert("check".into(), json!(places));
            }
            if only_logs {
                rail.insert("action".into(), json!("log"));
            }
            rail
        };
        let act = |action: Option<&str>| match action {
            Some(action) if action.eq_ignore_ascii_case("block") => "block",
            _ => "mask",
        };
        let url_of = |converter: &mut Self, params: &mut Fields, name: &str, variable: &str| {
            let given = text(params, name).and_then(|url| converter.resolve(url));
            given.or_else(|| converter.value(variable))
        };
        // Several of these can come from one of LiteLLM's.
        let mut parts: Vec<(&str, Map<String, Value>)> = Vec::new();
        match kind.as_str() {
            "litellm_content_filter" => {
                let mut found: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
                let mut own: BTreeMap<&str, (Vec<Value>, Map<String, Value>)> = BTreeMap::new();
                let patterns = params.shift_remove("patterns");
                for pattern in patterns.iter().filter_map(Value::as_array).flatten() {
                    let action = act(pattern["action"].as_str());
                    let label = pattern["pattern_name"]
                        .as_str()
                        .or(pattern["name"].as_str())
                        .unwrap_or("pattern");
                    if let Some(regex) = pattern["pattern"].as_str() {
                        own.entry(action)
                            .or_default()
                            .1
                            .insert(label.to_owned(), json!(regex));
                    } else if let Some((_, kind, ours)) =
                        PATTERNS.iter().find(|(name, ..)| *name == label)
                    {
                        if put_action(found.entry(kind).or_default(), ours, action) {
                            self.notes.add("guardrails.patterns", label, STRICTER);
                        }
                    } else {
                        self.notes.add(
                            "guardrails.patterns",
                            label,
                            "isn't built in here, so nothing looks for it now. Add it to `patterns` of a guardrail of the type words",
                        );
                    }
                }
                let mut words = params.shift_remove("blocked_words").unwrap_or(Value::Null);
                if let Some(path) = text(&mut params, "blocked_words_file") {
                    let read = read_yaml(&self.folder.join(&path));
                    match read.map(|mut file| file.shift_remove("blocked_words")) {
                        Ok(Some(Value::Array(more))) => match &mut words {
                            Value::Array(words) => words.extend(more),
                            words => *words = Value::Array(more),
                        },
                        _ => self.notes.add(
                            "guardrails.blocked_words_file",
                            &path,
                            "can't be read, so its words aren't blocked now",
                        ),
                    }
                }
                for word in words.as_array().into_iter().flatten() {
                    if let Some(keyword) = word["keyword"].as_str() {
                        own.entry(act(word["action"].as_str().or(Some("block"))))
                            .or_default()
                            .0
                            .push(json!(keyword));
                    }
                }
                for (kind, kinds) in found {
                    let mut rail = base(kind);
                    rail.insert("only".into(), kinds.keys().cloned().collect());
                    let blocked: Map<String, Value> = kinds
                        .into_iter()
                        .filter(|(_, action)| action == "block")
                        .collect();
                    if !blocked.is_empty() && !only_logs {
                        rail.insert("actions".into(), Value::Object(blocked));
                    }
                    parts.push((if kind == "secrets" { "secrets" } else { "data" }, rail));
                }
                for (action, (words, patterns)) in own {
                    let mut rail = base("words");
                    if !only_logs {
                        rail.insert("action".into(), json!(action));
                    }
                    if !words.is_empty() {
                        rail.insert("words".into(), Value::Array(words));
                    }
                    if !patterns.is_empty() {
                        rail.insert("patterns".into(), Value::Object(patterns));
                    }
                    parts.push((
                        if action == "block" {
                            "words"
                        } else {
                            "masked-words"
                        },
                        rail,
                    ));
                }
                let categories = params.shift_remove("categories");
                for category in categories.iter().filter_map(Value::as_array).flatten() {
                    let named = category["category"].as_str().unwrap_or_default();
                    if named.starts_with("prompt_injection") {
                        if !parts.iter().any(|(part, _)| *part == "attacks") {
                            let mut rail = base("prompt_attacks");
                            rail.shift_remove("check");
                            parts.push(("attacks", rail));
                        }
                        continue;
                    }
                    self.notes.add(
                        "guardrails.categories",
                        category["category"].as_str().unwrap_or(given),
                        "have no equivalent here. A guardrail of the type moderation finds hate, violence, sexual content and self-harm",
                    );
                }
            }
            "hide-secrets" => parts.push(("", base("secrets"))),
            "prompt_injection" => {
                let mut rail = base("prompt_attacks");
                rail.shift_remove("check");
                parts.push(("", rail));
            }
            "presidio" => {
                let url = url_of(
                    self,
                    &mut params,
                    "presidio_analyzer_api_base",
                    "PRESIDIO_ANALYZER_API_BASE",
                );
                let mut rail = base(if url.is_some() {
                    "presidio"
                } else {
                    "personal_data"
                });
                match url {
                    Some(url) => {
                        rail.insert("url".into(), json!(url));
                        if let Some(language) = text(&mut params, "presidio_language") {
                            rail.insert("language".into(), json!(language));
                        }
                        let entities = section(&mut params, "pii_entities_config");
                        if !entities.is_empty() {
                            rail.insert("only".into(), entities.keys().cloned().collect());
                            let blocked: Map<String, Value> = entities
                                .into_iter()
                                .filter(|(_, action)| act(action.as_str()) == "block")
                                .map(|(entity, _)| (entity, json!("block")))
                                .collect();
                            if !blocked.is_empty() && !only_logs {
                                rail.insert("actions".into(), Value::Object(blocked));
                            }
                        }
                        let scores = section(&mut params, "presidio_score_thresholds");
                        let lowest = scores.values().filter_map(Value::as_f64).reduce(f64::min);
                        if let Some(score) = scores.get("ALL").and_then(Value::as_f64).or(lowest) {
                            rail.insert("minimum_score".into(), json!(score));
                        }
                    }
                    None => {
                        let entities = section(&mut params, "pii_entities_config");
                        let mut kinds = Map::new();
                        for (entity, action) in entities {
                            match ENTITIES.iter().find(|(name, _)| *name == entity) {
                                Some((_, kind)) => {
                                    if put_action(&mut kinds, kind, act(action.as_str())) {
                                        self.notes.add(
                                            "guardrails.pii_entities_config",
                                            &entity,
                                            STRICTER,
                                        );
                                    }
                                }
                                None => self.notes.add(
                                    "guardrails.pii_entities_config",
                                    &entity,
                                    "isn't built in here, so nothing looks for it until you give the guardrail the address of a Presidio server",
                                ),
                            }
                        }
                        if !kinds.is_empty() {
                            rail.insert("only".into(), kinds.keys().cloned().collect());
                            kinds.retain(|_, action| action == "block");
                        }
                        if !kinds.is_empty() && !only_logs {
                            rail.insert("actions".into(), Value::Object(kinds));
                        }
                        params.shift_remove("presidio_language");
                        self.notes.add(
                        "guardrails.presidio",
                        given,
                        "has no address in PRESIDIO_ANALYZER_API_BASE, so the built-in finder took its place. It doesn't know names and places",
                    )
                    }
                }
                rail.insert(
                    "restore".into(),
                    json!(is_on(&mut params, "output_parse_pii")),
                );
                match text(&mut params, "presidio_filter_scope").as_deref() {
                    Some("input") => {
                        drop(rail.insert("check".into(), json!(["prompts", "tool_results"])))
                    }
                    Some("output") => {
                        drop(rail.insert("check".into(), json!(["answers", "tool_calls"])))
                    }
                    _ => {}
                }
                params.shift_remove("presidio_anonymizer_api_base");
                parts.push(("", rail));
            }
            "openai_moderation" => {
                let mut rail = base("moderation");
                if let Some(key) = text(&mut params, "api_key") {
                    let variable = self.key_variable(Some(key), "OPENAI_API_KEY");
                    rail.insert("key_env".into(), json!(variable));
                }
                if let Some(url) = text(&mut params, "api_base").and_then(|url| self.resolve(url)) {
                    let url = format!(
                        "{}/moderations",
                        url.trim_end_matches('/').trim_end_matches("/moderations")
                    );
                    rail.insert("url".into(), json!(url));
                    if !rail.contains_key("key_env") {
                        rail.insert("key_env".into(), json!("OPENAI_API_KEY"));
                    }
                }
                if let Some(model) = text(&mut params, "model") {
                    rail.insert("model".into(), json!(model));
                }
                parts.push(("", rail));
            }
            "bedrock" => {
                let mut rail = base("bedrock");
                for (theirs, ours) in [
                    ("guardrailIdentifier", "guardrail_id"),
                    ("guardrailVersion", "version"),
                    ("aws_region_name", "region"),
                ] {
                    let value = match params.shift_remove(theirs) {
                        Some(Value::Number(number)) => Some(number.to_string()),
                        Some(Value::String(text)) => self.resolve(text),
                        _ if ours == "region" => self.value("AWS_REGION"),
                        _ => None,
                    };
                    if let Some(value) = value {
                        rail.insert(ours.into(), json!(value));
                    }
                }
                for (field, usual) in [
                    ("aws_access_key_id", "AWS_ACCESS_KEY_ID"),
                    ("aws_secret_access_key", "AWS_SECRET_ACCESS_KEY"),
                    ("aws_session_token", "AWS_SESSION_TOKEN"),
                    ("aws_role_name", "AWS_ROLE_ARN"),
                    ("aws_profile_name", "AWS_ACCESS_KEY_ID"),
                ] {
                    let given = text(&mut params, field);
                    if given.is_some_and(|given| given != format!("os.environ/{usual}")) {
                        self.notes.add(
                            &format!("guardrails.{field}"),
                            &name,
                            "isn't used. This guardrail signs with the platform's standard variables, such as AWS_ACCESS_KEY_ID, so set those to the account that has it",
                        );
                    }
                }
                parts.push(("", rail));
            }
            "lakera" | "lakera_v2" => {
                let mut rail = base("lakera");
                if let Some(key) = text(&mut params, "api_key") {
                    let variable = self.key_variable(Some(key), "LAKERA_API_KEY");
                    if variable != "LAKERA_API_KEY" {
                        rail.insert("key_env".into(), json!(variable));
                    }
                }
                if let Some(url) = url_of(self, &mut params, "api_base", "LAKERA_API_BASE") {
                    rail.insert("url".into(), json!(url));
                }
                if let Some(project) = text(&mut params, "project_id") {
                    rail.insert("project".into(), json!(self.resolve(project)));
                }
                let only_watches = ["monitor", "log"]
                    .contains(&text(&mut params, "on_flagged").unwrap_or_default().as_str());
                if only_watches {
                    rail.insert("action".into(), json!("log"));
                } else if !only_logs {
                    // There it hides personal data that Lakera shows, and blocks the rest.
                    rail.insert("action".into(), json!("mask"));
                }
                for unused in ["payload", "breakdown", "dev_info", "metadata"] {
                    params.shift_remove(unused);
                }
                parts.push(("", rail));
            }
            "azure/prompt_shield" | "azure/text_moderations" => {
                let mut rail = base("azure_content_safety");
                let shields = kind == "azure/prompt_shield";
                rail.insert(
                    "only".into(),
                    json!([if shields { "prompt_attacks" } else { "harm" }]),
                );
                if let Some(key) = text(&mut params, "api_key") {
                    let variable = self.key_variable(Some(key), "CONTENT_SAFETY_KEY");
                    if variable != "CONTENT_SAFETY_KEY" {
                        rail.insert("key_env".into(), json!(variable));
                    }
                }
                if let Some(url) = text(&mut params, "api_base").and_then(|url| self.resolve(url)) {
                    rail.insert("url".into(), json!(url));
                }
                let all = params.shift_remove("severity_threshold");
                let each = section(&mut params, "severity_threshold_by_category");
                let named: Vec<String> = match params.shift_remove("categories") {
                    Some(Value::Array(names)) => names
                        .iter()
                        .filter_map(|name| Some(name.as_str()?.to_owned()))
                        .collect(),
                    _ => HARMS.map(str::to_owned).into(),
                };
                if !shields {
                    let read = |value: &Value| match value {
                        Value::String(text) => text.trim().parse().ok(),
                        value => value.as_f64(),
                    };
                    let all = all.as_ref().and_then(read);
                    let each: BTreeMap<&String, f64> = each
                        .iter()
                        .filter_map(|(name, value)| Some((name, read(value)?)))
                        .collect();
                    // Without any, everything that isn't harmless counts there.
                    let usual = (all.is_none() && each.is_empty()).then_some(2.0);
                    let limit = |name: &String| {
                        let limit = each.get(name).copied().or(all).or(usual)?;
                        Some((name.clone(), json!(limit.clamp(1.0, 7.0))))
                    };
                    rail.insert(
                        "thresholds".into(),
                        named.iter().filter_map(limit).collect(),
                    );
                }
                let mut settings = Map::new();
                for field in ["blocklistNames", "haltOnBlocklistHit", "outputType"] {
                    if let Some(value) = params.shift_remove(field).filter(|it| !it.is_null()) {
                        settings.insert(field.into(), value);
                    }
                }
                if !settings.is_empty() && !shields {
                    rail.insert("settings".into(), Value::Object(settings));
                }
                for unused in ["api_version", "cost_tier", "price_per_1000_text_records"] {
                    params.shift_remove(unused);
                }
                parts.push(("", rail));
            }
            "model_armor" => {
                let mut rail = base("model_armor");
                for (theirs, ours) in [
                    ("template_id", "guardrail_id"),
                    ("project_id", "project"),
                    ("location", "region"),
                    ("api_endpoint", "url"),
                ] {
                    let value = text(&mut params, theirs).and_then(|value| self.resolve(value));
                    let usual = (ours == "region").then(|| "us-central1".to_owned());
                    if let Some(value) = value.or(usual) {
                        rail.insert(ours.into(), json!(value));
                    }
                }
                if text(&mut params, "credentials").is_some() {
                    self.notes.add(
                        "guardrails.credentials",
                        &name,
                        "isn't used. This guardrail signs in with GOOGLE_APPLICATION_CREDENTIALS, so set that to the file of the account that may use it",
                    );
                }
                if params.shift_remove("fail_on_error") == Some(Value::Bool(false)) {
                    rail.insert("if_down".into(), json!("allow"));
                }
                // Without these, sensitive data is refused there and not hidden.
                let hides = [
                    is_on(&mut params, "mask_request_content"),
                    is_on(&mut params, "mask_response_content"),
                ];
                params.shift_remove("sanitize_error_detail");
                let asked = |place: &&str| places.is_empty() || places.contains(place);
                let sides = [["prompts", "tool_results"], ["answers", "tool_calls"]];
                let sides = sides.map(|side| side.into_iter().filter(asked).collect::<Vec<_>>());
                let is_split =
                    !only_logs && hides[0] != hides[1] && sides.iter().all(|it| !it.is_empty());
                if is_split {
                    for (side, hides) in sides.into_iter().zip(hides) {
                        let mut rail = rail.clone();
                        rail.insert("check".into(), json!(side));
                        if !hides {
                            rail.insert("action".into(), json!("block"));
                        }
                        parts.push((
                            if side.contains(&"prompts") {
                                ""
                            } else {
                                "answers"
                            },
                            rail,
                        ));
                    }
                } else {
                    let hides = hides[usize::from(sides[0].is_empty())];
                    if !only_logs && !hides {
                        rail.insert("action".into(), json!("block"));
                    }
                    parts.push(("", rail));
                }
            }
            "generic_guardrail_api" => {
                let mut rail = base("service");
                let path = "/beta/litellm_basic_guardrail_api";
                if let Some(url) =
                    url_of(self, &mut params, "api_base", "GENERIC_GUARDRAIL_API_BASE")
                {
                    let url = url.trim_end_matches('/');
                    let whole = if url.ends_with(path) {
                        url.to_owned()
                    } else {
                        format!("{url}{path}")
                    };
                    rail.insert("url".into(), json!(whole));
                }
                if let Some(key) = text(&mut params, "api_key") {
                    let variable = self.key_variable(Some(key), "GUARDRAIL_KEY");
                    rail.insert("key_env".into(), json!(variable));
                }
                let mut headers = Map::new();
                for (header, value) in section(&mut params, "headers") {
                    let value = value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned);
                    let value = self.header(&header, &value, "GUARDRAIL_HEADER");
                    headers.insert(header, json!(value));
                }
                if !headers.is_empty() {
                    rail.insert("headers".into(), Value::Object(headers));
                }
                let passes =
                    text(&mut params, "unreachable_fallback").as_deref() == Some("fail_open");
                if passes || params.shift_remove("fail_on_error") == Some(Value::Bool(false)) {
                    rail.insert("if_down".into(), json!("allow"));
                }
                if let Some(limit) = number(&mut params, "timeout") {
                    rail.insert("timeout_seconds".into(), json!(seconds(limit).min(60)));
                }
                let more = section(&mut params, "additional_provider_specific_params");
                if !more.is_empty() {
                    rail.insert("settings".into(), Value::Object(more));
                }
                params.shift_remove("num_retries");
                parts.push(("", rail));
            }
            "tool_permission" => {
                let mut rail = base("tools");
                let denies = text(&mut params, "default_action").as_deref() != Some("allow");
                let (mut allowed, mut blocked, mut arguments) =
                    (Vec::new(), Vec::new(), Map::new());
                let rules = params.shift_remove("rules");
                for rule in rules.iter().filter_map(Value::as_array).flatten() {
                    let regex = rule["tool_name"].as_str().unwrap_or(".*");
                    let Some(tool) = as_glob(regex) else {
                        self.notes.add(
                            "guardrails.rules",
                            regex,
                            "is no plain name with .* in it, so this rule was left out",
                        );
                        continue;
                    };
                    if rule["decision"] == "deny" {
                        blocked.push(json!(tool));
                    } else {
                        allowed.push(json!(tool));
                        if let Some(patterns) = rule["allowed_param_patterns"].as_object() {
                            arguments.insert(tool, Value::Object(patterns.clone()));
                        }
                    }
                }
                if denies {
                    rail.insert("allowed_tools".into(), Value::Array(allowed));
                }
                if !blocked.is_empty() {
                    rail.insert("blocked_tools".into(), Value::Array(blocked));
                }
                if !arguments.is_empty() {
                    rail.insert("arguments".into(), Value::Object(arguments));
                }
                params.shift_remove("on_disallowed_action");
                parts.push(("", rail));
            }
            _ => {}
        }
        params.shift_remove("violation_message_template");
        if parts.is_empty() {
            return self.notes.add(
                "guardrails",
                given,
                format!(
                    "wasn't converted, so NOTHING does its work now. There is no connection to {} here. \
                     A guardrail of the type service can ask a program of yours that calls it",
                    if kind.is_empty() { "it" } else { &kind }
                ),
            );
        }
        self.notes.leftovers("guardrails", &params);
        let mut names = Vec::new();
        for (index, (part, mut rail)) in parts.into_iter().enumerate() {
            let name = if index == 0 {
                name.clone()
            } else {
                unused(format!("{name}-{part}"), &mut taken)
            };
            if !always {
                rail.insert("optional".into(), json!(true));
            }
            let rail = Value::Object(rail);
            let checked = serde_json::from_value::<Guardrail>(rail.clone())
                .map_err(anyhow::Error::from)
                .and_then(|rail| rail.validate(&name));
            match checked {
                Ok(()) => {
                    names.push(name.clone());
                    all.insert(name, rail);
                }
                Err(err) => self.notes.add(
                    "guardrails",
                    given,
                    format!("wasn't converted, so NOTHING does its work now: {err:#}"),
                ),
            }
        }
        // Whoever names the first one gets them all.
        if let Some((first, others)) = names.split_first() {
            if !others.is_empty() {
                all[first]["with"] = json!(others);
            }
            self.known
                .guardrails
                .insert(given.to_owned(), first.clone());
        }
    }
}

impl Names {
    /// What a key, team or user of LiteLLM's may use, as our `allowed_mcp`.
    pub(super) fn grants(
        &self,
        permission: Option<&Fields>,
        place: &str,
        notes: &mut Notes,
    ) -> Option<Vec<String>> {
        let permission = permission?;
        let names = |field: &str| -> Vec<&str> {
            let items = permission.get(field).and_then(Value::as_array);
            items
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        };
        let servers = names("mcp_servers");
        let groups = names("mcp_access_groups");
        if servers.contains(&"no-mcp-servers") {
            return Some(Vec::new());
        }
        let tools = match permission.get("mcp_tool_permissions") {
            Some(Value::Object(tools)) => tools.clone(),
            // Some versions store JSON in a text.
            Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_default(),
            _ => Fields::new(),
        };
        if !names("mcp_toolsets").is_empty() {
            notes.add(
                "MCP toolsets",
                place,
                "weren't converted; give these keys the single tools as SERVER/TOOL",
            );
        }
        if servers.is_empty() && groups.is_empty() && tools.is_empty() {
            return None;
        }
        let mut limits: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (server, tools) in &tools {
            let tools = tools
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            if let Some(name) = self.servers.get(server) {
                limits.entry(name).or_default().extend(tools);
            }
        }
        let mut grants = BTreeSet::new();
        let members = groups
            .iter()
            .filter_map(|group| self.access_groups.get(*group))
            .flatten();
        let mut granted: Vec<&String> = members.collect();
        for server in servers
            .iter()
            .copied()
            .chain(tools.keys().map(String::as_str))
        {
            match self.servers.get(server) {
                Some(name) => granted.push(name),
                // A group can be named here, too.
                None => match self.access_groups.get(server) {
                    Some(members) => granted.extend(members),
                    None => notes.add(
                        "MCP servers that aren't in the config",
                        place,
                        "were left out of what it may use",
                    ),
                },
            }
        }
        for name in granted {
            match limits.get(name.as_str()) {
                Some(tools) => {
                    let front = format!("{name}-");
                    grants.extend(tools.iter().map(|tool| {
                        format!("{name}/{}", tool.strip_prefix(&front).unwrap_or(tool))
                    }));
                }
                None => {
                    grants.insert(name.clone());
                }
            }
        }
        // Nothing that it may use exists, which must not turn into everything.
        Some(grants.into_iter().collect())
    }

    /// The guardrails for everyone that a team doesn't take part in. None stands for all of them.
    pub(super) fn left_out(&self, team: &Fields) -> Option<Vec<String>> {
        let Some(metadata) = team.get("metadata") else {
            return Some(Vec::new());
        };
        if metadata["disable_global_guardrails"] == true {
            return None;
        }
        let named = metadata["opted_out_global_guardrails"].as_array();
        let named = named.into_iter().flatten().filter_map(Value::as_str);
        Some(
            named
                .filter_map(|name| self.guardrails.get(name).cloned())
                .collect(),
        )
    }

    /// The guardrails that a row's metadata names.
    pub(super) fn rails(&self, row: &Fields, place: &str, notes: &mut Notes) -> Vec<String> {
        let Some(metadata) = row.get("metadata") else {
            return Vec::new();
        };
        let is_team = place.starts_with("team ");
        if !is_team && metadata["disable_global_guardrails"] == true {
            notes.add(
                "disable_global_guardrails",
                place,
                "has no equivalent for one key or user. A guardrail can have a team in `except`",
            );
        }
        let named = metadata["guardrails"].as_array().into_iter().flatten();
        let mut rails = Vec::new();
        for name in named.filter_map(Value::as_str) {
            match self.guardrails.get(name) {
                Some(ours) => rails.push(ours.clone()),
                None => notes.add(
                    "guardrails that don't exist here",
                    place,
                    format!("{name} doesn't check it any more"),
                ),
            }
        }
        rails
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::convert, *};

    #[test]
    fn tool_rules_are_names_with_stars() {
        for (regex, glob) in [
            ("^mcp__github_.*$", Some("mcp__github_*")),
            ("Bash", Some("Bash")),
            ("^(a|b)$", None),
            ("a.c", None),
        ] {
            assert_eq!(as_glob(regex).as_deref(), glob, "{regex}");
        }
    }

    #[test]
    fn search_services_convert() {
        let file = "model_list:\n\
            - {model_name: m, litellm_params: {model: openai/gpt-6-luna, api_key: sk-1}}\n\
            search_tools:\n\
            - {search_tool_name: my.search, litellm_params: {search_provider: exa_ai, api_key: exa-1}}\n\
            - {search_tool_name: own, litellm_params: {search_provider: searxng, api_base: 'http://127.0.0.1:8888/'}}\n\
            - {search_tool_name: lost, litellm_params: {search_provider: searxng}}\n\
            - {search_tool_name: full, litellm_params: {search_provider: searxng, api_base: 'http://127.0.0.1:8888/search'}}\n\
            - {search_tool_name: other, litellm_params: {search_provider: dataforseo}}\n";
        let (converted, notes, config) = convert(file);
        let servers = &config.mcp_servers;
        let header = &servers["my_search"].headers["x-api-key"];
        let variable = header.trim_start_matches("${").trim_end_matches('}');
        assert_eq!(converted.secrets[variable], "exa-1");
        assert_eq!(servers["own"].place(), "http://127.0.0.1:8888/search");
        assert_eq!(servers["full"].place(), "http://127.0.0.1:8888/search");
        assert!(servers["own"].everyone && !servers.contains_key("other"));
        assert!(!servers.contains_key("lost"));
        assert!(notes.open.contains_key("search_tools"));
    }

    #[test]
    fn mcp_servers_and_who_may_use_them_convert() {
        let (converted, mut notes, config) =
            convert(include_str!("../../../tests/litellm/tools.yaml"));
        let servers = &config.mcp_servers;
        assert_eq!(
            servers["github"].headers["Authorization"],
            "Bearer ${GITHUB_TOKEN}"
        );
        assert_eq!(servers["github"].blocked_tools, ["delete_repo"]);
        assert_eq!(servers["docs"].call_price_micros, Some(10_000));
        assert!(servers["docs"].everyone);
        assert_eq!(servers["files"].command.as_deref(), Some("npx"));
        assert_eq!(servers["shop"].openapi.as_deref(), Some("./shop.yaml"));
        let token = servers["notes"].user_token.as_ref().unwrap();
        assert_eq!(
            (token.header.as_str(), token.prefix.as_str()),
            ("Authorization", "Bearer ")
        );
        let search = config.mcp.as_ref().unwrap().tool_search.as_ref().unwrap();
        assert_eq!(search.results, 12);
        // A key in the file moves to a variable.
        let header = &servers["crm"].headers["X-API-Key"];
        let variable = header.trim_start_matches("${").trim_end_matches('}');
        assert_eq!(converted.secrets[variable], "crm-secret");
        let oauth = servers["wiki"].oauth.as_ref().unwrap();
        assert_eq!(oauth.client_id.as_deref(), Some("wiki-client"));
        assert!(!servers.contains_key("signed"));
        assert!(notes.open["mcp_servers"].1.contains("signed"));

        let row = |value: Value| -> Fields { serde_json::from_value(value).unwrap() };
        let mut grants =
            |value: Value| converted.known.grants(Some(&row(value)), "key", &mut notes);
        let id = hex::encode(Sha256::digest(
            "crm_server|https://crm.example.com/mcp|http|api_key|crm",
        ));
        assert_eq!(grants(json!({"mcp_servers":[id[..32]]})).unwrap(), ["crm"]);
        assert_eq!(
            grants(json!({"mcp_access_groups":["dev"]})).unwrap(),
            ["files", "github"]
        );
        assert_eq!(
            grants(json!({"mcp_servers":["github"],"mcp_tool_permissions":{"github":["github-search","read"]}})).unwrap(),
            ["github/read", "github/search"]
        );
        assert_eq!(
            grants(json!({"mcp_servers":["gone"]})).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            grants(json!({"mcp_servers":[],"mcp_tool_permissions":null})),
            None
        );
        assert_eq!(config.apps["master"].allowed_mcp.as_deref().unwrap(), ["*"]);
    }

    #[test]
    fn kinds_that_are_one_here_keep_the_stricter_action_and_free_tools_stay_free() {
        let (_, notes, config) = convert(
            r#"
model_list:
  - model_name: luna
    litellm_params: { model: gpt-6-luna, api_key: sk-1 }
mcp_servers:
  shop:
    url: https://shop.example.com/mcp
    transport: http
    mcp_info:
      mcp_server_cost_info:
        default_cost_per_query: 0.01
        tool_name_to_cost_per_query: { search: 0, buy: 0.5 }
guardrails:
  - guardrail_name: filter
    litellm_params:
      guardrail: litellm_content_filter
      mode: pre_call
      patterns:
        - { pattern_type: prebuilt, pattern_name: visa, action: BLOCK }
        - { pattern_type: prebuilt, pattern_name: amex, action: MASK }
  - guardrail_name: aws
    litellm_params:
      guardrail: bedrock
      mode: pre_call
      guardrailIdentifier: abc
      guardrailVersion: "1"
      aws_region_name: eu-west-1
      aws_access_key_id: AKIAOTHER
      aws_secret_access_key: another-secret
"#,
        );
        let rails = json!(config.guardrails);
        assert!(rails["filter"].to_string().contains("block"), "{rails}");
        assert!(!rails["filter"].to_string().contains("mask"), "{rails}");
        assert!(notes.open.contains_key("guardrails.patterns"));
        assert!(notes.open.contains_key("guardrails.aws_access_key_id"));
        let shop = &config.mcp_servers["shop"];
        assert_eq!(shop.call_price_micros, Some(10_000));
        assert_eq!(shop.tool_prices_micros["search"], 0);
        assert_eq!(shop.tool_prices_micros["buy"], 500_000);
    }

    #[test]
    fn guardrails_convert_and_missing_ones_are_loud() {
        let (converted, mut notes, config) =
            convert(include_str!("../../../tests/litellm/tools.yaml"));
        let rails = json!(config.guardrails);
        assert_eq!(
            rails["filter"],
            json!({"type":"personal_data","optional":true,"check":["prompts","tool_results"],
                "only":["email","national_id"],"actions":{"national_id":"block"},
                "with":["filter-secrets","filter-words"]})
        );
        assert_eq!(rails["filter-secrets"]["only"], json!(["aws_key"]));
        assert_eq!(rails["filter-words"]["words"], json!(["project heron"]));
        assert_eq!(
            rails["filter-words"]["patterns"],
            json!({"badge":"EMP-[0-9]{5}"})
        );
        assert_eq!(rails["pii"]["only"], json!(["CREDIT_CARD", "PERSON"]));
        assert_eq!(rails["pii"]["restore"], true);
        assert_eq!(rails["pii"].get("optional"), None);
        assert_eq!(
            rails["own"]["url"],
            "https://guard.example.com/beta/litellm_basic_guardrail_api"
        );
        assert_eq!(rails["own"]["if_down"], "allow");
        assert_eq!(
            rails["tools"]["allowed_tools"],
            json!(["Bash", "mcp__github_*"])
        );
        assert_eq!(rails["prompt-attacks"]["type"], "prompt_attacks");
        assert!(rails.get("unknown-guard").is_none());
        assert_eq!(
            rails["lakera-guard"],
            json!({"type":"lakera","optional":true,"check":["prompts","tool_results"],
                "action":"mask","project":"project-1"})
        );
        assert_eq!(
            rails["azure-harm"],
            json!({"type":"azure_content_safety","optional":true,"check":["prompts","tool_results"],
                "only":["harm"],"url":"https://x.cognitiveservices.azure.com",
                "thresholds":{"Hate":2.0,"Violence":4.0}})
        );
        assert_eq!(rails["azure-shield"]["only"], json!(["prompt_attacks"]));
        assert_eq!(
            rails["armor"],
            json!({"type":"model_armor","optional":true,"check":["prompts","tool_results"],
                "action":"block","guardrail_id":"t1","project":"p1","region":"europe-west4"})
        );
        assert_eq!(rails["azure-quoted"]["thresholds"], json!({"Hate":3.0}));
        // Hidden in prompts, but refused in answers.
        let (asks, answers) = (&rails["armor-both"], &rails["armor-both-answers"]);
        assert_eq!(asks["check"], json!(["prompts", "tool_results"]));
        assert_eq!(answers["check"], json!(["answers", "tool_calls"]));
        assert_eq!(
            (&asks["action"], &answers["action"]),
            (&Value::Null, &json!("block"))
        );
        assert_eq!(
            rails["bedrock-guard"],
            json!({"type":"bedrock","optional":true,"check":["prompts","tool_results"],
                "guardrail_id":"abc","version":"DRAFT","region":"eu-west-1"})
        );
        assert!(notes.open["guardrails"].0.contains("NOTHING"));
        let row =
            serde_json::from_value(json!({"metadata":{"guardrails":["filter","gone"]}})).unwrap();
        assert_eq!(converted.known.rails(&row, "key", &mut notes), ["filter"]);
        assert!(notes.open.contains_key("guardrails that don't exist here"));
    }
}

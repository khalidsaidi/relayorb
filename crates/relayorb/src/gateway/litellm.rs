//! Converts a LiteLLM Proxy setup: its `config.yaml`, and the keys, teams, users and spending in
//! its database. Whatever has no equivalent here is listed instead of being dropped quietly.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use clap::Args;
use serde_json::{json, Map, Value};

use super::{
    config::{includes, App, Config, Limits},
    db::{args, postgres_url, Db},
    ledger::Ledger,
    live,
    manage::TERMINAL,
    parse_usd,
    people::{record, Role, Team, TeamRole, User, Whole},
    prices::List,
    short_usd,
};
use crate::store::now_ms;

#[derive(Args)]
pub struct Import {
    /// LiteLLM's config.yaml
    file: PathBuf,
    /// Where to write the RelayOrb config
    #[arg(long, default_value = "relayorb.json")]
    out: PathBuf,
    /// Also bring keys, teams, users and spending from LiteLLM's PostgreSQL database, which is
    /// only read. Clients can keep their keys
    #[arg(long, value_name = "URL")]
    database: Option<String>,
    /// Monthly limit on everything together, for setups without a budget of their own
    #[arg(long, default_value = "100", value_parser = parse_usd)]
    monthly_usd: i64,
    /// Replace files from an earlier import
    #[arg(long)]
    replace: bool,
    /// Show what would happen without writing anything
    #[arg(long)]
    dry_run: bool,
}

type Fields = Map<String, Value>;
/// A route and what its deployment says about its share: `weight`, `rpm` and `tpm`.
type Deployment = (Value, [Option<f64>; 3]);

/// Settings that only matter to how LiteLLM itself runs.
const NOT_NEEDED: &[&str] = &[
    "alerting_threshold",
    "allow_requests_on_db_unavailable",
    "background_health_checks",
    "coordination_redis",
    "database_connection_pool_limit",
    "database_connection_timeout",
    "database_url",
    "detailed_debug",
    "disable_spend_logs",
    "drop_params",
    "enable_pre_call_checks",
    "health_check_interval",
    "infer_model_from_keys",
    "json_logs",
    "maximum_spend_logs_retention_period",
    "proxy_batch_write_at",
    "proxy_budget_rescheduler_max_time",
    "proxy_budget_rescheduler_min_time",
    "redis_host",
    "redis_password",
    "redis_port",
    "redis_url",
    "salt_key",
    "set_verbose",
    "store_model_in_db",
    "store_prompts_in_spend_logs",
    "suppress_debug_info",
    "telemetry",
    "turn_off_message_logging",
    "use_client_credentials_pass_through_routes",
    "use_redis_transaction_buffer",
];

/// How a provider is called there and here, with the variables LiteLLM reads its key from.
const PROVIDERS: &[(&str, &str, &[&str])] = &[
    ("openai", "openai", &["OPENAI_API_KEY"]),
    ("anthropic", "anthropic", &["ANTHROPIC_API_KEY"]),
    ("azure", "azure", &["AZURE_API_KEY"]),
    ("azure_ai", "azure", &["AZURE_AI_API_KEY"]),
    ("bedrock", "bedrock", &[]),
    ("vertex_ai", "vertex", &[]),
    ("baseten", "baseten", &["BASETEN_API_KEY"]),
    ("cerebras", "cerebras", &["CEREBRAS_API_KEY"]),
    ("cloudflare", "cloudflare", &["CLOUDFLARE_API_KEY"]),
    ("cohere", "cohere", &["COHERE_API_KEY", "CO_API_KEY"]),
    ("cohere_chat", "cohere", &["COHERE_API_KEY", "CO_API_KEY"]),
    ("dashscope", "dashscope", &["DASHSCOPE_API_KEY"]),
    ("deepinfra", "deepinfra", &["DEEPINFRA_API_KEY"]),
    ("deepseek", "deepseek", &["DEEPSEEK_API_KEY"]),
    (
        "fireworks_ai",
        "fireworks",
        &[
            "FIREWORKS_API_KEY",
            "FIREWORKS_AI_API_KEY",
            "FIREWORKSAI_API_KEY",
            "FIREWORKS_AI_TOKEN",
        ],
    ),
    (
        "friendliai",
        "friendli",
        &["FRIENDLIAI_API_KEY", "FRIENDLI_TOKEN"],
    ),
    ("gemini", "gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    ("groq", "groq", &["GROQ_API_KEY"]),
    (
        "huggingface",
        "huggingface",
        &["HUGGINGFACE_API_KEY", "HF_TOKEN"],
    ),
    ("inception", "inception", &["INCEPTION_API_KEY"]),
    ("minimax", "minimax", &["MINIMAX_API_KEY"]),
    ("mistral", "mistral", &["MISTRAL_API_KEY"]),
    ("moonshot", "moonshot", &["MOONSHOT_API_KEY"]),
    ("novita", "novita", &["NOVITA_API_KEY"]),
    ("openrouter", "openrouter", &["OPENROUTER_API_KEY"]),
    (
        "perplexity",
        "perplexity",
        &["PERPLEXITY_API_KEY", "PERPLEXITYAI_API_KEY"],
    ),
    ("sambanova", "sambanova", &["SAMBANOVA_API_KEY"]),
    (
        "together_ai",
        "together",
        &[
            "TOGETHER_API_KEY",
            "TOGETHER_AI_API_KEY",
            "TOGETHERAI_API_KEY",
        ],
    ),
    (
        "vercel_ai_gateway",
        "vercel",
        &["VERCEL_AI_GATEWAY_API_KEY", "VERCEL_OIDC_TOKEN"],
    ),
    ("xai", "xai", &["XAI_API_KEY"]),
    ("zai", "zai", &["ZAI_API_KEY"]),
];

/// Providers without a name here that speak OpenAI's format, with the address LiteLLM uses.
const COMPATIBLE: &[(&str, &str, &str)] = &[
    (
        "codestral",
        "https://codestral.mistral.ai/v1",
        "CODESTRAL_API_KEY",
    ),
    (
        "featherless_ai",
        "https://api.featherless.ai/v1",
        "FEATHERLESS_AI_API_KEY",
    ),
    (
        "github",
        "https://models.inference.ai.azure.com",
        "GITHUB_API_KEY",
    ),
    (
        "hyperbolic",
        "https://api.hyperbolic.ai/inference/v1",
        "HYPERBOLIC_API_KEY",
    ),
    ("lambda_ai", "https://api.lambda.ai/v1", "LAMBDA_API_KEY"),
    (
        "nebius",
        "https://api.studio.nebius.ai/v1",
        "NEBIUS_API_KEY",
    ),
    (
        "nvidia_nim",
        "https://integrate.api.nvidia.com/v1",
        "NVIDIA_NIM_API_KEY",
    ),
    (
        "volcengine",
        "https://ark.cn-beijing.volces.com/api/v3",
        "ARK_API_KEY",
    ),
    (
        "xiaomi_mimo",
        "https://api.xiaomimimo.com/v1",
        "XIAOMI_MIMO_API_KEY",
    ),
];

/// Servers that people run themselves, whose tokens cost nothing.
const OWN_SERVERS: &[&str] = &[
    "ollama",
    "ollama_chat",
    "hosted_vllm",
    "vllm",
    "lm_studio",
    "llamafile",
    "xinference",
];

#[derive(Default)]
struct Notes {
    /// What didn't convert, by setting, with where it was found.
    open: BTreeMap<String, (String, BTreeSet<String>)>,
    not_needed: BTreeSet<String>,
}

impl Notes {
    fn add(&mut self, setting: &str, place: &str, text: impl Into<String>) {
        let note = self
            .open
            .entry(setting.to_owned())
            .or_insert_with(|| (text.into(), BTreeSet::new()));
        if !place.is_empty() {
            note.1.insert(place.to_owned());
        }
    }

    /// Lists every setting that nothing asked for.
    fn leftovers(&mut self, section: &str, rest: &Fields) {
        for (name, value) in rest {
            let off = matches!(value, Value::Null | Value::Bool(false))
                || value.as_array().is_some_and(Vec::is_empty)
                || value.as_object().is_some_and(Map::is_empty);
            if NOT_NEEDED.contains(&name.as_str()) {
                self.not_needed.insert(name.clone());
            } else if !off {
                self.add(&format!("{section}.{name}"), "", "has no equivalent here");
            }
        }
    }

    fn show(&self) {
        if !self.open.is_empty() {
            eprintln!("\nNot the same as before:");
        }
        for (setting, (text, places)) in &self.open {
            let shown: Vec<&str> = places.iter().take(3).map(String::as_str).collect();
            let more = places.len().saturating_sub(3);
            let place = match (shown.is_empty(), more) {
                (true, _) => String::new(),
                (false, 0) => format!(" ({})", shown.join(", ")),
                (false, more) => format!(" ({} and {more} more)", shown.join(", ")),
            };
            eprintln!("  {setting}{place}: {text}");
        }
        if !self.not_needed.is_empty() {
            let names: Vec<&str> = self.not_needed.iter().map(String::as_str).collect();
            eprintln!("\nNot needed here: {}", names.join(", "));
        }
    }
}

struct Converter<'a> {
    list: &'a List,
    notes: Notes,
    routes: BTreeMap<String, Value>,
    pools: BTreeMap<String, Value>,
    /// Models by the name that clients ask for, with their routes and weights.
    groups: BTreeMap<String, Vec<(String, u32)>>,
    /// LiteLLM's access groups, which stand for several models.
    access: BTreeMap<String, Vec<String>>,
    /// Keys that were written into the config, by the variable they move to.
    secrets: BTreeMap<String, String>,
    /// Variables that the config needs now and that aren't set.
    unset: BTreeSet<String>,
}

/// What a config turns into.
struct Converted {
    config: Value,
    secrets: BTreeMap<String, String>,
    limits: Limits,
    access: BTreeMap<String, Vec<String>>,
    names: BTreeSet<String>,
    has_database: bool,
    /// How long keys keep answers, if LiteLLM's response cache was on.
    cache_seconds: u32,
}

fn section(fields: &mut Fields, name: &str) -> Fields {
    match fields.shift_remove(name) {
        Some(Value::Object(section)) => section,
        _ => Fields::new(),
    }
}

fn text(fields: &mut Fields, name: &str) -> Option<String> {
    match fields.shift_remove(name)? {
        Value::String(text) if !text.is_empty() => Some(text),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// YAML 1.1 allows `100_000` for a number, and people write numbers in quotes.
fn number(fields: &mut Fields, name: &str) -> Option<f64> {
    match fields.shift_remove(name)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.replace('_', "").parse().ok(),
        _ => None,
    }
}

fn whole(fields: &mut Fields, name: &str) -> Option<u64> {
    number(fields, name)
        .filter(|number| *number > 0.0)
        .map(|number| number.ceil() as u64)
}

/// Seconds that a route accepts as its timeout.
fn seconds(limit: f64) -> u64 {
    limit.ceil().clamp(1.0, 3_600.0) as u64
}

fn micros(dollars: f64) -> i64 {
    (dollars * 1e6).round() as i64
}

/// Names in LiteLLM may hold anything, and these appear in addresses and logs.
fn simple_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|letter| {
            if letter.is_ascii_alphanumeric() || "-_.".contains(letter) {
                letter
            } else {
                '-'
            }
        })
        .take(56)
        .collect();
    match name.trim_matches('-') {
        "" => "unnamed".to_owned(),
        name => name.to_owned(),
    }
}

fn unused(name: String, taken: &mut BTreeSet<String>) -> String {
    let mut candidate = name.clone();
    let mut next = 2;
    while !taken.insert(candidate.clone()) {
        candidate = format!("{name}-{next}");
        next += 1;
    }
    candidate
}

/// Puts a budget on the calendar. The same amount for a longer period is never more generous.
fn put_budget(limits: &mut Limits, amount: f64, duration: Option<&str>) -> Option<&'static str> {
    let amount = Some(micros(amount));
    let Some(duration) = duration else {
        limits.budget_micros = amount;
        return None;
    };
    let digits = duration.trim_end_matches(|letter: char| letter.is_ascii_alphabetic());
    let count: f64 = digits.parse().unwrap_or(1.0);
    let days = match &duration[digits.len()..] {
        "s" => count / 86_400.0,
        "m" => count / 1_440.0,
        "h" => count / 24.0,
        "d" => count,
        "w" => count * 7.0,
        "mo" => count * 30.0,
        _ => f64::MAX,
    };
    let (field, name) = if days <= 1.0 {
        (&mut limits.daily_budget_micros, "each UTC day")
    } else if days <= 7.0 {
        (
            &mut limits.weekly_budget_micros,
            "each week from Monday (UTC)",
        )
    } else if days <= 31.0 {
        (
            &mut limits.monthly_budget_micros,
            "each calendar month (UTC)",
        )
    } else {
        (&mut limits.budget_micros, "the key's lifetime")
    };
    *field = amount;
    Some(name)
}

impl<'a> Converter<'a> {
    fn new(list: &'a List) -> Self {
        Self {
            list,
            notes: Notes::default(),
            routes: BTreeMap::new(),
            pools: BTreeMap::new(),
            groups: BTreeMap::new(),
            access: BTreeMap::new(),
            secrets: BTreeMap::new(),
            unset: BTreeSet::new(),
        }
    }

    /// A variable that is set here or in the config's `environment_variables`.
    fn value(&self, name: &str) -> Option<String> {
        let found = self.secrets.get(name).cloned();
        found.or_else(|| env::var(name).ok().filter(|value| !value.is_empty()))
    }

    /// Follows `os.environ/NAME`, which most settings allow.
    fn resolve(&mut self, value: String) -> Option<String> {
        let Some(variable) = value.strip_prefix("os.environ/") else {
            return Some(value);
        };
        let found = self.value(variable);
        if found.is_none() {
            self.unset.insert(variable.to_owned());
        }
        found
    }

    /// The variable that holds a key. A key in the config itself moves to a new variable.
    fn key_variable(&mut self, key: Option<String>, usual: &str) -> String {
        let Some(key) = key else {
            return usual.to_owned();
        };
        if let Some(variable) = key.strip_prefix("os.environ/") {
            return variable.to_owned();
        }
        if let Some((name, _)) = self.secrets.iter().find(|(_, known)| **known == key) {
            return name.clone();
        }
        // A name of its own, because the usual one may already hold another key that would win.
        let name = (1..)
            .map(|number| format!("IMPORTED_{usual}_{number}"))
            .find(|name| !self.secrets.contains_key(name))
            .unwrap_or_default();
        self.secrets.insert(name.clone(), key);
        name
    }

    /// Splits `provider/model`. A bare model belongs to whoever makes it.
    fn provider(&self, model: &str, named: Option<String>) -> (String, String) {
        if let Some(provider) = named {
            let model = model.strip_prefix(&format!("{provider}/")).unwrap_or(model);
            return (provider, model.to_owned());
        }
        if let Some((provider, rest)) = model.split_once('/') {
            return (provider.to_owned(), rest.to_owned());
        }
        let provider = [
            ("claude", "anthropic"),
            ("gemini", "vertex_ai"),
            ("command", "cohere_chat"),
        ]
        .into_iter()
        .find(|(start, _)| model.starts_with(start))
        .map_or("openai", |(_, provider)| provider);
        (provider.to_owned(), model.to_owned())
    }

    /// Turns one deployment into a route's settings, or explains why it can't.
    fn deployment(&mut self, name: &str, mut params: Fields, info: &mut Fields) -> Option<Value> {
        let named = text(&mut params, "custom_llm_provider");
        let Some(model) = text(&mut params, "model") else {
            self.notes
                .add("model_list", name, "has no litellm_params.model");
            return None;
        };
        let (from, mut model) = self.provider(&model, named);
        let own_server = OWN_SERVERS.contains(&from.as_str());
        let known = PROVIDERS.iter().find(|(there, ..)| *there == from);
        let compatible = COMPATIBLE.iter().find(|(there, ..)| *there == from);
        let (provider, usual_key) = match known {
            Some((_, here, keys)) => {
                let set = keys.iter().find(|name| self.value(name).is_some());
                (*here, *set.or(keys.first()).unwrap_or(&""))
            }
            None if compatible.is_some() => ("openai", compatible.map_or("", |(.., key)| key)),
            None if own_server || params.contains_key("api_base") => ("openai", ""),
            None => {
                self.notes.add(
                    &format!("provider {from}"),
                    name,
                    "isn't supported, so these models were left out",
                );
                return None;
            }
        };
        let mut route = json!({"provider":provider});

        let key = text(&mut params, "api_key").filter(|key| {
            // Servers without a key still need a value there, and these are the usual ones.
            !(own_server || known.is_none() && compatible.is_none())
                || !matches!(
                    key.as_str(),
                    "none" | "None" | "fake-key" | "dummy" | "EMPTY"
                )
        });
        let base = text(&mut params, "api_base").or_else(|| text(&mut params, "base_url"));
        let base = match base {
            Some(base) => Some(self.resolve(base)?),
            None if from.starts_with("ollama") => Some(
                self.value("OLLAMA_API_BASE")
                    .unwrap_or_else(|| "http://localhost:11434".to_owned()),
            ),
            // Without its address, the prompts would go to OpenAI.
            None if own_server => {
                let start = from.trim_start_matches("hosted_").to_uppercase();
                let named = format!("{}_API_BASE", from.to_uppercase());
                let found = self
                    .value(&named)
                    .or_else(|| self.value(&format!("{start}_API_BASE")));
                Some(match found {
                    Some(base) => base,
                    None => self.resolve(format!("os.environ/{named}"))?,
                })
            }
            None if from == "azure_ai" => self.resolve("os.environ/AZURE_AI_API_BASE".to_owned()),
            None if from == "cloudflare" => {
                let account = self.resolve("os.environ/CLOUDFLARE_ACCOUNT_ID".to_owned())?;
                Some(format!(
                    "https://api.cloudflare.com/client/v4/accounts/{account}/ai/v1"
                ))
            }
            // A key works only in its own region, and LiteLLM calls the one in China.
            None if from == "dashscope" => Some(
                self.value("DASHSCOPE_API_BASE")
                    .unwrap_or_else(|| "https://dashscope.aliyuncs.com/compatible-mode/v1".into()),
            ),
            None => compatible.map(|(_, base, _)| (*base).to_owned()),
        };
        if matches!(provider, "bedrock" | "vertex") {
            for field in [
                "aws_access_key_id",
                "aws_secret_access_key",
                "aws_session_token",
                "vertex_credentials",
            ] {
                if let Some(value) = text(&mut params, field) {
                    if value != format!("os.environ/{}", field.to_uppercase()) {
                        self.notes.add(
                            &format!("litellm_params.{field}"),
                            name,
                            "set the platform's standard variables instead, such as \
                             AWS_ACCESS_KEY_ID or GOOGLE_APPLICATION_CREDENTIALS",
                        );
                    }
                }
            }
        } else if key.is_some() || known.is_some() || compatible.is_some() {
            let usual = if usual_key.is_empty() {
                format!("{}_API_KEY", from.to_uppercase().replace('-', "_"))
            } else {
                usual_key.to_owned()
            };
            route["key_env"] = json!(self.key_variable(key, &usual));
        }
        if let Some(base) = base {
            let base = base.trim_end_matches('/');
            route["base_url"] = json!(match provider {
                "azure" => {
                    let base = base.split("/openai").next().unwrap_or(base);
                    base.trim_end_matches("/models").to_owned()
                }
                "openai" if from.starts_with("ollama") && !base.ends_with("/v1") =>
                    format!("{base}/v1"),
                _ => base.to_owned(),
            });
        } else if provider == "azure" {
            let base = self.resolve("os.environ/AZURE_API_BASE".to_owned())?;
            route["base_url"] = json!(base.trim_end_matches('/'));
        }
        match provider {
            "azure" => {
                if text(&mut params, "api_version").is_some() {
                    self.notes.not_needed.insert("api_version".to_owned());
                }
                let listed = text(info, "base_model").or_else(|| text(&mut params, "base_model"));
                if let Some(listed) = listed {
                    let listed = listed.rsplit('/').next().unwrap_or(&listed).to_owned();
                    route["price_as"] = json!(listed);
                } else if self.list.models("azure").any(|listed| listed == model) {
                    // LiteLLM too takes a deployment with a model's name for that model.
                    route["price_as"] = json!(model);
                }
            }
            "bedrock" => {
                for style in ["converse/", "invoke/"] {
                    model = model.strip_prefix(style).unwrap_or(&model).to_owned();
                }
                let region = text(&mut params, "aws_region_name")
                    .or_else(|| Some("os.environ/AWS_REGION".to_owned()))
                    .and_then(|region| self.resolve(region));
                route["region"] = json!(region?);
            }
            "vertex" => {
                let project = text(&mut params, "vertex_project")
                    .unwrap_or_else(|| "os.environ/VERTEXAI_PROJECT".to_owned());
                route["project"] = json!(self.resolve(project)?);
                if let Some(region) = text(&mut params, "vertex_location") {
                    route["region"] = json!(self.resolve(region)?);
                }
            }
            _ => {}
        }
        // `huggingface/PROVIDER/OWNER/MODEL` names the provider that Hugging Face should use.
        if provider == "huggingface" && model.matches('/').count() == 2 {
            if let Some((through, name)) = model.split_once('/') {
                model = format!("{name}:{through}");
            }
        }
        route["model"] = json!(model);

        for source in [&mut params, info] {
            if let Some(tokens) = whole(source, "max_input_tokens") {
                route["context_tokens"] = json!(tokens);
            }
            let reply = whole(source, "max_output_tokens").or_else(|| whole(source, "max_tokens"));
            if let Some(tokens) = reply {
                route["max_output_tokens"] = json!(tokens);
            }
            let input = number(source, "input_cost_per_token");
            let output = number(source, "output_cost_per_token");
            let read = number(source, "cache_read_input_token_cost");
            let write = number(source, "cache_creation_input_token_cost");
            if input.is_some() || output.is_some() {
                let rates = |input: Option<f64>, output, read, write| {
                    let mut prices = json!({});
                    for (field, cost) in [
                        ("input_micros_per_million", input),
                        ("output_micros_per_million", output),
                        ("cache_read_micros_per_million", read),
                        ("cache_write_micros_per_million", write),
                    ] {
                        if let Some(cost) = cost {
                            prices[field] = json!(micros(cost * 1e6));
                        }
                    }
                    prices
                };
                let mut prices = rates(input, output, read, write);
                // `input_cost_per_token_above_200k_tokens` and the like.
                let above = source.iter().find_map(|(name, value)| {
                    let size = name.strip_prefix("input_cost_per_token_above_")?;
                    let size = size.strip_suffix("k_tokens")?.parse::<u32>().ok()?;
                    (!value.is_null() && output.is_some()).then_some(size)
                });
                if let Some(above) = above {
                    let mut long =
                        |kind: &str| number(source, &format!("{kind}_above_{above}k_tokens"));
                    let mut long = rates(
                        long("input_cost_per_token"),
                        long("output_cost_per_token").or(output),
                        long("cache_read_input_token_cost"),
                        long("cache_creation_input_token_cost"),
                    );
                    long["above_input_tokens"] = json!(above * 1_000);
                    prices["long_context"] = long;
                }
                route["prices"] = prices;
            }
            let costs: Vec<String> = source
                .iter()
                .filter(|(field, value)| field.contains("cost") && !value.is_null())
                .map(|(field, _)| field.clone())
                .collect();
            for field in costs {
                source.shift_remove(&field);
                self.notes.add(
                    &field,
                    name,
                    "isn't used; budgets count `prices` on the route instead",
                );
            }
        }
        if own_server && route["prices"].is_null() {
            route["prices"] = json!({"input_micros_per_million":0,"output_micros_per_million":0});
            self.notes.add(
                "your own servers",
                name,
                "count as free; set `prices` on their routes if they aren't",
            );
        }
        if (own_server || known.is_none() && compatible.is_none())
            && route["context_tokens"].is_null()
        {
            route["context_tokens"] = json!(131_072);
            if route["max_output_tokens"].is_null() {
                route["max_output_tokens"] = json!(16_384);
            }
            self.notes.add(
                "context size",
                name,
                "isn't in the config, so 131,072 tokens in and 16,384 out were assumed",
            );
        }
        if let Some(retries) = number(&mut params, "max_retries") {
            route["retries"] = json!((retries.max(0.0) as u64).min(5));
        }
        for limit in ["rpm", "tpm"] {
            if params.shift_remove(limit).is_some() {
                self.notes.add(
                    "rpm and tpm of a deployment",
                    name,
                    "became weights; limits apply to keys, users, teams and the whole gateway",
                );
            }
        }
        if let Some(limit) = number(&mut params, "timeout") {
            route["timeout_seconds"] = json!(seconds(limit));
        }
        for name in ["order", "tags", "stream_timeout"] {
            if params.shift_remove(name).is_some() {
                self.notes.add(
                    &format!("litellm_params.{name}"),
                    route["model"].as_str().unwrap_or_default(),
                    "has no equivalent here",
                );
            }
        }
        params.shift_remove("weight");
        let defaults: Vec<&str> = params
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(name, _)| name.as_str())
            .collect();
        for field in defaults {
            self.notes.add(
                &format!("litellm_params.{field}"),
                name,
                "isn't added to requests; send it from the client",
            );
        }
        Some(route)
    }

    fn models(&mut self, list: Value) -> Result<()> {
        let Value::Array(list) = list else {
            bail!("model_list isn't a list");
        };
        let mut deployments: BTreeMap<String, Vec<Deployment>> = BTreeMap::new();
        for entry in list {
            let Value::Object(mut entry) = entry else {
                bail!("model_list has an entry that isn't a mapping");
            };
            let name = text(&mut entry, "model_name")
                .context("model_list has an entry without a model_name")?;
            let mut params = section(&mut entry, "litellm_params");
            let mut info = section(&mut entry, "model_info");
            if let Some(Value::Array(groups)) = info.shift_remove("access_groups") {
                for group in groups.iter().filter_map(Value::as_str) {
                    self.access
                        .entry(group.to_owned())
                        .or_default()
                        .push(name.clone());
                }
            }
            for limit in ["rpm", "tpm"] {
                if let Some(value) = entry.shift_remove(limit) {
                    params.entry(limit).or_insert(value);
                }
            }
            let shares = ["weight", "rpm", "tpm"].map(|field| number(&mut params.clone(), field));
            if let Some(route) = self.deployment(&name, params, &mut info) {
                deployments.entry(name).or_default().push((route, shares));
            }
        }
        let mut taken: BTreeSet<String> = deployments.keys().cloned().collect();
        for (name, deployments) in deployments {
            let several = deployments.len() > 1;
            if several && name.contains('*') {
                self.notes.add(
                    "load balancing of a wildcard",
                    &name,
                    "isn't supported, so only the first deployment is used",
                );
            }
            // LiteLLM weighs by the first of these that a deployment has.
            let field =
                (0..3).find(|field| deployments.iter().any(|(_, share)| share[*field].is_some()));
            let share = |shares: &[Option<f64>; 3]| {
                let share = field.and_then(|field| shares[field]);
                share.unwrap_or(if field.is_some() { 0.0 } else { 1.0 })
            };
            let most = deployments
                .iter()
                .map(|(_, shares)| share(shares))
                .fold(0.0, f64::max);
            // Weights are whole numbers of at most a million.
            let scale = if most > 1_000_000.0 || most <= 1.0 && most > 0.0 {
                1_000.0 / most
            } else {
                1.0
            };
            let mut members = Vec::new();
            for (route, shares) in deployments {
                let route_name = if several && !name.contains('*') {
                    unused(format!("{name}-{}", members.len() + 1), &mut taken)
                } else {
                    name.clone()
                };
                let weight = (share(&shares) * scale).round().max(1.0) as u32;
                members.push((route_name.clone(), if several { weight } else { 1 }));
                self.routes.insert(route_name, route);
                if name.contains('*') {
                    break;
                }
            }
            self.groups.insert(name, members);
        }
        Ok(())
    }

    /// Makes a group a pool, which is what can have fallbacks of its own.
    fn pool(&mut self, name: &str) -> &mut Value {
        if !self.pools.contains_key(name) {
            let mut members = self.groups[name].clone();
            if let [(only, _)] = members.as_mut_slice() {
                if only == name {
                    let mut taken = self
                        .groups
                        .keys()
                        .chain(self.routes.keys())
                        .cloned()
                        .collect();
                    let renamed = unused(format!("{name}-1"), &mut taken);
                    if let Some(route) = self.routes.remove(name) {
                        self.routes.insert(renamed.clone(), route);
                    }
                    *only = renamed;
                    self.groups.insert(name.to_owned(), members.clone());
                }
            }
            let routes: BTreeMap<_, _> = members.into_iter().collect();
            self.pools.insert(name.to_owned(), json!({"routes":routes}));
        }
        self.pools.entry(name.to_owned()).or_default()
    }

    fn fallbacks(&mut self, lists: Vec<Value>, defaults: Option<Value>) {
        let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let names = |value: &Value| -> Vec<String> {
            let names = value.as_array().into_iter().flatten();
            names
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect()
        };
        for pair in lists.iter().filter_map(Value::as_array).flatten() {
            for (name, fallbacks) in pair.as_object().into_iter().flatten() {
                wanted
                    .entry(name.clone())
                    .or_default()
                    .extend(names(fallbacks));
            }
        }
        if let Some(defaults) = defaults {
            for name in self.groups.keys() {
                wanted
                    .entry(name.clone())
                    .or_insert_with(|| names(&defaults));
            }
        }
        wanted.retain(|_, fallbacks| !fallbacks.is_empty());
        let usable: Vec<(String, Vec<String>)> = wanted
            .into_iter()
            .filter(|(name, _)| {
                let usable = self.groups.contains_key(name) && !name.contains('*');
                if !usable {
                    self.notes.add(
                        "fallbacks",
                        name,
                        "aren't set up for models that have no route of their own",
                    );
                }
                usable
            })
            .collect();
        // Names settle first, because a fallback may itself have fallbacks.
        for (name, _) in &usable {
            self.pool(name);
        }
        for (name, fallbacks) in usable {
            let mut routes: Vec<String> = Vec::new();
            for fallback in fallbacks.into_iter().filter(|fallback| *fallback != name) {
                match self.groups.get(&fallback) {
                    Some(members) => {
                        if members.len() > 1 {
                            self.notes.add(
                                &format!("fallbacks to {fallback}"),
                                &name,
                                "try its deployments one after another, without balancing the load",
                            );
                        }
                        routes.extend(members.iter().map(|(route, _)| route.clone()));
                    }
                    None => self.notes.add(
                        "fallbacks",
                        &fallback,
                        "aren't set up for models that have no route of their own",
                    ),
                }
            }
            let mut seen = BTreeSet::new();
            routes.retain(|route| seen.insert(route.clone()));
            self.pool(&name)["fallbacks"] = json!(routes);
        }
    }

    /// Reads the response cache's settings. Here each key has its own cache, in memory.
    fn cache(&mut self, settings: &mut Fields) -> u32 {
        let on = settings.shift_remove("cache") == Some(Value::Bool(true));
        let mut params = section(settings, "cache_params");
        if !on {
            return 0;
        }
        let kind = text(&mut params, "type").unwrap_or_else(|| "local".to_owned());
        if kind.contains("semantic") {
            self.notes.add(
                "litellm_settings.cache_params",
                &kind,
                "matches similar prompts, and the cache here only identical ones, so it's off",
            );
            return 0;
        }
        if text(&mut params, "mode").as_deref() == Some("default_off") {
            self.notes.add(
                "litellm_settings.cache_params.mode",
                "default_off",
                "was left off; turn it on for a key with `cache_ttl_seconds`",
            );
            return 0;
        }
        // LiteLLM's own defaults.
        let usual = if kind == "local" { 600.0 } else { 60.0 };
        let keep = number(&mut params, "ttl")
            .or(number(&mut params, "default_in_redis_ttl"))
            .or(number(&mut params, "default_in_memory_ttl"))
            .unwrap_or(usual);
        self.notes.add(
            "litellm_settings.cache",
            "",
            "became `cache_ttl_seconds` on the converted keys. Each keeps its own answers, in memory. \
             Set it in the dashboard for keys you add later",
        );
        keep.clamp(1.0, 86_400.0) as u32
    }

    fn logging(&mut self, settings: &mut Fields, general: &mut Fields) -> Fields {
        let mut names = BTreeSet::new();
        for field in ["callbacks", "success_callback", "failure_callback"] {
            match settings.shift_remove(field) {
                Some(Value::Array(list)) => {
                    names.extend(list.iter().filter_map(Value::as_str).map(str::to_owned));
                }
                Some(Value::String(name)) => {
                    names.insert(name);
                }
                _ => {}
            }
        }
        if let Some(Value::Array(list)) = general.shift_remove("alerting") {
            names.extend(
                list.iter()
                    .filter_map(Value::as_str)
                    .map(|name| format!("{name} alerts")),
            );
        }
        let mut logging = Fields::new();
        for name in names {
            let (field, value, missing) = match name.as_str() {
                "langfuse" | "langfuse_otel" => {
                    let host = self
                        .value("LANGFUSE_HOST")
                        .or_else(|| self.value("LANGFUSE_BASE_URL"))
                        .unwrap_or_else(|| "https://cloud.langfuse.com".to_owned());
                    let project = self.value("LANGFUSE_PUBLIC_KEY");
                    let value = json!({"url":host,"project":project,
                        "secret_key_env":"LANGFUSE_SECRET_KEY"});
                    let ready = project.and(self.value("LANGFUSE_SECRET_KEY")).is_some();
                    let missing = "LANGFUSE_PUBLIC_KEY and LANGFUSE_SECRET_KEY";
                    ("langfuse", value, (!ready).then_some(missing))
                }
                "datadog" | "datadog_llm_observability" => {
                    let site = self.value("DD_SITE");
                    let value = json!({"site":site.as_deref().unwrap_or("datadoghq.com"),
                        "api_key_env":"DD_API_KEY"});
                    let missing = self.value("DD_API_KEY").is_none().then_some("DD_API_KEY");
                    ("datadog", value, missing)
                }
                "otel" => {
                    let endpoint = self
                        .value("OTEL_EXPORTER_OTLP_ENDPOINT")
                        .or_else(|| self.value("OTEL_ENDPOINT"))
                        .map(|url| url.trim_end_matches('/').replace("/v1/traces", ""))
                        .filter(|url| url.starts_with("http"));
                    let missing = "OTEL_EXPORTER_OTLP_ENDPOINT, for OTLP over HTTP";
                    let missing = endpoint.is_none().then_some(missing);
                    ("opentelemetry", json!({"endpoint":endpoint}), missing)
                }
                "prometheus" => {
                    self.notes.add(
                        "prometheus",
                        "",
                        "needs the admin key, or a token named in `logging.prometheus.token_env`, \
                         to read /metrics. The metrics have other names",
                    );
                    ("prometheus", json!({}), None)
                }
                "slack alerts" => {
                    let missing = self.value("SLACK_WEBHOOK_URL").is_none();
                    let missing = missing.then_some("SLACK_WEBHOOK_URL");
                    ("slack", json!({"webhook_env":"SLACK_WEBHOOK_URL"}), missing)
                }
                _ => {
                    self.notes.add(
                        "logging and callbacks",
                        &name,
                        "aren't here. Webhooks and OpenTelemetry can feed most other tools",
                    );
                    continue;
                }
            };
            if let Some(missing) = missing {
                self.notes.add(
                    &name,
                    "",
                    format!("was left out, because it needs {missing}. Set it and import again"),
                );
                continue;
            }
            logging.insert(field.to_owned(), value);
        }
        if logging.contains_key("langfuse") || logging.contains_key("datadog") {
            self.notes.add(
                "prompts and answers",
                "",
                "aren't sent to logging tools unless you set `logging.content` to true",
            );
        }
        logging
    }

    /// Sign-in for the dashboard, which LiteLLM sets up with variables.
    fn sign_in(&mut self, general: &mut Fields) -> Option<Value> {
        let ways = [
            ("GOOGLE", "Google"),
            ("MICROSOFT", "Microsoft"),
            ("GENERIC", "Single sign-on"),
        ];
        let (prefix, title) = ways
            .into_iter()
            .find(|(prefix, _)| self.value(&format!("{prefix}_CLIENT_ID")).is_some())?;
        let issuer = match prefix {
            "GOOGLE" => Some("https://accounts.google.com".to_owned()),
            "MICROSOFT" => self
                .value("MICROSOFT_TENANT")
                .map(|tenant| format!("https://login.microsoftonline.com/{tenant}/v2.0")),
            _ => None,
        };
        let address = self.value("PROXY_BASE_URL");
        let secret = format!("{prefix}_CLIENT_SECRET");
        let ready = self.value(&secret).is_some();
        let (Some(issuer), Some(address), true) = (issuer, address, ready) else {
            self.notes.add(
                "single sign-on",
                title,
                "wasn't converted; set `sso` in the config with your provider's issuer address",
            );
            return None;
        };
        let mut sso = json!({"name":title,"issuer":issuer,
            "client_id":self.value(&format!("{prefix}_CLIENT_ID")),
            "client_secret_env":secret,"public_url":address.trim_end_matches('/')});
        let domains = self.value("ALLOWED_EMAIL_DOMAINS").unwrap_or_default();
        let mut domains: Vec<String> = domains
            .split(',')
            .map(|domain| domain.trim().to_owned())
            .filter(|domain| !domain.is_empty())
            .collect();
        if let Some(Value::Array(more)) = general.shift_remove("allowed_email_domains") {
            domains.extend(more.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        if domains.is_empty() {
            self.notes.add(
                "single sign-on",
                title,
                "lets in only the users you add, until you set `sso.allowed_domains`",
            );
        } else {
            sso["allowed_domains"] = json!(domains);
        }
        self.notes.add(
            "single sign-on address",
            title,
            "is /admin/callback here; add it to the redirect addresses at your provider",
        );
        Some(sso)
    }

    fn convert(mut self, mut file: Fields, monthly: i64) -> Result<(Converted, Notes)> {
        for (name, value) in section(&mut file, "environment_variables") {
            let value = match value {
                Value::String(value) => value,
                Value::Null => continue,
                other => other.to_string(),
            };
            if !value.starts_with("os.environ/") && !value.is_empty() {
                self.secrets.insert(name, value);
            }
        }
        let list = file
            .shift_remove("model_list")
            .context("this file has no model_list")?;
        self.models(list)?;
        let mut settings = section(&mut file, "litellm_settings");
        let mut router = section(&mut file, "router_settings");
        let mut general = section(&mut file, "general_settings");
        ensure!(
            self.unset.is_empty(),
            "the config reads {}. Set what LiteLLM has there, and run this again",
            self.unset.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        ensure!(!self.routes.is_empty(), "no model could be converted");

        for (name, members) in &self.groups {
            if members.len() > 1 {
                let routes: BTreeMap<_, _> = members.iter().cloned().collect();
                self.pools.insert(name.clone(), json!({"routes":routes}));
            }
        }
        let retries = number(&mut router, "num_retries").or(number(&mut settings, "num_retries"));
        let cooldown = number(&mut router, "cooldown_time");
        let timeout = number(&mut router, "timeout").or(number(&mut settings, "request_timeout"));
        for route in self.routes.values_mut() {
            if let (Some(retries), true) = (retries, route["retries"].is_null()) {
                route["retries"] = json!((retries.max(0.0) as u64).min(5));
            }
            if let (Some(timeout), true) = (timeout, route["timeout_seconds"].is_null()) {
                route["timeout_seconds"] = json!(seconds(timeout));
            }
            if let Some(cooldown) = cooldown {
                route["cooldown_seconds"] = json!(cooldown.max(0.0).ceil() as u64);
            }
        }
        let mut lists = Vec::new();
        let mut defaults = None;
        for section in [&mut router, &mut settings] {
            lists.extend(section.shift_remove("fallbacks"));
            defaults = defaults.or(section.shift_remove("default_fallbacks"));
        }
        for section in [&mut router, &mut settings] {
            let Some(list) = section.shift_remove("context_window_fallbacks") else {
                continue;
            };
            if list.as_array().is_some_and(|list| !list.is_empty()) {
                self.notes.add(
                    "context_window_fallbacks",
                    "",
                    "joined the other fallbacks, which serve both when a model fails and when a \
                     prompt is too long for it",
                );
            }
            lists.push(list);
        }
        self.fallbacks(lists, defaults);
        if let Some(Value::Object(aliases)) = router.shift_remove("model_group_alias") {
            for (alias, target) in aliases {
                let target = target
                    .as_str()
                    .or(target["model"].as_str())
                    .unwrap_or_default();
                if self.groups.contains_key(target) && !self.groups.contains_key(&alias) {
                    let pool = self.pool(target).clone();
                    self.pools.insert(alias.clone(), pool);
                    self.groups.insert(alias, self.groups[target].clone());
                } else {
                    self.notes.add(
                        "router_settings.model_group_alias",
                        &alias,
                        "names no known model",
                    );
                }
            }
        }
        if let Some(strategy) = text(&mut router, "routing_strategy") {
            if strategy != "simple-shuffle" {
                self.notes.add(
                    "router_settings.routing_strategy",
                    &strategy,
                    "became weighted choice",
                );
            }
        }

        let mut limits = Limits::default();
        if let Some(budget) = number(&mut settings, "max_budget").filter(|budget| *budget > 0.0) {
            let duration = text(&mut settings, "budget_duration");
            if let Some(period) = put_budget(&mut limits, budget, duration.as_deref()) {
                self.notes.add(
                    "litellm_settings.budget_duration",
                    duration.as_deref().unwrap_or_default(),
                    format!("became a budget for {period}"),
                );
            }
        }
        let own_budget = limits.any();
        if !own_budget {
            limits.monthly_budget_micros = Some(monthly);
        }
        limits.parallel_requests =
            whole(&mut general, "global_max_parallel_requests").map(|most| most as u32);
        let mut config = json!({"listen":"127.0.0.1:4000"});
        let cache_seconds = self.cache(&mut settings);
        let logging = self.logging(&mut settings, &mut general);
        if !logging.is_empty() {
            config["logging"] = Value::Object(logging);
        }
        if let Some(sso) = self.sign_in(&mut general) {
            config["sso"] = sso;
        }
        if let Some(key) = text(&mut general, "master_key") {
            let variable = self.key_variable(Some(key), "LITELLM_MASTER_KEY");
            let mut app = App {
                key_env: Some(variable),
                allowed_routes: vec!["*".to_owned()],
                cache_ttl_seconds: cache_seconds,
                ..App::default()
            };
            app.set_limits(&limits);
            config["apps"] = json!({"master":app});
        }
        self.secrets
            .insert("RELAYORB_ADMIN_KEY".to_owned(), super::keys::generate());
        config["admin_key_env"] = json!("RELAYORB_ADMIN_KEY");
        config["routes"] = json!(self.routes);
        if !self.pools.is_empty() {
            config["pools"] = json!(self.pools);
        }
        let has_database = general.contains_key("database_url")
            || env::var("DATABASE_URL").is_ok_and(|url| url.starts_with("postgres"));
        self.notes.leftovers("general_settings", &general);
        self.notes.leftovers("litellm_settings", &settings);
        self.notes.leftovers("router_settings", &router);
        for (name, value) in &file {
            if !value.is_null() {
                self.notes.add(name, "", "has no equivalent here");
            }
        }
        Ok((
            Converted {
                config,
                secrets: self.secrets,
                limits,
                access: self.access,
                names: self.groups.into_keys().collect(),
                has_database,
                cache_seconds,
            },
            self.notes,
        ))
    }
}

/// Reads the file and those it includes.
fn read_yaml(path: &Path) -> Result<Fields> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut value: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&text).with_context(|| format!("read {}", path.display()))?;
    value.apply_merge()?;
    let Value::Object(mut fields) = serde_json::to_value(value)? else {
        bail!("{} isn't a LiteLLM config", path.display());
    };
    if let Some(Value::Array(files)) = fields.shift_remove("include") {
        for file in files.iter().filter_map(Value::as_str) {
            for (name, value) in read_yaml(&path.with_file_name(file))? {
                match (fields.get_mut(&name), value) {
                    (Some(Value::Array(all)), Value::Array(more)) => all.extend(more),
                    (_, value) => {
                        fields.insert(name, value);
                    }
                }
            }
        }
    }
    Ok(fields)
}

/// Rows of LiteLLM's tables as JSON, whatever columns its version has.
struct Tables {
    keys: Vec<Fields>,
    teams: Vec<Fields>,
    users: Vec<Fields>,
    budgets: BTreeMap<String, Fields>,
    models: Vec<Fields>,
    member_budgets: usize,
    organizations: usize,
}

fn read_tables(url: String) -> Result<Tables> {
    ensure!(
        url.starts_with("postgres://") || url.starts_with("postgresql://"),
        "--database needs an address like postgresql://user:password@host:5432/litellm"
    );
    // A PostgreSQL connection has a runtime of its own, which can't start inside another.
    std::thread::spawn(move || {
        let mut db = Db::open(Path::new(&url)).context("open LiteLLM's database")?;
        db.snapshot(|db| {
            let mut rows = |table: &str, filter: &str| -> Result<Vec<Fields>> {
                let sql = format!("SELECT row_to_json(t)::text FROM \"{table}\" t {filter}");
                db.query(&sql, args![])
                    .context("read LiteLLM's tables")?
                    .iter()
                    .map(|row| Ok(serde_json::from_str(&row.get::<String>(0)?)?))
                    .collect()
            };
            Ok(Tables {
                keys: rows("LiteLLM_VerificationToken", "ORDER BY created_at")?,
                teams: rows("LiteLLM_TeamTable", "ORDER BY created_at")?,
                users: rows("LiteLLM_UserTable", "ORDER BY user_id")?,
                budgets: rows("LiteLLM_BudgetTable", "")?
                    .into_iter()
                    .filter_map(|mut row| Some((text(&mut row, "budget_id")?, row)))
                    .collect(),
                models: rows("LiteLLM_ProxyModelTable", "")?,
                member_budgets: rows("LiteLLM_TeamMembership", "WHERE budget_id IS NOT NULL")?
                    .len(),
                organizations: rows("LiteLLM_OrganizationTable", "")?.len(),
            })
        })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("could not read LiteLLM's database"))?
}

/// Everything the ledger gains.
#[derive(Default)]
struct People {
    keys: Vec<ImportedKey>,
    teams: Vec<(String, Team, i64)>,
    users: Vec<(String, User, i64)>,
    /// Keys that no longer work in LiteLLM.
    stopped: Vec<[u8; 32]>,
}

struct ImportedKey {
    name: String,
    digest: [u8; 32],
    app: App,
    expires_ms: Option<i64>,
    spent: i64,
    /// It's in the ledger already with other settings, which stay.
    keep: bool,
}

struct PeopleConverter<'a> {
    converted: &'a Converted,
    budgets: &'a BTreeMap<String, Fields>,
    notes: &'a mut Notes,
}

impl PeopleConverter<'_> {
    fn limits(&mut self, row: &mut Fields, place: &str) -> Limits {
        // A shared budget fills in what the row doesn't say.
        if let Some(shared) = text(row, "budget_id").and_then(|id| self.budgets.get(&id)) {
            for (name, value) in shared {
                if row.get(name).is_none_or(Value::is_null) {
                    row.insert(name.clone(), value.clone());
                }
            }
        }
        let mut limits = Limits {
            requests_per_minute: whole(row, "rpm_limit")
                .map(|most| most.min(u32::MAX.into()) as u32),
            tokens_per_minute: whole(row, "tpm_limit"),
            parallel_requests: whole(row, "max_parallel_requests")
                .map(|most| most.min(u32::MAX.into()) as u32),
            ..Limits::default()
        };
        let duration = text(row, "budget_duration");
        if let Some(budget) = number(row, "max_budget") {
            let period = put_budget(&mut limits, budget.max(0.000_001), duration.as_deref());
            if let Some(period) = period {
                self.notes.add(
                    &format!("budget_duration {}", duration.unwrap_or_default()),
                    place,
                    format!("starts again {period}"),
                );
            }
        }
        // These only describe the row, or are read elsewhere.
        const PLAIN: [&str; 38] = [
            "admins",
            "agent_id",
            "auto_rotate",
            "blocked",
            "budget_id",
            "budget_reset_at",
            "config",
            "created_at",
            "created_by",
            "default_team_member_models",
            "key_id",
            "key_name",
            "key_rotation_at",
            "key_type",
            "last_active",
            "last_breach_check_at",
            "last_rotation_at",
            "members",
            "members_with_roles",
            "metadata",
            "model_id",
            "model_spend",
            "models",
            "organization_id",
            "password",
            "rotation_count",
            "rotation_interval",
            "settings_updated_at",
            "soft_budget_cooldown",
            "spend",
            "sso_user_id",
            "team_id",
            "teams",
            "total_spend",
            "updated_at",
            "updated_by",
            "user_alias",
            "user_id",
        ];
        let is_set = |value: &Value| match value {
            Value::Null | Value::Bool(false) => false,
            Value::Object(fields) => !fields.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Number(number) => number.as_f64() != Some(0.0),
            Value::String(text) => !text.is_empty(),
            Value::Bool(true) => true,
        };
        let known = ["expires", "token", "user_email", "user_role", "project_id"];
        let left = row
            .iter()
            .filter(|(name, _)| !PLAIN.contains(&name.as_str()) && !known.contains(&name.as_str()));
        let within = row.get("metadata").and_then(Value::as_object);
        let within = within.into_iter().flatten().filter(|(name, _)| {
            [
                "limit",
                "budget",
                "guardrail",
                "tags",
                "allowed",
                "rpm",
                "tpm",
            ]
            .iter()
            .any(|part| name.contains(part))
        });
        for (field, _) in left.chain(within).filter(|(_, value)| is_set(value)) {
            self.notes.add(field, place, "isn't enforced here");
        }
        limits
    }

    /// Whether LiteLLM lets this row send nothing at all.
    fn is_stopped(row: &Fields) -> bool {
        ["rpm_limit", "tpm_limit", "max_parallel_requests"]
            .iter()
            .any(|name| row.get(*name).and_then(Value::as_f64) == Some(0.0))
    }

    /// Whether a key may call models. LiteLLM can limit keys to other parts of its API.
    fn calls_models(row: &Fields) -> bool {
        let routes = row.get("allowed_routes").and_then(Value::as_array);
        routes.is_none_or(|routes| {
            routes.is_empty()
                || routes.iter().filter_map(Value::as_str).any(|route| {
                    route == "llm_api_routes" || route == "openai_routes" || {
                        route.starts_with('/') && !route.contains("info")
                    }
                })
        })
    }

    /// The names in `models`, which LiteLLM also uses for groups and for everything.
    fn routes(&mut self, row: &mut Fields, place: &str) -> Vec<String> {
        let Some(Value::Array(models)) = row.shift_remove("models") else {
            return Vec::new();
        };
        let mut routes = BTreeSet::new();
        for model in models.iter().filter_map(Value::as_str) {
            if matches!(model, "all-proxy-models" | "all-team-models" | "*") {
                return Vec::new();
            }
            if let Some(members) = self.converted.access.get(model) {
                routes.extend(members.iter().cloned());
            } else if model.ends_with('*')
                || self.converted.names.contains(model)
                || includes(
                    &self.converted.names.iter().cloned().collect::<Vec<_>>(),
                    model,
                )
            {
                routes.insert(model.to_owned());
            } else if model != "no-default-models" {
                self.notes
                    .add("models that no longer exist", place, "were left out");
            }
        }
        if routes.is_empty() && !models.is_empty() {
            // Nothing it may use exists, which must not turn into everything.
            routes.insert("nothing*".to_owned());
        }
        routes.into_iter().collect()
    }

    fn run(&mut self, tables: Tables) -> People {
        let mut people = People::default();
        let (mut key_names, mut team_names) = (BTreeSet::new(), BTreeSet::new());
        key_names.insert("master".to_owned());
        let (mut teams, mut users) = (BTreeMap::new(), BTreeMap::new());
        let mut roles: Vec<(String, String, TeamRole)> = Vec::new();
        let mut closed = BTreeSet::new();
        for mut row in tables.teams {
            let Some(id) = text(&mut row, "team_id") else {
                continue;
            };
            let alias = text(&mut row, "team_alias").unwrap_or_else(|| id.clone());
            let name = unused(simple_name(&alias), &mut team_names);
            if row.get("blocked") == Some(&Value::Bool(true)) || Self::is_stopped(&row) {
                closed.insert(id);
                self.notes
                    .add("blocked teams", &name, "were left out with their keys");
                continue;
            }
            let team = Team {
                limits: self.limits(&mut row, &format!("team {name}")),
                allowed_routes: self.routes(&mut row, &format!("team {name}")),
            };
            for member in row
                .get("members_with_roles")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(user) = member["user_id"].as_str() {
                    let role = if member["role"] == "admin" {
                        TeamRole::Lead
                    } else {
                        TeamRole::Member
                    };
                    roles.push((user.to_owned(), name.clone(), role));
                }
            }
            let spent = micros(number(&mut row, "spend").unwrap_or_default());
            teams.insert(id, name.clone());
            people.teams.push((name, team, spent));
        }
        let mut user_names = BTreeSet::new();
        for mut row in tables.users {
            let Some(id) = text(&mut row, "user_id") else {
                continue;
            };
            // Every proxy has this one for its master key.
            if id == "default_user_id" {
                continue;
            }
            let name = text(&mut row, "user_email").unwrap_or_else(|| id.clone());
            let name = name.to_ascii_lowercase().replace(
                |letter: char| !letter.is_ascii_alphanumeric() && !"-_.+@".contains(letter),
                "-",
            );
            let name = unused(name, &mut user_names);
            let place = format!("user {name}");
            let role = match text(&mut row, "user_role").as_deref() {
                Some("proxy_admin") => Role::Admin,
                Some("proxy_admin_viewer") => Role::Viewer,
                Some("internal_user_viewer") => {
                    self.notes.add(
                        "read-only users",
                        &name,
                        "can make keys here, within their own limits; remove those who shouldn't",
                    );
                    Role::Member
                }
                _ => Role::Member,
            };
            let disabled = Self::is_stopped(&row);
            let user = User {
                role,
                limits: self.limits(&mut row, &place),
                allowed_routes: self.routes(&mut row, &place),
                teams: roles
                    .iter()
                    .filter(|(user, ..)| *user == id)
                    .map(|(_, team, role)| (team.clone(), *role))
                    .collect(),
                disabled,
            };
            let spent = micros(number(&mut row, "spend").unwrap_or_default());
            users.insert(id, name.clone());
            people.users.push((name, user, spent));
        }
        for mut row in tables.keys {
            let shown = text(&mut row, "key_name").unwrap_or_default();
            let alias = text(&mut row, "key_alias")
                .unwrap_or_else(|| format!("key-{}", shown.rsplit('.').next().unwrap_or_default()));
            // LiteLLM keeps the dashboard's own sessions among the keys.
            if row.get("team_id").and_then(Value::as_str) == Some("litellm-dashboard") {
                continue;
            }
            let name = unused(simple_name(&alias), &mut key_names);
            let digest = text(&mut row, "token")
                .and_then(|token| hex::decode(token).ok())
                .and_then(|bytes| bytes.try_into().ok());
            let Some(digest) = digest else {
                self.notes
                    .add("keys in an unknown format", &name, "were left out");
                continue;
            };
            let expires_ms = text(&mut row, "expires").and_then(|expires| epoch_ms(&expires));
            let team = text(&mut row, "team_id");
            let blocked = row.get("blocked") == Some(&Value::Bool(true))
                || expires_ms.is_some_and(|expires| expires <= now_ms())
                || team.as_ref().is_some_and(|team| closed.contains(team))
                || Self::is_stopped(&row)
                || !Self::calls_models(&row);
            if blocked {
                people.stopped.push(digest);
                self.notes
                    .add("keys that may not call models", &name, "were left out");
                continue;
            }
            let place = format!("key {name}");
            let limits = self.limits(&mut row, &place);
            let mut app = App {
                allowed_routes: self.routes(&mut row, &place),
                team: team.and_then(|team| teams.get(&team).cloned()),
                user: text(&mut row, "user_id").and_then(|user| users.get(&user).cloned()),
                cache_ttl_seconds: self.converted.cache_seconds,
                ..App::default()
            };
            if app.allowed_routes.is_empty() {
                app.allowed_routes.push("*".to_owned());
            }
            app.set_limits(&limits);
            // A key can only be in a team that its user is in.
            if let (Some(team), Some(user)) = (&app.team, &app.user) {
                if let Some((_, user, _)) = people.users.iter_mut().find(|(name, ..)| name == user)
                {
                    user.teams.entry(team.clone()).or_insert(TeamRole::Member);
                }
            }
            people.keys.push(ImportedKey {
                name,
                digest,
                app,
                expires_ms,
                spent: micros(number(&mut row, "spend").unwrap_or_default()),
                keep: false,
            });
        }
        if tables.member_budgets > 0 {
            self.notes.add(
                "budgets of members within a team",
                "",
                format!(
                    "{} aren't enforced here; give those people's keys a budget",
                    tables.member_budgets
                ),
            );
        }
        if tables.organizations > 0 {
            self.notes.add(
                "organizations",
                "",
                format!(
                    "{} have no equivalent; their teams were kept",
                    tables.organizations
                ),
            );
        }
        if !tables.models.is_empty() {
            let names: Vec<_> = tables
                .models
                .into_iter()
                .filter_map(|mut row| text(&mut row, "model_name"))
                .collect();
            self.notes.add(
                "models added in LiteLLM's dashboard",
                &names.join(", "),
                "are encrypted there; add routes for them by hand",
            );
        }
        people
    }
}

/// Reads PostgreSQL's `2027-01-31T12:00:00[.123]`, which LiteLLM stores in UTC.
fn epoch_ms(time: &str) -> Option<i64> {
    let (date, clock) = time.split_once(['T', ' '])?;
    let mut parts = clock
        .get(..8)?
        .split(':')
        .map(|part| part.parse::<i64>().ok());
    let seconds = parts.next()?? * 3_600 + parts.next()?? * 60 + parts.next()??;
    Some((super::prices::day_number(date)? * 86_400 + seconds) * 1_000)
}

const CARRIED: &str = "imported";

/// Counts earlier spending in the current period, as LiteLLM did.
fn carry(
    db: &mut Db,
    id: &str,
    app: &str,
    team: Option<&String>,
    user: Option<&String>,
    spent: i64,
) -> Result<()> {
    if spent > 0 {
        db.execute(
        "INSERT INTO gateway_requests (id, started_ms, app, team, member, provider, model, outcome)
         VALUES (?1,?2,?3,?4,?5,'litellm','before the switch',?6) ON CONFLICT (id) DO NOTHING",
        args![id, now_ms(), app, team, user, CARRIED],
    )?;
    }
    db.execute(
        "UPDATE gateway_requests SET cost_micros=?2 WHERE id=?1",
        args![id, spent],
    )?;
    Ok(())
}

/// Fits an import into a ledger that is already in use. Without `replace`, nothing that is there
/// changes, and it returns the teams and users that are there with other settings.
fn fit(
    ledger: &Ledger,
    people: &mut People,
    limits: &mut Option<Limits>,
    replace: bool,
    notes: &mut Notes,
) -> Result<Vec<String>> {
    /// A key that the ledger has.
    struct Existing {
        name: String,
        settings: (String, Option<i64>),
        works: bool,
    }
    let keys: BTreeMap<[u8; 32], Existing> = ledger.read(|db: &mut Db| {
        db.query(
            "SELECT digest, name, settings, expires_ms, revoked_ms FROM gateway_keys",
            args![],
        )?
        .iter()
        .map(|row| {
            let digest: Vec<u8> = row.get(0)?;
            let key = Existing {
                name: row.get(1)?,
                settings: (row.get(2)?, row.get(3)?),
                works: row.get::<Option<i64>>(4)?.is_none(),
            };
            Ok((digest.try_into().ok().context("a damaged key")?, key))
        })
        .collect()
    })?;
    let mut taken: BTreeSet<String> = keys.values().map(|key| key.name.clone()).collect();
    taken.extend(people.keys.iter().map(|key| key.name.clone()));
    for key in &mut people.keys {
        if let Some(existing) = keys.get(&key.digest) {
            key.name.clone_from(&existing.name);
            let now = (serde_json::to_string(&key.app)?, key.expires_ms);
            if !replace && existing.settings != now {
                key.keep = true;
                notes.add(
                    "keys that are here already with other limits",
                    &existing.name,
                    "stay as they are here; --replace gives them LiteLLM's",
                );
            }
        } else if keys.values().any(|other| other.name == key.name) {
            let name = unused(key.name.clone(), &mut taken);
            let note = format!("exists here already, so LiteLLM's became {name}");
            notes.add("a key's name", &key.name, note);
            key.name = name;
        }
    }
    // Deleted there since an earlier import. They may also come from another LiteLLM.
    let known = |digest: &[u8; 32]| {
        people.keys.iter().any(|key| key.digest == *digest) || people.stopped.contains(digest)
    };
    let earlier: Vec<Value> = ledger.read(|db: &mut Db| {
        db.query(
            "SELECT detail FROM gateway_audit WHERE action='import'",
            args![],
        )?
        .iter()
        .map(|row| Ok(serde_json::from_str(&row.get::<String>(0)?)?))
        .collect()
    })?;
    for (_, Existing { name, .. }) in keys.iter().filter(|(digest, _)| !known(digest)) {
        if earlier.iter().any(|import| {
            let names = import["names"].as_array();
            names.is_some_and(|names| names.iter().any(|other| other == name))
        }) {
            notes.add(
                "keys from an earlier import that aren't in LiteLLM any more",
                name,
                "still work here; end one with `relayorb gateway key revoke NAME`",
            );
        }
    }
    let stopped = people.stopped.iter().filter_map(|digest| keys.get(digest));
    for key in stopped.filter(|key| key.works) {
        let note = if replace {
            "are revoked here too"
        } else {
            "still work here; --replace revokes them too"
        };
        notes.add("keys that LiteLLM stopped", &key.name, note);
    }
    if replace {
        return Ok(Vec::new());
    }
    people.stopped.clear();
    let here: BTreeMap<(String, String), String> = ledger.read(|db: &mut Db| {
        db.query("SELECT kind, name, settings FROM gateway_groups", args![])?
            .iter()
            .map(|row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))
            .collect()
    })?;
    let differs = |kind: &str, name: &str, settings: String| {
        here.get(&(kind.to_owned(), name.to_owned()))
            .is_some_and(|now| *now != settings)
    };
    let mut clashes = Vec::new();
    for (name, team, _) in &people.teams {
        if differs("team", name, serde_json::to_string(team)?) {
            clashes.push(format!("team {name}"));
        }
    }
    for (name, user, _) in &people.users {
        if differs("user", name, serde_json::to_string(user)?) {
            clashes.push(format!("user {name}"));
        }
    }
    if here.contains_key(&("all".to_owned(), String::new())) {
        *limits = None;
        notes.add(
            "limits on the whole gateway",
            "",
            "stay as they were here; --replace changes them",
        );
    }
    Ok(clashes)
}

fn refuse_clashes(clashes: &[String]) -> Result<()> {
    ensure!(
        clashes.is_empty(),
        "this ledger already has {}. Nothing was changed. --replace gives them LiteLLM's settings, \
         and --db names another ledger",
        clashes.join(", ")
    );
    Ok(())
}

fn save(ledger: &Ledger, people: People, limits: Option<Limits>) -> Result<()> {
    ledger.write(move |db| {
        let now = now_ms();
        for digest in &people.stopped {
            db.execute(
                "UPDATE gateway_keys SET revoked_ms=?2 WHERE digest=?1 AND revoked_ms IS NULL",
                args![digest, now],
            )?;
        }
        let mut put = |kind: &str, name: &str, settings: String| {
            db.execute(
                "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,?4)
                 ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings, removed_ms=NULL",
                args![kind, name, settings, now],
            )
        };
        if let Some(limits) = limits {
            put("all", "", serde_json::to_string(&Whole { limits })?)?;
        }
        for (name, team, _) in &people.teams {
            put("team", name, serde_json::to_string(team)?)?;
        }
        for (name, user, _) in &people.users {
            put("user", name, serde_json::to_string(user)?)?;
        }
        let mut in_teams: BTreeMap<&String, i64> = BTreeMap::new();
        let mut in_users: BTreeMap<&String, i64> = BTreeMap::new();
        for key in &people.keys {
            if !key.keep {
                db.execute(
                    "INSERT INTO gateway_keys (name, digest, settings, created_ms, expires_ms, granted)
                     VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT (digest) DO UPDATE
                     SET settings=excluded.settings, granted=excluded.granted, expires_ms=excluded.expires_ms",
                    args![&key.name, &key.digest, serde_json::to_string(&key.app)?, now, key.expires_ms,
                        super::keys::grant(Some(key.app.limits()))?],
                )
                .with_context(|| format!("another key is already named {}", key.name))?;
            }
            let id = format!("litellm-key-{}", hex::encode(&key.digest[..8]));
            carry(db, &id, &key.name, key.app.team.as_ref(), key.app.user.as_ref(), key.spent)?;
            if let Some(team) = &key.app.team {
                *in_teams.entry(team).or_default() += key.spent;
            }
            if let Some(user) = &key.app.user {
                *in_users.entry(user).or_default() += key.spent;
            }
        }
        // Keys that are gone left spending with their team and user.
        for (name, _, spent) in &people.teams {
            let rest = (spent - in_teams.get(name).copied().unwrap_or_default()).max(0);
            carry(db, &format!("litellm-team-{name}"), "(earlier keys)", Some(name), None, rest)?;
        }
        for (name, _, spent) in &people.users {
            let rest = (spent - in_users.get(name).copied().unwrap_or_default()).max(0);
            carry(db, &format!("litellm-user-{name}"), "(earlier keys)", None, Some(name), rest)?;
        }
        let detail = json!({"keys":people.keys.len(),"teams":people.teams.len(),"users":people.users.len(),
            "names":people.keys.iter().map(|key| &key.name).collect::<Vec<_>>()});
        record(db, TERMINAL.name(), "import", "litellm", &detail)
    })
}

fn write_file(path: &Path, text: &str, replace: bool, private: bool) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options
        .write(true)
        .create(true)
        .truncate(true)
        .create_new(!replace);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options
        .open(path)
        .with_context(|| format!("write {}; --replace overwrites it", path.display()))?;
    // The mode above only counts for a new file.
    #[cfg(unix)]
    if private {
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    }
    Ok(file.write_all(text.as_bytes())?)
}

/// Takes out models and groups that the gateway would refuse to start with.
fn leave_out_broken(config: &mut Config, notes: &mut Notes) {
    loop {
        let broken = config
            .routes
            .keys()
            .chain(config.pools.keys())
            .find_map(|name| Some((name.clone(), config.check(name).err()?)));
        let Some((name, err)) = broken else {
            return;
        };
        notes.add(&name, "", format!("was left out: {err:#}"));
        config.routes.remove(&name);
        config.pools.remove(&name);
        for route in config.routes.values_mut() {
            route.fallbacks.retain(|other| *other != name);
        }
        for pool in config.pools.values_mut() {
            pool.routes.remove(&name);
            pool.fallbacks.retain(|other| *other != name);
        }
        for app in config.apps.values_mut() {
            app.allowed_routes.retain(|other| *other != name);
        }
    }
}

pub fn run(import: Import, db: &Path) -> Result<()> {
    let file = read_yaml(&import.file)?;
    let list = List::shipped();
    let converter = Converter::new(&list);
    let (converted, mut notes) = converter.convert(file, import.monthly_usd)?;
    let mut config: Config = serde_json::from_value(converted.config.clone())?;
    leave_out_broken(&mut config, &mut notes);
    config.validate()?;
    for (name, settings) in &live::expand(config.clone(), &list).0.routes {
        if let Err(err) = list.resolve(settings, super::prices::today()) {
            let reason = format!(
                "{err:#}. Until then its requests go to its fallbacks, if it has any, or are refused"
            );
            notes.add(&format!("{name} isn't used yet"), "", reason);
        }
    }
    let mut people = match import.database {
        Some(url) => {
            let tables = read_tables(url)?;
            let budgets = tables.budgets.clone();
            let mut converter = PeopleConverter {
                converted: &converted,
                budgets: &budgets,
                notes: &mut notes,
            };
            converter.run(tables)
        }
        None => People::default(),
    };
    let secrets_path = import.out.with_extension("env");
    let counts = (people.keys.len(), people.teams.len(), people.users.len());
    if !import.dry_run {
        for path in [&import.out, &secrets_path] {
            ensure!(
                import.replace || !path.exists(),
                "{} exists. Nothing was changed. --replace overwrites it, and --out names another \
                 file",
                path.display()
            );
        }
        let ledger = Ledger::open(db)?;
        let mut limits = Some(converted.limits.clone());
        let clashes = fit(
            &ledger,
            &mut people,
            &mut limits,
            import.replace,
            &mut notes,
        )?;
        refuse_clashes(&clashes)?;
        save(&ledger, people, limits)?;
        let text = serde_json::to_string_pretty(&config)? + "\n";
        write_file(&import.out, &text, import.replace, false)?;
        let secrets: String = converted
            .secrets
            .iter()
            .map(|(name, value)| format!("{name}={value}\n"))
            .collect();
        write_file(&secrets_path, &secrets, import.replace, true)?;
    } else if postgres_url(db).is_some() {
        eprintln!("A dry run doesn't look at what RelayOrb's PostgreSQL database already has.");
    } else if db.exists() {
        let mut limits = Some(converted.limits.clone());
        let ledger = Ledger::open(db)?;
        for clash in fit(
            &ledger,
            &mut people,
            &mut limits,
            import.replace,
            &mut notes,
        )? {
            notes.add(
                "teams and users that are here already with other settings",
                &clash,
                "stop the import; --replace gives them LiteLLM's",
            );
        }
    }
    let count = |number, thing| format!("{number} {thing}{}", if number == 1 { "" } else { "s" });
    let verb = if import.dry_run {
        "Would write"
    } else {
        "Wrote"
    };
    eprintln!(
        "{verb} {} with {} and {}",
        import.out.display(),
        count(config.routes.len(), "route"),
        count(config.pools.len(), "pool")
    );
    eprintln!(
        "{verb} {} with {}. Keep it private",
        secrets_path.display(),
        count(converted.secrets.len(), "secret")
    );
    if counts != (0, 0, 0) {
        let verb = if import.dry_run {
            "Would bring"
        } else {
            "Brought"
        };
        eprintln!(
            "{verb} {}, {} and {} with their spending. Clients keep their keys",
            count(counts.0, "key"),
            count(counts.1, "team"),
            count(counts.2, "user")
        );
    } else if converted.has_database {
        eprintln!("To bring keys, teams, users and spending too, add --database \"$DATABASE_URL\"");
    }
    if let Some(monthly) = converted.limits.monthly_budget_micros {
        eprintln!(
            "Everything together may spend {} a month. Change it with `relayorb gateway limits \
             --monthly-usd 500`",
            short_usd(monthly)
        );
        if config.apps.contains_key("master") {
            eprintln!(
                "The master key has the same budget of its own, `monthly_budget_micros` in {}",
                import.out.display()
            );
        }
    }
    notes.show();
    if !import.dry_run {
        eprintln!("\nStart it with:\n  relayorb gateway serve --config {}\nIt listens on port 4000, as LiteLLM does. The dashboard is at http://127.0.0.1:4000/admin, with the RELAYORB_ADMIN_KEY in {}.", import.out.display(), secrets_path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::ledger::{test_path, Scope};

    fn convert(yaml: &str) -> (Converted, Notes, Config) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, yaml).unwrap();
        let list = List::shipped();
        let (converted, notes) = Converter::new(&list)
            .convert(read_yaml(&path).unwrap(), 100_000_000)
            .unwrap();
        let config: Config = serde_json::from_value(converted.config.clone()).unwrap();
        config.validate().unwrap();
        (converted, notes, config)
    }

    #[test]
    fn a_small_config_keeps_its_names_and_its_master_key() {
        let (converted, notes, config) = convert(include_str!("../../tests/litellm/small.yaml"));
        let names: Vec<_> = config.routes.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["claude-sonnet-5-6", "gpt-6-luna", "local-llama", "openai/*"]
        );
        let local = &config.routes["local-llama"];
        assert_eq!(local.base_url.as_deref(), Some("http://localhost:11434/v1"));
        assert_eq!((&local.key_env, local.retries), (&None, 3));
        let master = config.apps["master"].key_env.as_ref().unwrap();
        assert_eq!(converted.secrets[master], "sk-1234");
        assert_eq!(converted.limits.monthly_budget_micros, Some(100_000_000));
        assert_eq!(local.timeout_seconds, Some(600));
        assert!(notes.not_needed.contains("drop_params"));
    }

    #[test]
    fn balancing_fallbacks_aliases_and_budgets_convert() {
        let (converted, notes, config) = convert(include_str!("../../tests/litellm/balanced.yaml"));
        for name in ["chat", "gpt-4"] {
            let pool = &config.pools[name];
            let weights: Vec<_> = pool.routes.values().copied().collect();
            assert_eq!(weights, [6000, 2000]);
            assert_eq!(pool.fallbacks, ["backup"]);
        }
        let azure = &config.routes["chat-2"];
        assert_eq!(azure.price_as.as_deref(), Some("gpt-6-luna"));
        assert_eq!((azure.retries, azure.cooldown_seconds), (2, 45));
        // The merge key brought the model along.
        assert_eq!(config.routes["cheap-1"].model, "gpt-6-luna");
        assert_eq!(converted.limits.monthly_budget_micros, Some(500_000_000));
        assert_eq!(converted.access["everyone"], ["cheap"]);
        assert!(converted.has_database);
        for setting in [
            "context_window_fallbacks",
            "litellm_params.temperature",
            "router_settings.routing_strategy",
        ] {
            assert!(notes.open.contains_key(setting), "{setting}");
        }
    }

    #[test]
    fn keys_leave_the_config_and_unknown_things_are_listed() {
        let (converted, notes, config) = convert(include_str!("../../tests/litellm/platform.yaml"));
        assert_eq!(config.pools["claude"].routes.values().sum::<u32>(), 4);
        assert_eq!(config.pools["claude"].fallbacks, ["claude-direct-1"]);
        assert!(!converted.config.to_string().contains("sk-ant"));
        let key = |route: &str| {
            let variable = config.routes[route].key_env.as_ref().unwrap();
            converted.secrets[variable].as_str()
        };
        assert_eq!(key("claude-direct-1"), "sk-ant-first");
        assert_eq!(key("claude-second-account-1"), "sk-ant-second");
        let prices = config.routes["in-house-1"].prices.as_ref().unwrap();
        assert_eq!(prices.input_micros_per_million, 200_000);
        assert_eq!(prices.output_micros_per_million, 600_000);
        assert!(notes.open["provider petals"].1.contains("mystery"));
        assert!(notes.open.contains_key("guardrails"));
        assert!(notes.open.contains_key("logging and callbacks"));
    }

    #[test]
    fn named_providers_logging_the_cache_and_sign_in_convert() {
        let (converted, notes, config) = convert(include_str!("../../tests/litellm/startup.yaml"));
        let route = |name: &str| {
            let route = &config.routes[name];
            (route.provider.name(), route.model.as_str())
        };
        assert_eq!(route("fast-1"), ("groq", "openai/gpt-oss-120b"));
        assert_eq!(route("gemini"), ("gemini", "gemini-3.8-flash"));
        assert_eq!(
            route("together"),
            ("together", "deepseek-ai/DeepSeek-V4.1-Flash")
        );
        assert_eq!(route("hf"), ("huggingface", "openai/gpt-oss-120b:cerebras"));
        assert_eq!(route("nim"), ("openai", "meta/llama-4-maverick"));
        assert_eq!(
            config.routes["nim"].key_env.as_deref(),
            Some("NVIDIA_NIM_API_KEY")
        );
        assert_eq!(
            config.routes["edge"].base_url.as_deref(),
            Some("https://api.cloudflare.com/client/v4/accounts/abc123/ai/v1")
        );
        assert_eq!(config.routes["foundry"].provider.name(), "azure");
        assert_eq!(config.pools["fast"].fallbacks, ["gemini"]);
        assert_eq!(config.apps["master"].cache_ttl_seconds, 300);
        let logging = config.logging.as_ref().unwrap();
        assert!(!logging.content);
        assert_eq!(logging.langfuse.as_ref().unwrap().project, "pk-lf-example");
        assert!(logging.prometheus.is_some() && logging.slack.is_some());
        assert!(logging.datadog.is_none());
        assert!(notes.open["datadog"].0.contains("DD_API_KEY"));
        let sso = config.sso.as_ref().unwrap();
        assert_eq!(sso.issuer, "https://accounts.google.com");
        assert!(sso.allowed_domains.contains("example.com"));
        assert_eq!(
            converted.secrets["GOOGLE_CLIENT_SECRET"],
            "secret-for-google"
        );
        assert!(!converted.config.to_string().contains("secret-for-google"));
    }

    #[test]
    fn a_model_that_cannot_run_here_is_left_out_and_said() {
        let yaml = "model_list:\n\
            - {model_name: good, litellm_params: {model: openai/gpt-4o-mini, api_key: sk-1}}\n\
            - {model_name: inside, litellm_params: {model: hosted_vllm/m, api_base: 'http://vllm:8000/v1', api_key: sk-2}}\n\
            - {model_name: tiers, litellm_params: {model: openai/x, api_base: 'https://h.example/v1', api_key: sk-3}, \
               model_info: {input_cost_per_token: 0.000001, output_cost_per_token: 0.000002, \
               input_cost_per_token_above_200k_tokens: 0.000003, output_cost_per_token_above_200k_tokens: 0.000004, \
               input_cost_per_audio_token: 0.1}}\n\
            - {model_name: vectors, litellm_params: {model: openai/e, api_base: 'https://h.example/v1', api_key: sk-3, input_cost_per_token: 0.000001}}\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, yaml).unwrap();
        let list = List::shipped();
        let (converted, mut notes) = Converter::new(&list)
            .convert(read_yaml(&path).unwrap(), 100_000_000)
            .unwrap();
        let mut config: Config = serde_json::from_value(converted.config).unwrap();
        leave_out_broken(&mut config, &mut notes);
        config.validate().unwrap();
        let lost = "model_list: [{model_name: lost, litellm_params: {model: lm_studio/qwen3}}]";
        fs::write(&path, lost).unwrap();
        let refused = Converter::new(&list).convert(read_yaml(&path).unwrap(), 1);
        let refused = refused.err().unwrap().to_string();
        assert!(refused.contains("LM_STUDIO_API_BASE"), "{refused}");
        let names: Vec<_> = config.routes.keys().map(String::as_str).collect();
        assert_eq!(names, ["good", "tiers", "vectors"]);
        assert!(notes.open["inside"].0.contains("https"));
        let long = config.routes["tiers"].prices.as_ref().unwrap();
        let long = long.long_context.as_ref().unwrap();
        assert_eq!(
            (
                long.above_input_tokens,
                long.input_micros_per_million,
                long.output_micros_per_million
            ),
            (200_000, 3_000_000, 4_000_000)
        );
        assert!(notes.open.contains_key("input_cost_per_audio_token"));
        assert!(!config.routes["vectors"]
            .prices
            .as_ref()
            .unwrap()
            .has_output());
    }

    #[test]
    fn an_import_changes_nothing_that_is_there_unless_asked() {
        let (converted, _, _) = convert(include_str!("../../tests/litellm/small.yaml"));
        let token = |key: &str| hex::encode(super::super::config::digest(key));
        let import = |ledger: &Ledger, keys: Value, team_budget: i64, replace| {
            let mut notes = Notes::default();
            let budgets = BTreeMap::new();
            let tables = Tables {
                teams: rows(
                    json!([{"team_id":"t","team_alias":"growth","max_budget":team_budget}]),
                ),
                users: Vec::new(),
                keys: rows(keys),
                budgets: BTreeMap::new(),
                models: Vec::new(),
                member_budgets: 0,
                organizations: 0,
            };
            let mut people = PeopleConverter {
                converted: &converted,
                budgets: &budgets,
                notes: &mut notes,
            }
            .run(tables);
            let mut limits = Some(converted.limits.clone());
            let clashes = fit(ledger, &mut people, &mut limits, replace, &mut notes)?;
            refuse_clashes(&clashes)?;
            save(ledger, people, limits)?;
            anyhow::Ok(notes)
        };
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&test_path(dir.path())).unwrap();
        let works = |key: &str| {
            let digest = super::super::config::digest(key);
            ledger.authenticate(&digest).unwrap()
        };
        let named = |key: &str, more: Value| {
            let mut row = json!({"token":token(key),"key_alias":"default"});
            row.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            row
        };
        // Keys that LiteLLM stopped with a limit of 0, or that only read information.
        let notes = import(
            &ledger,
            json!([
                named("sk-1", json!({"metadata":{"model_rpm_limit":{"gpt-4":1}}})),
                named("sk-paused", json!({"rpm_limit":0})),
                named("sk-info", json!({"allowed_routes":["info_routes"]})),
            ]),
            10,
            false,
        )
        .unwrap();
        assert!(works("sk-1").is_some());
        assert!(works("sk-paused").is_none() && works("sk-info").is_none());
        assert!(notes.open.contains_key("model_rpm_limit"));
        // Another key of the same name gets a free one.
        import(&ledger, json!([named("sk-2", json!({}))]), 10, false).unwrap();
        assert_ne!(works("sk-1").unwrap().name, works("sk-2").unwrap().name);
        let refused = import(&ledger, json!([]), 99, false).err().unwrap();
        assert!(refused.to_string().contains("team growth"), "{refused}");
        // Changed here since, or blocked in LiteLLM.
        let raised = json!([named("sk-1", json!({"rpm_limit":9}))]);
        let notes = import(&ledger, raised.clone(), 10, false).unwrap();
        let known = "keys that are here already with other limits";
        assert!(notes.open.contains_key(known));
        assert_eq!(works("sk-1").unwrap().app.requests_per_minute, None);
        import(&ledger, raised, 10, true).unwrap();
        assert_eq!(works("sk-1").unwrap().app.requests_per_minute, Some(9));
        let blocked = json!([named("sk-1", json!({"blocked":true}))]);
        let notes = import(&ledger, blocked.clone(), 10, false).unwrap();
        assert!(works("sk-1").is_some());
        assert!(notes.open.contains_key("keys that LiteLLM stopped"));
        let notes = import(&ledger, blocked, 99, true).unwrap();
        assert!(works("sk-1").is_none() && works("sk-2").is_some());
        assert!(notes
            .open
            .contains_key("keys from an earlier import that aren't in LiteLLM any more"));
    }

    fn rows(value: Value) -> Vec<Fields> {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn keys_teams_users_and_spending_move_and_a_second_import_adds_nothing() {
        let (converted, mut notes, config) =
            convert(include_str!("../../tests/litellm/balanced.yaml"));
        let token = |key: &str| hex::encode(super::super::config::digest(key));
        let import = |spend: f64, notes: &mut Notes| {
            let tables = Tables {
                teams: rows(
                    json!([{"team_id":"t1","team_alias":"Growth Team","max_budget":10,
                    "budget_duration":"30d","spend":3.0,"models":["everyone","chat","left-long-ago"],
                    "members_with_roles":[{"user_id":"u1","role":"admin"}]}]),
                ),
                users: rows(
                    json!([{"user_id":"default_user_id"},{"user_id":"u1","spend":1.0,
                    "user_email":"Ada@Example.com","user_role":"proxy_admin_viewer","models":[]}]),
                ),
                keys: rows(json!([
                    {"token":token("sk-a"),"key_alias":"a","team_id":"t1","user_id":"u1","spend":spend,
                        "models":["all-team-models"],"budget_id":"b1","expires":"2099-01-01T00:00:00"},
                    {"token":token("sk-b"),"key_name":"sk-...wxyz","models":["left-long-ago"]},
                    {"token":token("sk-c"),"key_alias":"c","expires":"2020-01-01T00:00:00.123"},
                    {"token":token("sk-d"),"key_alias":"d","blocked":true}])),
                budgets: [(
                    "b1".to_owned(),
                    serde_json::from_value(
                        json!({"max_budget":2,"budget_duration":"12h","rpm_limit":7}),
                    )
                    .unwrap(),
                )]
                .into(),
                models: rows(json!([{"model_name":"from-the-ui"}])),
                member_budgets: 1,
                organizations: 0,
            };
            let budgets = tables.budgets.clone();
            PeopleConverter {
                converted: &converted,
                budgets: &budgets,
                notes,
            }
            .run(tables)
        };
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&test_path(dir.path())).unwrap();
        for spend in [0.5, 0.75] {
            let people = import(spend, &mut notes);
            save(&ledger, people, Some(converted.limits.clone())).unwrap();
        }

        let caller = ledger
            .authenticate(&super::super::config::digest("sk-a"))
            .unwrap()
            .unwrap();
        assert_eq!(caller.name, "a");
        assert_eq!(caller.app.allowed_routes, ["chat", "cheap"]);
        // Half a day's budget lasts a whole day, which is never more generous.
        assert_eq!(caller.app.daily_budget_micros, Some(2_000_000));
        assert_eq!(caller.app.requests_per_minute, Some(7));
        let narrow = ledger
            .authenticate(&super::super::config::digest("sk-b"))
            .unwrap()
            .unwrap();
        assert_eq!(narrow.name, "key-wxyz");
        assert!(config.target(&narrow.app, "chat").is_none());
        for gone in ["sk-c", "sk-d"] {
            let found = ledger.authenticate(&super::super::config::digest(gone));
            assert!(found.unwrap().is_none());
        }
        let spent = |scope| ledger.all_totals(vec![scope]).unwrap()[0].spent_this_month_micros;
        assert_eq!(spent(Scope::Key("a".into())), 750_000);
        assert_eq!(spent(Scope::User("ada@example.com".into())), 1_000_000);
        // What the team spent through keys that are gone still counts.
        assert_eq!(spent(Scope::Team("Growth-Team".into())), 3_000_000);
        let user = &ledger.groups::<User>().unwrap()[0];
        assert_eq!(user.settings.role, Role::Viewer);
        assert_eq!(user.settings.teams["Growth-Team"], TeamRole::Lead);
        for note in [
            "budgets of members within a team",
            "models added in LiteLLM's dashboard",
            "keys that may not call models",
        ] {
            assert!(notes.open.contains_key(note), "{note}");
        }
    }
}

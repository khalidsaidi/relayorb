//! Converts a LiteLLM Proxy setup: its `config.yaml`, and the keys, teams, users and spending in
//! its database. Whatever has no equivalent here is listed instead of being dropped quietly.

pub mod admin_api;
mod agents;
mod stored;
mod tools;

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
    config::{self, includes, valid_label, App, Config, Limits, Temporary, MOST_TAGS},
    db::{args, postgres_url, Db},
    extras,
    ledger::{Ledger, AGENT_PREFIX},
    live,
    manage::TERMINAL,
    parse_usd,
    pass_through::PassThrough,
    people::{record, Customer, Organization, Role, Tag, Team, TeamRole, User, Whole},
    prices::List,
    prompts::Prompt,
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
    #[arg(long, value_parser = parse_usd)]
    monthly_usd: Option<i64>,
    /// Replace files from an earlier import
    #[arg(long)]
    replace: bool,
    /// Show what would happen without writing anything
    #[arg(long)]
    dry_run: bool,
}

/// Where a route's own limits wait until its name is settled.
const OWN_LIMITS: &str = "limits";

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
    ("jina_ai", "jina", &["JINA_AI_API_KEY", "JINA_AI_TOKEN"]),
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
    ("aihubmix", "aihubmix", &["AIHUBMIX_API_KEY"]),
    ("chutes", "chutes", &["CHUTES_API_KEY"]),
    ("featherless_ai", "featherless", &["FEATHERLESS_AI_API_KEY"]),
    ("morph", "morph", &["MORPH_API_KEY"]),
    ("nano-gpt", "nanogpt", &["NANOGPT_API_KEY"]),
    ("ovhcloud", "ovhcloud", &["OVHCLOUD_API_KEY"]),
    ("poe", "poe", &["POE_API_KEY"]),
    ("publicai", "publicai", &["PUBLICAI_API_KEY"]),
    ("synthetic", "synthetic", &["SYNTHETIC_API_KEY"]),
    ("wandb", "wandb", &["WANDB_API_KEY"]),
    ("zai", "zai", &["ZAI_API_KEY"]),
    ("assemblyai", "assemblyai", &["ASSEMBLYAI_API_KEY"]),
    (
        "databricks",
        "databricks",
        &["DATABRICKS_API_KEY", "DATABRICKS_TOKEN"],
    ),
    ("deepgram", "deepgram", &["DEEPGRAM_API_KEY"]),
    ("elevenlabs", "elevenlabs", &["ELEVENLABS_API_KEY"]),
    ("fal_ai", "fal", &["FAL_AI_API_KEY", "FAL_KEY"]),
    ("recraft", "recraft", &["RECRAFT_API_KEY"]),
    ("voyage", "voyage", &["VOYAGE_API_KEY"]),
    ("black_forest_labs", "black_forest_labs", &["BFL_API_KEY"]),
    ("nebius", "nebius", &["NEBIUS_API_KEY"]),
    ("nvidia_nim", "nvidia_nim", &["NVIDIA_NIM_API_KEY"]),
    (
        "replicate",
        "replicate",
        &["REPLICATE_API_KEY", "REPLICATE_API_TOKEN"],
    ),
    ("sagemaker", "sagemaker", &[]),
    ("sagemaker_chat", "sagemaker", &[]),
    ("sagemaker_nova", "sagemaker", &[]),
    (
        "watsonx",
        "watsonx",
        &["WX_API_KEY", "WATSONX_API_KEY", "WATSONX_APIKEY"],
    ),
];

/// Providers without a name here that speak OpenAI's format, with the address LiteLLM uses.
const COMPATIBLE: &[(&str, &str, &str)] = &[
    (
        "codestral",
        "https://codestral.mistral.ai/v1",
        "CODESTRAL_API_KEY",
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
    known: tools::Names,
    /// Where the config is, for the files that it names.
    folder: PathBuf,
    /// Models whose routes send a copy of each request to another model.
    mirrors: Vec<(String, String)>,
    /// Models that stand for small and large ones, with what LiteLLM has for each difficulty.
    by_difficulty: BTreeMap<String, Fields>,
    /// Whether tags choose routes. LiteLLM also uses them for reports only.
    tags_route: bool,
    /// Limits on the whole gateway.
    whole: Whole,
}

/// What a config turns into.
struct Converted {
    config: Value,
    secrets: BTreeMap<String, String>,
    whole: Whole,
    /// Whether LiteLLM had a budget for everything.
    has_own_budget: bool,
    /// Access groups that couldn't keep their name, because a model has it.
    access: BTreeMap<String, Vec<String>>,
    names: BTreeSet<String>,
    agents: BTreeSet<String>,
    has_database: bool,
    /// How long keys keep answers, if LiteLLM's response cache was on.
    cache_seconds: u32,
    known: tools::Names,
    tags_route: bool,
    /// How alike two questions must be to share an answer, if it compared their meaning.
    cache_similarity: Option<f64>,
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
            known: tools::Names::default(),
            folder: PathBuf::new(),
            mirrors: Vec::new(),
            by_difficulty: BTreeMap::new(),
            tags_route: false,
            whole: Whole::default(),
        }
    }

    /// The first of these variables that is set.
    fn first(&self, names: &[&str]) -> Option<String> {
        names.iter().find_map(|name| self.value(name))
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

    /// Without what a variable holds, something would quietly go elsewhere.
    fn all_set(&self) -> Result<()> {
        ensure!(
            self.unset.is_empty(),
            "the config reads {}. Set what LiteLLM has there, and run this again",
            self.unset.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        Ok(())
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

    /// Headers with `os.environ/NAME` in the form used here. Whole values that aren't a variable
    /// may be secrets, so they move to one.
    fn headers(&mut self, headers: Fields) -> Fields {
        let mut converted = Fields::new();
        for (name, value) in headers {
            let Some(value) = value.as_str().filter(|value| !value.is_empty()) else {
                continue;
            };
            let plain = ["accept", "content-type", "user-agent"];
            let lower = name.to_ascii_lowercase();
            let written = if value.contains("os.environ/") {
                let words = value
                    .split(' ')
                    .map(|word| match word.strip_prefix("os.environ/") {
                        Some(variable) => format!("${{{variable}}}"),
                        None => word.to_owned(),
                    });
                words.collect::<Vec<_>>().join(" ")
            } else if plain.contains(&lower.as_str()) || lower.contains("version") {
                value.to_owned()
            } else {
                let usual = name.to_ascii_uppercase().replace(['-', '.'], "_");
                format!("${{{}}}", self.key_variable(Some(value.to_owned()), &usual))
            };
            // Requests and answers have a type of their own here.
            if !matches!(lower.as_str(), "content-type" | "content-length" | "host") {
                converted.insert(name, json!(written));
            }
        }
        converted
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
        if model == "auto_router/complexity_router" {
            let mut config = section(&mut params, "complexity_router_config");
            if let Some(usual) = params.shift_remove("complexity_router_default_model") {
                config.insert("default".to_owned(), usual);
            }
            self.by_difficulty.insert(name.to_owned(), config);
            return None;
        }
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
            None if from == "databricks" => {
                self.resolve("os.environ/DATABRICKS_API_BASE".to_owned())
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
        // Other gateways add this part themselves.
        let base = base.map(|base| match provider {
            "elevenlabs" | "recraft" if base.matches('/').count() == 2 => format!("{base}/v1"),
            _ => base,
        });
        if matches!(provider, "bedrock" | "sagemaker" | "vertex") {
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
        if let Some(base) = base.filter(|base| {
            let own = "https://api.openai.com/v1";
            provider != "openai" || base.trim_end_matches('/') != own
        }) {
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
            "sagemaker" => {
                if let Some(component) = text(&mut params, "model_id") {
                    model = format!("{model}/{component}");
                }
                let region = text(&mut params, "aws_region_name")
                    .or_else(|| Some("os.environ/AWS_REGION".to_owned()))
                    .and_then(|region| self.resolve(region));
                route["region"] = json!(region?);
            }
            "watsonx" => {
                params.shift_remove("api_version");
                let space = text(&mut params, "space_id")
                    .or_else(|| text(&mut params, "deployment_space_id"));
                let project = text(&mut params, "project_id");
                let is_deployed = model.starts_with("deployment/");
                let place = match (project, space) {
                    (Some(project), _) => Some(self.resolve(project)?),
                    (None, Some(space)) => Some(format!("space:{}", self.resolve(space)?)),
                    (None, None) => self
                        .first(&["WATSONX_PROJECT_ID", "WX_PROJECT_ID"])
                        .or_else(|| {
                            let spaces = [
                                "WATSONX_DEPLOYMENT_SPACE_ID",
                                "WATSONX_SPACE_ID",
                                "WX_SPACE_ID",
                            ];
                            self.first(&spaces).map(|space| format!("space:{space}"))
                        }),
                };
                match place {
                    Some(place) => route["project"] = json!(place),
                    None if is_deployed => {}
                    None => {
                        let id = self.resolve("os.environ/WATSONX_PROJECT_ID".to_owned())?;
                        route["project"] = json!(id);
                    }
                }
                if let Some(region) = text(&mut params, "region_name") {
                    route["region"] = json!(self.resolve(region)?);
                } else if route["base_url"].is_null() {
                    let base = self.first(&["WATSONX_API_BASE", "WATSONX_URL", "WX_URL"]);
                    if let Some(base) = base {
                        route["base_url"] = json!(base.trim_end_matches('/'));
                    }
                }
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

        let mode = info.get("mode").and_then(Value::as_str);
        let is_video = mode == Some("video_generation") || model.contains("video");
        for (index, source) in [&mut params, info].into_iter().enumerate() {
            if let Some(tokens) = whole(source, "max_input_tokens") {
                route["context_tokens"] = json!(tokens);
            }
            // Among the parameters `max_tokens` is only what requests get that set none.
            let is_info = index == 1;
            let reply = whole(source, "max_output_tokens")
                .or_else(|| is_info.then(|| whole(source, "max_tokens")).flatten());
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
                let input = number(source, "input_cost_per_token_priority");
                let output = number(source, "output_cost_per_token_priority").or(output);
                let read = number(source, "cache_read_input_token_cost_priority");
                if input.is_some() {
                    prices["priority"] = rates(input, output, read, None);
                }
                route["prices"] = prices;
            }
            // `output_cost_per_second`, and `output_cost_per_second_1080p` for some resolutions.
            if is_video && matches!(provider, "xai" | "fal" | "gemini") {
                let mut seconds = serde_json::Map::new();
                let names: Vec<String> = source.keys().cloned().collect();
                for name in names {
                    let rest = name
                        .strip_prefix("output_cost_per_second")
                        .or(name.strip_prefix("output_cost_per_video_per_second"));
                    let resolution = match rest {
                        Some("") => "any",
                        Some(rest) => rest.trim_start_matches('_'),
                        None => continue,
                    };
                    if let Some(cost) = number(source, &name) {
                        seconds.insert(resolution.to_owned(), json!(micros(cost)));
                    }
                }
                if !seconds.is_empty() {
                    if route["prices"].is_null() {
                        route["prices"] = json!({});
                    }
                    route["prices"]["media"] = json!({"micros_per_video_second":seconds});
                }
            }
            let page = number(source, "ocr_cost_per_page");
            let annotated = number(source, "annotation_cost_per_page");
            if let Some(page) = page.filter(|_| provider == "mistral") {
                // Some have their prices as zero tokens too, which says nothing.
                route["prices"] = json!({"media":{"micros_per_page":micros(page)}});
                if let Some(annotated) = annotated {
                    route["prices"]["media"]["micros_per_annotated_page"] =
                        json!(micros(annotated));
                }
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
        // LiteLLM goes by the model's name, whatever server it's on.
        let is_elsewhere = !route["base_url"].is_null() && !own_server;
        if is_elsewhere && route["prices"].is_null() && matches!(provider, "openai" | "anthropic") {
            if let Some((context, output, prices)) =
                self.list
                    .for_route(provider, &model, super::prices::today())
            {
                route["prices"] = json!(prices);
                for (field, tokens) in [("context_tokens", context), ("max_output_tokens", output)]
                {
                    if route[field].is_null() {
                        route[field] = json!(tokens);
                    }
                }
                self.notes.add(
                    "prices on other servers",
                    name,
                    format!(
                        "are those of {}, by the model's name, as in LiteLLM. They stay as \
                         they are now; change `prices` on the route if this server charges something \
                         else",
                        route["model"].as_str().unwrap_or(provider)
                    ),
                );
            }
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
                    "became weights, unless the deployments have a `weight`; to enforce them, set a limit on the route under Settings in \
                     the dashboard, or with `relayorb gateway limits --model-limit`",
                );
            }
        }
        if let Some(limit) = number(&mut params, "timeout") {
            route["timeout_seconds"] = json!(seconds(limit));
        }
        if let Some(budget) = number(&mut params, "max_budget") {
            let mut limits = Limits::default();
            let duration = text(&mut params, "budget_duration");
            put_budget(&mut limits, budget.max(0.000_001), duration.as_deref());
            // The route's name isn't settled yet, so this stays with it until then.
            route[OWN_LIMITS] = json!(limits);
        }
        for name in ["order", "stream_timeout"] {
            if params.shift_remove(name).is_some() {
                self.notes.add(
                    &format!("litellm_params.{name}"),
                    route["model"].as_str().unwrap_or_default(),
                    "has no equivalent here",
                );
            }
        }
        if let Some(Value::Array(tags)) = params.shift_remove("tags") {
            // Routes without tags are what LiteLLM tags as `default`.
            let is_default = tags.iter().any(|tag| tag == "default");
            if self.tags_route && !is_default {
                route["tags"] = json!(tags);
            }
        }
        match params.shift_remove("silent_model") {
            Some(Value::String(model)) => self.mirrors.push((name.to_owned(), model)),
            Some(Value::Array(models)) => {
                if let Some(first) = models.first().and_then(Value::as_str) {
                    self.mirrors.push((name.to_owned(), first.to_owned()));
                }
                if models.len() > 1 {
                    self.notes.add(
                        "litellm_params.silent_model",
                        name,
                        "sends its copy to the first of these models only",
                    );
                }
            }
            _ => {}
        }
        let headers = section(&mut params, "extra_headers");
        if !headers.is_empty() {
            route["headers"] = Value::Object(self.headers(headers));
        }
        if let Some(base) = route["base_url"]
            .as_str()
            .filter(|_| !(route["key_env"].is_null() && route["headers"].is_null()))
        {
            let url = reqwest::Url::parse(base).ok();
            if url.is_some_and(|url| url.scheme() == "http" && !config::is_private(&url)) {
                route["allow_http"] = json!(true);
                self.notes.add(
                    "servers without https",
                    name,
                    "get their key and headers over plain HTTP, as before. Remove `allow_http` from the route \
                     once the server has https",
                );
            }
        }
        let mut defaults = Fields::new();
        for setting in extras::SETTINGS {
            if let Some(value) = params
                .shift_remove(setting)
                .filter(|value| !value.is_null())
            {
                defaults.insert(setting.to_owned(), value);
            }
        }
        if !defaults.is_empty() {
            route["defaults"] = Value::Object(defaults);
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
                "isn't added to requests; name it in the route's extra_fields and defaults if its \
                 provider needs it",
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
                let mut route = route;
                let own = route.as_object_mut();
                let own = own.and_then(|fields| fields.shift_remove(OWN_LIMITS));
                if let Some(limits) = own.and_then(|own| serde_json::from_value(own).ok()) {
                    self.whole.per_model.insert(route_name.clone(), limits);
                }
                self.routes.insert(route_name, route);
                if name.contains('*') {
                    self.notes.add(
                        "models with a *",
                        &name,
                        "cover every model whose price is known. Others, such as some dated \
                         versions, are refused until they have a route with a price",
                    );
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
                    if let Some(limits) = self.whole.per_model.remove(name) {
                        self.whole.per_model.insert(renamed.clone(), limits);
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
            let pool = self.pool(&name);
            pool["fallbacks"] = json!(routes);
            pool["fallbacks_need_access"] = json!(true);
        }
    }

    /// Pools that choose by how hard a prompt is, and copies of requests. These name routes, so
    /// they come after everything that renames some.
    fn finish_routing(&mut self, router: &mut Fields) {
        let strategy = text(router, "routing_strategy").unwrap_or_default();
        let chosen = match strategy.as_str() {
            "" | "simple-shuffle" => None,
            "latency-based-routing" => Some("fastest"),
            "cost-based-routing" => Some("cheapest"),
            "least-busy" => Some("least_busy"),
            other => {
                let (chosen, text) = if other.starts_with("usage-based-routing") {
                    (
                        Some("least_busy"),
                        "became `least_busy`, the nearest strategy here",
                    )
                } else {
                    (None, "became weighted choice")
                };
                self.notes
                    .add("router_settings.routing_strategy", other, text);
                chosen
            }
        };
        let mut sticky = false;
        for check in router
            .shift_remove("optional_pre_call_checks")
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            match check {
                "session_affinity"
                | "deployment_affinity"
                | "prompt_caching"
                | "encrypted_content_affinity" => sticky = true,
                // Always on here.
                "responses_api_deployment_check" => {}
                other => self.notes.add(
                    "router_settings.optional_pre_call_checks",
                    other,
                    "has no equivalent here",
                ),
            }
        }
        for pool in self.pools.values_mut() {
            if pool["routes"]
                .as_object()
                .is_some_and(|routes| routes.len() > 1)
            {
                if let Some(chosen) = chosen {
                    pool["strategy"] = json!(chosen);
                }
                if sticky {
                    pool["session_affinity"] = json!(true);
                }
            }
        }

        for (name, mut config) in std::mem::take(&mut self.by_difficulty) {
            let mut tiers = section(&mut config, "tiers");
            let usual = config.shift_remove("default");
            let mut routes: BTreeMap<String, u32> = BTreeMap::new();
            let mut hard = BTreeSet::new();
            for (tier, is_hard) in [
                ("SIMPLE", false),
                ("MEDIUM", false),
                ("COMPLEX", true),
                ("REASONING", true),
            ] {
                let models = match tiers.shift_remove(tier).or_else(|| usual.clone()) {
                    Some(Value::Array(models)) => models,
                    Some(model) => vec![model],
                    None => continue,
                };
                for model in models.iter().filter_map(Value::as_str) {
                    let Some(members) = self.groups.get(model) else {
                        self.notes.add(
                            "complexity_router",
                            model,
                            "isn't one of the models here, so that part was left out",
                        );
                        continue;
                    };
                    for (route, weight) in members {
                        // A model for easy prompts stays one, wherever else it's named.
                        if routes.insert(route.clone(), *weight).is_none() && is_hard {
                            hard.insert(route.clone());
                        }
                    }
                }
            }
            if routes.is_empty() {
                continue;
            }
            self.notes.add(
                "complexity_router",
                &name,
                "became a pool with `hard_routes`. It knows easy and hard prompts, by a few fixed \
                 rules, instead of four levels",
            );
            let mut pool = json!({"routes":routes});
            if !hard.is_empty() && hard.len() < routes.len() {
                pool["hard_routes"] = json!(hard);
            }
            self.groups
                .insert(name.clone(), routes.into_iter().collect());
            self.pools.insert(name, pool);
        }

        for (model, copy) in std::mem::take(&mut self.mirrors) {
            let target = self.groups.get(&copy).and_then(|members| members.first());
            let Some((target, _)) = target.cloned() else {
                let text = "names no known model";
                self.notes.add("litellm_params.silent_model", &copy, text);
                continue;
            };
            let mirror = json!({"route":target,"percent":100});
            if let Some(pool) = self.pools.get_mut(&model) {
                pool["mirror"] = mirror;
            } else if let Some(route) = self.routes.get_mut(&model) {
                route["mirror"] = mirror;
            }
        }
    }

    /// Which headers of clients go on to the providers.
    fn forward_headers(&mut self, settings: &mut Fields, general: &mut Fields) {
        let mut some = section(settings, "model_group_settings");
        let named = some.shift_remove("forward_client_headers_to_llm_api");
        let all =
            general.shift_remove("forward_client_headers_to_llm_api") == Some(Value::Bool(true));
        let named: Vec<String> = named
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect();
        for (group, members) in &self.groups {
            if all || includes(&named, group) {
                for (route, _) in members {
                    if let Some(route) = self.routes.get_mut(route) {
                        route["forward_headers"] = json!(["x-*", "anthropic-beta"]);
                    }
                }
            }
        }
    }

    fn pass_through(&mut self, general: &mut Fields) -> Fields {
        let mut converted = Fields::new();
        let Some(Value::Array(list)) = general.shift_remove("pass_through_endpoints") else {
            return converted;
        };
        for entry in list {
            let Value::Object(mut entry) = entry else {
                continue;
            };
            let (Some(path), Some(url)) = (text(&mut entry, "path"), text(&mut entry, "target"))
            else {
                continue;
            };
            let path = path.trim_end_matches('/').to_owned();
            let headers = section(&mut entry, "headers");
            let price = number(&mut entry, "cost_per_request").unwrap_or(0.0);
            let is_exact = entry.shift_remove("include_subpath") != Some(Value::Bool(true));
            let mut target = json!({"url":url,"keys":["*"],"price_micros":micros(price),
                "exact":is_exact});
            if !headers.is_empty() {
                target["headers"] = Value::Object(self.headers(headers));
            }
            if entry.shift_remove("forward_headers") == Some(Value::Bool(true)) {
                target["forward_headers"] = json!(["x-*", "accept-*", "user-agent"]);
            }
            if let Some(methods) = entry.shift_remove("methods").filter(Value::is_array) {
                target["methods"] = methods;
            }
            let checked = serde_json::from_value::<PassThrough>(target.clone())
                .map_err(anyhow::Error::from)
                .and_then(|target| target.validate(&path));
            if let Err(err) = checked {
                let text = format!("was left out: {err:#}");
                self.notes.add(&format!("pass-through {path}"), "", text);
                continue;
            }
            if entry.shift_remove("auth") != Some(Value::Bool(true)) {
                self.notes.add(
                    "pass_through_endpoints without auth",
                    &path,
                    "need a key now, like everything else",
                );
            }
            if price == 0.0 {
                self.notes.add(
                    "pass_through_endpoints without cost_per_request",
                    &path,
                    "count as free; set `price_micros` if they aren't",
                );
            }
            self.notes.leftovers("pass_through_endpoints", &entry);
            converted.insert(path, target);
        }
        converted
    }

    /// Reads the response cache's settings: how long keys keep answers, how alike two questions
    /// must be if meaning counts, and the config's own part.
    fn cache(&mut self, settings: &mut Fields) -> Result<(u32, Option<f64>, Option<Value>)> {
        let on = settings.shift_remove("cache") == Some(Value::Bool(true));
        let mut params = section(settings, "cache_params");
        if !on {
            return Ok((0, None, None));
        }
        let kind = text(&mut params, "type").unwrap_or_else(|| "local".to_owned());
        let mut cache = Map::new();
        if kind.starts_with("redis") {
            if let Some(url) = self.redis(&mut params)? {
                let variable = self.key_variable(Some(url), "REDIS_URL");
                cache.insert("store".to_owned(), json!("redis"));
                cache.insert("redis_url_env".to_owned(), json!(variable));
            }
        } else if !["local", "disk"].contains(&kind.as_str()) {
            self.notes.add(
                "litellm_settings.cache_params.type",
                &kind,
                "became a cache in each gateway's memory; `cache.store` can also be redis, or \
                 ledger for the PostgreSQL that gateways share",
            );
        }
        let mut similarity = None;
        if kind.contains("semantic") {
            let field =
                |name: &str| format!("{}_semantic_cache_{name}", kind.replace("-semantic", ""));
            let model = text(&mut params, &field("embedding_model"))
                .unwrap_or_else(|| "text-embedding-ada-002".to_owned());
            let least = number(&mut params, "similarity_threshold").unwrap_or(0.8);
            let route = self.groups.get(&model).and_then(|routes| routes.first());
            if let Some((route, _)) = route {
                cache.insert("semantic_route".to_owned(), json!(route));
                similarity = Some(least.clamp(0.5, 1.0));
            } else {
                self.notes.add(
                    "litellm_settings.cache_params",
                    &model,
                    "compared questions, and isn't in model_list. Until you add a route for it and \
                     name that in `cache.semantic_route`, only identical requests share answers",
                );
            }
        }
        let cache = (!cache.is_empty()).then_some(Value::Object(cache));
        if text(&mut params, "mode").as_deref() == Some("default_off") {
            self.notes.add(
                "litellm_settings.cache_params.mode",
                "default_off",
                "was left off; a request can still ask for it, and `cache_ttl_seconds` turns it on \
                 for a key",
            );
            return Ok((0, None, cache));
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
            "became `cache_ttl_seconds` on the converted keys. Each key gets only its own answers. \
             Set it in the dashboard for keys you add later",
        );
        Ok((keep.clamp(1.0, 86_400.0) as u32, similarity, cache))
    }

    /// The address of Redis, which LiteLLM takes in one piece or in parts.
    fn redis(&mut self, params: &mut Fields) -> Result<Option<String>> {
        let mut part = |name: &str| {
            let given = match text(params, name) {
                Some(value) => self.resolve(value),
                None => None,
            };
            given.or_else(|| self.value(&format!("REDIS_{}", name.to_uppercase())))
        };
        if let Some(url) = part("url") {
            return Ok(Some(url));
        }
        let (host, port, user, password) = (
            part("host"),
            part("port"),
            part("username"),
            part("password"),
        );
        let secure = params
            .shift_remove("ssl")
            .is_some_and(|ssl| ssl == true || ssl == "true")
            || self
                .value("REDIS_SSL")
                .is_some_and(|ssl| ssl.eq_ignore_ascii_case("true"));
        let Some(host) = host else {
            self.notes.add(
                "litellm_settings.cache_params",
                "redis",
                "has no address, so each gateway keeps answers in memory",
            );
            return Ok(None);
        };
        let kind = if secure { "rediss" } else { "redis" };
        let mut url = reqwest::Url::parse(&format!("{kind}://{host}"))
            .with_context(|| format!("the host of Redis, {host}"))?;
        let port = port.and_then(|port| port.parse().ok());
        // These fail only for addresses without a host.
        let _ = url.set_port(port);
        if let Some(password) = password {
            let _ = url.set_username(&user.unwrap_or_default());
            let _ = url.set_password(Some(&password));
        }
        Ok(Some(url.to_string()))
    }

    /// Discounts and margins, which LiteLLM writes as shares of one.
    fn adjustments(&mut self, settings: &mut Fields) -> Map<String, Value> {
        let mut found = Map::new();
        let discounts = section(settings, "cost_discount_config");
        let margins = section(settings, "cost_margin_config");
        // A margin for everyone also counts for providers that only have a discount.
        let usual = margins.get("global").cloned();
        for provider in discounts.keys().chain(margins.keys()) {
            let known = PROVIDERS.iter().find(|(there, ..)| there == provider);
            let name = match (provider.as_str(), known) {
                ("global", _) => "*",
                (_, Some((_, here, _))) => here,
                _ => {
                    self.notes.add(
                        "cost_discount_config and cost_margin_config",
                        provider,
                        "name providers that aren't here",
                    );
                    continue;
                }
            };
            let share = |value: Option<&Value>| value.and_then(Value::as_f64).unwrap_or(0.0);
            let margin = margins.get(provider).or(usual.as_ref());
            if margin.is_some_and(|margin| share(margin.get("fixed_amount")) != 0.0) {
                self.notes.add(
                    "cost_margin_config.fixed_amount",
                    provider,
                    "isn't added; margins here are a share of the price",
                );
            }
            let percent = share(margin) + share(margin.and_then(|margin| margin.get("percentage")));
            let discount = share(discounts.get(provider));
            let new = json!({"discount_percent":discount * 100.0,"margin_percent":percent * 100.0});
            let factor = |it: &Value| {
                let percent = |name: &str| it[name].as_f64().unwrap_or(0.0) / 100.0;
                (1.0 - percent("discount_percent")) * (1.0 + percent("margin_percent"))
            };
            // Some of LiteLLM's providers are one here. Counting too little would break budgets.
            if let Some(known) = found.get(name).filter(|known| **known != new) {
                self.notes.add(
                    "cost_discount_config and cost_margin_config",
                    provider,
                    format!("shares the higher price with others that are also {name} here"),
                );
                if factor(known) >= factor(&new) {
                    continue;
                }
            }
            found.insert(name.to_owned(), new);
        }
        found
    }

    /// Tokens of an identity provider as keys.
    fn tokens(&mut self, general: &mut Fields) -> Option<Value> {
        let on = general.shift_remove("enable_jwt_auth") == Some(Value::Bool(true));
        let mut fields = section(general, "litellm_jwtauth");
        if !on {
            return None;
        }
        let (keys, audience) = (self.value("JWT_PUBLIC_KEY_URL"), self.value("JWT_AUDIENCE"));
        let (Some(issuer), Some(audience)) = (self.value("JWT_ISSUER"), audience) else {
            self.notes.add(
                "enable_jwt_auth",
                "",
                "wasn't converted; set `jwt` in the config with your provider's issuer and audience",
            );
            return None;
        };
        let mut jwt = json!({"issuer":issuer,"audience":audience});
        if let Some(url) = keys.filter(|url| !url.contains(',')) {
            jwt["jwks_url"] = json!(url);
        }
        let user = text(&mut fields, "user_email_jwt_field");
        if let Some(claim) = user.or(text(&mut fields, "user_id_jwt_field")) {
            jwt["user_claim"] = json!(claim);
        }
        let team =
            text(&mut fields, "team_ids_jwt_field").or(text(&mut fields, "team_id_jwt_field"));
        if let Some(claim) = team {
            jwt["team_claim"] = json!(claim);
        }
        if fields.shift_remove("user_id_upsert") == Some(Value::Bool(true)) {
            jwt["create_users"] = json!(true);
        }
        self.notes.add(
            "enable_jwt_auth",
            "",
            "became `jwt`. Tokens need the name of a user here in the claim that `user_claim` \
             names, and teams go by their names; map other values with `jwt.team_groups`",
        );
        self.notes.leftovers("litellm_jwtauth", &fields);
        Some(jwt)
    }

    /// Webhooks in place of LiteLLM's callback that posts each request to an address.
    fn webhook(&mut self, url: Option<String>, headers: &str, name: &str) -> Option<Value> {
        let Some(url) = url.and_then(|url| self.resolve(url)) else {
            self.notes.add(
                name,
                "",
                "was left out, because it has no address. Set GENERIC_LOGGER_ENDPOINT and import again",
            );
            return None;
        };
        if let Err(err) = super::observe::settings::address("its address", &url) {
            self.notes
                .add(name, "", format!("was left out, because {err:#}"));
            return None;
        }
        let taken = |name: &String| self.secrets.contains_key(name);
        let secret = (1..)
            .map(|number| match number {
                1 => "RELAYORB_WEBHOOK_SECRET".to_owned(),
                _ => format!("RELAYORB_WEBHOOK_SECRET_{number}"),
            })
            .find(|name| !taken(name))?;
        self.secrets.insert(secret.clone(), super::keys::generate());
        self.notes.add(
            name,
            "",
            "became a webhook. Its events have other fields, listed in the guide to logging",
        );
        let mut webhook = json!({"url":url,"secret_env":secret});
        if !headers.is_empty() {
            let variable = secret.replace("_SECRET", "_HEADERS");
            self.secrets.insert(variable.clone(), headers.to_owned());
            webhook["headers_env"] = variable.into();
        }
        Some(webhook)
    }

    fn logging(&mut self, settings: &mut Fields, general: &mut Fields, own: &mut Fields) -> Fields {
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
        let (mut webhooks, mut tracing) = (Vec::new(), Vec::new());
        for name in names {
            let mut custom = match own.get(&name).map(|it| &it["callback_type"]) {
                Some(kind) if kind == "generic_api" => section(own, &name),
                _ => Fields::new(),
            };
            if name == "generic_api" || name == "generic" || !custom.is_empty() {
                let url =
                    text(&mut custom, "endpoint").or_else(|| self.value("GENERIC_LOGGER_ENDPOINT"));
                // A comma or a percent sign in a value would end it there.
                let written: Vec<String> = section(&mut custom, "headers")
                    .into_iter()
                    .filter_map(|(name, value)| {
                        let value = self.resolve(value.as_str()?.to_owned())?;
                        let value = value.replace('%', "%25").replace(',', "%2C");
                        Some(format!("{name}={value}"))
                    })
                    .collect();
                let headers = match written.is_empty() {
                    true => self.value("GENERIC_LOGGER_HEADERS").unwrap_or_default(),
                    false => written.join(","),
                };
                webhooks.extend(self.webhook(url, &headers, &name));
                continue;
            }
            if let Some((value, missing)) = self.tracing(&name) {
                if missing.is_empty() {
                    tracing.push(value);
                } else {
                    let missing = missing.join(" and ");
                    self.notes.add(
                        &name,
                        "",
                        format!(
                            "was left out, because it needs {missing}. Set it and import again"
                        ),
                    );
                }
                continue;
            }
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
                "s3" | "s3_v2" => {
                    let (value, ready) = self.s3(settings);
                    let missing = "s3_callback_params with a bucket and keys that are set";
                    ("s3", value, (!ready).then_some(missing))
                }
                "slack alerts" => {
                    let missing = self.value("SLACK_WEBHOOK_URL").is_none();
                    let missing = missing.then_some("SLACK_WEBHOOK_URL");
                    // LiteLLM posts to Teams with the same setting.
                    let address = self.value("SLACK_WEBHOOK_URL").unwrap_or_default();
                    let is_teams = ["office.com", "logic.azure.com", "powerplatform.com"]
                        .iter()
                        .any(|host| address.contains(host));
                    let field = if is_teams { "microsoft_teams" } else { "slack" };
                    (field, json!({"webhook_env":"SLACK_WEBHOOK_URL"}), missing)
                }
                "pagerduty alerts" | "pagerduty" => {
                    let missing = self.value("PAGERDUTY_API_KEY").is_none();
                    let missing = missing.then_some("PAGERDUTY_API_KEY");
                    (
                        "pagerduty",
                        json!({"routing_key_env":"PAGERDUTY_API_KEY"}),
                        missing,
                    )
                }
                "email alerts" | "smtp_email" => {
                    let (host, from) = (self.value("SMTP_HOST"), self.value("SMTP_SENDER_EMAIL"));
                    // It can be `Name <address>`.
                    let from = from.map(|from| match from.trim().strip_suffix('>') {
                        Some(named) => named.rsplit('<').next().unwrap_or_default().to_owned(),
                        None => from.trim().to_owned(),
                    });
                    let port = self.value("SMTP_PORT").unwrap_or_else(|| "587".to_owned());
                    let is_set = host.is_some() && from.is_some();
                    let mut value = json!({"server":format!("{}:{port}", host.unwrap_or_default()),
                        "from":from,"to":[from],"owners":true});
                    let user = self.value("SMTP_USERNAME");
                    if let Some(user) = user.filter(|_| self.value("SMTP_PASSWORD").is_some()) {
                        value["username"] = json!(user);
                        value["password_env"] = json!("SMTP_PASSWORD");
                    }
                    let read =
                        serde_json::from_value::<super::observe::settings::Email>(value.clone());
                    let ready = is_set && read.is_ok_and(|email| email.validate().is_ok());
                    if ready {
                        self.notes.add(
                            "email",
                            "",
                            "alerts go to whoever has the budget and to the sender's address. \
                             Set `logging.email.to` to those who should hear of all of them",
                        );
                    }
                    let missing = "SMTP_HOST and SMTP_SENDER_EMAIL, as a name and an address";
                    ("email", value, (!ready).then_some(missing))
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
        if !webhooks.is_empty() {
            logging.insert("webhooks".to_owned(), json!(webhooks));
        }
        if !tracing.is_empty() {
            logging.insert("tracing".to_owned(), json!(tracing));
        }
        self.team_logging(settings, &mut logging);
        if ["langfuse", "tracing", "datadog", "webhooks"]
            .iter()
            .any(|name| logging.contains_key(*name))
        {
            self.notes.add(
                "prompts and answers",
                "",
                "aren't sent to logging tools unless you set `logging.content` to true",
            );
        }
        logging
    }

    /// A tool for traces that has a name of its own here, and what it needs that isn't set.
    fn tracing(&self, name: &str) -> Option<(Value, Vec<&'static str>)> {
        // The service, then variables with its key, project, space and address.
        let (service, key, project, space, url) = match name {
            "langsmith" => (
                "langsmith",
                "LANGSMITH_API_KEY",
                "LANGSMITH_PROJECT",
                "",
                "LANGSMITH_BASE_URL",
            ),
            "braintrust" => (
                "braintrust",
                "BRAINTRUST_API_KEY",
                "",
                "",
                "BRAINTRUST_API_BASE",
            ),
            "arize" => (
                "arize",
                "ARIZE_API_KEY",
                "ARIZE_PROJECT_NAME",
                "ARIZE_SPACE_ID",
                "ARIZE_HTTP_ENDPOINT",
            ),
            "arize_phoenix" => (
                "phoenix",
                "PHOENIX_API_KEY",
                "PHOENIX_PROJECT_NAME",
                "",
                "PHOENIX_COLLECTOR_HTTP_ENDPOINT",
            ),
            "posthog" => ("posthog", "POSTHOG_API_KEY", "", "", "POSTHOG_API_URL"),
            "mlflow" => (
                "mlflow",
                "MLFLOW_TRACKING_TOKEN",
                "MLFLOW_EXPERIMENT_ID",
                "",
                "MLFLOW_TRACKING_URI",
            ),
            "weave_otel" | "weave" => (
                "weave",
                "WANDB_API_KEY",
                "WANDB_PROJECT_ID",
                "",
                "WANDB_HOST",
            ),
            "opik" => (
                "opik",
                "OPIK_API_KEY",
                "OPIK_PROJECT_NAME",
                "OPIK_WORKSPACE",
                "OPIK_URL_OVERRIDE",
            ),
            _ => return None,
        };
        let mut missing = Vec::new();
        let mut value = json!({"service":service});
        let or = |name: &str, other: &str| self.value(name).or_else(|| self.value(other));
        let (project_id, space_id, address) = match service {
            "arize" => (
                self.value(project),
                or(space, "ARIZE_SPACE_KEY"),
                self.value(url),
            ),
            "phoenix" => (
                or(project, "ARIZE_PROJECT_NAME"),
                None,
                or(url, "PHOENIX_COLLECTOR_ENDPOINT"),
            ),
            _ => (self.value(project), self.value(space), self.value(url)),
        };
        // These speak gRPC, and traces go over HTTP here.
        let is_grpc = |url: &str| {
            url.starts_with("grpc://") || url.contains(":4317") && !url.contains("/v1/traces")
        };
        match service {
            "phoenix" if address.as_deref().is_some_and(is_grpc) => missing.push(url),
            "arize" if address.is_none() && self.value("ARIZE_ENDPOINT").is_some() => {
                missing.push(url);
            }
            _ => {}
        }
        if let Some(project) = project_id {
            value["project"] = json!(project);
        }
        if let Some(space) = space_id {
            value["space"] = json!(space);
        }
        if let Some(url) = address {
            let url = url.trim_end_matches('/');
            value["url"] = json!(match service {
                "langsmith" if !url.ends_with("/otel") => format!("{url}/otel"),
                "opik" if !url.ends_with("/otel") => format!("{url}/v1/private/otel"),
                "braintrust" => format!("{}/otel", url.trim_end_matches("/v1")),
                "weave" if url.starts_with("http") => format!("{url}/otel"),
                "weave" => format!("https://{url}/otel"),
                "phoenix" => url.trim_end_matches("/v1").to_owned(),
                _ => url.to_owned(),
            });
        }
        let read = |value: &Value| {
            serde_json::from_value::<super::observe::settings::Tracing>(value.clone()).ok()
        };
        let is_open = read(&value).is_some_and(|it| it.is_open());
        if self.value(key).is_some() {
            value["api_key_env"] = json!(key);
        } else if !is_open {
            missing.push(key);
        }
        match service {
            // Its projects are chosen for each request there, with this one for the rest.
            "braintrust" => value["project"] = json!("RelayOrb"),
            "weave" => match self
                .value(project)
                .as_deref()
                .and_then(|it| it.split_once('/'))
            {
                Some((entity, project)) => {
                    value["space"] = json!(entity);
                    value["project"] = json!(project);
                }
                None => missing.push("WANDB_PROJECT_ID as entity/project"),
            },
            "mlflow" if value.get("project").is_none() => missing.push("MLFLOW_EXPERIMENT_ID"),
            "arize" | "opik" if value.get("space").is_none() && !is_open => missing.push(space),
            _ => {}
        }
        if missing.is_empty() && read(&value).is_none_or(|it| it.validate().is_err()) {
            missing.push("a valid address that starts with https");
        }
        Some((value, missing))
    }

    /// Where requests are kept, and whether the keys for it are set.
    fn s3(&mut self, settings: &mut Fields) -> (Value, bool) {
        let mut params = section(settings, "s3_callback_params");
        let mut get = |name| text(&mut params, name);
        let (bucket, region) = (get("s3_bucket_name"), get("s3_region_name"));
        let (path, endpoint) = (get("s3_path"), get("s3_endpoint_url"));
        let (id, key) = (get("s3_aws_access_key_id"), get("s3_aws_secret_access_key"));
        let bucket = bucket.and_then(|bucket| self.resolve(bucket));
        let mut value = json!({"bucket":bucket});
        if let Some(region) = region.and_then(|region| self.resolve(region)) {
            value["region"] = json!(region);
        }
        let path = path.and_then(|path| self.resolve(path));
        let endpoint = endpoint.and_then(|endpoint| self.resolve(endpoint));
        if let Some(path) = path.filter(|path| !path.is_empty()) {
            value["prefix"] = json!(format!("{}/", path.trim_end_matches('/')));
        }
        // Amazon's own address follows from the region.
        if let Some(endpoint) = endpoint.filter(|url| !url.contains("amazonaws.com")) {
            value["endpoint"] = json!(endpoint);
        }
        let mut names = vec!["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if id.is_some() && key.is_some() {
            names = vec![
                self.key_variable(id, "AWS_ACCESS_KEY_ID"),
                self.key_variable(key, "AWS_SECRET_ACCESS_KEY"),
            ];
            value["access_key_id_env"] = json!(names[0]);
            value["secret_access_key_env"] = json!(names[1]);
        }
        let ready = bucket.is_some() && names.iter().all(|name| self.value(name).is_some());
        self.notes.add(
            "s3",
            "",
            "keeps many requests in each file, one on each line, with other field names",
        );
        (value, ready)
    }

    /// Keys that LiteLLM reads from a secret manager: the ones that aren't set here.
    fn secret_manager(&mut self, general: &mut Fields, config: &Value) -> Option<Value> {
        let system = text(general, "key_management_system")?;
        let mut settings = section(general, "key_management_settings");
        let mut names = BTreeSet::new();
        for (field, value) in config.as_object().into_iter().flatten() {
            // Prompts can have anything in them.
            if field != "prompts" {
                variables(value, &mut names);
            }
        }
        names.retain(|name| self.value(name).is_none());
        if let Some(Value::Array(hosted)) = settings.shift_remove("hosted_keys") {
            names.retain(|name| hosted.iter().any(|hosted| hosted == name));
        }
        // One secret can hold all keys, each under its name.
        let shared = text(&mut settings, "primary_secret_name");
        let field = |name: &str, usual: Option<&str>| match &shared {
            Some(_) => json!(name),
            None => json!(usual),
        };
        let mut variables = Fields::new();
        for name in names {
            let secret = shared.as_deref().unwrap_or(&name);
            let place = match system.as_str() {
                "aws_secret_manager" => {
                    let region = text(&mut settings.clone(), "aws_region_name");
                    json!({"aws":secret,"field":field(&name, None),"region":region})
                }
                "google_secret_manager" => {
                    let project = self.value("GOOGLE_SECRET_MANAGER_PROJECT_ID");
                    let project = project.unwrap_or_else(|| "PROJECT".to_owned());
                    json!({"google":format!("projects/{project}/secrets/{secret}"),
                        "field":field(&name, None)})
                }
                "azure_key_vault" => {
                    let vault = self.value("AZURE_KEY_VAULT_URI");
                    let vault = vault.unwrap_or_else(|| "https://VAULT.vault.azure.net".to_owned());
                    // Names there have no underscores.
                    let secret = secret.replace('_', "-");
                    json!({"azure":format!("{}/secrets/{secret}", vault.trim_end_matches('/'))})
                }
                "hashicorp_vault" => {
                    let mount = self.value("HCP_VAULT_MOUNT_NAME");
                    let mount = mount.unwrap_or_else(|| "secret".to_owned());
                    let prefix = self.value("HCP_VAULT_PATH_PREFIX");
                    let prefix = prefix.map_or_else(String::new, |prefix| format!("{prefix}/"));
                    let usual = self.value("HCP_VAULT_DATA_KEY");
                    let usual = usual.unwrap_or_else(|| "key".to_owned());
                    json!({"vault":format!("{mount}/data/{prefix}{secret}"),
                        "field":field(&name, Some(&usual))})
                }
                _ => {
                    self.notes.add(
                        "general_settings.key_management_system",
                        &system,
                        "isn't supported. Set the keys as variables or files",
                    );
                    return None;
                }
            };
            variables.insert(name, place);
        }
        let sign_in = match system.as_str() {
            "hashicorp_vault" => "VAULT_ADDR and VAULT_ROLE_ID with VAULT_SECRET_ID or VAULT_TOKEN",
            "azure_key_vault" => "AZURE_TENANT_ID, AZURE_CLIENT_ID and AZURE_CLIENT_SECRET",
            "aws_secret_manager" => "the usual AWS credentials",
            _ => "the usual Google credentials",
        };
        self.notes.add(
            "general_settings.key_management_system",
            &system,
            format!("became `secrets`. The gateway signs in with {sign_in}"),
        );
        (!variables.is_empty()).then(|| json!({"variables":variables}))
    }

    /// Prompts in LiteLLM's own format. Others come from a service at each request.
    fn prompts(&mut self, file: &mut Fields) -> Fields {
        let mut found = Fields::new();
        let Some(Value::Array(list)) = file.shift_remove("prompts") else {
            return found;
        };
        for entry in list {
            let Value::Object(mut entry) = entry else {
                continue;
            };
            let id = text(&mut entry, "prompt_id").unwrap_or_default();
            let mut params = section(&mut entry, "litellm_params");
            let source = text(&mut params, "prompt_integration").unwrap_or_default();
            let content = match text(&mut params, "dotprompt_content") {
                Some(whole) => Some(front_matter(&whole)),
                None => {
                    let mut data = section(&mut params, "prompt_data");
                    let mut data = section(&mut data, &id);
                    let more = section(&mut data, "metadata");
                    text(&mut data, "content").map(|content| (more, content))
                }
            };
            let Some((mut more, content)) = content.filter(|_| source == "dotprompt") else {
                self.notes.add(
                    &format!("prompts in {source}"),
                    &id,
                    "aren't read from there. Add them in the dashboard under Prompts",
                );
                continue;
            };
            let mut prompt = json!({"messages":messages(&content)});
            if let Some(model) = text(&mut more, "model") {
                // LiteLLM allows a provider in front, which routes here don't have.
                let bare = model.split_once('/').map_or(&*model, |(_, model)| model);
                let known = [&*model, bare]
                    .into_iter()
                    .find(|name| self.groups.contains_key(*name));
                match known {
                    Some(name) => prompt["model"] = json!(name),
                    None => self.notes.add(
                        &format!("the model {model} of a prompt"),
                        &id,
                        "isn't in the model list, so the request's own model is used",
                    ),
                }
            }
            for name in ["input", "output"] {
                more.shift_remove(name);
            }
            if !more.is_empty() {
                prompt["settings"] = Value::Object(more);
            }
            let checked = serde_json::from_value::<Prompt>(prompt.clone())
                .map_err(anyhow::Error::from)
                .and_then(|checked| checked.validate(&id));
            match checked {
                Ok(()) => {
                    found.insert(id, prompt);
                }
                Err(err) => self.notes.add(
                    &format!("the prompt {id}"),
                    "",
                    format!("was left out: {err:#}"),
                ),
            }
        }
        found
    }

    /// Teams that log to a Langfuse project of their own.
    fn team_logging(&mut self, settings: &mut Fields, logging: &mut Fields) {
        let Some(Value::Array(teams)) = settings.shift_remove("default_team_settings") else {
            return;
        };
        let mut projects = Vec::new();
        let mut moved = Vec::new();
        for team in teams {
            let Value::Object(mut team) = team else {
                continue;
            };
            let id = text(&mut team, "team_id").unwrap_or_default();
            let project = text(&mut team, "langfuse_public_key");
            let project = project.and_then(|project| self.resolve(project));
            let key = text(&mut team, "langfuse_secret")
                .or_else(|| text(&mut team, "langfuse_secret_key"));
            let host = text(&mut team, "langfuse_host").and_then(|host| self.resolve(host));
            let (Some(project), Some(key), false) = (project, key, id.is_empty()) else {
                self.notes.add(
                    "litellm_settings.default_team_settings",
                    &id,
                    "has no complete Langfuse project, which is the only kind that is converted",
                );
                continue;
            };
            let key = self.key_variable(Some(key), "LANGFUSE_SECRET_KEY");
            let host = host.unwrap_or_else(|| "https://cloud.langfuse.com".to_owned());
            projects.push(json!({"url":host,"project":project,"secret_key_env":key,
                "only":{"teams":[id]}}));
            moved.push(id);
        }
        if projects.is_empty() {
            return;
        }
        self.notes.add(
            "langfuse in default_team_settings",
            "",
            "became Langfuse projects with `only`. Teams go by name there, so put in the names if \
             these are LiteLLM's IDs",
        );
        // LiteLLM sends a team's requests to its own project instead of the shared one.
        if let Some(mut shared) = logging.shift_remove("langfuse") {
            shared["except"] = json!({"teams":moved});
            projects.insert(0, shared);
        }
        logging.insert("langfuse".to_owned(), json!(projects));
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

    fn convert(
        mut self,
        mut file: Fields,
        monthly: i64,
        rows: agents::Rows,
    ) -> Result<(Converted, Notes)> {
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
        self.tags_route = file
            .get("router_settings")
            .is_some_and(|router| router["enable_tag_filtering"] == true);
        let has_agents = ["agents", "agent_list"].iter().any(|name| {
            let agents = file.get(*name).and_then(Value::as_array);
            agents.is_some_and(|agents| !agents.is_empty())
        });
        let list = match file.shift_remove("model_list") {
            Some(list) => list,
            None if has_agents || !rows.agents.is_empty() => json!([]),
            None => bail!("this file has no model_list and no agents"),
        };
        self.models(list)?;
        let mut settings = section(&mut file, "litellm_settings");
        let mut router = section(&mut file, "router_settings");
        let mut general = section(&mut file, "general_settings");
        let servers = self.mcp(&mut file, &mut settings);
        let guardrails = self.guardrails(&mut file, &mut settings);
        let agents = self.agents(&mut file, &mut settings, &mut general, rows);
        self.all_set()?;
        ensure!(
            !self.routes.is_empty() || !agents.is_empty(),
            "no model could be converted"
        );

        for (name, members) in &self.groups {
            if members.len() > 1 {
                let routes: BTreeMap<_, _> = members.iter().cloned().collect();
                self.pools.insert(name.clone(), json!({"routes":routes}));
            }
        }
        let retries = number(&mut router, "num_retries").or(number(&mut settings, "num_retries"));
        let cooldown = number(&mut router, "cooldown_time");
        let allowed =
            number(&mut router, "allowed_fails").or(number(&mut settings, "allowed_fails"));
        let (timeout, overall) = (
            number(&mut router, "timeout"),
            number(&mut settings, "request_timeout"),
        );
        if let (Some(timeout), Some(overall)) = (timeout, overall) {
            if timeout.to_bits() != overall.to_bits() {
                self.notes.add(
                    "request_timeout",
                    "every route",
                    format!("isn't used, because the router's timeout of {timeout} seconds is"),
                );
            }
        }
        let timeout = timeout.or(overall);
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
            if let Some(allowed) = allowed.filter(|allowed| *allowed >= 1.0) {
                route["allowed_failures"] = json!(allowed as u32);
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
        for section in [&mut router, &mut settings] {
            let Some(list) = section.shift_remove("content_policy_fallbacks") else {
                continue;
            };
            if list.as_array().is_some_and(|list| !list.is_empty()) {
                self.notes.add(
                    "content_policy_fallbacks",
                    "",
                    "joined the other fallbacks, which also serve when a provider refuses a prompt \
                     for its content",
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
        self.finish_routing(&mut router);
        self.forward_headers(&mut settings, &mut general);
        router.shift_remove("enable_tag_filtering");
        let passed = self.pass_through(&mut general);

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
        if !guardrails.is_empty() {
            config["guardrails"] = Value::Object(guardrails);
        }
        let has_servers = !servers.is_empty();
        if has_servers {
            config["mcp_servers"] = Value::Object(servers);
        }
        let agent_names: BTreeSet<String> = agents.keys().cloned().collect();
        if !agents.is_empty() {
            config["agents"] = Value::Object(agents);
        }
        if let Some(search) = self.tool_search(&mut settings) {
            config["mcp"] = search;
        }
        let (cache_seconds, cache_similarity, cache) = self.cache(&mut settings)?;
        if let Some(cache) = cache {
            config["cache"] = cache;
        }
        let adjustments = self.adjustments(&mut settings);
        if !adjustments.is_empty() {
            config["price_adjustments"] = Value::Object(adjustments);
        }
        if let Some(jwt) = self.tokens(&mut general) {
            config["jwt"] = jwt;
        }
        if general.shift_remove("custom_auth").is_some() {
            self.notes.add(
                "general_settings.custom_auth",
                "",
                "is Python code that can't run here; `key_webhook` asks a service of yours instead",
            );
        }
        for (name, value) in section(&mut router, "provider_budget_config") {
            let known = PROVIDERS.iter().find(|(there, ..)| *there == name);
            let mut value = value.as_object().cloned().unwrap_or_default();
            let budget = number(&mut value, "budget_limit").or(number(&mut value, "max_budget"));
            let (Some((_, here, _)), Some(budget)) = (known, budget) else {
                self.notes.add(
                    "router_settings.provider_budget_config",
                    &name,
                    "names a provider that isn't here",
                );
                continue;
            };
            let period = text(&mut value, "time_period").or(text(&mut value, "budget_duration"));
            let mut new = Limits::default();
            put_budget(&mut new, budget.max(0.000_001), period.as_deref());
            let limits = self
                .whole
                .per_provider
                .entry((*here).to_owned())
                .or_default();
            // Some of LiteLLM's providers are one here, and then the lower budget holds for all.
            let mut is_shared = false;
            for (budget, new) in [
                (&mut limits.budget_micros, new.budget_micros),
                (&mut limits.daily_budget_micros, new.daily_budget_micros),
                (&mut limits.weekly_budget_micros, new.weekly_budget_micros),
                (&mut limits.monthly_budget_micros, new.monthly_budget_micros),
            ] {
                is_shared |= budget.is_some() && new.is_some();
                *budget = match (*budget, new) {
                    (Some(budget), Some(new)) => Some(budget.min(new)),
                    (budget, new) => budget.or(new),
                };
            }
            if is_shared {
                self.notes.add(
                    "router_settings.provider_budget_config",
                    &name,
                    format!("shares the lower budget with others that are also {here} here"),
                );
            }
        }
        if let Some(budget) = number(&mut settings, "max_end_user_budget") {
            self.whole.per_customer.budget_micros = Some(micros(budget).max(1));
        }
        let mut own_callbacks = section(&mut file, "callback_settings");
        let logging = self.logging(&mut settings, &mut general, &mut own_callbacks);
        self.notes.leftovers("callback_settings", &own_callbacks);
        self.all_set()?;
        if !logging.is_empty() {
            config["logging"] = Value::Object(logging);
        }
        let checks = general.shift_remove("background_health_checks");
        let every = whole(&mut general, "health_check_interval").unwrap_or(300);
        if checks == Some(Value::Bool(true)) {
            config["health_checks"] = json!({"every_seconds":every.max(30)});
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
                allowed_mcp: has_servers.then(|| vec!["*".to_owned()]),
                allowed_agents: (!agent_names.is_empty()).then(|| vec!["*".to_owned()]),
                cache_similarity,
                ..App::default()
            };
            app.set_limits(&limits);
            config["apps"] = json!({"master":app});
        }
        self.secrets
            .insert("RELAYORB_ADMIN_KEY".to_owned(), super::keys::generate());
        config["admin_key_env"] = json!("RELAYORB_ADMIN_KEY");
        config["own_model_names"] = json!(true);
        config["routes"] = json!(self.routes);
        if !passed.is_empty() {
            config["pass_through"] = Value::Object(passed);
        }
        if !self.pools.is_empty() {
            config["pools"] = json!(self.pools);
        }
        let prompts = self.prompts(&mut file);
        if !prompts.is_empty() {
            config["prompts"] = Value::Object(prompts);
        }
        if let Some(secrets) = self.secret_manager(&mut general, &config) {
            config["secrets"] = secrets;
        }
        let mut access = BTreeMap::new();
        let mut groups = BTreeMap::new();
        for (name, mut models) in std::mem::take(&mut self.access) {
            models.retain(|model| self.groups.contains_key(model));
            models.dedup();
            if models.is_empty() {
                continue;
            }
            let is_free = !self.routes.contains_key(&name) && !self.groups.contains_key(&name);
            if is_free && valid_label(&name) && !name.contains('*') {
                groups.insert(name, models);
            } else {
                access.insert(name, models);
            }
        }
        if !groups.is_empty() {
            config["model_groups"] = json!(groups);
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
                whole: Whole {
                    limits,
                    ..self.whole
                },
                has_own_budget: own_budget,
                access,
                names: self.groups.into_keys().chain(groups.into_keys()).collect(),
                agents: agent_names,
                has_database,
                cache_seconds,
                known: self.known,
                tags_route: self.tags_route,
                cache_similarity,
            },
            self.notes,
        ))
    }
}

/// Splits a `.prompt` file into its settings and its text.
fn front_matter(whole: &str) -> (Fields, String) {
    let parts = whole
        .trim_start()
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("\n---"));
    let Some((settings, content)) = parts else {
        return (Fields::new(), whole.to_owned());
    };
    let settings = serde_yaml_ng::from_str(settings).unwrap_or_default();
    (settings, content.to_owned())
}

/// Lines that begin with a role start a message. Without any, all of it is from the user.
fn messages(content: &str) -> Vec<Value> {
    let mut all: Vec<(&str, String)> = Vec::new();
    for line in content.trim().lines() {
        let role = line.split_once(':').and_then(|(role, rest)| {
            let role = match role.trim().to_lowercase().as_str() {
                "system" | "developer" => "system",
                "user" => "user",
                "assistant" => "assistant",
                _ => return None,
            };
            Some((role, rest.trim_start().to_owned()))
        });
        match (role, all.last_mut()) {
            (Some(message), _) => all.push(message),
            (None, Some((_, text))) => {
                text.push('\n');
                text.push_str(line);
            }
            (None, None) => all.push(("user", line.to_owned())),
        }
    }
    all.into_iter()
        .map(|(role, text)| json!({"role":role,"content":text.trim()}))
        .collect()
}

/// The variables that a config names.
fn variables(config: &Value, names: &mut BTreeSet<String>) {
    match config {
        Value::Object(fields) => {
            for (field, value) in fields {
                match value.as_str() {
                    Some(name) if field.ends_with("_env") => {
                        names.insert(name.to_owned());
                    }
                    _ => variables(value, names),
                }
            }
        }
        // Such as the header `Bearer ${TOKEN}`.
        Value::String(text) => {
            let parts = text.split("${").skip(1);
            let named = parts.filter_map(|part| Some(part.split_once('}')?.0));
            names.extend(
                named
                    .filter(|name| {
                        !name.is_empty()
                            && name
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    })
                    .map(str::to_owned),
            );
        }
        Value::Array(list) => list.iter().for_each(|value| variables(value, names)),
        _ => {}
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
    read_prompts(path, &mut fields)?;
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

/// Puts the text of prompts that are in files of their own into the config.
fn read_prompts(path: &Path, fields: &mut Fields) -> Result<()> {
    let folder = fields
        .get("litellm_settings")
        .and_then(|settings| settings["global_prompt_directory"].as_str())
        .map(|folder| path.with_file_name(folder));
    if let Some(Value::Object(settings)) = fields.get_mut("litellm_settings") {
        settings.shift_remove("global_prompt_directory");
    }
    let Some(Value::Array(prompts)) = fields.get_mut("prompts") else {
        return Ok(());
    };
    for prompt in prompts {
        let id = prompt["prompt_id"].as_str().unwrap_or_default().to_owned();
        let params = &mut prompt["litellm_params"];
        if params["prompt_integration"] != "dotprompt"
            || !params["dotprompt_content"].is_null()
            || !params["prompt_data"].is_null()
        {
            continue;
        }
        let file = match params["prompt_file"].as_str() {
            Some(file) => path.with_file_name(file),
            None => match &folder {
                Some(folder) => folder.join(format!("{id}.prompt")),
                None => continue,
            },
        };
        let text = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
        params["dotprompt_content"] = json!(text);
    }
    Ok(())
}

/// Rows of LiteLLM's tables as JSON, whatever columns its version has.
struct Tables {
    keys: Vec<Fields>,
    teams: Vec<Fields>,
    users: Vec<Fields>,
    budgets: BTreeMap<String, Fields>,
    models: Vec<Fields>,
    /// Provider keys that several models share.
    credentials: Vec<Fields>,
    /// What keys, teams and users may use besides models, by ID.
    permissions: BTreeMap<String, Fields>,
    mcp_servers: Vec<Fields>,
    agents: agents::Rows,
    guardrails: Vec<Fields>,
    /// What people may use of their teams' money.
    members: Vec<Fields>,
    customers: Vec<Fields>,
    tags: Vec<Fields>,
    organizations: Vec<Fields>,
    /// Who has which role in an organization.
    organization_members: Vec<Fields>,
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
            // Older versions don't have all tables.
            let mut maybe = |table: &str| -> Result<Vec<Fields>> {
                let found = rows("pg_tables", &format!("WHERE tablename='{table}'"))?;
                if found.is_empty() {
                    return Ok(Vec::new());
                }
                rows(table, "")
            };
            let permissions = maybe("LiteLLM_ObjectPermissionTable")?
                .into_iter()
                .filter_map(|mut row| Some((text(&mut row, "object_permission_id")?, row)))
                .collect();
            let mcp_servers = maybe("LiteLLM_MCPServerTable")?;
            let guardrails = maybe("LiteLLM_GuardrailsTable")?;
            let agents = agents::Rows {
                agents: maybe("LiteLLM_AgentsTable")?,
                groups: maybe("LiteLLM_AccessGroupTable")?,
            };
            let tags = maybe("LiteLLM_TagTable")?;
            let credentials = maybe("LiteLLM_CredentialsTable")?;
            let organization_members = maybe("LiteLLM_OrganizationMembership")?;
            Ok(Tables {
                permissions,
                mcp_servers,
                agents,
                guardrails,
                keys: rows("LiteLLM_VerificationToken", "ORDER BY created_at")?,
                teams: rows("LiteLLM_TeamTable", "ORDER BY created_at")?,
                users: rows("LiteLLM_UserTable", "ORDER BY user_id")?,
                budgets: rows("LiteLLM_BudgetTable", "")?
                    .into_iter()
                    .filter_map(|mut row| Some((text(&mut row, "budget_id")?, row)))
                    .collect(),
                models: rows("LiteLLM_ProxyModelTable", "ORDER BY created_at")?,
                credentials,
                members: rows("LiteLLM_TeamMembership", "WHERE budget_id IS NOT NULL")?,
                customers: rows("LiteLLM_EndUserTable", "ORDER BY user_id")?,
                tags,
                organizations: rows("LiteLLM_OrganizationTable", "ORDER BY created_at")?,
                organization_members,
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
    organizations: Vec<(String, Organization, i64)>,
    users: Vec<(String, User, i64)>,
    customers: Vec<(String, Customer, i64)>,
    tags: Vec<(String, Tag, i64)>,
    /// Keys that no longer work in LiteLLM.
    stopped: Vec<[u8; 32]>,
    /// The IDs that teams and users had, with their kind and their name here.
    ids: Vec<(&'static str, String, String)>,
    /// Teams that don't take part in some guardrails, or in none.
    left_out: Vec<(String, Option<Vec<String>>)>,
}

/// What everything together may spend in a month if the old config doesn't say it.
const USUAL_LIMIT: i64 = 100_000_000;

/// What the budgets of all teams, and of the keys and users without one, add up to in a month.
fn budgets_a_month(people: &People) -> i64 {
    let month = |limits: Limits| {
        let days = limits
            .daily_budget_micros
            .map(|most| most.saturating_mul(31));
        let weeks = limits
            .weekly_budget_micros
            .map(|most| most.saturating_mul(5));
        let all = [
            limits.monthly_budget_micros,
            days,
            weeks,
            limits.budget_micros,
        ];
        all.into_iter().flatten().min().unwrap_or(0)
    };
    let of = |organization: Option<&String>| {
        let teams = people.teams.iter();
        let teams = teams.filter(move |(_, team, _)| team.organization.as_ref() == organization);
        teams
            .map(|(_, team, _)| month(team.limits.clone()))
            .collect::<Vec<_>>()
    };
    let organizations = people.organizations.iter().map(|(name, one, _)| {
        let (whole, teams) = (month(one.limits.clone()), of(Some(name)));
        let sum = teams.iter().copied().fold(0, i64::saturating_add);
        // A team without a budget can use all that the organization has.
        match whole {
            0 => sum,
            whole if teams.contains(&0) || teams.is_empty() => whole,
            whole => whole.min(sum),
        }
    });
    let teams = of(None).into_iter().chain(organizations);
    let users = people
        .users
        .iter()
        .map(|(_, user, _)| month(user.limits.clone()));
    let keys = people.keys.iter().map(|key| &key.app);
    let keys = keys.filter(|app| app.team.is_none() && app.user.is_none());
    teams
        .chain(users)
        .chain(keys.map(|app| month(app.limits())))
        .fold(0, i64::saturating_add)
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
    /// A shared budget fills in what a row doesn't say.
    fn fill(&self, row: &mut Fields) {
        if let Some(shared) = text(row, "budget_id").and_then(|id| self.budgets.get(&id)) {
            for (name, value) in shared {
                if row.get(name).is_none_or(Value::is_null) {
                    row.insert(name.clone(), value.clone());
                }
            }
        }
    }

    fn limits(&mut self, row: &mut Fields, place: &str) -> Limits {
        self.fill(row);
        let is_stopped = Self::is_stopped(row);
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
        let several = match row.shift_remove("budget_limits") {
            Some(Value::String(text)) => serde_json::from_str(&text).unwrap_or_default(),
            several => several.unwrap_or_default(),
        };
        for one in several.as_array().into_iter().flatten() {
            let mut one = one.as_object().cloned().unwrap_or_default();
            let Some(budget) = number(&mut one, "max_budget") else {
                continue;
            };
            let duration = text(&mut one, "budget_duration");
            let mut other = Limits::default();
            put_budget(&mut other, budget.max(0.000_001), duration.as_deref());
            // Two of them can be for the same period here. The lower one holds.
            for (mine, new) in [
                (&mut limits.budget_micros, other.budget_micros),
                (&mut limits.daily_budget_micros, other.daily_budget_micros),
                (&mut limits.weekly_budget_micros, other.weekly_budget_micros),
                (
                    &mut limits.monthly_budget_micros,
                    other.monthly_budget_micros,
                ),
            ] {
                *mine = mine.iter().copied().chain(new).min();
            }
        }
        // No limit can be 0 here, and none at all would let everything through.
        if is_stopped {
            limits.budget_micros = Some(1);
            self.notes.add(
                "limits of 0",
                place,
                "became a budget of a millionth of a dollar, which refuses everything that costs something",
            );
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
        let known = [
            "alias",
            "allowed_model_region",
            "default_model",
            "description",
            "expires",
            "litellm_budget_table",
            "model_info",
            "object_permission_id",
            "project_id",
            "tag_name",
            "token",
            "user_email",
            "user_role",
        ];
        let left = row
            .iter()
            .filter(|(name, _)| !PLAIN.contains(&name.as_str()) && !known.contains(&name.as_str()));
        let within = row.get("metadata").and_then(Value::as_object);
        let within = within.into_iter().flatten().filter(|(name, _)| {
            ["limit", "budget", "guardrail", "allowed", "rpm", "tpm"]
                .iter()
                .any(|part| name.contains(part))
        });
        for (field, _) in left.chain(within).filter(|(_, value)| is_set(value)) {
            self.notes.add(field, place, "isn't enforced here");
        }
        limits
    }

    /// The limits on single models, which are in a column and in two lists in the metadata.
    fn per_model(&mut self, row: &mut Fields, place: &str) -> BTreeMap<String, Limits> {
        let mut found: BTreeMap<String, Limits> = BTreeMap::new();
        let mut budgets = section(row, "model_max_budget");
        if let Some(Value::Object(metadata)) = row.get_mut("metadata") {
            budgets.extend(section(metadata, "model_max_budget"));
            for (model, most) in section(metadata, "model_rpm_limit") {
                let most = most
                    .as_u64()
                    .map(|most| most.clamp(1, u32::MAX.into()) as u32);
                found.entry(model).or_default().requests_per_minute = most;
            }
            for (model, most) in section(metadata, "model_tpm_limit") {
                found.entry(model).or_default().tokens_per_minute =
                    most.as_u64().map(|most| most.max(1));
            }
        }
        for (model, budget) in budgets {
            let mut budget = match budget {
                Value::Object(budget) => budget,
                amount => [("max_budget".to_owned(), amount)].into_iter().collect(),
            };
            let amount = number(&mut budget, "max_budget").or(number(&mut budget, "budget_limit"));
            let period = text(&mut budget, "budget_duration").or(text(&mut budget, "time_period"));
            if let Some(amount) = amount {
                let limits = found.entry(model).or_default();
                put_budget(limits, amount.max(0.000_001), period.as_deref());
            }
        }
        // Agents are among the models here, with another word in front.
        let (agents, mut found): (BTreeMap<_, _>, BTreeMap<_, _>) =
            (found.into_iter()).partition(|(model, _)| model.starts_with("a2a_agent/"));
        for (name, mut limits) in agents {
            let own = name.trim_start_matches("a2a_agent/");
            if limits.tokens_per_minute.take().is_some() {
                let note = "aren't here for single agents";
                self.notes.add("limits on tokens per minute", place, note);
            }
            match self.converted.known.agents.named(own) {
                Some(own) if limits.any() => {
                    found.insert(format!("{AGENT_PREFIX}{own}"), limits);
                }
                Some(_) => {}
                None => {
                    let note = "are about agents that aren't here";
                    self.notes.add("limits on single agents", place, note);
                }
            }
        }
        found.retain(|model, limits| {
            if model.starts_with(AGENT_PREFIX) {
                return true;
            }
            // LiteLLM also takes the provider's name in front of a model.
            let known = self.converted.names.contains(model);
            if !known {
                let note = "are about models that aren't here";
                self.notes.add("limits on single models", place, note);
            }
            known && limits.any()
        });
        found
    }

    /// Whether LiteLLM lets this row send nothing at all.
    fn is_stopped(row: &Fields) -> bool {
        ["rpm_limit", "tpm_limit", "max_parallel_requests"]
            .iter()
            .any(|name| row.get(*name).and_then(Value::as_f64) == Some(0.0))
    }

    /// Takes out what `is_stopped` saw, for those that are blocked here instead.
    fn without_zeros(row: &mut Fields) {
        for name in ["rpm_limit", "tpm_limit", "max_parallel_requests"] {
            if row.get(name).and_then(Value::as_f64) == Some(0.0) {
                row.shift_remove(name);
            }
        }
    }

    /// Whether a key may call models. LiteLLM can limit keys to other parts of its API.
    fn calls_models(row: &Fields) -> bool {
        let routes = row.get("allowed_routes").and_then(Value::as_array);
        routes.is_none_or(|routes| {
            routes.is_empty()
                || routes
                    .iter()
                    .filter_map(Value::as_str)
                    .any(Self::is_model_route)
        })
    }

    fn is_model_route(route: &str) -> bool {
        const GROUPS: [&str; 5] = [
            "llm_api_routes",
            "openai_routes",
            "anthropic_routes",
            "google_routes",
            "mapped_pass_through_routes",
        ];
        const FIRST: [&str; 33] = [
            "*",
            "anthropic",
            "assistants",
            "audio",
            "azure",
            "azure_ai",
            "batches",
            "bedrock",
            "chat",
            "cohere",
            "completions",
            "deployments",
            "embeddings",
            "engines",
            "files",
            "fine_tuning",
            "gemini",
            "images",
            "interactions",
            "messages",
            "mistral",
            "moderations",
            "ocr",
            "openai",
            "realtime",
            "rerank",
            "responses",
            "search",
            "threads",
            "vector_stores",
            "vertex_ai",
            "videos",
            "vllm",
        ];
        let Some(path) = route.strip_prefix('/') else {
            return GROUPS.contains(&route) || route == "*";
        };
        let mut parts = path.split('/');
        let mut first = parts.next().unwrap_or_default();
        if matches!(first, "v1" | "v2" | "v1beta" | "openai_passthrough") {
            // `/v1` alone isn't a path that anything has.
            first = parts.next().unwrap_or_default();
        }
        // Google has the call behind the model's name.
        let is_call = first == "models" && (path.contains(':') || path.contains("Content"));
        FIRST.contains(&first) || is_call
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

    fn grants(
        &mut self,
        row: &Fields,
        permissions: &BTreeMap<String, Fields>,
        place: &str,
    ) -> Option<Vec<String>> {
        let id = row.get("object_permission_id")?.as_str()?;
        let permission = permissions.get(id);
        self.converted.known.grants(permission, place, self.notes)
    }

    fn agents(
        &mut self,
        row: &Fields,
        permissions: &BTreeMap<String, Fields>,
        place: &str,
    ) -> Option<Vec<String>> {
        let id = row.get("object_permission_id").and_then(Value::as_str);
        let permission = id.and_then(|id| permissions.get(id));
        let (known, agents) = (&self.converted.known.agents, &self.converted.agents);
        known.grants(row, permission, agents, place, self.notes)
    }

    fn rails(&mut self, row: &Fields, place: &str) -> Vec<String> {
        self.converted.known.rails(row, place, self.notes)
    }

    fn run(&mut self, tables: Tables) -> People {
        let mut people = People::default();
        let (mut key_names, mut team_names) = (BTreeSet::new(), BTreeSet::new());
        key_names.insert("master".to_owned());
        let (mut teams, mut users) = (BTreeMap::new(), BTreeMap::new());
        let mut roles: Vec<(String, String, TeamRole)> = Vec::new();
        let mut closed = BTreeSet::new();
        let mut shares: BTreeMap<String, Vec<Fields>> = BTreeMap::new();
        for mut row in tables.members {
            if let Some(team) = text(&mut row, "team_id") {
                shares.entry(team).or_default().push(row);
            }
        }
        let (mut organizations, mut taken) = (BTreeMap::new(), BTreeSet::new());
        for mut row in tables.organizations {
            let Some(id) = text(&mut row, "organization_id") else {
                continue;
            };
            self.fill(&mut row);
            let alias = text(&mut row, "organization_alias").unwrap_or_else(|| id.clone());
            let name = unused(simple_name(&alias), &mut taken);
            let place = format!("organization {name}");
            let disabled = Self::is_stopped(&row);
            Self::without_zeros(&mut row);
            let one = Organization {
                per_model: self.per_model(&mut row, &place),
                limits: self.limits(&mut row, &place),
                allowed_routes: self.routes(&mut row, &place),
                allowed_mcp: self.grants(&row, &tables.permissions, &place),
                allowed_agents: self.agents(&row, &tables.permissions, &place),
                guardrails: self.rails(&row, &place),
                disabled,
                ..Organization::default()
            };
            let spent = micros(number(&mut row, "spend").unwrap_or_default());
            organizations.insert(id, name.clone());
            people.organizations.push((name, one, spent));
        }
        let mut runs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for mut row in tables.organization_members {
            let organization = text(&mut row, "organization_id");
            let organization = organization.and_then(|id| organizations.get(&id));
            let (Some(name), Some(user)) = (organization, text(&mut row, "user_id")) else {
                continue;
            };
            if row.get("user_role").and_then(Value::as_str) == Some("org_admin") {
                runs.entry(user.clone()).or_default().insert(name.clone());
            }
            if row.get("budget_id").is_some_and(|budget| !budget.is_null()) {
                self.notes.add(
                    "budgets of people within an organization",
                    name,
                    "have no equivalent. Give the person a budget, or a share of a team",
                );
            }
        }
        // A person's share needs their name here, which comes later.
        let mut own_shares = Vec::new();
        for mut row in tables.teams {
            let Some(id) = text(&mut row, "team_id") else {
                continue;
            };
            self.fill(&mut row);
            let alias = text(&mut row, "team_alias").unwrap_or_else(|| id.clone());
            let name = unused(simple_name(&alias), &mut team_names);
            if row.get("blocked") == Some(&Value::Bool(true)) || Self::is_stopped(&row) {
                closed.insert(id);
                self.notes
                    .add("blocked teams", &name, "were left out with their keys");
                continue;
            }
            let place = format!("team {name}");
            let per_model = self.per_model(&mut row, &place);
            let metadata = row.get_mut("metadata").and_then(Value::as_object_mut);
            let usual = metadata.and_then(|metadata| {
                metadata.shift_remove("team_member_key_duration");
                text(metadata, "team_member_budget_id")
            });
            let mut share = |budget: Option<String>| {
                let mut row = Fields::new();
                row.insert("budget_id".to_owned(), json!(budget));
                self.limits(&mut row, &format!("members of {place}"))
            };
            let per_member = share(usual.clone());
            for mut member in shares.remove(&id).unwrap_or_default() {
                let budget = text(&mut member, "budget_id");
                if budget != usual {
                    if let Some(user) = text(&mut member, "user_id") {
                        own_shares.push((name.clone(), user, share(budget)));
                    }
                }
            }
            people
                .left_out
                .push((name.clone(), self.converted.known.left_out(&row)));
            let organization = row.get("organization_id").and_then(Value::as_str);
            let organization = organization.and_then(|id| organizations.get(id).cloned());
            let team = Team {
                per_model,
                organization,
                per_member,
                limits: self.limits(&mut row, &format!("team {name}")),
                allowed_routes: self.routes(&mut row, &format!("team {name}")),
                allowed_mcp: self.grants(&row, &tables.permissions, &format!("team {name}")),
                allowed_agents: self.agents(&row, &tables.permissions, &place),
                guardrails: self.rails(&row, &format!("team {name}")),
                ..Team::default()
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
            if id != name {
                people.ids.push(("team", id.clone(), name.clone()));
            }
            teams.insert(id, name.clone());
            people.teams.push((name, team, spent));
        }
        let mut user_names = BTreeSet::new();
        for mut row in tables.users {
            let Some(id) = text(&mut row, "user_id") else {
                continue;
            };
            // Every proxy has this one for its master key.
            if ["default_user_id", "litellm-proxy-budget"].contains(&id.as_str()) {
                continue;
            }
            let name = text(&mut row, "user_email").unwrap_or_else(|| id.clone());
            let name = name
                .to_ascii_lowercase()
                .replace(|letter: char| !super::people::fits_user(letter), "-");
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
            self.fill(&mut row);
            let disabled = Self::is_stopped(&row);
            Self::without_zeros(&mut row);
            if self.agents(&row, &tables.permissions, &place).is_some() {
                let note = "were left out, because LiteLLM doesn't enforce them";
                self.notes.add("lists of agents of users", &place, note);
            }
            let user = User {
                role,
                per_model: self.per_model(&mut row, &place),
                limits: self.limits(&mut row, &place),
                allowed_routes: self.routes(&mut row, &place),
                allowed_mcp: self.grants(&row, &tables.permissions, &place),
                guardrails: self.rails(&row, &place),
                teams: roles
                    .iter()
                    .filter(|(user, ..)| *user == id)
                    .map(|(_, team, role)| (team.clone(), *role))
                    .collect(),
                disabled,
                organizations: runs.remove(&id).unwrap_or_default(),
                ..User::default()
            };
            let spent = micros(number(&mut row, "spend").unwrap_or_default());
            if id != name {
                people.ids.push(("user", id.clone(), name.clone()));
            }
            users.insert(id, name.clone());
            people.users.push((name, user, spent));
        }
        for (team, user, limits) in own_shares {
            let team = people.teams.iter_mut().find(|(name, ..)| *name == team);
            if let (Some((_, team, _)), Some(user)) = (team, users.get(&user)) {
                team.members.insert(user.clone(), limits);
            }
        }
        for mut row in tables.customers {
            self.fill(&mut row);
            let blocked = row.get("blocked") == Some(&Value::Bool(true)) || Self::is_stopped(&row);
            Self::without_zeros(&mut row);
            let (Some(name), note) = (text(&mut row, "user_id"), text(&mut row, "alias")) else {
                continue;
            };
            let customer = Customer {
                limits: self.limits(&mut row, &format!("customer {name}")),
                blocked,
                note: note.unwrap_or_default(),
            };
            let spent = micros(number(&mut row, "spend").unwrap_or_default());
            if valid_label(&name) {
                people.customers.push((name, customer, spent));
            } else {
                self.notes
                    .add("customers with odd names", &name, "were left out");
            }
        }
        for mut row in tables.tags {
            let Some(name) = text(&mut row, "tag_name").filter(|name| valid_label(name)) else {
                continue;
            };
            let limits = self.limits(&mut row, &format!("tag {name}"));
            let spent = micros(number(&mut row, "spend").unwrap_or_default());
            people.tags.push((name, Tag { limits }, spent));
        }
        for mut row in tables.keys {
            self.fill(&mut row);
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
                self.notes.add(
                    "keys that are blocked, expired or for administration only",
                    &name,
                    "were left out",
                );
                continue;
            }
            let place = format!("key {name}");
            let per_model = self.per_model(&mut row, &place);
            let mut metadata = section(&mut row, "metadata");
            let mut tags: Vec<String> = match metadata.shift_remove("tags") {
                Some(Value::Array(tags)) => tags
                    .iter()
                    .filter_map(|tag| Some(tag.as_str()?.to_owned()))
                    .filter(|tag| valid_label(tag))
                    // It stands for deployments without a tag.
                    .filter(|tag| !(self.converted.tags_route && tag == "default"))
                    .collect(),
                _ => Vec::new(),
            };
            tags.truncate(MOST_TAGS);
            let extra = number(&mut metadata, "temp_budget_increase");
            let until = text(&mut metadata, "temp_budget_expiry");
            let extra = extra.zip(until.and_then(|until| epoch_ms(&until)));
            row.insert("metadata".to_owned(), Value::Object(metadata.clone()));
            let mut limits = self.limits(&mut row, &place);
            if limits.budgets().iter().any(Option::is_some) {
                limits.temporary_budget = extra
                    .filter(|(add, until)| *add > 0.0 && *until > now_ms())
                    .map(|(add, until_ms)| Temporary {
                        add_micros: micros(add),
                        until_ms,
                    });
            }
            if serde_json::to_string(&metadata).is_ok_and(|text| text.len() > 16_000) {
                self.notes
                    .add("metadata", &place, "is too long, so it was left out");
                metadata.clear();
            }
            let mut app = App {
                per_model,
                tags,
                metadata,
                allowed_routes: self.routes(&mut row, &place),
                team: team.and_then(|team| teams.get(&team).cloned()),
                user: text(&mut row, "user_id").and_then(|user| users.get(&user).cloned()),
                cache_ttl_seconds: self.converted.cache_seconds,
                allowed_mcp: self.grants(&row, &tables.permissions, &place),
                allowed_agents: self.agents(&row, &tables.permissions, &place),
                guardrails: self.rails(&row, &place),
                cache_similarity: self.converted.cache_similarity,
                ..App::default()
            };
            if app.allowed_routes.is_empty() {
                app.allowed_routes.push("*".to_owned());
            }
            let alone = row.get("organization_id").and_then(Value::as_str);
            if let Some(above) = alone.and_then(|id| organizations.get(id)) {
                if app.team.is_none() {
                    self.notes.add(
                        "keys of an organization without a team",
                        &name,
                        format!(
                            "isn't held to the limits of {above}, which hold for teams. Put it in a team there"
                        ),
                    );
                }
            }
            app.set_limits(&limits);
            let of_team = app.team.as_ref().and_then(|team| {
                let (_, team, _) = people.teams.iter().find(|(name, ..)| name == team)?;
                team.allowed_agents.as_ref()
            });
            let open = !self.converted.agents.is_empty() && !self.converted.known.agents.denies;
            if app.allowed_agents.is_none() && of_team.is_none() && open {
                // LiteLLM lets a key use every agent unless someone says otherwise.
                app.allowed_agents = Some(vec!["*".to_owned()]);
                self.notes.add(
                    "keys that may use every agent",
                    &name,
                    "keep that. `relayorb gateway key update NAME --agent AGENT` narrows it",
                );
            }
            if let Some(agent) = row.get("agent_id").and_then(Value::as_str) {
                self.notes.add(
                    "keys that belong to an agent",
                    agent,
                    "still pay for what the agent does. To count it for whoever calls the agent, \
                     list `models` at the agent and let it send its x-relayorb-pass header along",
                );
            }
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
        for (kind, name, rows) in [
            ("MCP servers", "server_name", &tables.mcp_servers),
            ("guardrails", "guardrail_name", &tables.guardrails),
        ] {
            let names: Vec<&str> = rows
                .iter()
                .filter_map(|row| row.get(name)?.as_str())
                .collect();
            if !names.is_empty() {
                self.notes.add(
                    &format!("{kind} added in LiteLLM's dashboard"),
                    &names.join(", "),
                    "have their secrets encrypted there; add them by hand",
                );
            }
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
    whole: &mut Option<Whole>,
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
    for (name, one, _) in &people.organizations {
        if differs("organization", name, serde_json::to_string(one)?) {
            clashes.push(format!("organization {name}"));
        }
    }
    for (name, user, _) in &people.users {
        if differs("user", name, serde_json::to_string(user)?) {
            clashes.push(format!("user {name}"));
        }
    }
    for (name, customer, _) in &people.customers {
        if differs("customer", name, serde_json::to_string(customer)?) {
            clashes.push(format!("customer {name}"));
        }
    }
    for (name, tag, _) in &people.tags {
        if differs("tag", name, serde_json::to_string(tag)?) {
            clashes.push(format!("tag {name}"));
        }
    }
    if here.contains_key(&("all".to_owned(), String::new())) {
        *whole = None;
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

fn save(ledger: &Ledger, people: People, whole: Option<Whole>) -> Result<()> {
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
        if let Some(whole) = whole {
            put("all", "", serde_json::to_string(&whole)?)?;
        }
        for (name, one, _) in &people.organizations {
            put("organization", name, serde_json::to_string(one)?)?;
        }
        for (name, team, _) in &people.teams {
            put("team", name, serde_json::to_string(team)?)?;
        }
        for (name, user, _) in &people.users {
            put("user", name, serde_json::to_string(user)?)?;
        }
        for (name, customer, _) in &people.customers {
            put("customer", name, serde_json::to_string(customer)?)?;
        }
        for (name, tag, _) in &people.tags {
            put("tag", name, serde_json::to_string(tag)?)?;
        }
        for (kind, id, name) in &people.ids {
            super::people::know_as(db, kind, id, name)?;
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
        // The keys above have paid already, so this counts only for these.
        let above = people.organizations.iter().map(|(name, _, spent)| (format!("organization:{name}"), spent));
        let customers = people.customers.iter().map(|(name, _, spent)| (format!("customer:{name}"), spent));
        let tags = people.tags.iter().map(|(name, _, spent)| (format!("tag:{name}"), spent));
        for (label, spent) in customers.chain(tags).chain(above).filter(|(_, spent)| **spent > 0) {
            // A second import on another day must not count the same money again.
            let known = db.execute(
                "UPDATE gateway_label_usage SET spent_micros=?2
                 WHERE label=?1 AND app='(earlier keys)'",
                args![&label, *spent],
            )?;
            if known == 0 {
                db.execute(
                    "INSERT INTO gateway_label_usage (label, day, app, team, member, requests,
                        input_tokens, output_tokens, spent_micros)
                     VALUES (?1,?2,'(earlier keys)','','',0,0,0,?3)",
                    args![label, now / 86_400_000, *spent],
                )?;
            }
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
            route.mirror.take_if(|mirror| mirror.route == name);
        }
        for pool in config.pools.values_mut() {
            pool.mirror.take_if(|mirror| mirror.route == name);
            pool.hard_routes.retain(|other| *other != name);
            pool.routes.remove(&name);
            if pool.hard_routes.len() == pool.routes.len() {
                pool.hard_routes.clear();
            }
            pool.fallbacks.retain(|other| *other != name);
        }
        for app in config.apps.values_mut() {
            app.allowed_routes.retain(|other| *other != name);
        }
        config.model_groups.retain(|_, parts| {
            parts.retain(|other| *other != name);
            !parts.is_empty()
        });
        if let Some(cache) = &mut config.cache {
            cache.semantic_route.take_if(|route| *route == name);
        }
        for (id, prompt) in &mut config.prompts {
            if prompt.model.take_if(|model| *model == name).is_some() {
                notes.add(
                    &format!("the model {name} of a prompt"),
                    id,
                    "was left out, so the request's own model is used",
                );
            }
        }
    }
}

/// Writes down which teams the guardrails for everyone don't check.
fn leave_alone(config: &mut Config, left_out: &[(String, Option<Vec<String>>)]) {
    for (name, rail) in &mut config.guardrails {
        for (team, rails) in left_out {
            let is_left_out = rails.as_ref().is_none_or(|rails| rails.contains(name));
            if is_left_out && !rail.optional {
                rail.except.push(format!("team:{team}"));
            }
        }
    }
}

pub fn run(import: Import, db: &Path) -> Result<()> {
    let mut file = read_yaml(&import.file)?;
    let list = List::shipped();
    let mut converter = Converter::new(&list);
    converter.folder = import
        .file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let mut tables = import.database.map(read_tables).transpose()?;
    let rows = tables
        .as_mut()
        .map(|tables| std::mem::take(&mut tables.agents));
    let (models, credentials) = tables.as_mut().map_or_else(Default::default, |tables| {
        let models = std::mem::take(&mut tables.models);
        (models, std::mem::take(&mut tables.credentials))
    });
    let key = stored::from_environment(&file);
    stored::add(
        &mut file,
        models,
        credentials,
        key.as_deref(),
        &mut converter.notes,
    );
    let monthly = import.monthly_usd.unwrap_or(USUAL_LIMIT);
    let (mut converted, mut notes) = converter.convert(file, monthly, rows.unwrap_or_default())?;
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
    let mut people = match tables {
        Some(tables) => {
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
    leave_alone(&mut config, &people.left_out);
    let secrets_path = import.out.with_extension("env");
    // The usual limit is for whoever has none, and isn't meant to undo the budgets of teams.
    let wanted = budgets_a_month(&people);
    let limit = &mut converted.whole.limits.monthly_budget_micros;
    let is_usual = import.monthly_usd.is_none() && !converted.has_own_budget;
    if is_usual && *limit == Some(USUAL_LIMIT) && wanted > USUAL_LIMIT {
        *limit = Some(wanted);
    }
    let counts = (people.keys.len(), people.teams.len(), people.users.len());
    let others = people.customers.len() + people.tags.len();
    let mut monthly = converted.whole.limits.monthly_budget_micros;
    if !import.dry_run {
        for path in [&import.out, &secrets_path] {
            ensure!(
                import.replace || !path.exists(),
                "{} exists. Nothing was changed. --replace overwrites it, and --out names another \
                 file",
                path.display()
            );
        }
        // Before anything changes, because it can have a line that nobody can read.
        let kept = match fs::read_to_string(&secrets_path) {
            Ok(before) => super::config::parse_variables(&before)
                .with_context(|| format!("read {}", secrets_path.display()))?,
            Err(_) => BTreeMap::new(),
        };
        let ledger = Ledger::open(db)?;
        let mut whole = Some(converted.whole.clone());
        let clashes = fit(&ledger, &mut people, &mut whole, import.replace, &mut notes)?;
        // A limit that nobody asked for doesn't undo one that somebody chose here.
        if is_usual
            && whole.is_some()
            && ledger
                .read(|db: &mut Db| super::people::group::<Whole>(db, ""))?
                .is_some()
        {
            whole = None;
            notes.add(
                "limits on the whole gateway",
                "",
                "stay as they were here, because LiteLLM has no budget for everything",
            );
        }
        refuse_clashes(&clashes)?;
        // What was set here since the first import stays.
        monthly = monthly.filter(|_| whole.is_some());
        save(&ledger, people, whole)?;
        let text = serde_json::to_string_pretty(&config)? + "\n";
        // The dashboard keeps its key, and webhooks their signatures.
        for (name, value) in kept {
            if name == super::start::ADMIN_KEY || name.starts_with("RELAYORB_WEBHOOK_SECRET") {
                if let Some(new) = converted.secrets.get_mut(&name) {
                    *new = value;
                }
            }
        }
        if import.out.exists() {
            let kept = import.out.with_extension("before.json");
            fs::copy(&import.out, &kept).with_context(|| format!("write {}", kept.display()))?;
            eprintln!(
                "{} is new. What you had changed in it is in {}",
                import.out.display(),
                kept.display()
            );
        }
        write_file(&import.out, &text, import.replace, false)?;
        let secrets: String = converted
            .secrets
            .iter()
            .map(|(name, value)| super::config::variable_line(name, value))
            .collect();
        write_file(&secrets_path, &secrets, import.replace, true)?;
    } else if postgres_url(db).is_some() {
        eprintln!("A dry run doesn't look at what RelayOrb's PostgreSQL database already has.");
    } else if db.exists() {
        let mut whole = Some(converted.whole.clone());
        let ledger = Ledger::open(db)?;
        for clash in fit(&ledger, &mut people, &mut whole, import.replace, &mut notes)? {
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
        if others > 0 {
            eprintln!("{verb} the budgets of customers and tags too ({others})");
        }
    } else if converted.has_database {
        eprintln!("To bring keys, teams, users and spending too, add --database \"$DATABASE_URL\"");
    }
    if let Some(monthly) = monthly {
        eprintln!(
            "Everything together may spend {} a month. Change it with `relayorb gateway limits \
             --monthly-usd 500`",
            short_usd(monthly)
        );
        let master = config.apps.get("master");
        if let Some(own) = master.and_then(|key| key.monthly_budget_micros) {
            eprintln!(
                "The master key may spend {} of that. Change it with `monthly_budget_micros` in {}",
                short_usd(own),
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

    pub(super) fn convert(yaml: &str) -> (Converted, Notes, Config) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, yaml).unwrap();
        let list = List::shipped();
        let (converted, notes) = Converter::new(&list)
            .convert(
                read_yaml(&path).unwrap(),
                100_000_000,
                agents::Rows::default(),
            )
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
        assert_eq!(
            converted.whole.limits.monthly_budget_micros,
            Some(100_000_000)
        );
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
        assert_eq!(
            converted.whole.limits.monthly_budget_micros,
            Some(500_000_000)
        );
        assert_eq!(config.model_groups["everyone"], ["cheap"]);
        assert!(converted.has_database);
        assert_eq!(config.routes["backup"].defaults["temperature"], 0.2);
        for setting in [
            "context_window_fallbacks",
            "router_settings.routing_strategy",
        ] {
            assert!(notes.open.contains_key(setting), "{setting}");
        }
    }

    #[test]
    fn routing_headers_and_paths_convert() {
        use crate::gateway::config::Strategy;
        let (converted, notes, config) = convert(include_str!("../../tests/litellm/routing.yaml"));
        let chat = &config.pools["chat"];
        assert!(chat.strategy == Strategy::Fastest && chat.session_affinity);
        assert_eq!(chat.mirror.as_ref().unwrap().route, "large-1");
        let (first, second) = (&config.routes["chat-1"], &config.routes["chat-2"]);
        assert_eq!(first.defaults["temperature"], 0.2);
        assert_eq!(first.defaults["reasoning_effort"], "low");
        assert_eq!(
            (first.tags.as_slice(), second.tags.len()),
            (&["eu".to_owned()][..], 0)
        );
        assert_eq!(first.headers["X-Gate"], "Bearer ${GATE_TOKEN}");
        let kept = first.headers["X-Team"].trim_matches(['$', '{', '}']);
        assert_eq!(converted.secrets[kept], "research");
        assert_eq!(first.forward_headers, ["x-*", "anthropic-beta"]);
        assert!(config.routes["tiers"].forward_headers.is_empty());
        let prices = config.routes["tiers"].prices.as_ref().unwrap();
        let priority = prices.priority.as_ref().unwrap();
        assert_eq!(priority.input_micros_per_million, 3_000_000);
        assert_eq!(config.pools["large"].fallbacks, ["tiers"]);
        let smart = &config.pools["smart"];
        assert_eq!(smart.hard_routes, ["large-1"]);
        assert_eq!(smart.routes.len(), 3);
        let search = &config.pass_through["/tools/search"];
        assert_eq!(search.headers["Authorization"], "bearer ${SEARCH_API_KEY}");
        assert_eq!((search.price_micros, search.exact), (5_000, false));
        assert!(notes.open.contains_key("pass-through /v1/special"));
        assert_eq!(config.pass_through.len(), 1);
        assert!(!notes
            .open
            .keys()
            .any(|name| name.starts_with("litellm_params")));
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
        assert!(notes.open.contains_key("guardrails.presidio"));
        assert!(config.guardrails["pii"].optional);
        assert!(notes.open.contains_key("logging and callbacks"));
    }

    #[test]
    fn platforms_convert_with_their_places() {
        let (_, _, config) = convert(
            r#"
model_list:
  - model_name: granite
    litellm_params: {model: watsonx/ibm/granite-4-h-small, project_id: p-1, region_name: eu-de}
  - model_name: tuned
    litellm_params: {model: watsonx/deployment/abc, space_id: s-1, api_base: "https://eu-gb.ml.cloud.ibm.com/"}
    model_info: {max_input_tokens: 8000, max_output_tokens: 800, input_cost_per_token: 0.000001, output_cost_per_token: 0.000001}
  - model_name: own
    litellm_params: {model: sagemaker_chat/my-endpoint, model_id: part-1, aws_region_name: us-west-2}
    model_info: {max_input_tokens: 8000, max_output_tokens: 800, input_cost_per_token: 0.000001, output_cost_per_token: 0.000001}
  - model_name: llama
    litellm_params: {model: replicate/meta/meta-llama-3-8b-instruct}
"#,
        );
        let route = |name: &str| {
            let route = &config.routes[name];
            let place = route.project.as_deref().or(route.region.as_deref());
            (route.provider.name(), route.model.as_str(), place)
        };
        let granite = ("watsonx", "ibm/granite-4-h-small", Some("p-1"));
        assert_eq!(route("granite"), granite);
        assert_eq!(config.routes["granite"].region.as_deref(), Some("eu-de"));
        let tuned = ("watsonx", "deployment/abc", Some("space:s-1"));
        assert_eq!(route("tuned"), tuned);
        let own = ("sagemaker", "my-endpoint/part-1", Some("us-west-2"));
        assert_eq!(route("own"), own);
        let llama = ("replicate", "meta/meta-llama-3-8b-instruct", None);
        assert_eq!(route("llama"), llama);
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
        assert_eq!(route("nim"), ("nvidia_nim", "meta/llama-4-maverick"));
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
        assert_eq!(logging.langfuse[0].project, "pk-lf-example");
        assert!(logging.prometheus.is_some() && !logging.slack.is_empty());
        assert!(logging.datadog.is_empty());
        let email = &logging.email[0];
        assert_eq!(email.server, "smtp.example.com:587");
        assert!(email.owners && email.password_env.as_deref() == Some("SMTP_PASSWORD"));
        assert_eq!(logging.pagerduty.len(), 1);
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
    fn storage_team_projects_and_health_checks_convert() {
        let (converted, notes, config) = convert(
            r#"
model_list:
  - model_name: luna
    litellm_params: { model: gpt-6-luna, api_key: sk-1 }
environment_variables:
  LANGFUSE_PUBLIC_KEY: pk-shared
  LANGFUSE_SECRET_KEY: sk-shared
litellm_settings:
  callbacks: ["s3_v2", "langfuse"]
  s3_callback_params:
    s3_bucket_name: logs
    s3_region_name: eu-west-1
    s3_path: calls
    s3_aws_access_key_id: AKIAEXAMPLE
    s3_aws_secret_access_key: a-secret-for-s3
  default_team_settings:
    - team_id: research
      success_callback: ["langfuse"]
      langfuse_public_key: pk-research
      langfuse_secret: sk-research
general_settings:
  background_health_checks: true
  health_check_interval: 120
"#,
        );
        let logging = config.logging.as_ref().unwrap();
        let s3 = &logging.s3[0];
        assert_eq!(
            (s3.bucket.as_str(), s3.region.as_str(), s3.prefix.as_str()),
            ("logs", "eu-west-1", "calls/")
        );
        let key = s3.secret_access_key_env.as_ref().unwrap();
        assert_eq!(converted.secrets[key], "a-secret-for-s3");
        assert!(!converted.config.to_string().contains("a-secret-for-s3"));
        let projects: Vec<_> = logging.langfuse.iter().map(|it| &it.project).collect();
        assert_eq!(projects, ["pk-shared", "pk-research"]);
        assert!(!logging.langfuse[0].audience().has(Some("research"), None));
        assert!(logging.langfuse[1].audience().has(Some("research"), None));
        let checks = config.health_checks.unwrap();
        assert_eq!(checks.every_seconds, Some(120));
        assert!(!notes.open.contains_key("logging and callbacks"));
    }

    #[test]
    fn keys_in_a_secret_manager_stay_there() {
        let yaml = |system: &str, more: &str| {
            format!(
                r#"
model_list:
  - model_name: luna
    litellm_params: {{ model: gpt-6-luna, api_key: os.environ/THE_LUNA_KEY }}
  - model_name: other
    litellm_params: {{ model: gpt-6-luna, api_key: sk-in-the-file }}
environment_variables: {{ AZURE_KEY_VAULT_URI: "https://my.vault.azure.net/" }}
general_settings:
  key_management_system: {system}
  {more}
"#
            )
        };
        let shared = "key_management_settings: { primary_secret_name: all }";
        for (system, more, place) in [
            (
                "aws_secret_manager",
                shared,
                json!({"aws":"all","field":"THE_LUNA_KEY"}),
            ),
            (
                "google_secret_manager",
                "",
                json!({"google":"projects/PROJECT/secrets/THE_LUNA_KEY"}),
            ),
            (
                "azure_key_vault",
                "",
                json!({"azure":"https://my.vault.azure.net/secrets/THE-LUNA-KEY"}),
            ),
            (
                "hashicorp_vault",
                "",
                json!({"vault":"secret/data/THE_LUNA_KEY","field":"key"}),
            ),
        ] {
            let (_, _, config) = convert(&yaml(system, more));
            let secrets = json!(config.secrets.unwrap());
            assert_eq!(secrets["variables"], json!({"THE_LUNA_KEY":place}));
        }
        let (_, notes, config) = convert(&yaml("cyberark", ""));
        assert!(config.secrets.is_none() && notes.open.len() == 1);
    }

    #[test]
    fn prompts_convert() {
        let (_, notes, config) = convert(
            r#"
model_list:
  - model_name: luna
    litellm_params: { model: gpt-6-luna, api_key: sk-1 }
prompts:
  - prompt_id: whole
    litellm_params:
      prompt_integration: dotprompt
      dotprompt_content: |
        ---
        model: openai/luna
        temperature: 0.7
        input: { schema: { topic: string } }
        ---
        System: You help
        with note: taking.

        User: Tell me about {{topic}}
  - prompt_id: inline
    litellm_params:
      prompt_integration: dotprompt
      prompt_data: { inline: { content: "Hi {{name}}", metadata: { max_tokens: 5 } } }
  - prompt_id: elsewhere
    litellm_params: { prompt_integration: gitlab }
"#,
        );
        let whole = &config.prompts["whole"];
        assert_eq!(
            json!(whole.messages),
            json!([{"role":"system","content":"You help\nwith note: taking."},
                {"role":"user","content":"Tell me about {{topic}}"}])
        );
        assert_eq!(whole.model.as_deref(), Some("luna"));
        assert_eq!(json!(whole.settings), json!({"temperature":0.7}));
        assert_eq!(config.prompts["inline"].settings["max_tokens"], 5);
        assert_eq!(config.prompts.len(), 2);
        assert!(notes.open.contains_key("prompts in gitlab"));
    }

    #[test]
    fn budgets_margins_access_groups_and_the_shared_cache_convert() {
        let (converted, notes, config) = convert(
            "model_list:\n\
            - {model_name: chat, litellm_params: {model: openai/gpt-4o-mini, api_key: sk-1, max_budget: 5, \
               budget_duration: 1d}, model_info: {access_groups: [beta, chat]}}\n\
            - {model_name: vectors, litellm_params: {model: openai/text-embedding-3-small, api_key: sk-1}, \
               model_info: {access_groups: [beta]}}\n\
            litellm_settings:\n\
            \x20 cache: true\n\
            \x20 cache_params: {type: redis-semantic, host: cache.example.com, port: 6380, password: 'p@ss', \
                ssl: true, ttl: 90, similarity_threshold: 0.92, redis_semantic_cache_embedding_model: vectors}\n\
            \x20 cost_discount_config: {openai: 0.05}\n\
            \x20 cost_margin_config: {global: 0.1, vertex_ai: {percentage: 0.2, fixed_amount: 0.01}}\n\
            \x20 max_end_user_budget: 0.5\n\
            router_settings: {provider_budget_config: {openai: {budget_limit: 20, time_period: 1d}}}\n\
            general_settings: {custom_auth: auth.check, enable_jwt_auth: true}\n",
        );
        assert_eq!(config.model_groups["beta"], ["chat", "vectors"]);
        assert_eq!(converted.access["chat"], ["chat"]);
        let whole = &converted.whole;
        assert_eq!(whole.per_model["chat"].daily_budget_micros, Some(5_000_000));
        let provider = &whole.per_provider["openai"];
        assert_eq!(provider.daily_budget_micros, Some(20_000_000));
        assert_eq!(whole.per_customer.budget_micros, Some(500_000));
        let adjusted = |name: &str| {
            let found = &config.price_adjustments[name];
            (found.discount_percent, found.margin_percent)
        };
        assert_eq!(adjusted("openai"), (5.0, 10.0));
        assert_eq!(
            (adjusted("*"), adjusted("vertex")),
            ((0.0, 10.0), (0.0, 20.0))
        );
        let cache = config.cache.as_ref().unwrap();
        assert_eq!(cache.semantic_route.as_deref(), Some("vectors"));
        let variable = cache.redis_url_env.as_ref().unwrap();
        assert_eq!(
            converted.secrets[variable],
            "rediss://:p%40ss@cache.example.com:6380"
        );
        assert_eq!(converted.cache_similarity, Some(0.92));
        for note in [
            "cost_margin_config.fixed_amount",
            "general_settings.custom_auth",
            "enable_jwt_auth",
        ] {
            assert!(notes.open.contains_key(note), "{note}");
        }
    }

    #[test]
    fn what_is_shared_or_hidden_in_a_config_is_not_lost() {
        let (converted, notes, config) = convert(
            r#"
model_list:
  - model_name: luna
    litellm_params: { model: gpt-6-luna, api_key: sk-1 }
environment_variables: { LOG_STORE: "https://minio.example.com", LOG_PATH: calls }
litellm_settings:
  callbacks: ["s3_v2"]
  s3_callback_params:
    s3_bucket_name: logs
    s3_path: os.environ/LOG_PATH
    s3_endpoint_url: os.environ/LOG_STORE
    s3_aws_access_key_id: AKIAEXAMPLE
    s3_aws_secret_access_key: a-secret-for-s3
  cost_discount_config: { azure: 0.5, azure_ai: 0.1 }
router_settings:
  provider_budget_config:
    azure: { budget_limit: 5, time_period: 1d }
    azure_ai: { budget_limit: 50, time_period: 1d }
"#,
        );
        let s3 = &config.logging.as_ref().unwrap().s3[0];
        assert_eq!(s3.endpoint.as_deref(), Some("https://minio.example.com"));
        assert_eq!(s3.prefix, "calls/");
        // Two providers there are one here, and neither may get more than before.
        let azure = &converted.whole.per_provider["azure"];
        assert_eq!(azure.daily_budget_micros, Some(5_000_000));
        let shares = &converted.config["provider_prices"];
        let shares = if shares.is_null() {
            converted.config.to_string()
        } else {
            shares.to_string()
        };
        assert!(shares.contains(r#""discount_percent":10.0"#), "{shares}");
        for note in [
            "router_settings.provider_budget_config",
            "cost_discount_config and cost_margin_config",
        ] {
            assert!(notes.open.contains_key(note), "{note}");
        }

        let mut names = BTreeSet::new();
        let place = json!({"a":{"headers":{"x":"Bearer ${CRM_TOKEN}"}},"key_env":"A_KEY","b":["${B}/${C}","$D"]});
        variables(&place, &mut names);
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        assert_eq!(names, ["A_KEY", "B", "C", "CRM_TOKEN"]);
    }

    #[test]
    fn budgets_add_up_to_a_month() {
        let team = |limits: Value| {
            let team: Team = serde_json::from_value(json!({"limits":limits})).unwrap();
            ("t".to_owned(), team, 0)
        };
        let people = People {
            teams: vec![
                team(json!({"monthly_budget_micros":300})),
                team(json!({"daily_budget_micros":10})),
                team(json!({})),
            ],
            ..People::default()
        };
        assert_eq!(budgets_a_month(&people), 610);
        // Teams of an organization share its budget, whatever they have themselves.
        let mut people = people;
        for (_, team, _) in &mut people.teams {
            team.organization = Some("o".to_owned());
        }
        let one = |limits: Value| {
            let one: Organization = serde_json::from_value(json!({"limits":limits})).unwrap();
            vec![("o".to_owned(), one, 0)]
        };
        people.organizations = one(json!({"monthly_budget_micros":5_000}));
        assert_eq!(budgets_a_month(&people), 5_000);
        people.teams.pop();
        assert_eq!(budgets_a_month(&people), 610);
        people.organizations = one(json!({"monthly_budget_micros":500}));
        assert_eq!(budgets_a_month(&people), 500);
    }

    #[test]
    fn a_callback_to_an_address_becomes_a_webhook_if_it_can() {
        let file = |url: &str| {
            format!(
                "model_list:\n  - model_name: luna\n    litellm_params: {{ model: gpt-6-luna, \
                 api_key: sk-1 }}\nlitellm_settings:\n  callbacks: [\"mine\"]\ncallback_settings:\n  \
                 mine: {{ callback_type: generic_api, endpoint: \"{url}\", \
                 headers: {{ X-Team: \"a, b\" }} }}\nrouter_settings:\n  allowed_fails: 3\n"
            )
        };
        let (converted, ..) = convert(&file("https://logs.example.com/in"));
        let webhook = &converted.config["logging"]["webhooks"][0];
        assert_eq!(webhook["url"], "https://logs.example.com/in");
        let secret = webhook["secret_env"].as_str().unwrap();
        assert!(converted.secrets[secret].len() > 20);
        let headers = webhook["headers_env"].as_str().unwrap();
        assert_eq!(converted.secrets[headers], "X-Team=a%2C b");
        assert_eq!(converted.config["routes"]["luna"]["allowed_failures"], 3);
        // This one can't work, and the rest of the import does.
        let (converted, ..) = convert(&file("http://logs.example.com/in"));
        assert!(converted.config["logging"]["webhooks"].is_null());
    }

    #[test]
    fn tracing_tools_keep_their_projects_and_addresses() {
        let (_, notes, config) = convert(
            r#"
environment_variables:
  LANGSMITH_API_KEY: ls
  LANGSMITH_PROJECT: shop
  LANGSMITH_BASE_URL: https://eu.api.smith.langchain.com
  ARIZE_API_KEY: az
  PHOENIX_COLLECTOR_HTTP_ENDPOINT: http://localhost:6006/v1/traces
  WANDB_API_KEY: wb
  WANDB_PROJECT_ID: team/shop
  OPIK_API_KEY: op
  OPIK_WORKSPACE: space
  OPIK_URL_OVERRIDE: http://insecure.example.com/api
model_list:
  - model_name: a
    litellm_params: { model: openai/gpt-6-luna, api_key: sk-1 }
litellm_settings:
  callbacks: ["langsmith", "arize", "arize_phoenix", "weave_otel", "opik"]
"#,
        );
        let logging = config.logging.unwrap();
        let addresses: Vec<String> = logging
            .tracing
            .iter()
            .map(|it| it.address().unwrap().into())
            .collect();
        assert_eq!(
            addresses,
            [
                "http://localhost:6006/v1/traces",
                "https://eu.api.smith.langchain.com/otel/v1/traces",
                "https://trace.wandb.ai/otel/v1/traces"
            ]
        );
        let weave = &logging.tracing[2];
        assert_eq!(weave.space.as_deref(), Some("team"));
        assert_eq!(weave.project.as_deref(), Some("shop"));
        assert!(notes.open["arize"].0.contains("ARIZE_SPACE_ID"));
        assert!(notes.open["opik"].0.contains("valid address"));
    }

    #[test]
    fn tracing_tools_of_your_own_and_mail_settings_come_along() {
        let file = |variables: &str, callbacks: &str| {
            format!(
                "environment_variables:\n{variables}\nmodel_list:\n  - model_name: a\n    \
                 litellm_params: {{ model: openai/gpt-6-luna, api_key: sk-1 }}\n\
                 general_settings:\n  alerting: [\"email\"]\n\
                 litellm_settings:\n  callbacks: {callbacks}\n"
            )
        };
        let all = r#"["arize_phoenix", "braintrust", "opik", "weave_otel"]"#;
        let own = file(
            "  PHOENIX_COLLECTOR_ENDPOINT: https://phoenix.example.com/v1\n  \
             ARIZE_PROJECT_NAME: shop\n  BRAINTRUST_API_KEY: bt\n  \
             BRAINTRUST_API_BASE: https://api-eu.braintrust.dev/v1\n  \
             OPIK_URL_OVERRIDE: http://localhost:5173/api\n  WANDB_API_KEY: wb\n  \
             WANDB_PROJECT_ID: team/shop\n  WANDB_HOST: own.wandb.io/traces\n  \
             SMTP_HOST: smtp.example.com\n  \
             SMTP_SENDER_EMAIL: \"Gateway <relay@example.com>\"",
            all,
        );
        let (_, _, config) = convert(&own);
        let logging = config.logging.unwrap();
        let mut addresses: Vec<String> = logging
            .tracing
            .iter()
            .map(|it| it.address().unwrap().into())
            .collect();
        addresses.sort();
        assert_eq!(
            addresses,
            [
                "http://localhost:5173/api/v1/private/otel/v1/traces",
                "https://api-eu.braintrust.dev/otel/v1/traces",
                "https://own.wandb.io/traces/otel/v1/traces",
                "https://phoenix.example.com/v1/traces",
            ]
        );
        assert_eq!(logging.email[0].from, "relay@example.com");

        // What can't work is left out, and the rest of the import does.
        let bad = file(
            "  PHOENIX_COLLECTOR_ENDPOINT: http://localhost:4317\n  \
             SMTP_HOST: smtp.example.com\n  SMTP_SENDER_EMAIL: nobody",
            r#"["arize_phoenix"]"#,
        );
        let (_, notes, config) = convert(&bad);
        assert!(config
            .logging
            .is_none_or(|it| it.tracing.is_empty() && it.email.is_empty()));
        assert!(notes.open["arize_phoenix"].0.contains("HTTP_ENDPOINT"));
        assert!(notes.open["email alerts"].0.contains("SMTP_SENDER_EMAIL"));
    }

    #[test]
    fn storage_whose_address_is_not_set_stops_the_import() {
        let yaml = r#"
model_list:
  - model_name: luna
    litellm_params: { model: gpt-6-luna, api_key: sk-1 }
litellm_settings:
  callbacks: ["s3_v2"]
  s3_callback_params: { s3_bucket_name: logs, s3_endpoint_url: os.environ/RELAYORB_TEST_NOT_SET }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, yaml).unwrap();
        let list = List::shipped();
        let refused =
            Converter::new(&list).convert(read_yaml(&path).unwrap(), 1, agents::Rows::default());
        let refused = refused.err().unwrap().to_string();
        assert!(refused.contains("RELAYORB_TEST_NOT_SET"), "{refused}");
    }

    #[test]
    fn a_shared_budget_of_no_requests_stops_everyone_who_has_it() {
        let (converted, mut notes, _) = convert(include_str!("../../tests/litellm/small.yaml"));
        let zero: Fields = serde_json::from_value(json!({"rpm_limit":0,"max_budget":9})).unwrap();
        let budgets = BTreeMap::from([("none".to_owned(), zero)]);
        let digest = |key: &str| hex::encode(super::super::config::digest(key));
        let tables = Tables {
            credentials: Vec::new(),
            teams: rows(
                json!([{"team_id":"t1","team_alias":"shut","budget_id":"none"},
                {"team_id":"t2","team_alias":"open","organization_id":"o1"}]),
            ),
            users: rows(json!([{"user_id":"u1","user_email":"a@example.com","budget_id":"none"}])),
            keys: rows(
                json!([{"token":digest("sk-a"),"key_alias":"a","budget_id":"none"},
                {"token":digest("sk-b"),"key_alias":"b"}]),
            ),
            budgets: budgets.clone(),
            models: Vec::new(),
            permissions: BTreeMap::new(),
            mcp_servers: Vec::new(),
            agents: agents::Rows::default(),
            guardrails: Vec::new(),
            members: rows(json!([{"user_id":"u1","team_id":"t2","budget_id":"none"}])),
            customers: rows(json!([{"user_id":"carl","budget_id":"none"}])),
            tags: rows(json!([{"tag_name":"shop","budget_id":"none"}])),
            organizations: rows(
                json!([{"organization_id":"o1","organization_alias":"Big Co","budget_id":"none","models":[],"spend":2.0}]),
            ),
            organization_members: rows(
                json!([{"user_id":"u1","organization_id":"o1","user_role":"org_admin"}]),
            ),
        };
        let people = PeopleConverter {
            converted: &converted,
            budgets: &budgets,
            notes: &mut notes,
        }
        .run(tables);
        assert_eq!(people.teams.len(), 1);
        let (name, above, spent) = &people.organizations[0];
        assert_eq!((name.as_str(), *spent), ("Big-Co", 2_000_000));
        assert!(above.disabled);
        assert_eq!(people.teams[0].1.organization.as_deref(), Some("Big-Co"));
        assert!(people.users[0].1.organizations.contains("Big-Co"));
        assert_eq!(people.keys.len(), 1);
        assert!(people.users[0].1.disabled);
        assert!(people.customers[0].1.blocked);
        assert_eq!(people.tags[0].1.limits.budget_micros, Some(1));
        assert_eq!(
            people.teams[0].1.members["a@example.com"].budget_micros,
            Some(1)
        );
        assert!(notes.open.contains_key("limits of 0"));
    }

    #[test]
    fn only_addresses_of_models_make_a_key_for_models() {
        let calls = |routes: Value| {
            let row = serde_json::from_value(json!({"allowed_routes":routes})).unwrap();
            PeopleConverter::calls_models(&row)
        };
        for models in [
            json!([]),
            json!(["llm_api_routes"]),
            json!(["/chat/completions"]),
            json!(["/key/generate", "/v1/messages"]),
            json!(["/v1/*"]),
            json!(["/openai/deployments/x/chat/completions"]),
            json!(["/v1beta/models/x:generateContent"]),
        ] {
            assert!(calls(models.clone()), "{models}");
        }
        for other in [
            json!(["/key/generate"]),
            json!(["/user/new", "/team/update"]),
            json!(["info_routes"]),
            json!(["management_routes", "/spend/logs"]),
            json!(["/model/info", "/v1/models"]),
        ] {
            assert!(!calls(other.clone()), "{other}");
        }
    }

    #[test]
    fn a_model_that_cannot_run_here_is_left_out_and_said() {
        let yaml = "model_list:\n\
            - {model_name: good, litellm_params: {model: openai/gpt-4o-mini, api_key: sk-1}}\n\
            - {model_name: inside, litellm_params: {model: hosted_vllm/m, api_base: 'ftp://vllm:8000/v1', api_key: sk-2}}\n\
            - {model_name: tiers, litellm_params: {model: openai/x, api_base: 'https://h.example/v1', api_key: sk-3}, \
               model_info: {input_cost_per_token: 0.000001, output_cost_per_token: 0.000002, \
               input_cost_per_token_above_200k_tokens: 0.000003, output_cost_per_token_above_200k_tokens: 0.000004, \
               input_cost_per_audio_token: 0.1}}\n\
            - {model_name: vectors, litellm_params: {model: openai/e, api_base: 'https://h.example/v1', api_key: sk-3, input_cost_per_token: 0.000001}}\n\
            - {model_name: film, litellm_params: {model: fal_ai/fal-ai/a/video, api_key: sk-4}, \
               model_info: {mode: video_generation, output_cost_per_second: 0.1, output_cost_per_second_1080p: 0.15}}\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, yaml).unwrap();
        let list = List::shipped();
        let (converted, mut notes) = Converter::new(&list)
            .convert(
                read_yaml(&path).unwrap(),
                100_000_000,
                agents::Rows::default(),
            )
            .unwrap();
        let mut config: Config = serde_json::from_value(converted.config).unwrap();
        let prompt = json!({"model":"inside","messages":[{"role":"user","content":"Hi"}]});
        let prompt = serde_json::from_value(prompt).unwrap();
        config.prompts.insert("greet".to_owned(), prompt);
        leave_out_broken(&mut config, &mut notes);
        config.validate().unwrap();
        assert_eq!(config.prompts["greet"].model, None);
        let lost = "model_list: [{model_name: lost, litellm_params: {model: lm_studio/qwen3}}]";
        fs::write(&path, lost).unwrap();
        let refused =
            Converter::new(&list).convert(read_yaml(&path).unwrap(), 1, agents::Rows::default());
        let refused = refused.err().unwrap().to_string();
        assert!(refused.contains("LM_STUDIO_API_BASE"), "{refused}");
        let names: Vec<_> = config.routes.keys().map(String::as_str).collect();
        assert_eq!(names, ["film", "good", "tiers", "vectors"]);
        assert!(notes.open["inside"].0.contains("https"));
        let film = config.routes["film"].prices.as_ref().unwrap();
        let film = &film.media.as_ref().unwrap().micros_per_video_second;
        assert_eq!((film["any"], film["1080p"]), (100_000, 150_000));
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
    fn agents_come_along_with_who_may_use_them() {
        let yaml = r#"
model_list:
  - {model_name: good, litellm_params: {model: openai/gpt-4o-mini, api_key: sk-1}}
general_settings: { master_key: sk-1234, agent_access_default_deny: true }
litellm_settings: { public_agent_groups: ["id-1"] }
agents:
  - agent_name: Billing Agent
    agent_card_params: { url: "https://billing.example.com", protocolVersion: "0.3.0", name: Billing Agent }
    litellm_params: { cost_per_query: 0.02, max_budget_per_session: 1.5, max_iterations: 9, api_key: agent-secret }
  - agent_name: inside
    agent_card_params: { url: "https://old.example.com" }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, yaml).unwrap();
        let rows = agents::Rows {
            agents: rows(json!([
                {"agent_name":"inside","agent_id":"id-1","rpm_limit":7,"enabled":false,
                    "agent_card_params":{"url":"https://new.example.com"},
                    "static_headers":{"x-team":"red"},"extra_headers":["x-lang"]},
                {"agent_name":"graph","agent_id":"id-2","agent_card_params":{"url":"https://g.example.com"},
                    "litellm_params":{"custom_llm_provider":"azure_ai"}},
                {"agent_name":"flow","agent_card_params":{"url":"http://127.0.0.1:2024"},
                    "litellm_params":{"custom_llm_provider":"langgraph","model":"langgraph/agent"}}])),
            groups: rows(json!([{"access_group_id":"g","access_group_name":"finance",
                "access_agent_ids":["id-1","id-2"]}])),
        };
        let list = List::shipped();
        let (converted, mut notes) = Converter::new(&list)
            .convert(read_yaml(&path).unwrap(), 100_000_000, rows)
            .unwrap();
        let config: Config = serde_json::from_value(converted.config.clone()).unwrap();
        config.validate().unwrap();
        let names: Vec<_> = config.agents.keys().map(String::as_str).collect();
        assert_eq!(names.len(), 3, "{names:?}");
        // The ID that LangGraph's server gives to a graph named agent.
        let id = "fe096781-5601-53d2-b2f6-0d3403f7e9ca";
        let flow = &config.agents["flow"];
        assert_eq!(flow.url, format!("http://127.0.0.1:2024/a2a/{id}"));
        let inside = &config.agents["inside"];
        assert_eq!(inside.url, "https://new.example.com");
        assert!(inside.blocked && inside.public_card);
        assert_eq!(inside.limits.requests_per_minute, Some(7));
        assert_eq!(inside.forward_headers, ["x-lang"]);
        let (billing, agent) = config
            .agents
            .iter()
            .find(|(name, _)| name.starts_with("Billing"))
            .unwrap();
        assert_eq!(agent.call_price_micros, Some(20_000));
        assert!(agent.aliases.contains(&"Billing Agent".to_owned()));
        assert_eq!(inside.aliases, ["id-1"]);
        assert_eq!(agent.max_cost_micros, Some(1_500_000));
        assert_eq!(agent.max_calls, Some(9));
        assert!(!converted.config.to_string().contains("agent-secret"));
        assert!(converted
            .secrets
            .values()
            .any(|value| value == "agent-secret"));
        assert!(notes.open.contains_key("agents that don't speak A2A"));

        let grants = |permission: Value, notes: &mut Notes| {
            let permission: Fields = serde_json::from_value(permission).unwrap();
            let known = config.agents.keys().cloned().collect();
            converted
                .known
                .agents
                .grants(&Fields::new(), Some(&permission), &known, "k", notes)
        };
        let all = json!({"agents":["Billing Agent"],"agent_access_groups":["finance"]});
        let both = grants(all, &mut notes).unwrap();
        assert_eq!(both.len(), 2);
        assert!(both.contains(billing) && both.contains(&"inside".to_owned()));
        // Only an agent that isn't here: no agent at all, rather than no limit.
        assert_eq!(
            grants(json!({"agents":["id-2"]}), &mut notes),
            Some(Vec::new())
        );
        assert_eq!(grants(json!({}), &mut notes), None);

        // Limits on single agents, which LiteLLM keeps among those on models.
        let mut people = PeopleConverter {
            converted: &converted,
            budgets: &BTreeMap::new(),
            notes: &mut notes,
        };
        let row = json!({"metadata":{"model_rpm_limit":{"a2a_agent/Billing Agent":10,
            "a2a_agent/gone":5,"good":3}}});
        let limits = people.per_model(&mut serde_json::from_value(row).unwrap(), "key k");
        let names = [format!("a2a/{billing}"), "good".to_owned()];
        assert!(limits.keys().eq(names.iter()), "{limits:?}");
        assert_eq!(limits[&names[0]].requests_per_minute, Some(10));
        config.check_per_model(&limits, &BTreeMap::new()).unwrap();
        assert!(notes.open.contains_key("limits on single agents"));
    }

    #[test]
    fn a_setup_with_only_agents_comes_along() {
        let list = List::shipped();
        let convert = |yaml: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.yaml");
            fs::write(&path, yaml).unwrap();
            let file = read_yaml(&path).unwrap();
            Converter::new(&list).convert(file, 100_000_000, agents::Rows::default())
        };
        let agents =
            "agent_list: [{agent_name: one, agent_card_params: {url: 'https://a.example.com'}}]\n";
        for yaml in [agents.to_owned(), format!("{agents}model_list: []\n")] {
            let (converted, _) = convert(&yaml).unwrap();
            let config: Config = serde_json::from_value(converted.config).unwrap();
            config.validate().unwrap();
            assert!(config.agents.contains_key("one"));
        }
        assert!(convert("general_settings: {}\n").is_err());
    }

    #[test]
    fn an_import_changes_nothing_that_is_there_unless_asked() {
        let (converted, _, _) = convert(include_str!("../../tests/litellm/small.yaml"));
        let token = |key: &str| hex::encode(super::super::config::digest(key));
        let import = |ledger: &Ledger, keys: Value, team_budget: i64, replace| {
            let mut notes = Notes::default();
            let budgets = BTreeMap::new();
            let tables = Tables {
                credentials: Vec::new(),
                teams: rows(
                    json!([{"team_id":"t","team_alias":"growth","max_budget":team_budget}]),
                ),
                users: Vec::new(),
                keys: rows(keys),
                budgets: BTreeMap::new(),
                models: Vec::new(),
                permissions: BTreeMap::new(),
                mcp_servers: Vec::new(),
                agents: agents::Rows::default(),
                guardrails: Vec::new(),
                members: Vec::new(),
                customers: Vec::new(),
                tags: Vec::new(),
                organizations: Vec::new(),
                organization_members: Vec::new(),
            };
            let mut people = PeopleConverter {
                converted: &converted,
                budgets: &budgets,
                notes: &mut notes,
            }
            .run(tables);
            let mut limits = Some(converted.whole.clone());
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
        assert!(notes.open.contains_key("limits on single models"));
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

    #[test]
    fn deployments_keep_their_defaults_and_servers_without_https() {
        let yaml = "model_list:\n\
            - {model_name: a, litellm_params: {model: openai/gpt-4o-mini, api_key: sk-1, max_tokens: 200}}\n\
            - {model_name: near, litellm_params: {model: openai/x, api_base: 'http://gpu:8000/v1', api_key: sk-2, \
               input_cost_per_token: 0.000001, output_cost_per_token: 0.000002}, model_info: {max_tokens: 900}}\n\
            - {model_name: far, litellm_params: {model: openai/x, api_base: 'http://gpu.example.com/v1', api_key: sk-3, \
               input_cost_per_token: 0.000001, output_cost_per_token: 0.000002}}\n";
        let (_, notes, config) = convert(yaml);
        let a = &config.routes["a"];
        assert_eq!(
            (a.max_output_tokens, &a.defaults["max_tokens"]),
            (None, &json!(200))
        );
        assert_eq!(config.routes["near"].max_output_tokens, Some(900));
        assert!(!config.routes["near"].allow_http && config.routes["far"].allow_http);
        assert!(notes.open.contains_key("servers without https"));
        assert!(config.own_model_names);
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
                credentials: Vec::new(),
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
                        "models":["all-team-models"],"budget_id":"b1","expires":"2099-01-01T00:00:00",
                        "model_max_budget":{"chat":{"budget_limit":0.1,"time_period":"1d"},"gone":1.0},
                        "metadata":{"tags":["shop"],"model_rpm_limit":{"chat":3},"cost_center":"7",
                            "temp_budget_increase":5,"temp_budget_expiry":"2099-01-01T00:00:00"}},
                    {"token":token("sk-b"),"key_name":"sk-...wxyz","models":["left-long-ago"],"budget_limits":[
                        {"budget_duration":"1d","max_budget":2.0},{"budget_duration":"30d","max_budget":9.0},
                        {"budget_duration":"12h","max_budget":3.0}]},
                    {"token":token("sk-c"),"key_alias":"c","expires":"2020-01-01T00:00:00.123"},
                    {"token":token("sk-d"),"key_alias":"d","blocked":true}])),
                budgets: [
                    (
                        "b1",
                        json!({"max_budget":2,"budget_duration":"12h","rpm_limit":7}),
                    ),
                    ("b2", json!({"max_budget":0.5,"budget_duration":"30d"})),
                ]
                .map(|(id, budget)| (id.to_owned(), serde_json::from_value(budget).unwrap()))
                .into(),
                models: rows(json!([{"model_name":"from-the-ui"}])),
                permissions: BTreeMap::new(),
                mcp_servers: Vec::new(),
                agents: agents::Rows::default(),
                guardrails: Vec::new(),
                members: rows(
                    json!([{"user_id":"u1","team_id":"t1","budget_id":"b2","spend":0.2}]),
                ),
                customers: rows(json!([{"user_id":"carl","alias":"Carl","spend":0.4,
                    "blocked":false,"budget_id":"b2"},{"user_id":"mallory","blocked":true}])),
                tags: rows(json!([{"tag_name":"shop","spend":0.3,"budget_id":"b2"}])),
                organizations: Vec::new(),
                organization_members: Vec::new(),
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
            save(&ledger, people, Some(converted.whole.clone())).unwrap();
        }

        // Scripts go on with the IDs that they know.
        assert_eq!(ledger.other_ids("team").unwrap()["t1"], "Growth-Team");
        assert_eq!(ledger.other_ids("user").unwrap()["u1"], "ada@example.com");

        // As if the first import was a while ago.
        ledger
            .write(|db| db.execute("UPDATE gateway_label_usage SET day=day-1", args![]))
            .unwrap();
        let people = import(0.75, &mut notes);
        save(&ledger, people, Some(converted.whole.clone())).unwrap();

        let find = |key: &str| {
            let found = ledger.authenticate(&super::super::config::digest(key));
            let mut caller = found.unwrap().unwrap();
            caller.narrow(&config);
            caller
        };
        let caller = find("sk-a");
        assert_eq!(caller.name, "a");
        assert_eq!(caller.app.allowed_routes, ["chat", "cheap"]);
        // Half a day's budget lasts a whole day, which is never more generous.
        assert_eq!(caller.app.daily_budget_micros, Some(2_000_000));
        assert_eq!(caller.app.requests_per_minute, Some(7));
        let narrow = find("sk-b");
        assert_eq!(narrow.name, "key-wxyz");
        let budgets = (
            narrow.app.daily_budget_micros,
            narrow.app.monthly_budget_micros,
        );
        assert_eq!(budgets, (Some(2_000_000), Some(9_000_000)));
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
        let share = Limits {
            monthly_budget_micros: Some(500_000),
            ..Limits::default()
        };
        let team = &ledger.groups::<Team>().unwrap()[0].settings;
        assert_eq!(team.members["ada@example.com"], share);
        let chat = &caller.app.per_model["chat"];
        assert_eq!(
            (chat.daily_budget_micros, chat.requests_per_minute),
            (Some(100_000), Some(3))
        );
        assert_eq!(caller.app.tags, ["shop"]);
        assert_eq!(caller.app.metadata["cost_center"], "7");
        assert_eq!(caller.app.temporary_budget.unwrap().add_micros, 5_000_000);
        let customers = ledger.groups::<Customer>().unwrap();
        assert_eq!(customers[0].settings.limits, share);
        assert_eq!(customers[0].settings.note, "Carl");
        assert!(customers[1].settings.blocked);
        let ever = |scope| ledger.all_totals(vec![scope]).unwrap()[0].spent_micros;
        assert_eq!(ever(Scope::Customer("carl".into())), 400_000);
        assert_eq!(ever(Scope::Tag("shop".into())), 300_000);
        for note in [
            "limits on single models",
            "keys that are blocked, expired or for administration only",
        ] {
            assert!(notes.open.contains_key(note), "{note}");
        }
    }
}

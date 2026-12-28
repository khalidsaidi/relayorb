use std::{
    collections::BTreeMap,
    env, fs,
    net::SocketAddr,
    path::Path,
    sync::{PoisonError, RwLock},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{
    a2a::settings as a2a_settings,
    extras,
    guard::settings::Guardrail,
    health,
    ledger::AGENT_PREFIX,
    mcp::settings as mcp_settings,
    media::{MediaPrices, MediaUnits},
    observe::settings::Logging,
    pass_through::PassThrough,
    platforms::{self, Platform},
    prices::Listing,
    prompts::Prompt,
    providers::{self, Named},
    secrets::Secrets,
    specialists::Format,
    sso::Sso,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Openai,
    Anthropic,
    Azure,
    Bedrock,
    Vertex,
    Named(&'static Named),
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Azure => "azure",
            Self::Bedrock => "bedrock",
            Self::Vertex => "vertex",
            Self::Named(named) => named.name,
        }
    }
}

/// The request and response format an upstream speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    Openai,
    Anthropic,
}

/// The API the client is speaking, which decides request parsing, pricing and error shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    Chat,
    /// OpenAI's first API, which takes a text instead of messages.
    Completions,
    Responses,
    Embeddings,
    Moderations,
    Messages,
    /// Google's `generateContent`.
    Gemini,
    /// The search endpoint Codex calls outside a model response. OpenAI doesn't document it.
    Search,
    Images,
    ImageEdits,
    Videos,
    Speech,
    Transcriptions,
    Translations,
    /// Cohere's first version of the endpoint, which Jina and others copied.
    Rerank,
    RerankV2,
    /// Mistral's endpoint that reads documents.
    Ocr,
    /// A conversation over a WebSocket.
    Realtime,
    /// A path that is passed on as it is.
    PassThrough,
    /// A call of an MCP server's tool.
    Tool,
    /// A message to an agent.
    Agent,
}

impl Api {
    /// Whether requests are priced by `media` rather than as text.
    pub fn is_media(self) -> bool {
        match self {
            Self::Chat
            | Self::Completions
            | Self::Responses
            | Self::Embeddings
            | Self::Moderations
            | Self::Messages
            | Self::Gemini
            | Self::Search
            | Self::PassThrough
            | Self::Tool
            | Self::Agent => false,
            Self::Realtime
            | Self::Images
            | Self::ImageEdits
            | Self::Videos
            | Self::Speech
            | Self::Transcriptions
            | Self::Translations
            | Self::Rerank
            | Self::RerankV2
            | Self::Ocr => true,
        }
    }
}

impl Api {
    pub fn name(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Completions => "completions",
            Self::Moderations => "moderations",
            Self::Gemini => "generate_content",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
            Self::Messages => "messages",
            Self::Search => "search",
            Self::Images => "images",
            Self::ImageEdits => "image_edits",
            Self::Videos => "videos",
            Self::Speech => "speech",
            Self::Tool => "tool",
            Self::Agent => "agent",
            Self::PassThrough => "pass_through",
            Self::Realtime => "realtime",
            Self::Transcriptions => "transcriptions",
            Self::Translations => "translations",
            Self::Rerank | Self::RerankV2 => "rerank",
            Self::Ocr => "ocr",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "local_address")]
    pub listen: SocketAddr,
    /// Required before the gateway will listen on anything but loopback.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_remote: bool,
    /// How long it goes on serving once a service manager stops it, while `/health/ready` already
    /// says no. 5 seconds with PostgreSQL, where other gateways can take over, and otherwise 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_seconds: Option<u32>,
    /// Turns on the dashboard and its API at /admin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_key_env: Option<String>,
    /// Whether to fetch the published price list every day.
    #[serde(default = "enabled", skip_serializing_if = "Clone::clone")]
    pub price_updates: bool,
    /// Another place to fetch the price list from, such as an internal mirror.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_list_url: Option<String>,
    /// Lets people sign in to the dashboard with an OpenID Connect provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sso: Option<Sso>,
    /// Lets the company's directory add users and put them in teams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scim: Option<super::scim::Scim>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub apps: BTreeMap<String, App>,
    #[serde(default)]
    pub routes: BTreeMap<String, RouteSettings>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pools: BTreeMap<String, Pool>,
    /// Names for several routes and pools at once, for lists of what a key may use.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_groups: BTreeMap<String, Vec<String>>,
    /// Discounts and margins by provider. `*` stands for all others.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub price_adjustments: BTreeMap<String, Adjustment>,
    /// Where cached answers are kept, and how similar questions are found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<super::cache::Settings>,
    /// Lets another service say which keys are valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_webhook: Option<super::outside::Webhook>,
    /// Takes tokens of an identity provider as keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwt: Option<super::outside::Jwt>,
    /// Tells other tools what the gateway did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<Logging>,
    /// Variables whose values are in a secret manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Secrets>,
    /// Keeps responses for models whose provider keeps none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_responses: Option<super::conversations::Settings>,
    /// Checks whether each model works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_checks: Option<health::Settings>,
    /// MCP servers that clients reach through `/mcp`.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        alias = "mcpServers"
    )]
    pub mcp_servers: BTreeMap<String, mcp_settings::Server>,
    /// How the gateway handles the tools of all servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<mcp_settings::Handling>,
    /// Agents that clients and other agents reach through `/a2a`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, a2a_settings::Agent>,
    /// How the gateway handles all agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a2a: Option<a2a_settings::Handling>,
    /// Prompts that requests name with `prompt_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prompts: BTreeMap<String, Prompt>,
    /// Checks on what goes to models and tools, and on what comes back.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub guardrails: BTreeMap<String, Guardrail>,
    /// Where browsers and other machines reach this gateway, such as `https://ai.example.com`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Shows clients only the names in this file: answers name the model that was asked for, and
    /// lists leave out providers' names and the routes of pools.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_model_names: bool,
    /// Paths that go to other servers as they are.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pass_through: BTreeMap<String, PassThrough>,
}

fn enabled() -> bool {
    true
}

pub fn local_address() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8787))
}

/// What one key may do. Apps in the config file name their key's variable; keys created at
/// runtime leave `key_env` empty.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// Names of routes and pools. A name may end in `*` to allow all that start the same.
    pub allowed_routes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_minute: Option<u32>,
    /// Lifetime budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_micros: Option<i64>,
    /// Budget for each UTC day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_budget_micros: Option<i64>,
    /// Budget for each week, from Monday in UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_budget_micros: Option<i64>,
    /// Budget for each UTC calendar month.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_budget_micros: Option<i64>,
    /// Refuses requests once those that finished in the last 60 seconds used this many tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_minute: Option<u64>,
    /// Requests that may run at the same time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_requests: Option<u32>,
    /// The team and the user whose limits this key's requests must also fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// MCP servers and tools it may use, such as `github` or `github/get_*`. Without a list, what
    /// its team and user may use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_mcp: Option<Vec<String>>,
    /// Agents it may use, such as `research` or `sales-*`. Without a list, what its team and user
    /// may use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_agents: Option<Vec<String>>,
    /// Refuses the key without the pass of an agent's call, so that an agent that has it can't
    /// spend outside its caller's budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_pass: bool,
    /// Lets it work without any budget. What it spends is counted all the same.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_budget: bool,
    /// Guardrails that check its requests, besides those that check everyone's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guardrails: Vec<String>,
    /// Calls of MCP tools that may start within 60 seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls_per_minute: Option<u32>,
    /// Serves repeated identical requests from memory for this long. Zero turns it off.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_ttl_seconds: u32,
    /// Also answers from memory when the last message only means the same as an earlier one. From
    /// 0.5 to 1, where 1 is the same meaning. Needs `cache.semantic_route` in the config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_similarity: Option<f64>,
    /// Limits on single routes, pools or model groups, next to those on everything the key does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub per_model: BTreeMap<String, Limits>,
    /// Raises each of the key's budgets for a while.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporary_budget: Option<Temporary>,
    /// What its requests are for. Spending is added up for each tag, and a tag can have limits.
    /// Pools whose routes have tags use only those with one of these, or without any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Refuses the key until an admin allows it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// For people.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// For other programs. RelayOrb only keeps it.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

/// Money on top of a budget that goes away by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Temporary {
    pub add_micros: i64,
    pub until_ms: i64,
}

pub const MOST_TAGS: usize = 20;

/// Whether a tag or the name of a customer can be kept. It appears in URLs, logs and lists.
pub fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 200
        && label.trim() == label
        && !label.chars().any(char::is_control)
}

/// The pools and model groups with what is in them, for limits that name one.
#[derive(Clone, Debug, Default)]
pub struct Names(BTreeMap<String, Vec<String>>);

impl Names {
    /// Whether a limit on `name` applies to a request that `route` serves. However the client got
    /// there, the limit is the same.
    pub fn covers(&self, name: &String, route: &str) -> bool {
        let name = std::slice::from_ref(name);
        includes(name, route)
            || self
                .0
                .iter()
                .any(|(group, parts)| includes(name, group) && includes(parts, route))
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Spreads requests over several routes in proportion to their weights.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub routes: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    /// Lets a key fall back only to models that it may use by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallbacks_need_access: bool,
    /// How to choose between the routes. The weights decide where this doesn't.
    #[serde(default, skip_serializing_if = "Strategy::is_default")]
    pub strategy: Strategy,
    /// Keeps each conversation on one route, whose provider then has it in its cache.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_affinity: bool,
    /// The routes for hard prompts. The others then take the easy ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hard_routes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<Mirror>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    #[default]
    Weighted,
    /// The route whose answers began soonest in the last minutes.
    Fastest,
    Cheapest,
    /// The route with the fewest requests under way, for its weight.
    LeastBusy,
}

impl Strategy {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Sends a copy of some requests to another route, whose answers nobody waits for. The key pays
/// for those too.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mirror {
    pub route: String,
    pub percent: u32,
}

/// A route as the config describes it. The price list fills in the limits and prices it omits.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteSettings {
    pub provider: Provider,
    /// The provider's model ID. For Azure this is the deployment name.
    pub model: String,
    /// The variable with the key. Without it, a provider's own servers get its usual one, and
    /// other servers none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// Another server that speaks this provider's API. OpenAI-style URLs include `/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Lets the key go to `base_url` over plain HTTP, also outside a private network.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_http: bool,
    /// The region of Bedrock or SageMaker, the Vertex location (`global` by default), or IBM
    /// Cloud's region for watsonx (`us-south` by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The Google Cloud project for Vertex. For watsonx, a project's ID, or `space:` and that of
    /// a deployment space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Extra attempts on this route after a temporary provider failure.
    #[serde(
        default = "default_retries",
        skip_serializing_if = "is_default_retries"
    )]
    pub retries: u32,
    /// How long a failing route is tried last instead of first.
    #[serde(
        default = "default_cooldown",
        skip_serializing_if = "is_default_cooldown"
    )]
    pub cooldown_seconds: u32,
    /// Failures within a minute that don't start a cooldown yet.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub allowed_failures: u32,
    /// How long to wait for an answer to begin before giving up on this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    /// Routes to try, in order, once this one is exhausted or if the prompt is too long for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    /// The entry in the price list to use, when `model` isn't its name there. Azure needs this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_as: Option<String>,
    /// The upstream model's documented context window, used as the input-token upper bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// The most hosted web searches one request may run.
    #[serde(
        default = "default_web_searches",
        skip_serializing_if = "is_default_web_searches"
    )]
    pub max_web_searches: u32,
    /// The most pages that Claude may fetch in one request. None unless it's set.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_web_fetches: u32,
    /// Whether models may run code on the provider's machines.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub run_code: bool,
    /// The most searches of vector stores that one request may run. Any number turns vector
    /// stores on.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_file_searches: u32,
    /// How much the vector stores of this route's account may hold together. OpenAI charges
    /// $0.10 a day for each GB after the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_store_gb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<Prices>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_prompt: bool,
    /// Settings for requests that don't choose their own, such as `temperature` or `system`.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub defaults: Map<String, Value>,
    /// Fields that clients may send although RelayOrb doesn't know them. `*` allows all, on a
    /// server with prices set by hand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_fields: Vec<String>,
    /// Headers for the provider. `${NAME}` stands for a variable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Headers of the client's that go to the provider too. A name may end in `*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward_headers: Vec<String>,
    /// Which requests this route is for, when a pool has more than one. Keys and requests have
    /// tags too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<Mirror>,
    /// For a pattern: what its models that aren't on the price list cost and can do. Without it,
    /// they are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlisted: Option<Unlisted>,
}

/// What counts for models that nobody has published a price for yet.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Unlisted {
    pub prices: Prices,
    #[serde(default = "unlisted_context")]
    pub context_tokens: u32,
    #[serde(default = "unlisted_output")]
    pub max_output_tokens: u32,
}

fn unlisted_context() -> u32 {
    200_000
}

fn unlisted_output() -> u32 {
    32_000
}

impl RouteSettings {
    /// The route for a model that this pattern covers and the price list doesn't have.
    pub fn for_unlisted(&self, pattern: &str, name: &str) -> Option<Self> {
        let (part, unlisted) = (matched(pattern, name)?, self.unlisted.as_ref()?);
        Some(Self {
            model: self.model.replacen('*', part, 1),
            prices: Some(unlisted.prices.clone()),
            context_tokens: Some(self.context_tokens.unwrap_or(unlisted.context_tokens)),
            max_output_tokens: Some(self.max_output_tokens.unwrap_or(unlisted.max_output_tokens)),
            unlisted: None,
            ..self.clone()
        })
    }
}

pub fn is_provider(name: &str) -> bool {
    providers::all().any(|provider| provider.name() == name)
}

/// Whoever waits this many seconds for a route without a limit of its own isn't in a hurry.
const USUAL_PATIENCE: u32 = 120;

/// A route with the limits and prices that apply to a request.
#[derive(Clone)]
pub struct Route {
    settings: RouteSettings,
    pub context_tokens: u32,
    pub max_output_tokens: u32,
    pub prices: Prices,
    /// Where the prices came from, unless they were set by hand.
    pub listing: Option<Listing>,
    /// Why a value from the price list may be wrong.
    pub warning: Option<String>,
    /// What the provider asks, when `prices` has a discount or a margin.
    pub provider_prices: Option<Box<Prices>>,
    /// Whether a client waits less than the route would. Running out of time says nothing about
    /// the provider then.
    pub is_hurried: bool,
}

impl std::ops::Deref for Route {
    type Target = RouteSettings;

    fn deref(&self) -> &RouteSettings {
        &self.settings
    }
}

impl Route {
    pub fn new(
        settings: RouteSettings,
        context_tokens: u32,
        max_output_tokens: u32,
        prices: Prices,
        listing: Option<Listing>,
    ) -> Self {
        Self {
            settings,
            context_tokens,
            max_output_tokens,
            prices,
            listing,
            warning: None,
            provider_prices: None,
            is_hurried: false,
        }
    }

    /// Whether nobody said how much this model takes, and it costs nothing, so that the server
    /// itself can decide.
    pub fn has_no_limits(&self) -> bool {
        self.settings.is_local()
            || self.listing.is_none() && self.settings.on_own_network() && self.prices.are_free()
    }

    /// Puts a discount or a margin on what the provider asks. Doing it again starts over.
    pub fn adjust(&mut self, adjustment: Option<&Adjustment>) {
        if let Some(own) = self.provider_prices.take() {
            self.prices = *own;
        }
        let Some(adjustment) = adjustment else {
            return;
        };
        let mut base = self.prices.clone();
        if self.first_party() {
            base.web_search_micros_per_call = Some(base.search_fee());
        }
        let adjusted = base.times(adjustment.parts_per_million());
        self.provider_prices = Some(Box::new(std::mem::replace(&mut self.prices, adjusted)));
    }

    /// Shortens the wait for an answer to begin, for one request.
    pub fn give_up_after(&mut self, seconds: Option<u32>) {
        let own = self.settings.timeout_seconds;
        self.settings.timeout_seconds = own.into_iter().chain(seconds).min();
        self.is_hurried = seconds.is_some_and(|most| most < own.unwrap_or(USUAL_PATIENCE));
    }

    /// What the config says, without anything from the price list.
    pub fn settings(&self) -> &RouteSettings {
        &self.settings
    }

    /// The same route with the prices of a service tier, if they are other ones.
    pub fn at_tier(&self, tier: &Value) -> Option<Self> {
        let prices = self.tier_prices(&self.prices, tier.as_str()?)?.clone();
        Some(Self {
            prices,
            ..self.clone()
        })
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.prices
                .allow_limits(self.context_tokens, self.max_output_tokens),
            "invalid token limits, or a missing price for text input or output"
        );
        ensure!(
            !self.cache_prompt
                || (self.wire() == Wire::Anthropic
                    && self.prices.cache_read_micros_per_million.is_some()
                    && self.prices.cache_write_micros_per_million.is_some()),
            "cache_prompt requires Claude cache read and write prices"
        );
        let compatible = match self.provider {
            Provider::Openai | Provider::Anthropic => self.other_url().is_some(),
            // Some give a model away.
            Provider::Named(_) => true,
            _ => false,
        };
        self.prices.validate(compatible)?;
        ensure!(
            self.max_file_searches == 0 || i128::from(self.prices.search_fee()) >= FILE_SEARCH_FEE,
            "file search needs a web_search_micros_per_call of at least {FILE_SEARCH_FEE}, because \
             it reserves as much"
        );
        let most = Demand {
            input_tokens: self.context_tokens,
            output_tokens: self.max_output_tokens,
            cache: CacheWrites::OneHour,
            web_searches: self.max_web_searches.max(self.max_file_searches),
            media: MediaUnits::default(),
        };
        self.prices.reserve(most.priced_by(&self.prices))?;
        Ok(())
    }

    /// Hosted search can be billed in ways that only OpenAI's and Anthropic's own APIs report
    /// reliably, so other servers need a fee set by hand.
    pub fn allows_web_search(&self) -> bool {
        self.max_web_searches > 0
            && (self.first_party()
                || (self.listing.is_none() && self.prices.web_search_micros_per_call.is_some()))
    }
}

/// What a provider's prices become here. Reservations, budgets and reports all use the result.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Adjustment {
    /// What the provider takes off its list prices for you.
    #[serde(skip_serializing_if = "is_nothing")]
    pub discount_percent: f64,
    /// What you add for the people who use the gateway.
    #[serde(skip_serializing_if = "is_nothing")]
    pub margin_percent: f64,
}

fn is_nothing(value: &f64) -> bool {
    *value == 0.0
}

impl Adjustment {
    fn parts_per_million(&self) -> i64 {
        let factor = (1.0 - self.discount_percent / 100.0) * (1.0 + self.margin_percent / 100.0);
        (factor * 1_000_000.0).round() as i64
    }

    fn validate(&self, provider: &str) -> Result<()> {
        ensure!(
            (0.0..100.0).contains(&self.discount_percent)
                && (0.0..=1_000.0).contains(&self.margin_percent),
            "price_adjustments for {provider} need a discount_percent from 0 to below 100, and a \
             margin_percent from 0 to 1000"
        );
        ensure!(
            provider == "*" || is_provider(provider),
            "price_adjustments name {provider}, which is no provider; use a name such as openai, \
             or * for all others"
        );
        Ok(())
    }
}

fn is_default_retries(value: &u32) -> bool {
    *value == default_retries()
}

fn is_default_cooldown(value: &u32) -> bool {
    *value == default_cooldown()
}

fn is_default_web_searches(value: &u32) -> bool {
    *value == default_web_searches()
}

fn default_retries() -> u32 {
    1
}

fn default_cooldown() -> u32 {
    30
}

fn default_web_searches() -> u32 {
    3
}

impl RouteSettings {
    pub fn wire(&self) -> Wire {
        match self.provider {
            Provider::Openai | Provider::Azure | Provider::Named(_) => Wire::Openai,
            Provider::Anthropic | Provider::Bedrock => Wire::Anthropic,
            Provider::Vertex if self.model.starts_with("claude") => Wire::Anthropic,
            Provider::Vertex => Wire::Openai,
        }
    }

    /// The host in `base_url`.
    pub fn custom_host(&self) -> Option<String> {
        let url = reqwest::Url::parse(self.other_url()?).ok()?;
        url.host_str().map(str::to_owned)
    }

    /// Whether the address is of this machine or a private network.
    pub fn on_own_network(&self) -> bool {
        matches!(self.provider, Provider::Openai | Provider::Anthropic)
            && (self.other_url())
                .and_then(|url| reqwest::Url::parse(url).ok())
                .is_some_and(|url| is_private(&url))
    }

    pub fn named(&self) -> Option<&'static Named> {
        match self.provider {
            Provider::Named(named) => Some(named),
            _ => None,
        }
    }

    /// The provider's own format, if that isn't OpenAI's or Anthropic's.
    pub fn format(&self) -> Option<Format> {
        self.named().and_then(|named| named.format)
    }

    /// The provider's own format for one kind of request.
    pub fn format_for(&self, api: Api) -> Option<Format> {
        if matches!(api, Api::Rerank | Api::RerankV2) {
            match self.provider {
                Provider::Bedrock => return Some(Format::BedrockRanking),
                Provider::Vertex => return Some(Format::GoogleRanking),
                provider if provider.name() == "deepinfra" => {
                    return Some(Format::DeepinfraRanking)
                }
                _ => {}
            }
        }
        let is_image = matches!(api, Api::Images | Api::ImageEdits);
        let is_google = match self.provider {
            Provider::Vertex => self.wire() == Wire::Openai,
            provider => provider.name() == "gemini",
        };
        match is_image && is_google {
            true => Some(Format::Google),
            false => self.format(),
        }
    }

    /// Where a provider ranks texts, if that isn't next to its other endpoints.
    pub fn ranking_endpoint(&self) -> String {
        let base = self.base_url.as_deref();
        let base = base.map(|base| base.trim_end_matches('/'));
        match self.provider {
            Provider::Bedrock => {
                let region = self.region.as_deref().unwrap_or_default();
                let domain = super::cloud::aws_domain(region);
                let own = format!("https://bedrock-agent-runtime.{region}.{domain}");
                format!("{}/rerank", base.unwrap_or(&own))
            }
            Provider::Vertex => format!(
                "{}/v1/projects/{}/locations/global/rankingConfigs/default_ranking_config:rank",
                base.unwrap_or("https://discoveryengine.googleapis.com"),
                self.project.as_deref().unwrap_or_default()
            ),
            _ => {
                let root = self.openai_root();
                let root = root.trim_end_matches("/openai");
                format!("{root}/inference/{}", self.model)
            }
        }
    }

    /// The full name of a model that ranks on Amazon Bedrock.
    pub fn ranking_model(&self) -> String {
        if self.model.starts_with("arn:") {
            return self.model.clone();
        }
        let region = self.region.as_deref().unwrap_or_default();
        let partition = match region {
            _ if region.starts_with("us-gov-") => "aws-us-gov",
            _ if region.starts_with("cn-") => "aws-cn",
            _ => "aws",
        };
        format!(
            "arn:{partition}:bedrock:{region}::foundation-model/{}",
            self.model
        )
    }

    /// Where Google's own API has this model.
    pub fn google_model(&self) -> String {
        let model = self.model.trim_start_matches("google/");
        if self.provider == Provider::Vertex {
            let chat = self.endpoint(Api::Chat, false);
            let parent = chat.trim_end_matches("/endpoints/openapi/chat/completions");
            return format!("{parent}/publishers/google/models/{model}:generateContent");
        }
        let root = self.openai_root();
        let root = root.trim_end_matches("/openai");
        format!("{root}/models/{model}:generateContent")
    }

    /// Whether this model draws, and Google charges its pictures by the token.
    pub fn draws_for_google(&self) -> bool {
        let model = self.price_as.as_deref().unwrap_or(&self.model);
        self.format_for(Api::Images) == Some(Format::Google)
            && ["-image", "banana"].iter().any(|part| model.contains(part))
    }

    pub fn platform(&self) -> Option<Platform> {
        self.named().and_then(|named| named.platform)
    }

    /// Whether the gateway's AWS account signs its requests.
    pub fn uses_aws(&self) -> bool {
        self.provider == Provider::Bedrock || self.platform() == Some(Platform::Sagemaker)
    }

    /// A server on the user's own hardware.
    pub fn is_local(&self) -> bool {
        self.named().is_some_and(Named::is_local)
    }

    /// The variable with this route's key. The usual one is only for the provider's own servers.
    pub fn key_variable(&self) -> Option<&str> {
        self.key_env.as_deref().or_else(|| {
            let own = self
                .custom_host()
                .is_none_or(|host| self.named().is_some_and(|named| named.has_host(&host)));
            self.provider.usual_key().filter(|_| own)
        })
    }

    pub fn on_openrouter(&self) -> bool {
        self.provider.name() == "openrouter"
            || self
                .custom_host()
                .is_some_and(|host| host == "openrouter.ai" || host.ends_with(".openrouter.ai"))
    }

    /// Whether requests go to OpenAI's or Anthropic's own API.
    pub fn first_party(&self) -> bool {
        matches!(self.provider, Provider::Openai | Provider::Anthropic)
            && self.other_url().is_none()
    }

    /// `base_url`, unless it only spells out the provider's own address.
    pub fn other_url(&self) -> Option<&str> {
        let own = match self.provider {
            Provider::Openai => "https://api.openai.com/v1",
            Provider::Anthropic => "https://api.anthropic.com",
            _ => "",
        };
        let url = self.base_url.as_deref()?;
        (url.trim_end_matches('/') != own).then_some(url)
    }

    /// A high rate for output that a provider generates without sending. The models on the
    /// listed platforms reached 250 tokens per second when measured in December 2026. Servers
    /// behind a custom URL can be much faster.
    pub fn hidden_tokens_per_second(&self) -> u64 {
        // The same models are as fast behind a proxy.
        let known = ["gpt-", "claude-", "o1", "o3", "o4"];
        if self.other_url().is_none() && self.named().is_none()
            || self.provider == Provider::Azure
            || known.iter().any(|start| self.model.starts_with(start))
                && !self.model.starts_with("gpt-oss")
        {
            500
        } else {
            3_000
        }
    }

    pub fn supports(&self, api: Api) -> bool {
        if let Some(format) = self.format_for(api) {
            return format.offers(api);
        }
        if let Some(platform) = self.platform() {
            return platform.offers(api);
        }
        match api {
            Api::Chat => true,
            // Every route takes these as chat completions.
            Api::Completions | Api::Gemini => false,
            Api::Moderations => match self.provider {
                Provider::Openai => true,
                Provider::Named(named) => !named.is_local(),
                _ => false,
            },
            Api::Messages => self.wire() == Wire::Anthropic,
            Api::Search => self.provider == Provider::Openai && self.first_party(),
            Api::Responses if self.provider == Provider::Azure => super::translate::is_openai(self),
            Api::Responses | Api::Embeddings => match self.provider {
                Provider::Openai | Provider::Azure => true,
                Provider::Named(named) if api == Api::Responses => named.responses,
                Provider::Named(named) => named.embeddings,
                _ => false,
            },
            // A provider without the endpoint answers so, for free. Only media prices open these.
            Api::Images
            | Api::ImageEdits
            | Api::Speech
            | Api::Transcriptions
            | Api::Translations => matches!(
                self.provider,
                Provider::Openai | Provider::Azure | Provider::Named(_)
            ),
            // OpenAI and Azure OpenAI have no such endpoint.
            Api::Rerank | Api::RerankV2 | Api::Ocr => match self.provider {
                Provider::Openai => !self.first_party(),
                Provider::Named(_) => true,
                _ => false,
            },
            Api::Realtime => matches!(self.provider, Provider::Openai | Provider::Azure),
            // These are at other servers.
            Api::Tool | Api::Agent | Api::PassThrough => false,
            // The price decides, which isn't known here.
            Api::Videos => false,
        }
    }

    /// Where the OpenAI-style paths of this route start.
    pub fn openai_root(&self) -> String {
        let base = self.base_url.as_deref().unwrap_or(match self.provider {
            Provider::Azure => "",
            Provider::Named(named) => named.base_url,
            _ => "https://api.openai.com/v1",
        });
        let base = base.trim_end_matches('/');
        if self.provider == Provider::Azure && !base.ends_with("/v1") {
            format!("{base}/openai/v1")
        } else {
            base.to_owned()
        }
    }

    /// Cohere has its own path for each version, next to the one for OpenAI's SDKs.
    fn rerank_endpoint(&self, version: &str) -> String {
        let root = self.openai_root();
        let cohere = reqwest::Url::parse(&root).ok().and_then(|url| {
            let host = url.host_str()?;
            ["api.cohere.com", "api.cohere.ai"]
                .contains(&host)
                .then(|| format!("https://{host}/{version}/rerank"))
        });
        cohere.unwrap_or_else(|| format!("{root}/rerank"))
    }

    pub fn endpoint(&self, api: Api, stream: bool) -> String {
        if let Some(platform) = self.platform() {
            return platforms::endpoint(platform, self, api, stream);
        }
        let base = self
            .base_url
            .as_deref()
            .map(|base| base.trim_end_matches('/'));
        let openai_path = match api {
            Api::Responses => "/responses",
            Api::Embeddings => "/embeddings",
            Api::Moderations => "/moderations",
            Api::Realtime => "/realtime",
            Api::Search => "/alpha/search",
            Api::Images => "/images/generations",
            Api::ImageEdits => "/images/edits",
            Api::Speech => "/audio/speech",
            Api::Transcriptions => "/audio/transcriptions",
            Api::Translations => "/audio/translations",
            Api::Ocr => "/ocr",
            Api::Rerank => return self.rerank_endpoint("v1"),
            Api::RerankV2 => return self.rerank_endpoint("v2"),
            Api::Chat
            | Api::Completions
            | Api::Gemini
            | Api::Messages
            | Api::Tool
            | Api::Agent
            | Api::Videos
            | Api::PassThrough => "/chat/completions",
        };
        let region = self.region.as_deref().unwrap_or("global");
        match self.provider {
            Provider::Openai | Provider::Azure | Provider::Named(_) => {
                format!("{}{openai_path}", self.openai_root())
            }
            Provider::Anthropic => {
                format!(
                    "{}/v1/messages",
                    base.unwrap_or("https://api.anthropic.com")
                )
            }
            Provider::Bedrock => {
                let host = format!("https://bedrock-runtime.{region}.amazonaws.com");
                let action = if stream {
                    "invoke-with-response-stream"
                } else {
                    "invoke"
                };
                format!(
                    "{}/model/{}/{action}",
                    base.unwrap_or(&host),
                    super::cloud::percent_encode(&self.model)
                )
            }
            Provider::Vertex => {
                let host = match region {
                    "global" => "https://aiplatform.googleapis.com".to_owned(),
                    "us" | "eu" => format!("https://aiplatform.{region}.rep.googleapis.com"),
                    _ => format!("https://{region}-aiplatform.googleapis.com"),
                };
                let parent = format!(
                    "{}/v1/projects/{}/locations/{region}",
                    base.unwrap_or(&host),
                    self.project.as_deref().unwrap_or_default()
                );
                match self.wire() {
                    Wire::Openai => format!("{parent}/endpoints/openapi/chat/completions"),
                    Wire::Anthropic => {
                        let action = if stream {
                            "streamRawPredict"
                        } else {
                            "rawPredict"
                        };
                        format!(
                            "{parent}/publishers/anthropic/models/{}:{action}",
                            self.model
                        )
                    }
                }
            }
        }
    }

    /// The prices of a service tier, where the provider has it and they are known. OpenAI bills
    /// flex processing like a batch.
    pub fn tier_prices<'a>(&self, prices: &'a Prices, tier: &str) -> Option<&'a Prices> {
        let own = self.first_party() && self.wire() == Wire::Openai;
        match tier {
            "flex" if own => prices.batch.as_deref(),
            "priority" if own || self.provider == Provider::Azure => prices.priority.as_deref(),
            _ => None,
        }
    }

    pub fn validate_connection(&self) -> Result<()> {
        let name_like = |value: &Option<String>| {
            value.as_ref().is_some_and(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
            })
        };
        match self.provider {
            Provider::Openai | Provider::Anthropic => {}
            Provider::Named(Named {
                platform: Some(platform),
                ..
            }) => {
                platforms::validate(*platform, self)?;
                ensure!(
                    *platform == Platform::Sagemaker || self.key_variable().is_some(),
                    "set key_env, because the usual key is only sent to {}'s own servers",
                    self.provider.title()
                );
            }
            Provider::Named(named) => {
                let example = match named.name {
                    "databricks" => "address, such as https://WORKSPACE_HOST/ai-gateway/mlflow/v1",
                    _ => {
                        "account ID, such as \
                         https://api.cloudflare.com/client/v4/accounts/ACCOUNT_ID/ai/v1"
                    }
                };
                ensure!(
                    self.base_url.is_some() || !named.base_url.is_empty(),
                    "{} needs a base_url with your {example}",
                    named.name
                );
                if named.is_local() {
                    // It would be billed as free.
                    let host = self.custom_host();
                    if let Some(name) = host.as_deref().and_then(providers::hosted_at) {
                        bail!("that base_url belongs to the provider {name}");
                    }
                } else {
                    ensure!(
                        self.key_variable().is_some(),
                        "set key_env, because {} is only sent to {}'s own servers",
                        named.key.unwrap_or_default(),
                        named.title
                    );
                }
            }
            Provider::Azure => ensure!(
                self.key_env.is_some() && self.base_url.is_some(),
                "azure needs key_env and base_url, such as https://my-resource.openai.azure.com"
            ),
            Provider::Bedrock => {
                ensure!(name_like(&self.region), "bedrock needs an AWS region");
                ensure!(
                    !self.cache_prompt,
                    "bedrock doesn't support cache_prompt; send cache_control breakpoints instead"
                );
            }
            Provider::Vertex => {
                ensure!(
                    name_like(&self.project),
                    "vertex needs a Google Cloud project"
                );
                ensure!(
                    self.region.is_none() || name_like(&self.region),
                    "region must be a Vertex location"
                );
                ensure!(
                    self.key_env.is_none(),
                    "vertex uses Google Application Default Credentials instead of key_env"
                );
                ensure!(
                    self.model
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.@/".contains(&byte)),
                    "invalid Vertex model name"
                );
            }
        }
        ensure!(
            self.region.is_none()
                || self.uses_aws()
                || self.provider == Provider::Vertex
                || self.platform() == Some(Platform::Watsonx),
            "region applies only to bedrock, sagemaker, vertex and watsonx"
        );
        ensure!(
            self.project.is_none()
                || self.provider == Provider::Vertex
                || self.platform() == Some(Platform::Watsonx),
            "project applies only to vertex and watsonx"
        );
        let Some(base) = &self.base_url else {
            return Ok(());
        };
        let url = reqwest::Url::parse(base).context("base_url is not a valid URL")?;
        ensure!(
            url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "base_url must contain only a scheme, host, port and path"
        );
        let is_near = is_private(&url) || self.allow_http;
        let sends_credential = self.key_variable().is_some()
            || !self.headers.is_empty()
            || self.uses_aws()
            || self.provider == Provider::Vertex;
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && (is_near || !sends_credential)),
            "base_url must use https when it sends a key outside your own network. If you trust the \
             way there, set allow_http on the route"
        );
        Ok(())
    }
}

pub fn is_loopback(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether plain HTTP to this address stays on this machine or a private network, such as another
/// container.
pub fn is_private(url: &reqwest::Url) -> bool {
    if is_loopback(url) {
        return true;
    }
    let host = url.host_str().map(|host| host.trim_matches(['[', ']']));
    host.is_some_and(|host| match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(address)) => address.is_private(),
        Ok(std::net::IpAddr::V6(address)) => address.is_unique_local(),
        Err(_) => {
            !host.contains('.')
                || [".internal", ".local", ".localhost", ".svc", ".lan"]
                    .iter()
                    .any(|end| host.ends_with(end))
        }
    })
}

/// How a request may write to the provider's prompt cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheWrites {
    Unspecified,
    FiveMinutes,
    OneHour,
}

/// The most a request could use.
#[derive(Clone, Copy, Debug)]
pub struct Demand {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache: CacheWrites,
    pub web_searches: u32,
    /// The most of everything that isn't text.
    pub media: MediaUnits,
}

/// What OpenAI takes for one file search by a model. It's never more than a web search, which is
/// what such a search reserves.
const FILE_SEARCH_FEE: i128 = 2_500;

/// Input tokens to allow for the results of one hosted search.
pub const SEARCH_RESULT_TOKENS: u64 = 20_000;

impl Demand {
    /// Input tokens including searches. The model rereads the prompt and all earlier results
    /// after each search, and every reading is billed.
    fn total_input(&self) -> u64 {
        if self.input_tokens == 0 {
            // A standalone search has no model reading its results.
            return 0;
        }
        let searches = u64::from(self.web_searches);
        let rounds = searches.saturating_add(self.media.tool_rounds).min(1 << 20);
        let result = match (searches, self.media.tool_rounds) {
            (_, 0) => SEARCH_RESULT_TOKENS,
            (0, _) => self.media.tool_tokens,
            _ => self.media.tool_tokens.max(SEARCH_RESULT_TOKENS),
        };
        let read = u64::from(self.input_tokens).saturating_mul(rounds + 1);
        let results = result.saturating_mul(rounds.saturating_mul(rounds + 1) / 2);
        read.saturating_add(results)
    }

    pub fn with_output(self, output_tokens: u32) -> Self {
        let mut media = self.media;
        media.audio_output_tokens = media.audio_output_tokens.min(output_tokens.into());
        Self {
            output_tokens,
            media,
            ..self
        }
    }

    /// Without the text that `prices` has no rate for, which requests are refused for.
    pub fn priced_by(self, prices: &Prices) -> Self {
        let kept = |tokens, rate| if rate == UNSET { 0 } else { tokens };
        Self {
            input_tokens: kept(self.input_tokens, prices.input_micros_per_million),
            output_tokens: kept(self.output_tokens, prices.output_micros_per_million),
            ..self
        }
    }
}

/// Stands for a text price that was left out. Nothing it would apply to is ever admitted.
const UNSET: i64 = i64::MIN;

fn unset() -> i64 {
    UNSET
}

fn is_unset(price: &i64) -> bool {
    *price == UNSET
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    /// Models that take or make no text leave out the price of what they don't have.
    #[serde(default = "unset", skip_serializing_if = "is_unset")]
    pub input_micros_per_million: i64,
    #[serde(default = "unset", skip_serializing_if = "is_unset")]
    pub output_micros_per_million: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_micros_per_million: Option<i64>,
    /// The fee for one hosted web search. OpenAI and Anthropic both charge $0.01, the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search_micros_per_call: Option<i64>,
    /// Rates for the whole request once its input passes a threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<Box<LongContext>>,
    /// Images, audio and reranking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<Box<MediaPrices>>,
    /// What requests in a batch cost instead. Without it they cost the same as others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<Box<Prices>>,
    /// What OpenAI's priority processing costs. Without it, requests can't ask for that tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Box<Prices>>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LongContext {
    pub above_input_tokens: u32,
    pub input_micros_per_million: i64,
    pub output_micros_per_million: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_micros_per_million: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    /// Cache writes other than those reported with a one-hour lifetime.
    pub cache_write: u64,
    pub cache_write_1h: u64,
    pub output: u64,
    pub web_searches: u64,
    #[serde(skip_serializing_if = "MediaUnits::is_empty")]
    pub media: MediaUnits,
}

/// What a key, a user, a team or the whole gateway may use. Unset means unlimited.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_micros: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_budget_micros: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_budget_micros: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly_budget_micros: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests_per_minute: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_minute: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_requests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls_per_minute: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temporary_budget: Option<Temporary>,
}

impl Limits {
    pub fn budgets(&self) -> [Option<i64>; 4] {
        [
            self.budget_micros,
            self.daily_budget_micros,
            self.weekly_budget_micros,
            self.monthly_budget_micros,
        ]
    }

    pub fn any(&self) -> bool {
        *self != Self::default()
    }

    pub fn has_budget(&self) -> bool {
        self.budgets().iter().any(Option::is_some)
    }

    /// Whether these budgets allow anything that the others didn't.
    pub fn may_spend_more(&self, than: &Self) -> bool {
        let mut each = self.budgets().into_iter().zip(than.budgets());
        self.has_budget() && !than.has_budget()
            || each.any(|(now, was)| was.is_some_and(|was| now.is_none_or(|now| now > was)))
            || self.temporary_budget.is_some() && self.temporary_budget != than.temporary_budget
    }

    /// The lower of each limit.
    pub fn tighter(&self, other: &Self) -> Self {
        fn low<T: Ord>(one: Option<T>, other: Option<T>) -> Option<T> {
            match (one, other) {
                (Some(one), Some(other)) => Some(one.min(other)),
                (one, other) => one.or(other),
            }
        }
        Self {
            budget_micros: low(self.budget_micros, other.budget_micros),
            daily_budget_micros: low(self.daily_budget_micros, other.daily_budget_micros),
            weekly_budget_micros: low(self.weekly_budget_micros, other.weekly_budget_micros),
            monthly_budget_micros: low(self.monthly_budget_micros, other.monthly_budget_micros),
            requests_per_minute: low(self.requests_per_minute, other.requests_per_minute),
            tokens_per_minute: low(self.tokens_per_minute, other.tokens_per_minute),
            parallel_requests: low(self.parallel_requests, other.parallel_requests),
            tool_calls_per_minute: low(self.tool_calls_per_minute, other.tool_calls_per_minute),
            temporary_budget: None,
        }
    }

    /// What a budget is raised by at this moment.
    pub fn raised_by(&self, now_ms: i64) -> i64 {
        self.temporary_budget
            .filter(|raise| raise.until_ms > now_ms)
            .map_or(0, |raise| raise.add_micros)
    }

    /// Checks limits, which are `whose`.
    pub fn check(&self, whose: &str) -> Result<()> {
        ensure!(
            self.are_valid(),
            "{whose} limits must be above zero; leave one out for no limit"
        );
        ensure!(
            self.temporary_budget.is_none() || self.budgets().iter().any(Option::is_some),
            "{whose} temporary budget needs a budget that it adds to"
        );
        Ok(())
    }

    /// Zero would refuse everything, which is what revoking is for.
    pub fn are_valid(&self) -> bool {
        self.budgets().iter().flatten().all(|budget| *budget > 0)
            && self.requests_per_minute != Some(0)
            && self.tokens_per_minute != Some(0)
            && self.parallel_requests != Some(0)
            && self.tool_calls_per_minute != Some(0)
            && self
                .temporary_budget
                .is_none_or(|raise| raise.add_micros > 0)
    }
}

impl App {
    /// Checks what isn't about limits.
    fn check_labels(&self) -> Result<()> {
        ensure!(
            self.tags.len() <= MOST_TAGS && self.tags.iter().all(|tag| valid_label(tag)),
            "a key can have up to {MOST_TAGS} tags of up to 200 characters"
        );
        ensure!(
            self.note.len() <= 2_000,
            "the note can have at most 2000 bytes"
        );
        ensure!(
            serde_json::to_string(&self.metadata)?.len() <= 16_384,
            "the metadata can have at most 16 KB"
        );
        ensure!(
            self.cache_similarity
                .is_none_or(|least| (0.5..=1.0).contains(&least)),
            "cache_similarity must be from 0.5 to 1"
        );
        Ok(())
    }

    pub fn set_limits(&mut self, limits: &Limits) {
        self.budget_micros = limits.budget_micros;
        self.daily_budget_micros = limits.daily_budget_micros;
        self.weekly_budget_micros = limits.weekly_budget_micros;
        self.monthly_budget_micros = limits.monthly_budget_micros;
        self.requests_per_minute = limits.requests_per_minute;
        self.tokens_per_minute = limits.tokens_per_minute;
        self.parallel_requests = limits.parallel_requests;
        self.tool_calls_per_minute = limits.tool_calls_per_minute;
        self.temporary_budget = limits.temporary_budget;
    }

    pub fn limits(&self) -> Limits {
        Limits {
            budget_micros: self.budget_micros,
            daily_budget_micros: self.daily_budget_micros,
            weekly_budget_micros: self.weekly_budget_micros,
            monthly_budget_micros: self.monthly_budget_micros,
            requests_per_minute: self.requests_per_minute,
            tokens_per_minute: self.tokens_per_minute,
            parallel_requests: self.parallel_requests,
            tool_calls_per_minute: self.tool_calls_per_minute,
            temporary_budget: self.temporary_budget,
        }
    }
}

impl Usage {
    pub fn total_tokens(self) -> u64 {
        self.total_input()
            .saturating_add(self.output)
            .saturating_add(self.media.tokens())
    }

    pub fn plus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            cache_write_1h: self.cache_write_1h.saturating_add(other.cache_write_1h),
            output: self.output.saturating_add(other.output),
            web_searches: self.web_searches.saturating_add(other.web_searches),
            media: self.media.plus(other.media),
        }
    }

    pub fn total_input(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.cache_write_1h)
    }
}

struct Rates {
    input: i128,
    output: i128,
    cache_read: i128,
    cache_write: i128,
    cache_write_1h: i128,
    /// Whether a five-minute write price was set rather than derived.
    write_set: bool,
}

impl Rates {
    // Unset cache rates fall back to Anthropic's published multiples of the input price
    // (1.25x and 2x for writes). An unset read rate is charged as ordinary input.
    fn new(
        input: i64,
        output: i64,
        read: Option<i64>,
        write: Option<i64>,
        write_1h: Option<i64>,
    ) -> Self {
        let input = i128::from(input.max(0));
        let cache_write = write.map_or((input * 5 + 3) / 4, i128::from);
        Self {
            input,
            output: output.max(0).into(),
            cache_read: read.map_or(input, i128::from),
            cache_write,
            cache_write_1h: write_1h.map_or((input * 2).max(cache_write), i128::from),
            write_set: write.is_some(),
        }
    }

    fn valid(&self, floor: i128) -> bool {
        self.input >= floor
            && self.output >= floor
            && self.cache_read >= 0
            && self.cache_write >= 0
            && self.cache_write_1h >= 0
    }

    fn input_ceiling(&self, cache: CacheWrites) -> i128 {
        let write = match cache {
            CacheWrites::Unspecified if self.write_set => self.cache_write,
            CacheWrites::Unspecified => 0,
            CacheWrites::FiveMinutes => self.cache_write,
            CacheWrites::OneHour => self.cache_write.max(self.cache_write_1h),
        };
        self.input.max(self.cache_read).max(write)
    }
}

pub fn dollars(micros: i64) -> String {
    let text = format!("{:.6}", micros as f64 / 1_000_000.0);
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    format!("${whole}.{:0<2}", fraction.trim_end_matches('0'))
}

/// Multiplies the amounts of money in a table of prices, and rounds up.
fn multiply(table: &mut serde_json::Value, parts_per_million: i64, is_money: bool) {
    match table {
        serde_json::Value::Object(fields) => {
            for (name, value) in fields {
                multiply(
                    value,
                    parts_per_million,
                    is_money || name.contains("micros"),
                );
            }
        }
        value if is_money => {
            if let Some(price) = value.as_i64() {
                let exact = i128::from(price) * i128::from(parts_per_million);
                *value = i64::try_from((exact + 999_999) / 1_000_000)
                    .unwrap_or(i64::MAX)
                    .into();
            }
        }
        _ => {}
    }
}

impl Prices {
    /// The same table with every price multiplied.
    fn times(&self, parts_per_million: i64) -> Self {
        let multiplied = serde_json::to_value(self).and_then(|mut table| {
            multiply(&mut table, parts_per_million, false);
            serde_json::from_value(table)
        });
        multiplied.unwrap_or_else(|_| self.clone())
    }

    /// One price for input, output and every kind of caching.
    pub fn flat(micros_per_million: i64) -> Self {
        Self {
            input_micros_per_million: micros_per_million,
            output_micros_per_million: micros_per_million,
            cache_read_micros_per_million: Some(micros_per_million),
            cache_write_micros_per_million: Some(micros_per_million),
            cache_write_1h_micros_per_million: Some(micros_per_million),
            web_search_micros_per_call: None,
            long_context: None,
            media: None,
            batch: None,
            priority: None,
        }
    }

    /// Whether any rate differs from `other` by more than `factor` times in either direction.
    pub fn moved_beyond(&self, other: &Self, factor: i64) -> bool {
        // Each rate as it is charged, and whether it was set or derived from the input price.
        let rates = |prices: &Self| {
            let long = prices.long_context.as_deref();
            let short = prices.standard();
            let set = |read: Option<i64>, write: Option<i64>, hour: Option<i64>| {
                [true, true, read.is_some(), write.is_some(), hour.is_some()]
            };
            let short_set = set(
                prices.cache_read_micros_per_million,
                prices.cache_write_micros_per_million,
                prices.cache_write_1h_micros_per_million,
            );
            let long_set = long.map_or(short_set, |long| {
                set(
                    long.cache_read_micros_per_million,
                    long.cache_write_micros_per_million,
                    long.cache_write_1h_micros_per_million,
                )
            });
            let long = prices.long(u64::MAX).unwrap_or_else(|| prices.standard());
            [(short, short_set), (long, long_set)]
                .into_iter()
                .flat_map(|(rates, set)| {
                    [
                        rates.input,
                        rates.output,
                        rates.cache_read,
                        rates.cache_write,
                        rates.cache_write_1h,
                    ]
                    .into_iter()
                    .zip(set)
                })
                .collect::<Vec<_>>()
        };
        let nothing = MediaPrices::default();
        let media = |prices: &Self| prices.media.as_deref().unwrap_or(&nothing).clone();
        let others = media(self).moved_beyond(&media(other), factor)
            || (self.batch.is_some() || other.batch.is_some())
                && self.in_batch().moved_beyond(other.in_batch(), factor);
        let factor = i128::from(factor);
        let far = |was: i128, now: i128| now > was * factor;
        // A first cache price is usually far below the input price, so only a rise counts then.
        let tokens =
            rates(self)
                .into_iter()
                .zip(rates(other))
                .any(|((was, was_set), (now, now_set))| {
                    far(was, now) || was_set && now_set && far(now, was)
                });
        // Where the higher rates start matters as much as the rates.
        let thresholds = self.long_context.as_ref().zip(other.long_context.as_ref());
        let threshold = thresholds.is_some_and(|(was, now)| {
            let (was, now) = (was.above_input_tokens.into(), now.above_input_tokens.into());
            far(was, now) || far(now, was)
        });
        let (was, now) = (self.search_fee(), other.search_fee());
        let search = far(was.into(), now.into()) || far(now.into(), was.into());
        tokens || threshold || search || others
    }

    /// What the same request costs in a batch.
    pub fn in_batch(&self) -> &Self {
        self.batch.as_deref().unwrap_or(self)
    }

    fn standard(&self) -> Rates {
        Rates::new(
            self.input_micros_per_million,
            self.output_micros_per_million,
            self.cache_read_micros_per_million,
            self.cache_write_micros_per_million,
            self.cache_write_1h_micros_per_million,
        )
    }

    /// The higher rates, when `input` tokens pass the long-context threshold.
    fn long(&self, input: u64) -> Option<Rates> {
        self.long_context
            .as_ref()
            .filter(|long| input > long.above_input_tokens.into())
            .map(|long| {
                Rates::new(
                    long.input_micros_per_million,
                    long.output_micros_per_million,
                    long.cache_read_micros_per_million,
                    long.cache_write_micros_per_million,
                    long.cache_write_1h_micros_per_million,
                )
            })
    }

    /// The higher of each rate in the two tables, counting what unset rates cost.
    pub fn higher(&self, other: &Self) -> Self {
        // Input, output, cache read, cache write and one-hour cache write.
        type Table = (i64, i64, [Option<i64>; 3]);
        let short = |prices: &Self| -> Table {
            let cached = [
                prices.cache_read_micros_per_million,
                prices.cache_write_micros_per_million,
                prices.cache_write_1h_micros_per_million,
            ];
            (
                prices.input_micros_per_million,
                prices.output_micros_per_million,
                cached,
            )
        };
        let long = |long: &LongContext| -> Table {
            let cached = [
                long.cache_read_micros_per_million,
                long.cache_write_micros_per_million,
                long.cache_write_1h_micros_per_million,
            ];
            (
                long.input_micros_per_million,
                long.output_micros_per_million,
                cached,
            )
        };
        let highest = |tables: &[Table]| -> Table {
            let mut most = (UNSET, UNSET, [0; 3]);
            let mut set = [false; 3];
            for (input, output, cached) in tables {
                let rates = Rates::new(*input, *output, cached[0], cached[1], cached[2]);
                most.0 = most.0.max(*input);
                most.1 = most.1.max(*output);
                let charged = [rates.cache_read, rates.cache_write, rates.cache_write_1h];
                for (index, rate) in charged.into_iter().enumerate() {
                    most.2[index] = most.2[index].max(i64::try_from(rate).unwrap_or(i64::MAX));
                    set[index] |= cached[index].is_some();
                }
            }
            let cached = [0, 1, 2].map(|index| set[index].then_some(most.2[index]));
            (most.0, most.1, cached)
        };
        let standard = [short(self), short(other)];
        let above: Vec<_> = [self, other]
            .into_iter()
            .filter_map(|prices| prices.long_context.as_deref())
            .collect();
        let long_context = above
            .iter()
            .map(|long| long.above_input_tokens)
            .min()
            .map(|start| {
                // One table's standard rates can still apply above the other's threshold.
                let tables: Vec<_> = standard
                    .into_iter()
                    .chain(above.iter().map(|table| long(table)))
                    .collect();
                let (input, output, [read, write, hour]) = highest(&tables);
                Box::new(LongContext {
                    above_input_tokens: start,
                    input_micros_per_million: input,
                    output_micros_per_million: output,
                    cache_read_micros_per_million: read,
                    cache_write_micros_per_million: write,
                    cache_write_1h_micros_per_million: hour,
                })
            });
        let (input, output, [read, write, hour]) = highest(&standard);
        Self {
            input_micros_per_million: input,
            output_micros_per_million: output,
            cache_read_micros_per_million: read,
            cache_write_micros_per_million: write,
            cache_write_1h_micros_per_million: hour,
            web_search_micros_per_call: self
                .web_search_micros_per_call
                .or(other.web_search_micros_per_call)
                .map(|_| self.search_fee().max(other.search_fee())),
            long_context,
            media: match (&self.media, &other.media) {
                (Some(one), Some(two)) => Some(Box::new(one.higher(two))),
                (one, two) => one.clone().or_else(|| two.clone()),
            },
            batch: (self.batch.is_some() || other.batch.is_some())
                .then(|| Box::new(self.in_batch().higher(other.in_batch()))),
            priority: match (&self.priority, &other.priority) {
                (Some(one), Some(two)) => Some(Box::new(one.higher(two))),
                (one, two) => one.clone().or_else(|| two.clone()),
            },
        }
    }

    /// Names the rates that differ in `now`, with both values.
    pub fn differences(&self, now: &Self) -> Vec<String> {
        let rates = |prices: &Self| {
            let long = prices.long_context.as_deref();
            [
                ("input", prices.input_rate()),
                ("output", prices.output_rate()),
                ("cache read", prices.cache_read_micros_per_million),
                ("cache write", prices.cache_write_micros_per_million),
                ("long cache write", prices.cache_write_1h_micros_per_million),
                ("web search", prices.web_search_micros_per_call),
                (
                    "long-context input",
                    long.map(|long| long.input_micros_per_million),
                ),
                (
                    "long-context output",
                    long.map(|long| long.output_micros_per_million),
                ),
                (
                    "long-context cache read",
                    long.and_then(|long| long.cache_read_micros_per_million),
                ),
                (
                    "long-context cache write",
                    long.and_then(|long| long.cache_write_micros_per_million),
                ),
                (
                    "long-context long cache write",
                    long.and_then(|long| long.cache_write_1h_micros_per_million),
                ),
            ]
        };
        let shown = |rate: Option<i64>| rate.map_or("none".to_owned(), dollars);
        let mut changed: Vec<String> = rates(self)
            .into_iter()
            .zip(rates(now))
            .filter(|((_, was), (_, now))| was != now)
            .map(|((label, was), (_, now))| {
                format!("{label} price from {} to {}", shown(was), shown(now))
            })
            .collect();
        let start = |prices: &Self| {
            prices
                .long_context
                .as_ref()
                .map(|long| long.above_input_tokens)
        };
        if let (Some(was), Some(now)) = (start(self), start(now)) {
            if was != now {
                changed.push(format!(
                    "start of long-context prices from {was} to {now} tokens"
                ));
            }
        }
        let nothing = MediaPrices::default();
        let media = |prices: &Self| prices.media.as_deref().unwrap_or(&nothing).labeled();
        let (before, after) = (media(self), media(now));
        for label in before
            .keys()
            .chain(after.keys().filter(|label| !before.contains_key(*label)))
        {
            let (was, now) = (before.get(label), after.get(label));
            if was != now {
                let shown =
                    |value: Option<&String>| value.map_or("none", String::as_str).to_owned();
                changed.push(format!("{label} from {} to {}", shown(was), shown(now)));
            }
        }
        if self.batch.is_some() || now.batch.is_some() {
            let batch = self.in_batch().differences(now.in_batch());
            changed.extend(batch.into_iter().map(|change| format!("batch {change}")));
        }
        changed
    }

    /// Whether token limits suit these prices. Only text requests need them, and only text output
    /// needs the second.
    pub fn allow_limits(&self, context: u32, output: u32) -> bool {
        output <= context
            && context > 0
            && self.input_rate().is_some()
            && (output > 0) == self.need_output_limit()
            || self.media.is_some() && output <= context
    }

    pub fn need_output_limit(&self) -> bool {
        self.media.is_none() && self.output_rate().is_some()
    }

    /// Whether text costs nothing, and nothing else has a price.
    pub fn are_free(&self) -> bool {
        self.media.is_none()
            && (
                self.input_micros_per_million,
                self.output_micros_per_million,
            ) == (0, 0)
    }

    pub fn has_output(&self) -> bool {
        self.output_rate().is_some()
    }

    pub fn input_rate(&self) -> Option<i64> {
        Some(self.input_micros_per_million).filter(|rate| *rate != UNSET)
    }

    pub fn output_rate(&self) -> Option<i64> {
        Some(self.output_micros_per_million).filter(|rate| *rate != UNSET)
    }

    /// The token prices in dollars per million, for people.
    pub fn describe(&self) -> String {
        let table = |input: Option<i64>, output: Option<i64>, read, write, hour| {
            let mut text = String::new();
            for (rate, label) in [
                (input, "input"),
                (output, "output"),
                (read, "cache read"),
                (write, "cache write"),
                (hour, "long cache write"),
            ] {
                if let Some(rate) = rate {
                    text += &format!("  {} {label}", dollars(rate));
                }
            }
            text.trim_start().to_owned()
        };
        let mut lines = Vec::new();
        let mut text = table(
            self.input_rate(),
            self.output_rate(),
            self.cache_read_micros_per_million,
            self.cache_write_micros_per_million,
            self.cache_write_1h_micros_per_million,
        );
        if !text.is_empty() {
            text += "  per million tokens";
        }
        if let Some(long) = &self.long_context {
            text += &format!("\n  Above {} input tokens  ", long.above_input_tokens);
            text += &table(
                Some(long.input_micros_per_million),
                Some(long.output_micros_per_million),
                long.cache_read_micros_per_million,
                long.cache_write_micros_per_million,
                long.cache_write_1h_micros_per_million,
            );
        }
        if let Some(fee) = self.web_search_micros_per_call {
            text += &format!("\n  {} per web search", dollars(fee));
        }
        lines.extend(Some(text).filter(|text| !text.is_empty()));
        if let Some(media) = &self.media {
            let labeled = media.labeled().into_iter();
            lines.extend(labeled.map(|(label, value)| format!("{value} {label}")));
        }
        if let Some(batch) = &self.batch {
            lines.push(format!("In a batch  {}", batch.describe()));
        }
        if let Some(priority) = &self.priority {
            lines.push(format!("With priority  {}", priority.describe()));
        }
        lines.join("\n  ")
    }

    /// What a search costs, also when the price isn't set.
    fn search_fee(&self) -> i64 {
        self.web_search_micros_per_call.unwrap_or(10_000)
    }

    pub fn validate(&self, allow_free: bool) -> Result<()> {
        let floor = i128::from(!allow_free);
        let set = |price: i64| price != UNSET;
        let short = Rates {
            input: if set(self.input_micros_per_million) {
                self.input_micros_per_million.into()
            } else {
                floor
            },
            output: if set(self.output_micros_per_million) {
                self.output_micros_per_million.into()
            } else {
                floor
            },
            ..self.standard()
        };
        ensure!(
            set(self.input_micros_per_million)
                || set(self.output_micros_per_million)
                || self.media.is_some(),
            "set the price of at least one thing"
        );
        if let Some(media) = &self.media {
            media.validate(allow_free)?;
        }
        if let Some(batch) = &self.batch {
            ensure!(
                batch.batch.is_none() && batch.priority.is_none(),
                "batch prices can't have batch or priority prices"
            );
            batch.validate(allow_free).context("batch prices")?;
        }
        if let Some(priority) = &self.priority {
            ensure!(
                priority.batch.is_none() && priority.priority.is_none(),
                "priority prices can't have batch or priority prices"
            );
            priority.validate(allow_free).context("priority prices")?;
        }
        ensure!(
            short.valid(floor)
                && self.long(u64::MAX).is_none_or(|rates| rates.valid(floor))
                && self.search_fee() >= 0,
            "token prices must be positive for input and output and nonnegative for cache"
        );
        Ok(())
    }

    /// The highest cost of a request.
    pub fn reserve(&self, demand: Demand) -> Result<i64> {
        micros(self.exact_reserve(demand)?)
    }

    /// In millionths of a micro, so that a batch can be added up before it's rounded.
    pub fn exact_reserve(&self, demand: Demand) -> Result<i128> {
        let input = demand.total_input();
        self.covers(input, demand.output_tokens.into())?;
        let media = self.media_cost(demand.media)?;
        let price = |rates: Rates| {
            i128::from(input) * rates.input_ceiling(demand.cache)
                + i128::from(demand.output_tokens) * rates.output
        };
        let tokens = price(self.standard()).max(self.long(input).map_or(0, price));
        let searches = i128::from(demand.web_searches) * i128::from(self.search_fee());
        Ok(tokens + media + searches * 1_000_000)
    }

    /// Whether audio in requests has a price.
    pub fn hears(&self) -> bool {
        let media = self.media.as_ref();
        media.is_some_and(|media| media.audio_input_micros_per_million.is_some())
    }

    /// Whether spoken answers have a price.
    pub fn speaks(&self) -> bool {
        let media = self.media.as_ref();
        media.is_some_and(|media| media.audio_output_micros_per_million.is_some())
    }

    /// Refuses text that has no price here.
    fn covers(&self, input: u64, output: u64) -> Result<()> {
        ensure!(
            input == 0 || self.input_rate().is_some(),
            "this route has no price for text input"
        );
        ensure!(
            output == 0 || self.output_rate().is_some(),
            "this route has no price for text output"
        );
        Ok(())
    }

    /// In millionths of a micro.
    fn media_cost(&self, units: MediaUnits) -> Result<i128> {
        match &self.media {
            Some(media) => media.cost(units),
            None if units.is_empty() => Ok(0),
            None => MediaPrices::default().cost(units),
        }
    }

    pub fn cost(&self, usage: Usage) -> Result<i64> {
        micros(self.exact_cost(usage)?)
    }

    /// In millionths of a micro.
    pub fn exact_cost(&self, mut usage: Usage) -> Result<i128> {
        // Some models report audio that costs as much as text.
        if !self.hears() && self.input_rate().is_some() {
            usage.input += std::mem::take(&mut usage.media.audio_input_tokens);
        }
        if !self.speaks() && self.output_rate().is_some() {
            usage.output += std::mem::take(&mut usage.media.audio_output_tokens);
        }
        self.covers(usage.total_input(), usage.output)?;
        let media = self.media_cost(usage.media)?;
        let rates = self
            .long(usage.total_input())
            .unwrap_or_else(|| self.standard());
        let searches = i128::from(usage.web_searches) * i128::from(self.search_fee())
            + i128::from(usage.media.file_searches) * FILE_SEARCH_FEE;
        Ok(i128::from(usage.input) * rates.input
            + i128::from(usage.output) * rates.output
            + i128::from(usage.cache_read) * rates.cache_read
            + i128::from(usage.cache_write) * rates.cache_write
            + i128::from(usage.cache_write_1h) * rates.cache_write_1h
            + media
            + searches * 1_000_000)
    }
}

/// Rounds millionths of a micro up to what the ledger holds.
pub fn micros(exact: i128) -> Result<i64> {
    i64::try_from((exact + 999_999) / 1_000_000).context("token prices exceed the ledger range")
}

/// Whether a list of names, some of which may end in `*`, includes this one.
pub fn includes(allowed: &[String], name: &str) -> bool {
    allowed.iter().any(|allowed| {
        allowed == name
            || allowed
                .strip_suffix('*')
                .is_some_and(|start| name.starts_with(start))
    })
}

/// The part of a name that the `*` in a pattern stands for.
pub fn matched<'a>(pattern: &str, name: &'a str) -> Option<&'a str> {
    let (start, end) = pattern.split_once('*')?;
    let part = name.strip_prefix(start)?.strip_suffix(end)?;
    (!part.is_empty()).then_some(part)
}

/// The names that two such lists have in common.
pub fn common(one: &[String], other: &[String]) -> Vec<String> {
    let both = one.iter().filter(|name| includes(other, name));
    let narrower = other
        .iter()
        .filter(|name| !one.contains(name) && includes(one, name));
    both.chain(narrower).cloned().collect()
}

/// The routes that may serve a request, before cooldowns are considered.
pub struct Target<'a> {
    /// Interchangeable routes with their weights.
    pub primary: Vec<(&'a str, u32)>,
    pub fallbacks: Vec<&'a str>,
    pub pool: Option<&'a Pool>,
    pub mirror: Option<&'a Mirror>,
}

impl Target<'_> {
    /// Leaves only the routes that suit.
    pub fn keep(&mut self, suits: impl Fn(&str) -> bool) {
        self.primary.retain(|(route, _)| suits(route));
        self.fallbacks.retain(|route| suits(route));
    }

    pub fn is_primary(&self, route: &str) -> bool {
        self.primary.iter().any(|(name, _)| *name == route)
    }
}

impl Config {
    /// The name that clients know a route by: its pool's, or else its own.
    pub fn public_name<'a>(&'a self, route: &'a str) -> &'a str {
        let pools = self.pools.iter();
        let mut names = pools
            .filter(|(_, pool)| pool.routes.contains_key(route))
            .map(|(name, _)| name);
        // Several pools can have it, and then the name most like its own says the most.
        let model = self.routes.get(route).map(|settings| &settings.model);
        let first = names.clone().next();
        names
            .find(|name| route.starts_with(name.as_str()) || Some(*name) == model)
            .or(first)
            .map_or(route, String::as_str)
    }

    /// Whether a key may use a route by its own name or through a pool that has it.
    fn may_use(&self, app: &App, route: &str) -> bool {
        let through = |(name, pool): (&String, &Pool)| {
            pool.routes.contains_key(route) && includes(&app.allowed_routes, name)
        };
        includes(&app.allowed_routes, route) || self.pools.iter().any(through)
    }

    pub fn read(path: &Path) -> Result<Self> {
        // Only a gateway that listens needs leave to be reached from elsewhere.
        Self::read_with(path, None, true)
    }

    fn parse(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&bytes).map_err(|err| {
            // A value of the wrong type is left out, because it could be a key.
            let (line, column, text) = (err.line(), err.column(), err.to_string());
            let reason = if text.starts_with("invalid") && err.is_data() {
                "a value has the wrong type"
            } else {
                text.split(" at line ").next().unwrap_or_default()
            };
            anyhow!("{} line {line}, column {column}: {reason}", path.display())
        })
    }

    /// Reads a config with the command line's address in place of its own.
    pub fn read_with(path: &Path, listen: Option<SocketAddr>, allow_remote: bool) -> Result<Self> {
        // The default name, for commands that go with `relayorb start`.
        let usual = super::start::usual_config();
        let path = if path == Path::new("relayorb.json") && !path.exists() && usual.exists() {
            &usual
        } else {
            path
        };
        let mut config = Self::parse(path)?;
        load_variables(path)?;
        config.listen = listen.unwrap_or(config.listen);
        config.allow_remote |= allow_remote;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.listen.ip().is_loopback() || self.allow_remote,
            "listen must be a local loopback address unless allow_remote is true"
        );
        ensure!(
            !self.routes.is_empty()
                || !self.mcp_servers.is_empty()
                || !self.agents.is_empty()
                || !self.pass_through.is_empty()
                || self.admin_key_env.is_some()
                || self.sso.is_some(),
            "configure at least one route, or set admin_key_env to add them in the dashboard"
        );
        if let Some(mcp) = &self.mcp {
            mcp.validate()?;
        }
        if let Some(a2a) = &self.a2a {
            a2a.validate()?;
        }
        if let Some(sso) = &self.sso {
            sso.validate()?;
        }
        if let Some(scim) = &self.scim {
            scim.validate()?;
        }
        if let Some(logging) = &self.logging {
            logging.validate()?;
        }
        if let Some(secrets) = &self.secrets {
            secrets.validate()?;
        }
        if let Some(stored) = &self.stored_responses {
            stored.check()?;
        }
        if let Some(checks) = &self.health_checks {
            checks.validate()?;
        }
        for (provider, adjustment) in &self.price_adjustments {
            adjustment.validate(provider)?;
        }
        if let Some(cache) = &self.cache {
            cache.validate(self)?;
        }
        if let Some(webhook) = &self.key_webhook {
            webhook.validate()?;
        }
        if let Some(jwt) = &self.jwt {
            jwt.validate(self.sso.as_ref())?;
        }
        if let Some(url) = &self.price_list_url {
            let url = reqwest::Url::parse(url).context("price_list_url is not a valid URL")?;
            ensure!(
                url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url)),
                "price_list_url must use https"
            );
            // The address appears in logs and in the dashboard.
            ensure!(
                url.username().is_empty() && url.password().is_none() && url.query().is_none(),
                "price_list_url must not contain a password or a query"
            );
        }
        for name in self.routes.keys().chain(self.pools.keys()) {
            self.check(name)?;
        }
        for (name, prompt) in &self.prompts {
            prompt.validate(name)?;
            if let Some(model) = &prompt.model {
                let unknown = self.unknown_route(std::slice::from_ref(model));
                ensure!(
                    unknown.is_none(),
                    "prompt {name}: no route or pool is named {model}"
                );
            }
        }
        for name in self.model_groups.keys() {
            self.check_group(name)?;
        }
        for (name, server) in &self.mcp_servers {
            server.validate(name)?;
        }
        for (name, agent) in &self.agents {
            agent.validate(name)?;
            self.check_agent(name, agent)?;
        }
        for (name, guardrail) in &self.guardrails {
            guardrail.validate(name)?;
            self.check_guardrails(&guardrail.with, &[])
                .with_context(|| format!("the guardrail {name}"))?;
        }
        for (path, target) in &self.pass_through {
            target
                .validate(path)
                .with_context(|| format!("pass_through {path}"))?;
        }
        if let Some(url) = &self.public_url {
            let url = reqwest::Url::parse(url).context("public_url is not a valid URL")?;
            ensure!(
                url.path() == "/"
                    && (url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url))),
                "public_url must use https, and can't have a path"
            );
        }
        for (name, app) in &self.apps {
            ensure!(
                !name.trim().is_empty() && app.key_env.as_ref().is_some_and(|key| !key.is_empty()),
                "app {name} needs key_env"
            );
            self.validate_app(name, app)?;
        }
        Ok(())
    }

    /// Checks the route or pool with this name.
    pub fn check(&self, name: &String) -> Result<()> {
        if let Some(route) = self.routes.get(name) {
            ensure!(
                !name.trim().is_empty()
                    && !route.model.trim().is_empty()
                    && route.key_env.as_ref().is_none_or(|name| !name.is_empty()),
                "route {name} has a missing model or credential variable"
            );
            route
                .validate_connection()
                .and_then(|()| extras::validate(route))
                .with_context(|| format!("route {name}"))?;
            ensure!(route.retries <= 5, "route {name} allows at most 5 retries");
            ensure!(
                route
                    .timeout_seconds
                    .is_none_or(|limit| (1..=3_600).contains(&limit)),
                "route {name} needs a timeout_seconds from 1 to 3600"
            );
            ensure!(
                route.max_web_searches <= 50,
                "route {name} allows at most 50 web searches"
            );
            ensure!(
                route.max_web_fetches == 0
                    || route.max_web_fetches <= 50 && route.provider == Provider::Anthropic,
                "route {name} allows at most 50 web fetches, and only at Anthropic"
            );
            ensure!(
                !route.run_code
                    || matches!(
                        route.provider,
                        Provider::Openai | Provider::Azure | Provider::Anthropic
                    ),
                "route {name} can have run_code only at OpenAI, Azure or Anthropic"
            );
            ensure!(
                route.max_file_searches == 0
                    || route.max_file_searches <= 50
                        && matches!(route.provider, Provider::Openai | Provider::Azure),
                "route {name} allows at most 50 file searches, and only at OpenAI or Azure"
            );
            // Mistakes in values set by hand stop the gateway from starting. A model without a
            // known price only turns off its own route.
            let prices = route.prices.clone().unwrap_or_else(|| Prices::flat(1));
            let output = u32::from(prices.need_output_limit());
            let hand_set = Route::new(
                route.clone(),
                route.context_tokens.unwrap_or(u32::MAX),
                route.max_output_tokens.unwrap_or(output),
                prices,
                None,
            );
            hand_set
                .validate()
                .with_context(|| format!("route {name}"))?;
            self.validate_fallbacks(&format!("route {name}"), &route.fallbacks, |fallback| {
                fallback == name
            })?;
            self.validate_mirror(&format!("route {name}"), route.mirror.as_ref())?;
            if let Some(one) = route.for_unlisted(name, &name.replacen('*', "x", 1)) {
                let hand_set = Route::new(
                    one.clone(),
                    one.context_tokens.unwrap_or_default(),
                    one.max_output_tokens.unwrap_or_default(),
                    one.prices.clone().unwrap_or_else(|| Prices::flat(0)),
                    None,
                );
                hand_set
                    .validate()
                    .with_context(|| format!("unlisted of route {name}"))?;
            }
            ensure!(
                route.unlisted.is_none() || name.contains('*'),
                "route {name} has no * in its name, so give it prices instead of unlisted"
            );
            if name.contains('*') || route.model.contains('*') {
                ensure!(
                    name.matches('*').count() == 1 && route.model.matches('*').count() == 1,
                    "route {name} needs one * in its name and one in its model"
                );
                ensure!(
                    !route.is_local()
                        && matches!(
                            route.provider,
                            Provider::Openai | Provider::Anthropic | Provider::Named(_)
                        )
                        && route.custom_host().is_none_or(|_| route.named().is_some())
                        && route.prices.is_none()
                        && route.price_as.is_none(),
                    "route {name} stands for the models in the price list, which works only with \
                     a provider's own servers and listed prices; add a route for each model instead"
                );
            }
        }
        if let Some(pool) = self.pools.get(name) {
            ensure!(
                !name.trim().is_empty() && !self.routes.contains_key(name),
                "pool {name} needs a name that no route uses"
            );
            ensure!(
                !pool.routes.is_empty()
                    && pool.routes.iter().all(|(route, weight)| {
                        self.has_route(route) && (1..=1_000_000).contains(weight)
                    }),
                "pool {name} needs known routes with weights of at least 1"
            );
            self.validate_fallbacks(&format!("pool {name}"), &pool.fallbacks, |fallback| {
                pool.routes.contains_key(fallback)
            })?;
            self.validate_mirror(&format!("pool {name}"), pool.mirror.as_ref())?;
            let hard = &pool.hard_routes;
            ensure!(
                hard.iter().all(|route| pool.routes.contains_key(route))
                    && (hard.is_empty() || pool.routes.keys().any(|route| !hard.contains(route))),
                "pool {name} needs hard_routes that are some of its routes, and not all"
            );
        }
        Ok(())
    }

    /// The discount or margin on a provider's prices.
    pub fn adjustment(&self, provider: Provider) -> Option<&Adjustment> {
        let own = self.price_adjustments.get(provider.name());
        own.or_else(|| self.price_adjustments.get("*"))
    }

    /// Checks the group of models with this name.
    pub fn check_group(&self, name: &str) -> Result<()> {
        let Some(parts) = self.model_groups.get(name) else {
            return Ok(());
        };
        ensure!(
            valid_label(name)
                && !name.contains('*')
                && !self.routes.contains_key(name)
                && !self.pools.contains_key(name),
            "model group {name} needs a name without * that no route or pool uses"
        );
        ensure!(!parts.is_empty(), "model group {name} is empty");
        let unknown = parts.iter().find(|part| {
            !part.ends_with('*') && !self.has_route(part) && !self.pools.contains_key(*part)
        });
        if let Some(part) = unknown {
            bail!("model group {name} has {part}, which is no route or pool");
        }
        Ok(())
    }

    /// The pools and groups with their routes.
    pub fn names(&self) -> Names {
        let mut names: BTreeMap<String, Vec<String>> = self
            .pools
            .iter()
            .map(|(name, pool)| (name.clone(), pool.routes.keys().cloned().collect()))
            .collect();
        for (name, parts) in &self.model_groups {
            let pools = self.pools.iter().filter(|(pool, _)| includes(parts, pool));
            let inside = pools.flat_map(|(_, pool)| pool.routes.keys().cloned());
            let all = inside.chain(parts.iter().cloned()).collect();
            names.insert(name.clone(), all);
        }
        Names(names)
    }

    /// Puts the parts of model groups in the place of their names. A list that names only groups
    /// that are gone allows nothing.
    pub fn without_groups(&self, allowed: &[String]) -> Vec<String> {
        let parts = |name: &String| match self.model_groups.get(name) {
            Some(parts) => parts.clone(),
            None => vec![name.clone()],
        };
        allowed.iter().flat_map(parts).collect()
    }

    /// Whether a route has this name, or a pattern such as `openai/*` that covers it.
    /// Whether a route or pool has exactly this name.
    pub fn has_target(&self, name: &str) -> bool {
        self.routes.contains_key(name) || self.pools.contains_key(name)
    }

    pub fn has_route(&self, name: &str) -> bool {
        if name.contains('*') {
            return false;
        }
        self.routes.contains_key(name)
            || self
                .routes
                .keys()
                .any(|route| route.contains('*') && matched(route, name).is_some())
    }

    fn validate_mirror(&self, owner: &str, mirror: Option<&Mirror>) -> Result<()> {
        ensure!(
            mirror.is_none_or(|mirror| {
                self.has_route(&mirror.route) && (1..=100).contains(&mirror.percent)
            }),
            "{owner} needs a mirror with a known route and a percent from 1 to 100"
        );
        Ok(())
    }

    fn validate_fallbacks(
        &self,
        owner: &str,
        fallbacks: &[String],
        own: impl Fn(&String) -> bool,
    ) -> Result<()> {
        for (index, fallback) in fallbacks.iter().enumerate() {
            ensure!(
                !own(fallback)
                    && self.has_route(fallback)
                    && !fallbacks[..index].contains(fallback),
                "{owner} has an unknown, repeated or self-referencing fallback {fallback}"
            );
        }
        Ok(())
    }

    /// Checks the limits and routes of an app from the config file or a key made at runtime.
    pub fn validate_app(&self, name: &str, app: &App) -> Result<()> {
        let limits = app.limits();
        ensure!(
            limits.are_valid()
                && !app.allowed_routes.is_empty()
                && self.unknown_route(&app.allowed_routes).is_none(),
            "app {name} has invalid limits or unknown allowed routes"
        );
        limits.check("the key's")?;
        self.check_per_model(&app.per_model, &BTreeMap::new())
            .and_then(|()| app.check_labels())
            .with_context(|| format!("app {name}"))?;
        self.check_tools(app.allowed_mcp.as_deref(), None)
            .with_context(|| format!("app {name}"))?;
        self.check_agents(app.allowed_agents.as_deref(), None)
            .with_context(|| format!("app {name}"))?;
        self.check_guardrails(&app.guardrails, &[])
            .with_context(|| format!("app {name}"))?;
        // A key made at runtime may lean on the budget of its team or user instead.
        ensure!(
            app.key_env.is_none() || app.no_budget || limits.budgets().iter().any(Option::is_some),
            "app {name} needs a lifetime, daily, weekly or monthly budget, or \"no_budget\": true"
        );
        ensure!(
            app.key_env.is_none() || (app.team.is_none() && app.user.is_none()),
            "app {name} is in the config, so it can't belong to a team or user; make a key with \
             `relayorb gateway key create` instead"
        );
        ensure!(
            app.cache_ttl_seconds <= 86_400,
            "app {name} can cache responses for at most a day"
        );
        // A key made at runtime simply doesn't use a fallback that it isn't allowed.
        let allowed = self.without_groups(&app.allowed_routes);
        for route_name in allowed.iter().filter(|_| app.key_env.is_some()) {
            let Some(route) = self.routes.get(route_name) else {
                continue;
            };
            for fallback in &route.fallbacks {
                ensure!(
                    includes(&allowed, fallback),
                    "app {name} allows route {route_name} but not its fallback {fallback}"
                );
            }
        }
        Ok(())
    }

    /// Checks limits on single models. Those there before may name routes that are gone.
    pub fn check_per_model(
        &self,
        limits: &BTreeMap<String, Limits>,
        before: &BTreeMap<String, Limits>,
    ) -> Result<()> {
        for (name, limits) in limits {
            ensure!(
                before.contains_key(name)
                    || self.unknown_route(std::slice::from_ref(name)).is_none()
                    || name
                        .strip_prefix(AGENT_PREFIX)
                        .is_some_and(|agent| self.agents.contains_key(agent)),
                "no route, pool or model group is named {name}"
            );
            limits.check(&format!("{name}'s"))?;
            ensure!(
                limits.any() && limits.tool_calls_per_minute.is_none(),
                "the limits of {name} need a budget, or limits on requests or tokens"
            );
        }
        Ok(())
    }

    /// Checks a list of MCP servers and tools. What was there before may have left the config.
    pub fn check_tools(&self, list: Option<&[String]>, before: Option<&[String]>) -> Result<()> {
        let servers: Vec<&str> = self.mcp_servers.keys().map(String::as_str).collect();
        mcp_settings::check_grants(
            list.unwrap_or_default(),
            before.unwrap_or_default(),
            &servers,
        )
    }

    /// Checks a list of agents. What was there before may have left the config.
    pub fn check_agents(&self, list: Option<&[String]>, before: Option<&[String]>) -> Result<()> {
        let mut new = list
            .unwrap_or_default()
            .iter()
            .filter(|name| !before.unwrap_or_default().contains(name));
        match new.find(|name| !name.contains('*') && !self.agents.contains_key(*name)) {
            Some(name) => bail!("no agent is named {name}"),
            None => Ok(()),
        }
    }

    /// Checks what an agent's settings say about the rest of the config.
    pub fn check_agent(&self, name: &str, agent: &a2a_settings::Agent) -> Result<()> {
        let check = || {
            if let Some(route) = self.unknown_route(&agent.models) {
                bail!("no route or pool is named {route}");
            }
            self.check_tools(Some(&agent.mcp), None)?;
            self.check_agents(Some(&agent.agents), None)?;
            self.check_guardrails(&agent.guardrails, &[])
        };
        check().with_context(|| format!("agent {name}"))
    }

    /// Checks the names of guardrails. What was there before may have left the config.
    pub fn check_guardrails(&self, names: &[String], before: &[String]) -> Result<()> {
        let mut new = names.iter().filter(|name| !before.contains(name));
        match new.find(|name| !self.guardrails.contains_key(*name)) {
            Some(name) => bail!("no guardrail is named {name}"),
            None => Ok(()),
        }
    }

    /// Where browsers reach this gateway, if the config says.
    pub fn address(&self) -> Option<String> {
        let own = self.public_url.as_ref();
        let url = own.or_else(|| Some(&self.sso.as_ref()?.public_url))?;
        Some(url.trim_end_matches('/').to_owned())
    }

    /// The first name that no route or pool has.
    pub fn unknown_route<'a>(&self, names: &'a [String]) -> Option<&'a String> {
        names.iter().find(|name| {
            !name.ends_with('*')
                && !self.has_route(name)
                && !self.pools.contains_key(*name)
                && !self.model_groups.contains_key(*name)
        })
    }

    /// The pools and routes that these names stand for, in order.
    pub fn granted<'a>(&'a self, allowed: &'a [String]) -> impl Iterator<Item = &'a String> {
        allowed.iter().flat_map(|name| {
            let start = name.strip_suffix('*');
            let matching = start.into_iter().flat_map(|start| {
                self.pools
                    .keys()
                    .chain(self.routes.keys())
                    .filter(move |name| name.starts_with(start))
            });
            start.is_none().then_some(name).into_iter().chain(matching)
        })
    }

    /// Finds an allowed pool or route by alias, or else by model name. The first listed match
    /// wins a shared model name, and a model name never stands in for a route that isn't allowed.
    pub fn target<'a>(&'a self, app: &'a App, name: &str) -> Option<Target<'a>> {
        let (pool, route) = (
            self.pools.get_key_value(name),
            self.routes.get_key_value(name),
        );
        let by_alias = pool
            .map(|(name, _)| name)
            .or(route.map(|(name, _)| name))
            .filter(|_| includes(&app.allowed_routes, name));
        // A provider's model with the same name isn't what was asked for.
        if by_alias.is_none() && (route.is_some() || pool.is_some()) {
            return None;
        }
        let serves = |alias: &&String| {
            let model = |route: &String| {
                self.routes
                    .get(route)
                    .is_some_and(|route| route.model == name)
            };
            model(alias)
                || self
                    .pools
                    .get(*alias)
                    .is_some_and(|pool| pool.routes.keys().any(model))
        };
        let alias = by_alias.or_else(|| self.granted(&app.allowed_routes).find(serves))?;
        if let Some(pool) = self.pools.get(alias) {
            return Some(Target {
                primary: pool
                    .routes
                    .iter()
                    .map(|(name, weight)| (name.as_str(), *weight))
                    .collect(),
                // Allowing a pool allows everything in it, unless the pool says otherwise.
                fallbacks: pool
                    .fallbacks
                    .iter()
                    .filter(|name| !pool.fallbacks_need_access || self.may_use(app, name))
                    .map(String::as_str)
                    .collect(),
                pool: Some(pool),
                mirror: pool.mirror.as_ref(),
            });
        }
        // A key made at runtime can outlive a route that was removed from the config.
        let route = self.routes.get(alias)?;
        Some(Target {
            primary: vec![(alias.as_str(), 1)],
            // The config may have gained this fallback after the key was made.
            fallbacks: route
                .fallbacks
                .iter()
                .filter(|fallback| includes(&app.allowed_routes, fallback))
                .map(String::as_str)
                .collect(),
            pool: None,
            mirror: route.mirror.as_ref(),
        })
    }
}

/// Variables from the file next to the config, such as `relayorb.env` for `relayorb.json`.
static FROM_FILE: RwLock<BTreeMap<String, String>> = RwLock::new(BTreeMap::new());

pub fn load_variables(config: &Path) -> Result<()> {
    let path = config.with_extension("env");
    let text = match fs::read_to_string(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        text => text.with_context(|| format!("read {}", path.display()))?,
    };
    let variables = parse_variables(&text).with_context(|| path.display().to_string())?;
    *FROM_FILE.write().unwrap_or_else(PoisonError::into_inner) = variables;
    Ok(())
}

/// A line that `parse_variables` reads back as it was.
pub fn variable_line(name: &str, value: &str) -> String {
    let needs_quotes =
        value.trim() != value || value.contains(" #") || value.starts_with(['"', '\'']);
    match needs_quotes {
        true if value.contains('"') => format!("{name}='{value}'\n"),
        true => format!("{name}=\"{value}\"\n"),
        false => format!("{name}={value}\n"),
    }
}

pub fn parse_variables(text: &str) -> Result<BTreeMap<String, String>> {
    let mut variables = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (name, value) = line
            .split_once('=')
            .with_context(|| format!("line {} isn't NAME=value", index + 1))?;
        // A comment can follow after a space.
        let quoted = value.trim_start().starts_with(['"', '\'']);
        let end = value.find(" #").filter(|_| !quoted);
        let value = value[..end.unwrap_or(value.len())].trim();
        let unquoted = ['"', '\'']
            .iter()
            .find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote));
        variables.insert(name.trim().to_owned(), unquoted.unwrap_or(value).to_owned());
    }
    Ok(variables)
}

/// Variables whose values came from a secret manager.
static FROM_STORES: RwLock<BTreeMap<String, String>> = RwLock::new(BTreeMap::new());

pub fn keep_secrets(values: BTreeMap<String, String>) {
    *FROM_STORES.write().unwrap_or_else(PoisonError::into_inner) = values;
}

/// Keys that admins entered in the dashboard.
static SAVED: RwLock<BTreeMap<String, String>> = RwLock::new(BTreeMap::new());

pub fn keep_saved<'a>(gone: impl Iterator<Item = &'a String>, values: BTreeMap<String, String>) {
    let mut saved = SAVED.write().unwrap_or_else(PoisonError::into_inner);
    for name in gone {
        saved.remove(name);
    }
    saved.extend(values);
}

/// The value in the file that `NAME_FILE` names, which is how containers get secrets.
fn from_named_file(name: &str) -> Option<String> {
    let path = env::var_os(format!("{name}_FILE"))?;
    match fs::read_to_string(&path) {
        Ok(text) => Some(text.trim_end_matches(['\r', '\n']).to_owned()),
        Err(err) => {
            eprintln!("Could not read the file in {name}_FILE: {err}");
            None
        }
    }
}

/// A variable from the secret manager that the config names for it, from this machine, or else the
/// key that an admin saved under this name.
pub fn variable(name: &str) -> Option<String> {
    set_outside(name).or_else(|| {
        let saved = SAVED.read().unwrap_or_else(PoisonError::into_inner);
        saved.get(name).cloned()
    })
}

/// A variable that is set where the gateway runs, and not in the dashboard.
pub fn set_outside(name: &str) -> Option<String> {
    let stored = FROM_STORES.read().unwrap_or_else(PoisonError::into_inner);
    let stored = stored.get(name).filter(|value| !value.is_empty()).cloned();
    stored.or_else(|| own_variable(name))
}

/// A variable from the environment, from the file that another variable names, or else from the
/// file next to the config. Signing in to a secret manager can't depend on what is in there.
pub fn own_variable(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .or_else(|| from_named_file(name))
        .or_else(|| {
            let file = FROM_FILE.read().unwrap_or_else(PoisonError::into_inner);
            file.get(name).cloned()
        })
        .filter(|value| !value.is_empty())
}

pub fn secret(name: &str) -> Result<String> {
    let value = variable(name).with_context(|| {
        format!("{name} isn't set. Enter the key in the dashboard under Models, export it, or add {name}=… to the file next to the config that has the same name and ends in .env")
    })?;
    ensure!(
        value.bytes().all(|byte| byte.is_ascii_graphic()),
        "{name} must contain an ASCII key without spaces"
    );
    Ok(value)
}

pub fn digest(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

pub fn matches_key(expected: &[u8; 32], actual: &[u8; 32]) -> bool {
    expected.ct_eq(actual).into()
}

use std::{
    collections::BTreeMap,
    env, fs,
    net::SocketAddr,
    path::Path,
    sync::{PoisonError, RwLock},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{
    media::{MediaPrices, MediaUnits},
    observe::settings::Logging,
    prices::Listing,
    providers::{self, Named},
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
    Responses,
    Embeddings,
    Messages,
    /// The search endpoint Codex calls outside a model response. OpenAI doesn't document it.
    Search,
    Images,
    ImageEdits,
    Speech,
    Transcriptions,
    Translations,
    /// Cohere's first version of the endpoint, which Jina and others copied.
    Rerank,
    RerankV2,
}

impl Api {
    /// Whether requests are priced by `media` rather than as text.
    pub fn is_media(self) -> bool {
        match self {
            Self::Chat | Self::Responses | Self::Embeddings | Self::Messages | Self::Search => {
                false
            }
            Self::Images
            | Self::ImageEdits
            | Self::Speech
            | Self::Transcriptions
            | Self::Translations
            | Self::Rerank
            | Self::RerankV2 => true,
        }
    }
}

impl Api {
    pub fn name(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
            Self::Messages => "messages",
            Self::Search => "search",
            Self::Images => "images",
            Self::ImageEdits => "image_edits",
            Self::Speech => "speech",
            Self::Transcriptions => "transcriptions",
            Self::Translations => "translations",
            Self::Rerank | Self::RerankV2 => "rerank",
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub apps: BTreeMap<String, App>,
    pub routes: BTreeMap<String, RouteSettings>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pools: BTreeMap<String, Pool>,
    /// Tells other tools what the gateway did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<Logging>,
}

fn enabled() -> bool {
    true
}

pub fn local_address() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8787))
}

/// What one key may do. Apps in the config file name their key's variable; keys created at
/// runtime leave `key_env` empty.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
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
    /// Serves repeated identical requests from memory for this long. Zero turns it off.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_ttl_seconds: u32,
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
    /// The Bedrock region, or the Vertex location (`global` by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The Google Cloud project for Vertex.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<Prices>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_prompt: bool,
}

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
        }
    }

    /// What the config says, without anything from the price list.
    pub fn settings(&self) -> &RouteSettings {
        &self.settings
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
            Provider::Openai | Provider::Anthropic => self.base_url.is_some(),
            // Some give a model away.
            Provider::Named(_) => true,
            _ => false,
        };
        self.prices.validate(compatible)?;
        let most = Demand {
            input_tokens: self.context_tokens,
            output_tokens: self.max_output_tokens,
            cache: CacheWrites::OneHour,
            web_searches: self.max_web_searches,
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
        let url = reqwest::Url::parse(self.base_url.as_deref()?).ok()?;
        url.host_str().map(str::to_owned)
    }

    pub fn named(&self) -> Option<&'static Named> {
        match self.provider {
            Provider::Named(named) => Some(named),
            _ => None,
        }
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
        matches!(self.provider, Provider::Openai | Provider::Anthropic) && self.base_url.is_none()
    }

    /// A high rate for output that a provider generates without sending. The models on the
    /// listed platforms reached 250 tokens per second when measured in December 2026. Servers
    /// behind a custom URL can be much faster.
    pub fn hidden_tokens_per_second(&self) -> u64 {
        if self.base_url.is_none() && self.named().is_none() || self.provider == Provider::Azure {
            500
        } else {
            3_000
        }
    }

    pub fn supports(&self, api: Api) -> bool {
        match api {
            Api::Chat => true,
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
            Api::Rerank | Api::RerankV2 => match self.provider {
                Provider::Openai => !self.first_party(),
                Provider::Named(_) => true,
                _ => false,
            },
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
        let base = self
            .base_url
            .as_deref()
            .map(|base| base.trim_end_matches('/'));
        let openai_path = match api {
            Api::Responses => "/responses",
            Api::Embeddings => "/embeddings",
            Api::Search => "/alpha/search",
            Api::Images => "/images/generations",
            Api::ImageEdits => "/images/edits",
            Api::Speech => "/audio/speech",
            Api::Transcriptions => "/audio/transcriptions",
            Api::Translations => "/audio/translations",
            Api::Rerank => return self.rerank_endpoint("v1"),
            Api::RerankV2 => return self.rerank_endpoint("v2"),
            Api::Chat | Api::Messages => "/chat/completions",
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

    fn validate_connection(&self) -> Result<()> {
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
            Provider::Named(named) => {
                ensure!(
                    self.base_url.is_some() || !named.base_url.is_empty(),
                    "{} needs a base_url with your account ID, such as \
                     https://api.cloudflare.com/client/v4/accounts/ACCOUNT_ID/ai/v1",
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
            self.region.is_none() || matches!(self.provider, Provider::Bedrock | Provider::Vertex),
            "region applies only to bedrock and vertex"
        );
        ensure!(
            self.project.is_none() || self.provider == Provider::Vertex,
            "project applies only to vertex"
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
        let local = is_loopback(&url);
        let sends_credential = self.key_variable().is_some()
            || matches!(self.provider, Provider::Bedrock | Provider::Vertex);
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && (local || !sends_credential)),
            "base_url must use https when it sends a key to another machine"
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

/// Input tokens to allow for the results of one hosted search.
const SEARCH_RESULT_TOKENS: u64 = 20_000;

impl Demand {
    /// Input tokens including searches. The model rereads the prompt and all earlier results
    /// after each search, and every reading is billed.
    fn total_input(&self) -> u64 {
        if self.input_tokens == 0 {
            // A standalone search has no model reading its results.
            return 0;
        }
        let searches = u64::from(self.web_searches);
        u64::from(self.input_tokens) * (searches + 1)
            + SEARCH_RESULT_TOKENS * searches * (searches + 1) / 2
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

    /// Zero would refuse everything, which is what revoking is for.
    pub fn are_valid(&self) -> bool {
        self.budgets().iter().flatten().all(|budget| *budget > 0)
            && self.requests_per_minute != Some(0)
            && self.tokens_per_minute != Some(0)
            && self.parallel_requests != Some(0)
    }
}

impl App {
    pub fn set_limits(&mut self, limits: &Limits) {
        self.budget_micros = limits.budget_micros;
        self.daily_budget_micros = limits.daily_budget_micros;
        self.weekly_budget_micros = limits.weekly_budget_micros;
        self.monthly_budget_micros = limits.monthly_budget_micros;
        self.requests_per_minute = limits.requests_per_minute;
        self.tokens_per_minute = limits.tokens_per_minute;
        self.parallel_requests = limits.parallel_requests;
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

impl Prices {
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

    pub fn has_output(&self) -> bool {
        self.output_rate().is_some()
    }

    fn input_rate(&self) -> Option<i64> {
        Some(self.input_micros_per_million).filter(|rate| *rate != UNSET)
    }

    fn output_rate(&self) -> Option<i64> {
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
                batch.batch.is_none(),
                "batch prices can't have batch prices"
            );
            batch.validate(allow_free).context("batch prices")?;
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
    pub fn exact_cost(&self, usage: Usage) -> Result<i128> {
        self.covers(usage.total_input(), usage.output)?;
        let media = self.media_cost(usage.media)?;
        let rates = self
            .long(usage.total_input())
            .unwrap_or_else(|| self.standard());
        let searches = i128::from(usage.web_searches) * i128::from(self.search_fee());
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
}

impl Target<'_> {
    pub fn is_primary(&self, route: &str) -> bool {
        self.primary.iter().any(|(name, _)| *name == route)
    }
}

impl Config {
    pub fn read(path: &Path) -> Result<Self> {
        Self::read_with(path, None, false)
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
            !self.routes.is_empty() || self.admin_key_env.is_some() || self.sso.is_some(),
            "configure at least one route, or set admin_key_env to add them in the dashboard"
        );
        if let Some(sso) = &self.sso {
            sso.validate()?;
        }
        if let Some(logging) = &self.logging {
            logging.validate()?;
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
        }
        Ok(())
    }

    /// Whether a route has this name, or a pattern such as `openai/*` that covers it.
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
        // A key made at runtime may lean on the budget of its team or user instead.
        ensure!(
            app.key_env.is_none() || limits.budgets().iter().any(Option::is_some),
            "app {name} needs a lifetime, daily, weekly or monthly budget"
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
        for route_name in app.allowed_routes.iter().filter(|_| app.key_env.is_some()) {
            let Some(route) = self.routes.get(route_name) else {
                continue;
            };
            for fallback in &route.fallbacks {
                ensure!(
                    includes(&app.allowed_routes, fallback),
                    "app {name} allows route {route_name} but not its fallback {fallback}"
                );
            }
        }
        Ok(())
    }

    /// The first name that no route or pool has.
    pub fn unknown_route<'a>(&self, names: &'a [String]) -> Option<&'a String> {
        names.iter().find(|name| {
            !name.ends_with('*') && !self.has_route(name) && !self.pools.contains_key(*name)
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
        if by_alias.is_none() && route.is_some() {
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
                // Allowing a pool allows everything in it, so its fallbacks need no separate grant.
                fallbacks: pool.fallbacks.iter().map(String::as_str).collect(),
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

/// A variable from the environment, or else from the file next to the config.
pub fn variable(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .or_else(|| {
            let file = FROM_FILE.read().unwrap_or_else(PoisonError::into_inner);
            file.get(name).cloned()
        })
        .filter(|value| !value.is_empty())
}

pub fn secret(name: &str) -> Result<String> {
    let value = variable(name).with_context(|| {
        format!("{name} isn't set. Export it, or add {name}=… to the file next to the config that has the same name and ends in .env")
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

use std::{collections::BTreeMap, env, fs, net::SocketAddr, path::Path};

use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Openai,
    Anthropic,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
        }
    }

    fn default_base(self) -> &'static str {
        match self {
            Self::Openai => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
        }
    }
}

/// The API the client is speaking, which decides request parsing, pricing and error shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    Chat,
    Responses,
    Embeddings,
    Messages,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "local_address")]
    pub listen: SocketAddr,
    pub apps: BTreeMap<String, App>,
    pub routes: BTreeMap<String, Route>,
}

fn local_address() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8787))
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    pub key_env: String,
    pub allowed_routes: Vec<String>,
    pub requests_per_minute: u32,
    pub budget_micros: i64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub provider: Provider,
    pub model: String,
    /// Optional only for servers reached through `base_url` that need no credential.
    pub key_env: Option<String>,
    /// Another server that speaks this provider's API. OpenAI-style URLs include `/v1`.
    pub base_url: Option<String>,
    /// Extra attempts on this route after a temporary provider failure.
    #[serde(default = "default_retries")]
    pub retries: u32,
    /// Routes to try, in order, once this one is exhausted.
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// The upstream model's documented context window, used as the input-token upper bound.
    pub context_tokens: u32,
    pub max_output_tokens: u32,
    pub prices: Prices,
    #[serde(default)]
    pub cache_prompt: bool,
}

fn default_retries() -> u32 {
    1
}

impl Route {
    pub fn endpoint(&self, api: Api) -> String {
        let base = self
            .base_url
            .as_deref()
            .unwrap_or(self.provider.default_base());
        let path = match (self.provider, api) {
            (Provider::Anthropic, _) => "/v1/messages",
            (Provider::Openai, Api::Responses) => "/responses",
            (Provider::Openai, Api::Embeddings) => "/embeddings",
            (Provider::Openai, Api::Chat | Api::Messages) => "/chat/completions",
        };
        format!("{}{path}", base.trim_end_matches('/'))
    }

    fn validate_connection(&self) -> Result<()> {
        let Some(base) = &self.base_url else {
            ensure!(self.key_env.is_some(), "key_env is required");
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
        let host = url.host_str().unwrap_or_default();
        let local = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        ensure!(
            url.scheme() == "https"
                || (url.scheme() == "http" && (local || self.key_env.is_none())),
            "base_url must use https when it sends a key to another machine"
        );
        Ok(())
    }
}

/// How a request may write to the provider's prompt cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheWrites {
    Unspecified,
    FiveMinutes,
    OneHour,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    pub input_micros_per_million: i64,
    pub output_micros_per_million: i64,
    pub cache_read_micros_per_million: Option<i64>,
    pub cache_write_micros_per_million: Option<i64>,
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
}

impl Prices {
    fn validate(&self, allow_free: bool) -> Result<()> {
        let floor = i64::from(!allow_free);
        ensure!(
            self.input_micros_per_million >= floor
                && self.output_micros_per_million >= floor
                && self.cache_read_micros_per_million.unwrap_or(0) >= 0
                && self.cache_write_micros_per_million.unwrap_or(0) >= 0
                && self.cache_write_1h_micros_per_million.unwrap_or(0) >= 0,
            "token prices must be positive for input and output and nonnegative for cache"
        );
        Ok(())
    }

    // Unset cache rates fall back to Anthropic's published multiples of the input price
    // (1.25x and 2x for writes). An unset read rate is charged as ordinary input.
    fn cache_read(&self) -> i128 {
        self.cache_read_micros_per_million
            .unwrap_or(self.input_micros_per_million)
            .into()
    }

    fn cache_write(&self) -> i128 {
        self.cache_write_micros_per_million.map_or_else(
            || (i128::from(self.input_micros_per_million) * 5 + 3) / 4,
            i128::from,
        )
    }

    fn cache_write_1h(&self) -> i128 {
        self.cache_write_1h_micros_per_million.map_or_else(
            || (i128::from(self.input_micros_per_million) * 2).max(self.cache_write()),
            i128::from,
        )
    }

    pub fn reserve(
        &self,
        input_tokens: u32,
        max_output_tokens: u32,
        cache: CacheWrites,
    ) -> Result<i64> {
        let write = match cache {
            CacheWrites::Unspecified => self.cache_write_micros_per_million.unwrap_or(0).into(),
            CacheWrites::FiveMinutes => self.cache_write(),
            CacheWrites::OneHour => self.cache_write().max(self.cache_write_1h()),
        };
        let input_ceiling = i128::from(self.input_micros_per_million)
            .max(self.cache_read())
            .max(write);
        micros(
            i128::from(input_tokens) * input_ceiling
                + i128::from(max_output_tokens) * i128::from(self.output_micros_per_million),
        )
    }

    pub fn cost(&self, usage: Usage) -> Result<i64> {
        micros(
            i128::from(usage.input) * i128::from(self.input_micros_per_million)
                + i128::from(usage.output) * i128::from(self.output_micros_per_million)
                + i128::from(usage.cache_read) * self.cache_read()
                + i128::from(usage.cache_write) * self.cache_write()
                + i128::from(usage.cache_write_1h) * self.cache_write_1h(),
        )
    }
}

fn micros(total: i128) -> Result<i64> {
    i64::try_from((total + 999_999) / 1_000_000).context("token prices exceed the ledger range")
}

impl Config {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let config: Self = serde_json::from_slice(&bytes).map_err(|err| {
            anyhow!(
                "invalid gateway config at line {}, column {}",
                err.line(),
                err.column()
            )
        })?;
        ensure!(
            config.listen.ip().is_loopback(),
            "listen must be a local loopback address"
        );
        ensure!(
            !config.apps.is_empty() && !config.routes.is_empty(),
            "configure at least one app and route"
        );
        for (name, route) in &config.routes {
            ensure!(
                !name.trim().is_empty()
                    && !route.model.trim().is_empty()
                    && route.key_env.as_ref().is_none_or(|name| !name.is_empty())
                    && route.context_tokens > 0
                    && route.max_output_tokens > 0
                    && route.max_output_tokens <= route.context_tokens,
                "route {name} has a missing model, credential variable or invalid token limits"
            );
            ensure!(
                !route.cache_prompt
                    || (route.provider == Provider::Anthropic
                        && route.prices.cache_read_micros_per_million.is_some()
                        && route.prices.cache_write_micros_per_million.is_some()),
                "route {name} requires Claude cache read and write prices to enable cache_prompt"
            );
            route
                .validate_connection()
                .and_then(|()| route.prices.validate(route.base_url.is_some()))
                .with_context(|| format!("route {name}"))?;
            route.prices.reserve(
                route.context_tokens,
                route.max_output_tokens,
                CacheWrites::OneHour,
            )?;
            ensure!(route.retries <= 5, "route {name} allows at most 5 retries");
            for (index, fallback) in route.fallbacks.iter().enumerate() {
                ensure!(
                    fallback != name
                        && config.routes.contains_key(fallback)
                        && !route.fallbacks[..index].contains(fallback),
                    "route {name} has an unknown, repeated or self-referencing fallback {fallback}"
                );
            }
        }
        for (name, app) in &config.apps {
            ensure!(
                !name.trim().is_empty()
                    && !app.key_env.is_empty()
                    && app.requests_per_minute > 0
                    && app.budget_micros > 0
                    && !app.allowed_routes.is_empty()
                    && app
                        .allowed_routes
                        .iter()
                        .all(|route| config.routes.contains_key(route)),
                "app {name} has invalid limits or unknown allowed routes"
            );
            for route_name in &app.allowed_routes {
                let route = &config.routes[route_name];
                ensure!(
                    !config.routes.contains_key(&route.model) || route_name == &route.model,
                    "app {name} has ambiguous route/model names for {}",
                    route.model
                );
                for fallback in &route.fallbacks {
                    ensure!(
                        app.allowed_routes.contains(fallback),
                        "app {name} allows route {route_name} but not its fallback {fallback}"
                    );
                }
            }
        }
        Ok(config)
    }

    /// Finds an allowed route by alias, or by model name. The first listed route wins a shared model.
    pub fn route<'a>(&'a self, app: &'a App, name: &str) -> Option<(&'a str, &'a Route)> {
        if self.routes.contains_key(name) {
            return app
                .allowed_routes
                .iter()
                .find(|route| *route == name)
                .map(|route| (route.as_str(), &self.routes[route]));
        }
        app.allowed_routes.iter().find_map(|route| {
            let entry = &self.routes[route];
            (entry.model == name).then_some((route.as_str(), entry))
        })
    }
}

pub fn secret(variable: &str) -> Result<String> {
    let value =
        env::var(variable).with_context(|| format!("set the {variable} environment variable"))?;
    ensure!(
        !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic()),
        "{variable} must contain a nonempty ASCII key without spaces"
    );
    Ok(value)
}

pub fn digest(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

pub fn matches_key(expected: &[u8; 32], actual: &[u8; 32]) -> bool {
    bool::from(expected.ct_eq(actual))
}

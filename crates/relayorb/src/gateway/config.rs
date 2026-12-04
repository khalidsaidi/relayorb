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

    pub fn endpoint(self) -> &'static str {
        match self {
            Self::Openai => "https://api.openai.com/v1/chat/completions",
            Self::Anthropic => "https://api.anthropic.com/v1/messages",
        }
    }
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
    pub key_env: String,
    /// The upstream model's documented context window, used as the input-token upper bound.
    pub context_tokens: u32,
    pub max_output_tokens: u32,
    pub prices: Prices,
    #[serde(default)]
    pub cache_prompt: bool,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    pub input_micros_per_million: i64,
    pub output_micros_per_million: i64,
    pub cache_read_micros_per_million: Option<i64>,
    pub cache_write_micros_per_million: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

impl Prices {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.input_micros_per_million > 0
                && self.output_micros_per_million > 0
                && self.cache_read_micros_per_million.unwrap_or(0) >= 0
                && self.cache_write_micros_per_million.unwrap_or(0) >= 0,
            "token prices must be positive for input and output and nonnegative for cache"
        );
        Ok(())
    }

    pub fn reserve(&self, context_tokens: u32, max_output_tokens: u32) -> Result<i64> {
        let input_ceiling = self
            .input_micros_per_million
            .max(self.cache_read_micros_per_million.unwrap_or(0))
            .max(self.cache_write_micros_per_million.unwrap_or(0));
        micros(
            i128::from(context_tokens) * i128::from(input_ceiling)
                + i128::from(max_output_tokens) * i128::from(self.output_micros_per_million),
        )
    }

    pub fn cost(&self, usage: Usage) -> Result<i64> {
        let cache_rate = |tokens, rate: Option<i64>| -> Result<i128> {
            if tokens == 0 {
                return Ok(0);
            }
            let rate = rate.context("provider reported usage for an unpriced cache category")?;
            Ok(i128::from(tokens) * i128::from(rate))
        };
        micros(
            i128::from(usage.input) * i128::from(self.input_micros_per_million)
                + i128::from(usage.output) * i128::from(self.output_micros_per_million)
                + cache_rate(usage.cache_read, self.cache_read_micros_per_million)?
                + cache_rate(usage.cache_write, self.cache_write_micros_per_million)?,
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
                    && !route.key_env.is_empty()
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
                .prices
                .validate()
                .with_context(|| format!("route {name}"))?;
            route
                .prices
                .reserve(route.context_tokens, route.max_output_tokens)?;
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
            let mut models = BTreeMap::new();
            for route_name in &app.allowed_routes {
                let route = &config.routes[route_name];
                ensure!(
                    models.insert(&route.model, route_name).is_none()
                        && (!config.routes.contains_key(&route.model)
                            || route_name == &route.model),
                    "app {name} has ambiguous route/model names for {}",
                    route.model
                );
            }
        }
        Ok(config)
    }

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

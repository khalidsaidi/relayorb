//! Agents in the config, and what they may use while they work for someone.

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::wire::Version;
use crate::gateway::{
    config::{is_private, Limits},
    mcp::settings::{valid_name, variables, Access, Oauth, Server, SignIn, UserToken},
};

/// The start of the names of variables that an agent from the dashboard may use.
pub const VARIABLE_PREFIX: &str = "RELAYORB_AGENT_";

/// How the gateway handles all agents.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Handling {
    /// How many agents can be at work for each other in one chain.
    pub max_depth: u32,
    /// How many calls of models, tools and agents one call of an agent can lead to.
    pub max_calls: u32,
    /// How long an agent can go on with a task after its answer, and how long its pass works.
    pub task_hours: u32,
    /// Lets clients have news about tasks sent to addresses in private networks.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_private_webhooks: bool,
    /// Lets every agent use only what its caller may use too.
    pub callers_access: bool,
}

impl Default for Handling {
    fn default() -> Self {
        Self {
            max_depth: 8,
            max_calls: 250,
            task_hours: 24,
            allow_private_webhooks: false,
            callers_access: false,
        }
    }
}

impl Handling {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=100).contains(&self.max_depth),
            "a2a.max_depth goes from 1 to 100"
        );
        ensure!(
            (1..=100_000).contains(&self.max_calls),
            "a2a.max_calls goes from 1 to 100000"
        );
        ensure!(
            (1..=720).contains(&self.task_hours),
            "a2a.task_hours goes from 1 to 720"
        );
        Ok(())
    }
}

/// An agent that speaks the A2A protocol.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Agent {
    /// Where the agent is. Its card says the rest.
    pub url: String,
    /// Other names under which clients find it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Where the card is, if not at the usual place under `url`. Messages then go to `url` itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_url: Option<String>,
    /// The card itself, for an agent that has none. Its fields also replace those of one that does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<Value>,
    /// The protocol of an agent without a card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Version>,
    /// Sent with every request. `${NAME}` stands for a variable.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Headers that clients may set for this agent, by sending `x-a2a-<agent>-<header>`, or the
    /// header itself if it isn't one that can have a key for the gateway.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub forward_headers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<Oauth>,
    /// Each person has a token of their own, which they enter on a page of the gateway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_token: Option<UserToken>,
    /// Signs in with the gateway's account at a cloud.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud: Option<Cloud>,
    /// Lets every key use it, whatever its `allowed_agents` says, unless that is an empty list.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub everyone: bool,
    /// Shows the agent's card to anyone who can reach the gateway.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub public_card: bool,
    /// Refuses every message to it until an admin allows them again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// How long it may stay silent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    /// What all keys together may use of it.
    #[serde(skip_serializing_if = "is_unlimited")]
    pub limits: Limits,
    /// What a message costs, in millionths of a dollar. It counts toward budgets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_price_micros: Option<i64>,
    /// Prices for what is written, next to `call_price_micros`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_prices: Option<TokenPrices>,
    /// Guardrails for its messages, besides those that check everyone's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub guardrails: Vec<String>,
    /// The models that it may use for its callers, with their budgets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// The MCP servers and tools that it may use for its callers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<String>,
    /// The agents that it may call for its callers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    /// Lets it use only what its caller may use too.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub callers_access: bool,
    /// The most that one message may cost, with everything that the agent does because of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_micros: Option<i64>,
    /// The most calls that one message may lead to, instead of `a2a.max_calls`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u32>,
}

fn is_unlimited(limits: &Limits) -> bool {
    !limits.any()
}

/// Agents don't say how many tokens they used, so one is counted for every 4 bytes of text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TokenPrices {
    /// Millionths of a dollar for a million tokens.
    pub input_micros_per_million: i64,
    pub output_micros_per_million: i64,
    /// What an answer is charged for at most. This much is reserved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

/// Bytes of text in one token, roughly.
const TOKEN: usize = 4;

pub fn tokens(bytes: usize) -> u64 {
    bytes.div_ceil(TOKEN) as u64
}

impl TokenPrices {
    /// The price of texts of this many bytes, rounded up.
    fn cost(&self, input: usize, output_tokens: u64) -> i64 {
        let each = |tokens: u64, price: i64| i128::from(tokens) * i128::from(price);
        let all = each(tokens(input), self.input_micros_per_million)
            + each(output_tokens, self.output_micros_per_million);
        i64::try_from((all + 999_999) / 1_000_000).unwrap_or(i64::MAX)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Cloud {
    /// Google Cloud, such as Agent Engine and Cloud Run.
    Google,
    /// Amazon Web Services, such as `bedrock-agentcore`.
    Aws { region: String, service: String },
}

/// Headers that belong to the protocol, the connection or the gateway.
const RESERVED: [&str; 10] = [
    "a2a-version",
    "accept",
    "connection",
    "content-length",
    "content-type",
    "host",
    "traceparent",
    "tracestate",
    "x-relayorb-pass",
    "last-event-id",
];

/// Headers in which a client may have sent its key for the gateway.
const KEYS: [&str; 7] = [
    "authorization",
    "proxy-authorization",
    "api-key",
    "x-api-key",
    "x-goog-api-key",
    "x-litellm-api-key",
    "cookie",
];

/// Whether a client's header may go on to an agent under its own name.
pub fn is_plain(header: &str) -> bool {
    let header = header.to_ascii_lowercase();
    !KEYS.contains(&header.as_str()) && !header.starts_with("x-relayorb-")
}

/// The agent with this name or alias, and its name.
pub fn find(agents: &BTreeMap<String, Agent>, name: &str) -> Option<(String, Agent)> {
    if let Some(agent) = agents.get(name) {
        return Some((name.to_owned(), agent.clone()));
    }
    let mut all = agents.iter();
    let known = all.find(|(_, agent)| agent.aliases.iter().any(|alias| alias == name))?;
    Some((known.0.clone(), known.1.clone()))
}

impl Agent {
    /// Whether it gets a pass, with which it works on its caller's budget.
    pub fn has_pass(&self) -> bool {
        !(self.models.is_empty() && self.mcp.is_empty() && self.agents.is_empty())
    }

    pub fn has_user_sign_in(&self) -> bool {
        self.user_token.is_some()
            || (self.oauth.as_ref()).is_some_and(|oauth| oauth.sign_in == SignIn::User)
    }

    /// The most that a message of this many bytes can cost on its own.
    pub fn reserve(&self, input: usize) -> i64 {
        let own = self.call_price_micros.unwrap_or(0);
        let tokens = self.token_prices.as_ref().map_or(0, |prices| {
            prices.cost(input, prices.max_output_tokens.unwrap_or(0).into())
        });
        own.saturating_add(tokens)
    }

    /// What it did cost, which is never more than was reserved.
    pub fn cost(&self, input: usize, output: usize) -> i64 {
        let own = self.call_price_micros.unwrap_or(0);
        let spent = self
            .token_prices
            .as_ref()
            .map_or(0, |prices| prices.cost(input, tokens(output)));
        own.saturating_add(spent).min(self.reserve(input))
    }

    /// How much text one message can be charged for at most.
    pub fn most_written(&self) -> usize {
        let most = self.token_prices.as_ref();
        let most = most.and_then(|prices| prices.max_output_tokens);
        usize::try_from(most.unwrap_or(0))
            .unwrap_or(usize::MAX)
            .saturating_mul(4)
    }

    /// What signs in to agents is what signs in to MCP servers.
    pub fn as_server(&self) -> Server {
        Server {
            url: Some(self.url.clone()),
            headers: self.headers.clone(),
            oauth: self.oauth.clone(),
            user_token: self.user_token.clone(),
            everyone: self.everyone,
            ..Server::default()
        }
    }

    pub fn is_open_to(&self, name: &str, access: &Access) -> bool {
        access.sees(name, &self.as_server())
    }

    pub fn validate(&self, name: &str) -> Result<()> {
        self.check(name).with_context(|| format!("agent {name}"))
    }

    fn check(&self, name: &str) -> Result<()> {
        ensure!(
            valid_name(name),
            "a name needs 1 to 40 letters, digits, dashes or underscores, and starts with a letter \
             or digit"
        );
        // The same rules for addresses, headers and sign-ins.
        self.as_server().validate(name)?;
        let url = reqwest::Url::parse(&self.url).context("its url isn't valid")?;
        let secret = self.has_pass() || self.cloud.is_some() || !self.forward_headers.is_empty();
        ensure!(
            url.scheme() == "https" || !secret || is_private(&url),
            "its url must use https, because secrets are sent there"
        );
        if let Some(card) = &self.card_url {
            let card = reqwest::Url::parse(card).context("its card_url isn't valid")?;
            ensure!(
                matches!(card.scheme(), "http" | "https") && card.host_str().is_some(),
                "its card_url must start with https:// or http://"
            );
        }
        if let Some(card) = &self.card {
            ensure!(card.is_object(), "its card must be a JSON object");
        }
        for alias in &self.aliases {
            ensure!(
                (1..=200).contains(&alias.len()) && !alias.contains(['/', '*']),
                "an alias has 1 to 200 characters, without / and *"
            );
        }
        for name in self.headers.keys().chain(&self.forward_headers) {
            let name = name.to_ascii_lowercase();
            ensure!(
                axum::http::HeaderName::from_bytes(name.as_bytes()).is_ok(),
                "{name} isn't a header name"
            );
            ensure!(
                !RESERVED.contains(&name.as_str()),
                "the gateway sets the header {name} itself"
            );
        }
        for name in &self.forward_headers {
            let twice = self
                .headers
                .keys()
                .any(|own| own.eq_ignore_ascii_case(name));
            let signs_in = self.oauth.is_some() || self.cloud.is_some();
            ensure!(
                !(twice || signs_in && name.eq_ignore_ascii_case("authorization")),
                "clients can't set {name}, because the gateway does"
            );
        }
        if self.cloud.is_some() {
            ensure!(
                self.oauth.is_none()
                    && self.user_token.is_none()
                    && !(self.headers.keys())
                        .any(|name| name.eq_ignore_ascii_case("authorization")),
                "cloud sets the Authorization header, so nothing else can"
            );
        }
        self.limits.check("the agent's")?;
        ensure!(
            self.limits.tool_calls_per_minute.is_none() && self.limits.tokens_per_minute.is_none(),
            "an agent's limits can be budgets, requests_per_minute and parallel_requests"
        );
        ensure!(
            (self.timeout_seconds).is_none_or(|limit| (1..=3_600).contains(&limit)),
            "timeout_seconds goes from 1 to 3600"
        );
        ensure!(
            (self.call_price_micros).is_none_or(|price| (0..=1_000_000_000).contains(&price)),
            "a message costs from 0 to 1000000000 millionths of a dollar"
        );
        if let Some(prices) = &self.token_prices {
            let valid = |price: i64| (0..=1_000_000_000_000).contains(&price);
            ensure!(
                valid(prices.input_micros_per_million) && valid(prices.output_micros_per_million),
                "token_prices go from 0 to 1000000000000 millionths of a dollar"
            );
            ensure!(
                prices.output_micros_per_million == 0
                    || prices.max_output_tokens.is_some_and(|most| most > 0),
                "a price for output needs max_output_tokens, so that budgets hold"
            );
        }
        ensure!(
            self.max_cost_micros.is_none_or(|most| most > 0),
            "max_cost_micros must be above zero"
        );
        ensure!(
            self.max_calls
                .is_none_or(|most| (1..=100_000).contains(&most)),
            "max_calls goes from 1 to 100000"
        );
        Ok(())
    }

    /// What an admin who can't edit the config file must not do: send the machine's secrets to an
    /// address of their choice.
    pub fn check_from_dashboard(&self) -> Result<()> {
        ensure!(
            self.cloud.is_none(),
            "an agent that the gateway's cloud account signs in to has to be in the config file"
        );
        let mut names = Vec::new();
        for value in self.headers.values() {
            names.extend(variables(value)?);
        }
        names.extend((self.oauth.iter()).filter_map(|oauth| oauth.client_secret_env.clone()));
        if let Some(name) = names.iter().find(|name| !name.starts_with(VARIABLE_PREFIX)) {
            anyhow::bail!(
                "to send what is in {name} to this agent, add the agent to the config file, or use \
                 a variable whose name starts with {VARIABLE_PREFIX}"
            );
        }
        Ok(())
    }
}

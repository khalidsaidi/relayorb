//! MCP servers in the config, and who may use which of their tools.

use std::collections::BTreeMap;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::engines::Engine;
use crate::gateway::{
    config::{self, is_loopback, is_private},
    hidden,
};

/// The start of the names of variables that a server from the dashboard may use.
pub const VARIABLE_PREFIX: &str = "RELAYORB_MCP_";
/// Between a server's name and its tool's, as in LiteLLM, so that prompts and allow-lists keep
/// working after a switch.
pub const SEPARATOR: char = '-';

/// How the gateway itself handles tools.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Handling {
    /// How often a model is asked for one request that uses the gateway's tools.
    pub max_rounds: u32,
    /// Shows a way to search instead of all tools, when there are many.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_search: Option<ToolSearch>,
}

impl Default for Handling {
    fn default() -> Self {
        Self {
            max_rounds: 10,
            tool_search: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolSearch {
    /// All tools are shown up to this number.
    pub above: usize,
    /// How many tools a search finds at most.
    pub results: usize,
}

impl Default for ToolSearch {
    fn default() -> Self {
        Self {
            above: 40,
            results: 8,
        }
    }
}

impl Handling {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=100).contains(&self.max_rounds),
            "mcp.max_rounds goes from 1 to 100"
        );
        if let Some(search) = &self.tool_search {
            ensure!(
                (1..=50).contains(&search.results),
                "mcp.tool_search.results goes from 1 to 50"
            );
        }
        Ok(())
    }

    /// How many tools a search shows, if this many need one.
    pub fn searches(&self, tools: usize) -> Option<usize> {
        let search = self.tool_search.as_ref()?;
        (tools > search.above).then_some(search.results)
    }
}

/// An MCP server. The first fields have the names that Claude Code's `.mcp.json` gives them, so
/// an entry can be copied from there.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Sent with every request. `${NAME}` stands for a variable.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// A program on this machine that speaks MCP over its standard input and output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// All that the program sees of the gateway's variables, apart from `PATH` and the like.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Runs one program for all keys, for servers that remember nothing about their callers.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// Told to the model next to the server's own instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<Oauth>,
    /// Where the OpenAPI file of a REST API is: an address, or a path on this machine. Its
    /// operations become the tools, and `url` is where the API itself is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openapi: Option<String>,
    /// A service that searches the web. It needs no `url`, unless people run it themselves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<Engine>,
    /// The variable with the search service's key, if it isn't the usual one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// Each person has a token of their own, which they enter in the dashboard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_token: Option<UserToken>,
    /// Headers that clients may set for this server, by sending `x-mcp-<server>-<header>`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub forward_headers: Vec<String>,
    /// Tools that exist for clients. Empty means all. `*` stands for any text.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocked_tools: Vec<String>,
    /// Lets every key use it, whatever its `allowed_mcp` says, unless that is an empty list.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub everyone: bool,
    /// How long a server may stay silent during a call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    /// What a call costs, in millionths of a dollar. It counts toward budgets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_price_micros: Option<i64>,
    /// Prices of single tools, which come before `call_price_micros`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_prices_micros: BTreeMap<String, i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    #[serde(alias = "streamable-http", alias = "streamable_http")]
    Http,
    Sse,
    Stdio,
}

/// How the gateway signs in to a server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oauth {
    pub sign_in: SignIn,
    /// Left out if the server lets clients register themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_env: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// Where to get tokens, if the server doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorize_url: Option<String>,
    /// Whether requests to the sign-in server say which server they are for. Unless this is set,
    /// they do if the server describes itself, as the protocol wants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names_resource: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignIn {
    /// Each person signs in with their own account, in a browser.
    User,
    /// The gateway signs in as itself, with its client ID and secret.
    Gateway,
}

/// How a person's own token is sent to a server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserToken {
    pub header: String,
    /// Put in front of the token.
    pub prefix: String,
    /// Tells people where they get a token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

impl Default for UserToken {
    fn default() -> Self {
        Self {
            header: "Authorization".to_owned(),
            prefix: "Bearer ".to_owned(),
            help: None,
        }
    }
}

impl Server {
    pub fn transport(&self) -> Transport {
        self.transport.unwrap_or(if self.command.is_some() {
            Transport::Stdio
        } else {
            Transport::Http
        })
    }

    pub fn price(&self, tool: &str) -> i64 {
        self.tool_prices_micros
            .get(tool)
            .copied()
            .or(self.call_price_micros)
            .or(self.search.map(Engine::price))
            .unwrap_or(0)
    }

    /// Its address.
    pub fn place(&self) -> &str {
        let usual = || self.search.and_then(Engine::address);
        self.url.as_deref().or_else(usual).unwrap_or_default()
    }

    /// Whether the config offers this tool to anyone.
    pub fn offers(&self, tool: &str) -> bool {
        let any = |patterns: &[String]| patterns.iter().any(|pattern| glob(pattern, tool));
        (self.allowed_tools.is_empty() || any(&self.allowed_tools)) && !any(&self.blocked_tools)
    }

    /// Whether each person uses it with an account or a token of their own.
    pub fn has_user_sign_in(&self) -> bool {
        self.user_token.is_some()
            || self
                .oauth
                .as_ref()
                .is_some_and(|oauth| oauth.sign_in == SignIn::User)
    }

    pub fn validate(&self, name: &str) -> Result<()> {
        self.check(name)
            .with_context(|| format!("MCP server {name}"))
    }

    fn check(&self, name: &str) -> Result<()> {
        ensure!(
            valid_name(name),
            "a name needs 1 to 40 letters, digits, dashes or underscores, and starts with a letter \
             or digit"
        );
        ensure!(
            self.search.is_some() || self.key_env.is_none(),
            "key_env is for search services; use headers"
        );
        if let Some(engine) = self.search {
            ensure!(
                self.transport.is_none()
                    && self.openapi.is_none()
                    && self.oauth.is_none()
                    && self.user_token.is_none()
                    && self.command.is_none(),
                "a search service takes url, key_env and headers, but no type, openapi, oauth, \
                 user_token or command"
            );
            ensure!(
                !self.place().is_empty(),
                "{} needs the url of its search page, such as http://127.0.0.1:8888/search",
                engine.title()
            );
        }
        match self.transport() {
            Transport::Stdio => {
                ensure!(
                    self.command
                        .as_ref()
                        .is_some_and(|command| !command.trim().is_empty()),
                    "a stdio server needs a command"
                );
                ensure!(
                    self.url.is_none()
                        && self.headers.is_empty()
                        && self.oauth.is_none()
                        && self.openapi.is_none()
                        && self.user_token.is_none()
                        && self.forward_headers.is_empty(),
                    "a program takes its secrets from env; url, headers, oauth, openapi, user_token \
                     and forward_headers are for servers with an address"
                );
            }
            Transport::Http | Transport::Sse => {
                let url = Some(self.place()).filter(|place| !place.is_empty());
                let url = url.context("it needs a url or a command")?;
                ensure!(
                    self.command.is_none()
                        && self.args.is_empty()
                        && self.env.is_empty()
                        && self.cwd.is_none()
                        && !self.shared,
                    "command, args, env, cwd and shared are for programs, not for servers with an \
                     address"
                );
                let url = reqwest::Url::parse(url).context("its url isn't valid")?;
                ensure!(
                    matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                    "its url must start with https:// or http://"
                );
                ensure!(
                    url.username().is_empty() && url.password().is_none(),
                    "its url must not contain a password; use headers"
                );
                let secret = self.key_env.is_some()
                    || self.search.is_some_and(|engine| engine.key_env().is_some())
                    || self.oauth.is_some()
                    || self.user_token.is_some()
                    || !self.headers.is_empty();
                ensure!(
                    url.scheme() == "https" || !secret || is_private(&url),
                    "its url must use https, because secrets are sent there"
                );
            }
        }
        if let Some(place) = &self.openapi {
            ensure!(!place.trim().is_empty(), "openapi names no file");
            ensure!(
                self.transport() == Transport::Http,
                "a server made from an OpenAPI file has no type"
            );
        }
        let token = self.user_token.as_ref().map(|token| &token.header);
        for name in self
            .headers
            .keys()
            .chain(&self.forward_headers)
            .chain(token)
        {
            let header = axum::http::HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("{name} isn't a header name"))?;
            ensure!(
                !RESERVED.contains(&header.as_str()),
                "the gateway sets the header {name} itself"
            );
        }
        for value in self.headers.values().chain(self.env.values()) {
            variables(value)?;
        }
        if let Some(token) = &self.user_token {
            ensure!(
                self.oauth.is_none(),
                "people sign in with oauth or with user_token, not with both"
            );
            ensure!(
                axum::http::HeaderValue::from_str(&token.prefix).is_ok(),
                "user_token has a prefix that can't be sent"
            );
            ensure!(
                !self
                    .headers
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case(&token.header)),
                "user_token sets the header {}, so headers can't",
                token.header
            );
        }
        if let Some(oauth) = &self.oauth {
            oauth.check()?;
            ensure!(
                !self
                    .headers
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case("authorization")),
                "oauth sets the Authorization header, so headers can't"
            );
        }
        ensure!(
            self.timeout_seconds
                .is_none_or(|limit| (1..=3_600).contains(&limit)),
            "timeout_seconds goes from 1 to 3600"
        );
        ensure!(
            self.call_price_micros
                .iter()
                .chain(self.tool_prices_micros.values())
                .all(|price| (0..=1_000_000_000).contains(price)),
            "a call costs from 0 to 1000000000 millionths of a dollar"
        );
        Ok(())
    }

    /// What an admin who can't edit the config file must not do: run programs on this machine, or
    /// send its secrets to an address of their choice.
    pub fn check_from_dashboard(&self) -> Result<()> {
        ensure!(
            self.transport() != Transport::Stdio,
            "a server that runs a program has to be in the config file"
        );
        ensure!(
            self.openapi
                .as_ref()
                .is_none_or(|place| super::openapi::is_address(place)),
            "to use an OpenAPI file on the gateway's machine, add the server to the config file. \
             Here, openapi has to be an address"
        );
        let mut names = Vec::new();
        for value in self.headers.values() {
            names.extend(variables(value)?);
        }
        names.extend(
            self.oauth
                .iter()
                .filter_map(|oauth| oauth.client_secret_env.clone()),
        );
        // The usual key goes only to the service that it belongs to.
        let usual = self.search.and_then(Engine::key_env);
        let usual = usual.filter(|_| self.url.is_some()).map(str::to_owned);
        names.extend(self.key_env.clone().or(usual));
        if let Some(name) = names.iter().find(|name| !name.starts_with(VARIABLE_PREFIX)) {
            bail!(
                "to send what is in {name} to this server, add the server to the config file, or \
                 use a variable whose name starts with {VARIABLE_PREFIX}"
            );
        }
        Ok(())
    }
}

/// Headers that belong to the protocol or the connection.
const RESERVED: [&str; 10] = [
    "accept",
    "connection",
    "content-length",
    "content-type",
    "host",
    "last-event-id",
    "mcp-method",
    "mcp-name",
    "mcp-protocol-version",
    "mcp-session-id",
];

impl Oauth {
    fn check(&self) -> Result<()> {
        for url in self.token_url.iter().chain(&self.authorize_url) {
            let url = reqwest::Url::parse(url).context("an oauth address isn't a valid URL")?;
            ensure!(
                url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url)),
                "oauth addresses must use https"
            );
        }
        if self.sign_in == SignIn::Gateway {
            ensure!(
                self.client_id.is_some() && self.client_secret_env.is_some(),
                "for the gateway to sign in as itself, oauth needs client_id and client_secret_env"
            );
        }
        Ok(())
    }
}

pub fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

/// The variables that a text refers to.
pub fn variables(text: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    replace(text, |name, _| {
        names.push(name.to_owned());
        Ok(String::new())
    })?;
    Ok(names)
}

/// Puts variables in their places. `${NAME:-text}` has a text for when there is none.
pub fn fill(text: &str) -> Result<String> {
    let opened = hidden::open(text)?;
    replace(opened.as_deref().unwrap_or(text), |name, default| {
        match (config::variable(name), default) {
            (Some(value), _) => Ok(value),
            (None, Some(default)) => Ok(default.to_owned()),
            (None, None) => bail!(
                "{name} isn't set. Export it, or add {name}=… to the file next to the config that \
                 has the same name and ends in .env"
            ),
        }
    })
}

fn replace(
    text: &str,
    mut value: impl FnMut(&str, Option<&str>) -> Result<String>,
) -> Result<String> {
    let (mut filled, mut rest) = (String::new(), text);
    while let Some((before, after)) = rest.split_once("${") {
        let (inside, after) = after.split_once('}').context("a ${ has no } after it")?;
        let (name, default) = match inside.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (inside, None),
        };
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "${{{name}}} doesn't name a variable"
        );
        filled += before;
        filled += &value(name, default)?;
        rest = after;
    }
    Ok(filled + rest)
}

/// Whether a pattern, in which `*` stands for any text, describes all of `text`.
pub fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let Some(last) = parts.next_back() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(place) => rest = &rest[place + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// Checks a list of what someone may use: `server`, `server/tool` or `*`.
pub fn check_grants(grants: &[String], known: &[String], servers: &[&str]) -> Result<()> {
    for grant in grants.iter().filter(|grant| !known.contains(grant)) {
        let (server, tool) = grant.split_once('/').unwrap_or((grant, "*"));
        ensure!(
            !server.is_empty() && !tool.is_empty(),
            "{grant} isn't an MCP server, or a server and a tool such as github/get_*"
        );
        ensure!(
            server.contains('*') || servers.contains(&server),
            "no MCP server is named {server}"
        );
    }
    Ok(())
}

/// What one caller may use. Every list that there is must allow a tool.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Access(pub Vec<Vec<String>>);

impl Access {
    pub fn add(&mut self, list: Option<Vec<String>>) {
        self.0.extend(list);
    }

    /// Narrows this to one more list, whether or not there was one before.
    pub fn within(&mut self, list: &[String]) {
        if self.0.is_empty() {
            // Without a list there is only what everyone may use. This one names nothing else.
            self.0.push(vec![String::new()]);
        }
        self.0.push(list.to_vec());
    }

    /// Whether any tool of this server may be used.
    pub fn sees(&self, name: &str, server: &Server) -> bool {
        self.all(server, |grant| {
            glob(
                grant.split_once('/').map_or(grant, |(server, _)| server),
                name,
            )
        })
    }

    pub fn allows(&self, name: &str, server: &Server, tool: &str) -> bool {
        self.all(server, |grant| match grant.split_once('/') {
            Some((server, pattern)) => glob(server, name) && glob(pattern, tool),
            None => glob(grant, name),
        }) && server.offers(tool)
    }

    /// Whether the whole server may be used, rather than some of its tools. Prompts and resources
    /// have no names in a list of tools, so they come with the whole server only.
    pub fn allows_all(&self, name: &str, server: &Server) -> bool {
        self.all(server, |grant| match grant.split_once('/') {
            Some((server, pattern)) => glob(server, name) && pattern == "*",
            None => glob(grant, name),
        })
    }

    fn all(&self, server: &Server, matches: impl Fn(&str) -> bool) -> bool {
        if server.everyone || self.0.is_empty() {
            // An empty list is for keys that must not use any tool at all.
            return server.everyone && self.0.iter().all(|list| !list.is_empty());
        }
        self.0
            .iter()
            .all(|list| list.iter().any(|grant| matches(grant)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(grants: &[&str]) -> Option<Vec<String>> {
        Some(grants.iter().map(|grant| (*grant).to_owned()).collect())
    }

    #[test]
    fn a_star_stands_for_any_text() {
        for (pattern, text, expected) in [
            ("get_*", "get_issue", true),
            ("get_*", "forget_issue", false),
            ("*_issue", "get_issue", true),
            ("get_*_issue", "get_issue", false),
            ("a*b*c", "a1b2c", true),
            ("a*b*c", "acb", false),
            ("*", "", true),
            ("same", "same", true),
            ("same", "same2", false),
            ("aa*aa", "aaa", false),
        ] {
            assert_eq!(glob(pattern, text), expected, "{pattern} {text}");
        }
    }

    #[test]
    fn every_list_must_allow_a_tool() {
        let server = Server::default();
        let open = Server {
            everyone: true,
            ..Server::default()
        };
        let mut access = Access::default();
        assert!(!access.allows("github", &server, "get"));
        assert!(access.allows("github", &open, "get"));

        access.add(list(&["github", "docs/read_*"]));
        assert!(access.allows("github", &server, "get"));
        assert!(access.allows("docs", &server, "read_page"));
        assert!(access.sees("docs", &server) && !access.allows_all("docs", &server));
        assert!(!access.allows("docs", &server, "write_page"));
        // What is open to everyone needs no place in a list.
        assert!(access.allows("other", &open, "get"));

        access.add(list(&["github/get*"]));
        assert!(access.allows("github", &server, "get"));
        assert!(!access.allows("github", &server, "delete"));
        assert!(!access.sees("docs", &server));

        access.add(list(&[]));
        assert!(!access.sees("github", &open));
    }

    #[test]
    fn blocked_tools_are_blocked_for_everyone() {
        let server = Server {
            everyone: true,
            allowed_tools: vec!["get_*".into()],
            blocked_tools: vec!["*secret*".into()],
            ..Server::default()
        };
        let access = Access::default();
        assert!(access.allows("s", &server, "get_page"));
        assert!(!access.allows("s", &server, "get_secret_page"));
        assert!(!access.allows("s", &server, "put_page"));
    }

    #[test]
    fn a_server_must_make_sense() {
        let parse = |text: &str| serde_json::from_str::<Server>(text).unwrap();
        for good in [
            r#"{"type":"http","url":"https://mcp.example.com/mcp","headers":{"Authorization":"Bearer ${TOKEN}"}}"#,
            r#"{"command":"npx","args":["-y","server"],"env":{"KEY":"${KEY:-none}"}}"#,
            r#"{"url":"http://tools:8000/mcp","headers":{"X-Key":"${KEY}"}}"#,
            r#"{"url":"http://example.com/mcp"}"#,
        ] {
            parse(good).validate("good").unwrap();
        }
        for (bad, reason) in [
            ("{}", "url or a command"),
            (r#"{"type":"stdio","url":"https://a.b"}"#, "needs a command"),
            (
                r#"{"command":"x","url":"https://a.b"}"#,
                "servers with an address",
            ),
            (r#"{"url":"https://u:p@a.b"}"#, "password"),
            (
                r#"{"url":"http://a.example.com","headers":{"A":"b"}}"#,
                "https",
            ),
            (
                r#"{"url":"https://a.b","headers":{"Mcp-Session-Id":"b"}}"#,
                "itself",
            ),
            (r#"{"url":"https://a.b","headers":{"A":"${b"}}"#, "no }"),
            (
                r#"{"url":"https://a.b","oauth":{"sign_in":"gateway"}}"#,
                "client_id",
            ),
            (r#"{"openapi":"https://a.b/openapi.json"}"#, "url"),
            (r#"{"command":"x","openapi":"a.json"}"#, "an address"),
            (r#"{"url":"http://a.example.com","user_token":{}}"#, "https"),
            (
                r#"{"url":"https://a.b","headers":{"authorization":"x"},"user_token":{}}"#,
                "headers can't",
            ),
            (
                r#"{"url":"https://a.b","oauth":{"sign_in":"user"},"user_token":{}}"#,
                "not with both",
            ),
        ] {
            let err = format!("{:#}", parse(bad).validate("bad").unwrap_err());
            assert!(err.contains(reason), "{bad}: {err}");
        }
    }

    #[test]
    fn the_dashboard_can_neither_run_programs_nor_send_secrets_away() {
        let check = |text: &str| {
            serde_json::from_str::<Server>(text)
                .unwrap()
                .check_from_dashboard()
        };
        assert!(check(r#"{"command":"sh"}"#).is_err());
        assert!(check(r#"{"url":"https://a.b","headers":{"A":"${OPENAI_API_KEY}"}}"#).is_err());
        assert!(check(r#"{"url":"https://a.b","headers":{"A":"${RELAYORB_MCP_A}"}}"#).is_ok());
        assert!(check(r#"{"url":"https://a.b","openapi":"/etc/passwd"}"#).is_err());
        assert!(check(r#"{"url":"https://a.b","openapi":"https://a.b/api.yaml"}"#).is_ok());
    }
}

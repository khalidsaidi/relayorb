//! How the gateway reaches an agent: its card, and requests in whatever version and binding the
//! card names.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method as Verb, StatusCode};
use eventsource_stream::Eventsource;
use futures_util::{stream::BoxStream, StreamExt};
use serde_json::{json, Value};

use super::{
    settings::{is_plain, Agent, Cloud},
    wire::{self, Answer, Method, Problem, Version},
};
use crate::{
    gateway::{
        cloud::{percent_encode, AwsAccount, GoogleTokens, ToSign},
        config::digest,
        ledger::Ledger,
        mcp::{self, lock, send_failure, set_headers, Failure},
    },
    store::now_ms,
};

/// How long a card is used before it's read again.
const FRESH: Duration = Duration::from_secs(300);
/// How long an agent whose card couldn't be read is left alone, if it took long to find out.
const PAUSE: Duration = Duration::from_secs(5);
const CARD_PATIENCE: Duration = Duration::from_secs(20);
pub const DEFAULT_SILENCE: u32 = 600;
/// The longest answer or event that an agent can send.
const LONGEST: usize = 64 * 1024 * 1024;

/// Where and how to talk to an agent.
#[derive(Clone, Debug, PartialEq)]
pub struct Interface {
    pub url: reqwest::Url,
    pub version: Version,
    /// Plain HTTP with JSON, instead of JSON-RPC.
    pub rest: bool,
    pub tenant: Option<String>,
}

#[derive(Debug)]
pub struct Card {
    /// As the agent sent it, with the config's changes.
    pub raw: Value,
    pub interface: Interface,
    pub streams: bool,
    pub extended: bool,
}

type Shelf = HashMap<String, (Instant, Result<Arc<Card>, Failure>)>;

/// What the gateway remembers about all agents.
#[derive(Default)]
pub struct Hub {
    cards: Mutex<Shelf>,
    google: tokio::sync::Mutex<Option<Arc<GoogleTokens>>>,
    aws: tokio::sync::Mutex<Option<Arc<AwsAccount>>>,
}

fn unusable(reason: impl std::fmt::Display) -> Failure {
    Failure::Unreachable(reason.to_string())
}

/// What a request takes along besides its content.
pub struct Contact<'a> {
    pub hub: &'a Hub,
    /// MCP servers and agents are signed in to in the same way.
    pub accounts: &'a mcp::Hub,
    pub ledger: &'a Ledger,
    pub name: &'a str,
    pub agent: &'a Agent,
    /// Whose sign-in to use, if people have their own.
    pub owner: String,
    /// For this request only.
    pub headers: HeaderMap,
}

/// The name under which the ledger keeps sign-ins to an agent.
pub fn account_name(agent: &str) -> String {
    format!("{}{agent}", mcp::AGENT)
}

async fn body_within(answer: reqwest::Response, limit: Duration) -> Result<Vec<u8>, Failure> {
    let read = tokio::time::timeout(limit, body(answer)).await;
    read.map_err(|_| Failure::TimedOut(limit.as_secs()))?
}

/// Counts the bytes of the event that a stream is in. An empty line ends an event.
struct EventSize {
    size: usize,
    is_line_empty: bool,
    last: u8,
}

impl Default for EventSize {
    fn default() -> Self {
        Self {
            size: 0,
            is_line_empty: true,
            last: 0,
        }
    }
}

impl EventSize {
    /// The size of the longest event that these bytes are in, as far as it's known.
    fn longest_with(&mut self, bytes: &[u8]) -> usize {
        let mut longest = self.size;
        for byte in bytes {
            self.size += 1;
            longest = longest.max(self.size);
            match byte {
                // The second half of a line's end.
                b'\n' if self.last == b'\r' => {}
                b'\n' | b'\r' => {
                    if self.is_line_empty {
                        self.size = 0;
                    }
                    self.is_line_empty = true;
                }
                _ => self.is_line_empty = false,
            }
            self.last = *byte;
        }
        longest
    }
}

/// Reads an answer, unless it's too long.
async fn body(mut answer: reqwest::Response) -> Result<Vec<u8>, Failure> {
    let mut all = Vec::new();
    while let Some(chunk) = answer.chunk().await.map_err(send_failure)? {
        all.extend_from_slice(&chunk);
        if all.len() > LONGEST {
            return Err(unusable("its answer is too long"));
        }
    }
    Ok(all)
}

fn is_events(answer: &reqwest::Response) -> bool {
    let kind = answer.headers().get(header::CONTENT_TYPE);
    kind.and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/event-stream"))
}

/// A path under an address, whose own path and query stay.
fn under(base: &reqwest::Url, path: &str) -> reqwest::Url {
    let mut url = base.clone();
    let own = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{own}/{path}"));
    url
}

fn origin_of(base: &reqwest::Url) -> reqwest::Url {
    let mut url = base.clone();
    url.set_path("/");
    url.set_query(None);
    url
}

/// Reads which interface to use. The newest version comes first, and JSON-RPC before plain HTTP.
fn interface(agent: &Agent, raw: &Value) -> Result<Interface, Failure> {
    let base = reqwest::Url::parse(&agent.url).map_err(unusable)?;
    let own = |version| Interface {
        url: base.clone(),
        version,
        rest: false,
        tenant: None,
    };
    let mut found: Vec<Interface> = Vec::new();
    let mut others = Vec::new();
    let mut add = |url: &Value, binding: &str, version: &str, tenant: &Value| {
        let version = Version::read(version).filter(|_| !version.is_empty());
        let rest = binding.eq_ignore_ascii_case("HTTP+JSON");
        let usable = binding.eq_ignore_ascii_case("JSONRPC") || rest;
        let url = url.as_str().and_then(|url| base.join(url).ok());
        match (url, version) {
            // The older version has other paths over plain HTTP, which hardly any agent uses.
            (Some(mut url), Some(version)) if usable && !(rest && version == Version::Old) => {
                // Agents behind a proxy often name an address that only they know. Secrets go only
                // to where the config says.
                if url.origin() != base.origin() {
                    let mut own = base.clone();
                    own.set_path(url.path());
                    own.set_query(url.query());
                    url = own;
                }
                let tenant = tenant.as_str().filter(|tenant| !tenant.is_empty());
                found.push(Interface {
                    url,
                    version,
                    rest,
                    tenant: tenant.map(str::to_owned),
                });
            }
            _ => others.push(binding.to_owned()),
        }
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    for it in raw["supportedInterfaces"].as_array().into_iter().flatten() {
        let version = text(&it["protocolVersion"]);
        add(
            &it["url"],
            &text(&it["protocolBinding"]),
            &version,
            &it["tenant"],
        );
    }
    if raw["url"].is_string() {
        let version = match text(&raw["protocolVersion"]) {
            version if version.is_empty() => "0.3".to_owned(),
            version => version,
        };
        let main = match text(&raw["preferredTransport"]) {
            binding if binding.is_empty() => "JSONRPC".to_owned(),
            binding => binding,
        };
        add(&raw["url"], &main, &version, &Value::Null);
        for it in raw["additionalInterfaces"].as_array().into_iter().flatten() {
            add(&it["url"], &text(&it["transport"]), &version, &Value::Null);
        }
    }
    // The agent's own card knows better than a setting that fits none of it.
    if let Some(wanted) = agent.protocol {
        if found.iter().any(|it| it.version == wanted) {
            found.retain(|it| it.version == wanted);
        }
    }
    found.sort_by_key(|it| (it.version == Version::Old, it.rest));
    let best = found.into_iter().next();
    match best {
        Some(mut best) => {
            if agent.card_url.is_some() {
                // The config names both, so the card can't send messages elsewhere.
                best.url = base;
            }
            Ok(best)
        }
        None if others.is_empty() => Ok(own(agent.protocol.unwrap_or_default())),
        None => Err(unusable(format!(
            "its card offers only {}, and RelayOrb speaks JSONRPC and HTTP+JSON",
            others.join(", ")
        ))),
    }
}

impl Hub {
    async fn cloud(
        &self,
        cloud: &Cloud,
        client: &reqwest::Client,
        verb: &Verb,
        url: &reqwest::Url,
        body: &[u8],
    ) -> anyhow::Result<HeaderMap> {
        match cloud {
            Cloud::Google => {
                let mut known = self.google.lock().await;
                let tokens = match &*known {
                    Some(tokens) => tokens.clone(),
                    None => known
                        .insert(Arc::new(GoogleTokens::from_env(client.clone())?))
                        .clone(),
                };
                drop(known);
                let mut headers = HeaderMap::new();
                headers.insert(header::AUTHORIZATION, tokens.authorization().await?);
                Ok(headers)
            }
            Cloud::Aws { region, service } => {
                let mut known = self.aws.lock().await;
                let account = match &*known {
                    Some(account) => account.clone(),
                    None => known
                        .insert(Arc::new(AwsAccount::from_env(client.clone())?))
                        .clone(),
                };
                drop(known);
                let request = ToSign {
                    method: verb.as_str(),
                    url,
                    region,
                    service,
                    body,
                    more: &[],
                };
                account.keys().await?.sign(&request, now_ms())
            }
        }
    }

    /// Forgets a card, so that the next message reads it again.
    pub fn forget(&self, name: &str) {
        let own = format!("{name} ");
        lock(&self.cards).retain(|key, _| !key.starts_with(&own));
    }
}

impl Contact<'_> {
    fn silence(&self) -> Duration {
        let seconds = self.agent.timeout_seconds.unwrap_or(DEFAULT_SILENCE);
        Duration::from_secs(seconds.into())
    }

    /// Sends one request. A token that the agent refuses is renewed once.
    async fn send(
        &self,
        verb: Verb,
        url: &reqwest::Url,
        content: Option<&Value>,
        more: &[(&'static str, &'static str)],
        silence: Duration,
    ) -> Result<reqwest::Response, Failure> {
        let server = self.agent.as_server();
        let mut headers = set_headers(&server)?;
        headers.extend(self.headers.clone());
        for (name, value) in more {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        let content = content.map(Value::to_string).unwrap_or_default();
        let account =
            (self.accounts).account(self.ledger, &account_name(self.name), &server, &self.owner);
        let mut refused: Option<HeaderValue> = None;
        loop {
            let mut headers = headers.clone();
            if let Some(account) = &account {
                headers.insert(account.header(), account.secret(refused.as_ref()).await?);
            }
            let client = self.accounts.http();
            if let Some(cloud) = &self.agent.cloud {
                let signed = self
                    .hub
                    .cloud(cloud, client, &verb, url, content.as_bytes())
                    .await;
                headers.extend(signed.map_err(|err| Failure::SignIn(format!("{err:#}")))?);
            }
            let mut request = client
                .request(verb.clone(), url.clone())
                .headers(headers.clone());
            if verb == Verb::POST {
                request = request.body(content.clone());
            }
            let answer = tokio::time::timeout(silence, request.send())
                .await
                .map_err(|_| Failure::TimedOut(silence.as_secs()))?
                .map_err(send_failure)?;
            if answer.status() != StatusCode::UNAUTHORIZED {
                return Ok(answer);
            }
            match (&account, &refused) {
                (Some(account), None) => refused = headers.get(account.header()).cloned(),
                _ => {
                    return Err(Failure::SignIn(
                        "it doesn't accept the gateway's sign-in (status 401)".to_owned(),
                    ))
                }
            }
        }
    }

    /// The agent's card, which is remembered for a while.
    pub async fn card(&self) -> Result<Arc<Card>, Failure> {
        let print = serde_json::to_string(self.agent).unwrap_or_default();
        let owner = if self.agent.has_user_sign_in() {
            &*self.owner
        } else {
            ""
        };
        let key = format!(
            "{} {} {owner}",
            self.name,
            hex::encode(&digest(&print)[..12])
        );
        let known = lock(&self.hub.cards).get(&key).cloned();
        let old = match known {
            Some((read, Ok(card))) if read.elapsed() < FRESH => return Ok(card),
            Some((read, Err(failure)))
                if read.elapsed() < PAUSE && !matches!(failure, Failure::SignIn(_)) =>
            {
                return Err(failure)
            }
            Some((_, Ok(card))) => Some(card),
            _ => None,
        };
        let begun = Instant::now();
        let read = match (self.read_card().await, old) {
            (Ok(card), _) => Ok(Arc::new(card)),
            // An old card is better than none.
            (Err(_), Some(old)) => Ok(old),
            (Err(failure), None) => Err(failure),
        };
        if read.is_err() && begun.elapsed() < Duration::from_secs(1) {
            // An agent that is just starting can be there for the next request.
            return read;
        }
        let mut cards = lock(&self.hub.cards);
        cards.retain(|_, (read, _)| read.elapsed() < 4 * FRESH);
        cards.insert(key, (Instant::now(), read.clone()));
        read
    }

    async fn read_card(&self) -> Result<Card, Failure> {
        let found = match self.fetch_card().await {
            Ok(found) => found,
            Err(_) if self.agent.card.is_some() => json!({}),
            Err(failure) => return Err(failure),
        };
        let mut raw = found;
        if let (Some(fields), Some(Value::Object(own))) = (raw.as_object_mut(), &self.agent.card) {
            fields.extend(own.clone());
        }
        let interface = interface(self.agent, &raw)?;
        let capabilities = &raw["capabilities"];
        Ok(Card {
            streams: capabilities["streaming"] == true,
            extended: capabilities["extendedAgentCard"] == true
                || raw["supportsAuthenticatedExtendedCard"] == true,
            interface,
            raw,
        })
    }

    async fn fetch_card(&self) -> Result<Value, Failure> {
        const NAMES: [&str; 2] = [
            ".well-known/agent-card.json",
            // Before version 0.3.
            ".well-known/agent.json",
        ];
        let base = reqwest::Url::parse(&self.agent.url).map_err(unusable)?;
        let mut places: Vec<reqwest::Url> = Vec::new();
        if let Some(own) = &self.agent.card_url {
            places.push(reqwest::Url::parse(own).map_err(unusable)?);
        } else if base.path().ends_with(".json") {
            places.push(base);
        } else {
            for base in [base.clone(), origin_of(&base)] {
                for name in NAMES {
                    let place = under(&base, name);
                    if !places.contains(&place) {
                        places.push(place);
                    }
                }
            }
        }
        let mut failure = None;
        for place in places {
            // Secrets stay where the config sends them.
            let is_own = reqwest::Url::parse(&self.agent.url)
                .is_ok_and(|own| own.origin() == place.origin());
            let accept = [("accept", "application/json")];
            let asked = async {
                if is_own {
                    self.send(Verb::GET, &place, None, &accept, CARD_PATIENCE)
                        .await
                } else {
                    let get = self.accounts.http().get(place.clone());
                    get.timeout(CARD_PATIENCE)
                        .send()
                        .await
                        .map_err(send_failure)
                }
            };
            let answer = match asked.await {
                Ok(answer) => answer,
                Err(err @ (Failure::Unreachable(_) | Failure::TimedOut(_))) => return Err(err),
                Err(err) => {
                    failure = Some(err);
                    continue;
                }
            };
            let status = answer.status();
            if !status.is_success() {
                let why = format!("there is no card at {} (status {status})", place.path());
                failure.get_or_insert(unusable(why));
                continue;
            }
            let read =
                serde_json::from_slice::<Value>(&body_within(answer, CARD_PATIENCE).await?).ok();
            match read.filter(|card| card["name"].is_string()) {
                Some(card) => return Ok(card),
                None => {
                    failure.get_or_insert(unusable(format!("{} is no agent card", place.path())));
                }
            }
        }
        Err(failure.unwrap_or_else(|| unusable("it has no card")))
    }

    /// The path, verb and content of a request over plain HTTP.
    fn rest(at: &Interface, method: Method, params: &Value) -> (Verb, reqwest::Url, Option<Value>) {
        let base = match &at.tenant {
            Some(tenant) => under(&at.url, &percent_encode(tenant)),
            None => at.url.clone(),
        };
        let id = percent_encode(params["id"].as_str().unwrap_or_default());
        let (verb, path, content) = match method {
            Method::Send => (Verb::POST, "message:send".to_owned(), Some(params.clone())),
            Method::Stream => (
                Verb::POST,
                "message:stream".to_owned(),
                Some(params.clone()),
            ),
            Method::Cancel => (Verb::POST, format!("tasks/{id}:cancel"), Some(json!({}))),
            Method::Subscribe => (Verb::GET, format!("tasks/{id}:subscribe"), None),
            Method::Card => (Verb::GET, "extendedAgentCard".to_owned(), None),
            _ => (Verb::GET, format!("tasks/{id}"), None),
        };
        let mut url = under(&base, &path);
        if let (Method::Get, Some(length)) = (method, params["historyLength"].as_u64()) {
            url.query_pairs_mut()
                .append_pair("historyLength", &length.to_string());
        }
        (verb, url, content)
    }

    async fn request(
        &self,
        at: &Interface,
        method: Method,
        mut params: Value,
    ) -> Result<reqwest::Response, Failure> {
        let accept = match method.streams() {
            true => "text/event-stream",
            false => "application/json",
        };
        let more = |kind| {
            [
                ("accept", accept),
                ("content-type", kind),
                ("a2a-version", at.version.as_str()),
            ]
        };
        let silence = match method {
            Method::Send | Method::Stream | Method::Subscribe => self.silence(),
            _ => self.silence().min(Duration::from_secs(60)),
        };
        if at.rest {
            let (verb, url, content) = Self::rest(at, method, &params);
            let more = more("application/a2a+json");
            let answer = self
                .send(verb, &url, content.as_ref(), &more, silence)
                .await?;
            let status = answer.status().as_u16();
            if method == Method::Subscribe && matches!(status, 404 | 405 | 501) {
                // The protocol's text and its definition name different verbs.
                let empty = json!({});
                return self
                    .send(Verb::POST, &url, Some(&empty), &more, silence)
                    .await;
            }
            return Ok(answer);
        }
        if let (Some(tenant), Some(fields)) = (&at.tenant, params.as_object_mut()) {
            fields.insert("tenant".into(), tenant.as_str().into());
        }
        if at.version == Version::Old {
            params = wire::params_down(method, params);
        }
        let content = json!({"jsonrpc":"2.0","id":uuid::Uuid::new_v4().to_string(),
            "method":method.name(at.version),"params":params});
        let more = more("application/json");
        self.send(Verb::POST, &at.url, Some(&content), &more, silence)
            .await
    }

    /// Reads one answer or one event.
    fn understand(
        at: &Interface,
        method: Method,
        status: StatusCode,
        content: &[u8],
    ) -> Result<Answer, Failure> {
        let Ok(mut value) = serde_json::from_slice::<Value>(content) else {
            return Err(match status.is_success() {
                true => unusable("its answer isn't JSON"),
                false => unusable(format!("it answered with status {status}")),
            });
        };
        if value["error"].is_object() {
            return Ok(Err(Problem::read(&value["error"])));
        }
        if !status.is_success() {
            // Some send the fields of an error without its envelope.
            if value["message"].is_string() || value["code"].is_i64() {
                return Ok(Err(Problem::read(&value)));
            }
            return Err(unusable(format!("it answered with status {status}")));
        }
        if !at.rest {
            value = match value.get_mut("result") {
                Some(result) => result.take(),
                None => return Err(unusable("its answer has no result")),
            };
        }
        if at.version == Version::Old {
            value = if method.streams() {
                wire::event_up(value)
            } else {
                wire::result_up(method, value)
            };
        }
        Ok(Ok(value))
    }

    /// Asks for one answer.
    pub async fn ask(&self, card: &Card, method: Method, params: Value) -> Result<Answer, Failure> {
        let at = &card.interface;
        let answer = self.request(at, method, params).await?;
        let status = answer.status();
        let content = body_within(answer, self.silence()).await?;
        Self::understand(at, method, status, &content)
    }

    /// Asks for a stream of events. What comes before the first event is told at once.
    pub async fn listen(
        &self,
        card: &Card,
        method: Method,
        params: Value,
    ) -> Result<Result<BoxStream<'static, Result<Answer, Failure>>, Problem>, Failure> {
        let at = card.interface.clone();
        let answer = self.request(&at, method, params).await?;
        let status = answer.status();
        if !status.is_success() || !is_events(&answer) {
            let content = body_within(answer, self.silence()).await?;
            return Ok(match Self::understand(&at, method, status, &content)? {
                Ok(event) => Ok(futures_util::stream::iter([Ok(Ok(event))]).boxed()),
                Err(problem) => Err(problem),
            });
        }
        let silence = self.silence();
        let mut size = EventSize::default();
        let bytes = answer.bytes_stream().map(move |chunk| {
            let chunk = chunk.map_err(send_failure)?;
            match size.longest_with(&chunk) > LONGEST {
                true => Err(unusable("one of its events is too long")),
                false => Ok(chunk),
            }
        });
        let events = tokio_stream::StreamExt::timeout(bytes.eventsource(), silence);
        let events = events.filter_map(move |event| {
            let heard = match event {
                Err(_) => Some(Err(Failure::TimedOut(silence.as_secs()))),
                Ok(Err(eventsource_stream::EventStreamError::Transport(failure))) => {
                    Some(Err(failure))
                }
                Ok(Err(err)) => Some(Err(unusable(err))),
                Ok(Ok(event)) if event.data.trim().is_empty() => None,
                Ok(Ok(event)) => Some(Self::understand(
                    &at,
                    Method::Stream,
                    StatusCode::OK,
                    event.data.as_bytes(),
                )),
            };
            std::future::ready(heard)
        });
        Ok(Ok(events.boxed()))
    }
}

/// The headers that a client sent for this agent, if the config lets it.
pub fn forwarded(name: &str, agent: &Agent, sent: &HeaderMap) -> HeaderMap {
    let mut found = HeaderMap::new();
    for header in &agent.forward_headers {
        let theirs = format!("x-a2a-{name}-{header}").to_ascii_lowercase();
        let plain = is_plain(header)
            .then(|| sent.get(header.as_str()))
            .flatten();
        if let (Some(value), Ok(header)) = (
            sent.get(&theirs).or(plain),
            HeaderName::from_bytes(header.as_bytes()),
        ) {
            let mut value = value.clone();
            value.set_sensitive(true);
            found.insert(header, value);
        }
    }
    if let Some(extensions) = sent.get("a2a-extensions") {
        found.insert("a2a-extensions", extensions.clone());
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_empty_line_ends_an_event() {
        for (end, longest) in [("\n", 25), ("\r\n", 29), ("\r", 25)] {
            let event = format!("data: 12345{end}data: 12345{end}{end}");
            let all = event.repeat(5);
            for piece in [1, 2, 3, 7, all.len()] {
                let mut size = EventSize::default();
                let found = all
                    .as_bytes()
                    .chunks(piece)
                    .map(|part| size.longest_with(part));
                let found = found.max().unwrap();
                assert!(
                    (longest - 1..=longest + 1).contains(&found),
                    "{end:?} {found}"
                );
            }
        }
    }

    fn at(settings: Value, card: Value) -> Result<Interface, Failure> {
        interface(&serde_json::from_value(settings).unwrap(), &card)
    }

    #[test]
    fn the_best_interface_is_used_at_the_address_of_the_config() {
        let card = json!({"supportedInterfaces":[
            {"url":"http://0.0.0.0:9/rest","protocolBinding":"HTTP+JSON","protocolVersion":"1.0"},
            {"url":"http://0.0.0.0:9/rpc?x=1","protocolBinding":"JSONRPC","protocolVersion":"1.0.1",
                "tenant":"acme"},
            {"url":"http://0.0.0.0:9/old","protocolBinding":"JSONRPC","protocolVersion":"0.3"}]});
        let found = at(json!({"url":"https://agents.example.com/a"}), card.clone()).unwrap();
        assert_eq!(found.url.as_str(), "https://agents.example.com/rpc?x=1");
        assert_eq!((found.version, found.rest), (Version::New, false));
        assert_eq!(found.tenant.as_deref(), Some("acme"));
        let old = at(
            json!({"url":"https://a.example.com","protocol":"0.3"}),
            card.clone(),
        );
        assert_eq!(old.unwrap().url.path(), "/old");
        let fixed = json!({"url":"https://a.example.com/x","card_url":"https://b.example.com/c"});
        assert_eq!(at(fixed, card).unwrap().url.path(), "/x");

        let old = json!({"url":"/v","protocolVersion":"0.3.0"});
        let found = at(json!({"url":"https://a.example.com/b"}), old).unwrap();
        assert_eq!((found.url.path(), found.version), ("/v", Version::Old));
        let grpc = json!({"supportedInterfaces":[
            {"url":"https://a.example.com","protocolBinding":"GRPC","protocolVersion":"1.0"}]});
        assert!(at(json!({"url":"https://a.example.com"}), grpc).is_err());
        let bare = at(json!({"url":"https://a.example.com/b"}), json!({})).unwrap();
        assert_eq!((bare.url.path(), bare.version), ("/b", Version::New));
    }
}

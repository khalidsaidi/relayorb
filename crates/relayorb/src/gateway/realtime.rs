//! OpenAI's Realtime API: a WebSocket through which a client and a model talk to each other. The
//! model may answer at any moment, so the most that its next answer can cost is always held.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::{self, client::IntoClientRequest},
    Connector, MaybeTlsStream, WebSocketStream,
};

use super::{
    batches::find_caller,
    config::{Api, CacheWrites, Demand, Route, RouteSettings, Usage},
    http::{
        admit, check_unread, denial, error, internal, reject, with_request_id, with_route, Gateway,
    },
    ledger::{Admission, Caller, Claim, Finish, Grant},
    live::Live,
    media::MediaUnits,
    observe::Watch,
    provider::Estimate,
    routing::choose_by_tags,
    upstream::Charge,
};

const API: Api = Api::Realtime;
/// How browsers send a key, because they can't set headers on a WebSocket.
const KEY_PROTOCOL: &str = "openai-insecure-api-key.";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to wait for what the last answers cost after the client has left.
const LAST_ANSWERS: Duration = Duration::from_secs(10);
/// OpenAI ends a session after an hour.
const LONGEST_SESSION: Duration = Duration::from_secs(2 * 3_600);

type Provided = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Deserialize)]
pub struct Asked {
    #[serde(default)]
    model: String,
}

pub async fn connect(
    State(state): State<Arc<Gateway>>,
    Query(asked): Query<Asked>,
    mut headers: HeaderMap,
    socket: WebSocketUpgrade,
) -> Response {
    let protocols: Vec<String> = headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_owned())
        .collect();
    let key = protocols
        .iter()
        .find_map(|name| name.strip_prefix(KEY_PROTOCOL));
    if let Some(Ok(key)) = key.map(|key| HeaderValue::from_str(&format!("Bearer {key}"))) {
        headers.entry(header::AUTHORIZATION).or_insert(key);
    }
    let caller = match find_caller(&state, &headers, API).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let watch = Watch::open(state.observer.as_ref(), API, &headers);
    watch.caller(&caller);
    // A client that leaves while this runs must not leave a reservation behind.
    let starting = tokio::spawn(async move {
        let response = start(
            state,
            caller,
            &asked.model,
            &headers,
            &protocols,
            socket,
            &watch,
        )
        .await;
        let status = response.status();
        if status == StatusCode::SWITCHING_PROTOCOLS {
            watch.dismiss();
        } else {
            watch.answered(status);
        }
        response
    });
    starting.await.unwrap_or_else(|_| internal(API))
}

/// The most that one answer can cost: a full context and a full answer, of whichever kind costs
/// most.
fn bound(route: &Route) -> Result<(Demand, i64)> {
    let text = |input_tokens, output_tokens, media| Demand {
        input_tokens,
        output_tokens,
        cache: CacheWrites::Unspecified,
        web_searches: 0,
        media,
    };
    let (context, reply) = (route.context_tokens, route.max_output_tokens);
    anyhow::ensure!(
        context > 0 && reply > 0,
        "a realtime route needs context_tokens and max_output_tokens"
    );
    let price = |demand: Demand| {
        route
            .prices
            .reserve(demand)
            .context("a realtime route needs prices for text and for audio, both in and out")
    };
    let none = MediaUnits::default();
    let heard = MediaUnits {
        audio_input_tokens: context.into(),
        ..none
    };
    let seen = MediaUnits {
        image_input_tokens: context.into(),
        ..none
    };
    let said = MediaUnits {
        audio_output_tokens: reply.into(),
        ..none
    };
    // Images need a price only once one is sent, and a route without it refuses them.
    let images = route.prices.reserve(text(0, 0, seen)).unwrap_or(0);
    let input = price(text(context, 0, none))?
        .max(price(text(0, 0, heard))?)
        .max(images);
    let output = price(text(0, reply, none))?.max(price(text(0, 0, said))?);
    let all = heard.plus(said);
    Ok((text(context, reply, all), input.saturating_add(output)))
}

#[allow(clippy::too_many_lines)]
async fn start(
    state: Arc<Gateway>,
    caller: Caller,
    model: &str,
    headers: &HeaderMap,
    protocols: &[String],
    socket: WebSocketUpgrade,
    watch: &Watch,
) -> Response {
    let live = state.live();
    let refuse = |alias: Option<&str>, status, code, message: &str| {
        let named = alias.map(|alias| (alias, None));
        reject(
            &state.ledger,
            watch,
            API,
            &caller,
            named,
            status,
            (code, message),
        )
    };
    if let Err(stop) = check_unread(&state, &live, &caller, "realtime sessions") {
        return refuse(None, stop.status(), stop.code, &stop.message);
    }
    let Some(mut target) = live.config.target(&caller.app, model) else {
        let message = "This key cannot use that model or route. Name one in ?model=.";
        let asked: String = model.chars().take(200).collect();
        return refuse(Some(&asked), StatusCode::FORBIDDEN, "route_denied", message);
    };
    let tags = caller.tags.iter().cloned().collect();
    if let Err(err) = choose_by_tags(&mut target, &live.config, &caller.app.tags, &tags) {
        let status = StatusCode::FORBIDDEN;
        return refuse(None, status, "route_denied", &err.to_string());
    }
    // Trying another route isn't another request.
    let mut first_id = None;
    let mut problem = "No route there has a realtime model.".to_owned();
    let mut failed = None;
    for (alias, _) in target
        .primary
        .iter()
        .copied()
        .chain(target.fallbacks.iter().map(|alias| (*alias, 1)))
    {
        let route = match live.priced.routes.get(alias) {
            Some(Ok(route)) if route.supports(API) => route,
            Some(Err(message)) => {
                problem.clone_from(message);
                continue;
            }
            _ => continue,
        };
        let (demand, reserve) = match bound(route) {
            Ok(bound) => bound,
            Err(err) => {
                problem = format!("{err:#}");
                continue;
            }
        };
        let mut session = Session {
            state: state.clone(),
            live: live.clone(),
            caller: caller.clone(),
            headers: headers.clone(),
            alias: alias.to_owned(),
            demand,
            reserve,
            first_id: first_id.clone(),
            ready: Vec::new(),
            asked: 0,
            running: BTreeMap::new(),
            ending: None,
        };
        match session.hold().await {
            Ok(None) => {}
            Ok(Some(refused)) => return denial(watch, API, alias, refused),
            Err(_) => return internal(API),
        }
        first_id.clone_from(&session.first_id);
        let id = session.ready.last().map(|grant| grant.id.clone());
        let id = id.unwrap_or_default();
        match dial(&state, route, headers).await {
            Ok(provided) => {
                let socket = if protocols.iter().any(|name| name == "realtime") {
                    socket.protocols(["realtime"])
                } else {
                    socket
                };
                let response = socket.on_upgrade(move |client| session.run(client, provided));
                return with_route(with_request_id(response, &id), alias);
            }
            Err(refused) => {
                session.release("upstream_error");
                let (status, message) = match refused {
                    Refused::Status(status, message) => (status, message),
                    Refused::Unreachable => (
                        StatusCode::BAD_GATEWAY,
                        "RelayOrb could not complete the connection to the model provider."
                            .to_owned(),
                    ),
                };
                let response = error(API, status, "provider_error", &message);
                failed = Some(with_route(with_request_id(response, &id), alias));
            }
        }
    }
    failed.unwrap_or_else(|| {
        let status = StatusCode::BAD_REQUEST;
        refuse(Some(model), status, "unsupported_request", &problem)
    })
}

enum Refused {
    Unreachable,
    Status(StatusCode, String),
}

async fn dial(state: &Gateway, route: &Route, client: &HeaderMap) -> Result<Provided, Refused> {
    let mut url =
        reqwest::Url::parse(&route.endpoint(API, true)).map_err(|_| Refused::Unreachable)?;
    let secure = url.scheme() == "https";
    url.query_pairs_mut().append_pair("model", &route.model);
    let _ = url.set_scheme(if secure { "wss" } else { "ws" });
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| Refused::Unreachable)?;
    let headers = request.headers_mut();
    // The first version of this API still needs its header.
    if let Some(beta) = client.get("openai-beta") {
        headers.insert("openai-beta", beta.clone());
    }
    let mut own = HeaderMap::new();
    super::extras::forward_headers(&route.forward_headers, client, &mut own);
    let credentials = state.live().credentials.clone();
    credentials
        .authorize(route, &url, &[], &mut own)
        .await
        .map_err(|_| Refused::Unreachable)?;
    headers.extend(own);
    let tls = super::db::tls_config(None).map_err(|_| Refused::Unreachable)?;
    let connector = Some(Connector::Rustls(Arc::new(tls)));
    let connecting = connect_async_tls_with_config(request, None, true, connector);
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(tungstenite::Error::Http(response))) => {
            let status = response.status();
            let body = response.body().as_deref().unwrap_or_default();
            let reply: Value = serde_json::from_slice(body).unwrap_or_default();
            let message = super::provider::error_message(&reply)
                .unwrap_or("The model provider refused the session.");
            Err(Refused::Status(status, message.to_owned()))
        }
        _ => Err(Refused::Unreachable),
    }
}

struct Session {
    state: Arc<Gateway>,
    live: Arc<Live>,
    caller: Caller,
    headers: HeaderMap,
    alias: String,
    demand: Demand,
    reserve: i64,
    /// The first reservation, which stands for the whole session.
    first_id: Option<String>,
    /// Reservations for answers that haven't begun. Without one, no answer may.
    ready: Vec<Grant>,
    /// How many of them the client asked for already.
    asked: usize,
    running: BTreeMap<String, (Charge, Watch)>,
    /// Why no further answer can begin.
    ending: Option<(&'static str, String)>,
}

impl Session {
    fn route(&self) -> Option<&Route> {
        self.live.priced.routes.get(&self.alias)?.as_ref().ok()
    }

    /// Reserves one more answer, or says why that can't be.
    async fn hold(&mut self) -> Result<Option<Admission>> {
        let route = self.route().context("the route is there")?;
        let claim = Claim {
            // The session counts toward the rate limit once.
            retry_of: self.first_id.clone(),
            alias: self.alias.clone(),
            served: route.settings().into(),
            reserve: self.reserve,
            record_shortfall: self.first_id.is_none(),
            least: None,
        };
        Ok(
            match admit(&self.state.ledger, &self.caller, claim).await? {
                Admission::Accepted(grant) => {
                    self.first_id.get_or_insert_with(|| grant.id.clone());
                    self.ready.push(grant);
                    None
                }
                refused => Some(refused),
            },
        )
    }

    /// Reserves one more answer. If it can't, the session ends after those that run.
    async fn hold_or_end(&mut self) -> bool {
        let reason = match self.hold().await {
            Ok(None) => return true,
            Ok(Some(Admission::OverBudget(_, message, _) | Admission::Held(_, message))) => {
                ("over_budget", message)
            }
            Ok(Some(Admission::RateLimited(_, message))) => ("rate_limited", message),
            Ok(Some(_)) => ("invalid_api_key", "This key was revoked.".to_owned()),
            Err(_) => (
                "ledger_error",
                "RelayOrb could not complete a local accounting operation.".to_owned(),
            ),
        };
        self.ending.get_or_insert(reason);
        false
    }

    /// Gives back what wasn't needed.
    fn release(&mut self, outcome: &'static str) {
        for grant in self.ready.drain(..) {
            let _ = self.state.ledger.finish(Finish {
                id: grant.id,
                outcome,
                usage: None,
                tokens: 0,
                cost: 0,
                counts_for: Vec::new(),
            });
        }
    }

    async fn run(mut self, mut client: WebSocket, mut provided: Provided) {
        let _ = tokio::time::timeout(LONGEST_SESSION, self.relay(&mut client, &mut provided)).await;
        self.finish(&mut provided).await;
        let reason = self.ending.take();
        let _ = provided.close(None).await;
        let frame = reason.map(|(code, _)| CloseFrame {
            // The connection broke a rule of whoever runs the gateway.
            code: 1008,
            reason: code.into(),
        });
        let _ = client.send(Message::Close(frame)).await;
    }

    async fn relay(&mut self, client: &mut WebSocket, provided: &mut Provided) {
        let limits = self
            .route()
            .and_then(|route| limit_event(route.settings(), self.is_beta()));
        if let Some(limits) = limits {
            if send(provided, &limits).await.is_err() {
                return;
            }
        }
        loop {
            if let Some((code, message)) = self.ending.as_ref().filter(|_| self.running.is_empty())
            {
                let _ = tell(client, code, message, &Value::Null).await;
                return;
            }
            tokio::select! {
                message = client.recv() => {
                    let text = match message {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                        // Pings are answered below this.
                        Some(Ok(_)) => continue,
                    };
                    let Ok(event) = serde_json::from_str::<Value>(&text) else {
                        if tell(client, "invalid_json", "Expected JSON.", &Value::Null).await.is_err() {
                            return;
                        }
                        continue;
                    };
                    if self.pass_to_provider(event, client, provided).await.is_err() {
                        return;
                    }
                }
                message = provided.next() => {
                    let text = match message {
                        Some(Ok(tungstenite::Message::Text(text))) => text,
                        Some(Ok(tungstenite::Message::Close(_)) | Err(_)) | None => return,
                        Some(Ok(_)) => continue,
                    };
                    self.heed(&text, provided).await;
                    if client.send(Message::Text(text.as_str().into())).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    fn is_beta(&self) -> bool {
        let beta = self.headers.get("openai-beta");
        beta.is_some_and(|value| value.as_bytes().starts_with(b"realtime"))
    }

    /// Passes an event on, unless it could cost something that isn't reserved or priced.
    async fn pass_to_provider(
        &mut self,
        mut event: Value,
        client: &mut WebSocket,
        provided: &mut Provided,
    ) -> Result<()> {
        let id = event["event_id"].clone();
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        let Some(route) = self.route() else {
            return Ok(());
        };
        let (model, most) = (route.model.clone(), route.max_output_tokens);
        let context = route.settings().context_tokens;
        // One that has no settings has to stay without them.
        let settings = event.get_mut(match kind.as_str() {
            "session.update" | "transcription_session.update" => "session",
            _ => "response",
        });
        let checked = settings.map_or(Ok(()), |settings| check(settings, &model, most, context));
        if let Err(message) = checked {
            return tell(client, "unsupported_request", message, &id).await;
        }
        if kind == "response.create" {
            // One stays in reserve for an answer that the model begins by itself.
            if self.ready.len() <= self.asked && !self.hold_or_end().await {
                return Ok(());
            }
            self.asked += 1;
        }
        if self.ending.is_some() && kind != "response.cancel" {
            // A pause in what the user says could start an answer.
            return Ok(());
        }
        // Written anew, so that both sides read the same thing.
        send(provided, &event).await
    }

    async fn heed(&mut self, text: &str, provided: &mut Provided) {
        let Ok(event) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let response = &event["response"];
        let id = response["id"].as_str().unwrap_or_default();
        match event["type"].as_str() {
            Some("response.created") => {
                self.asked = self.asked.saturating_sub(1);
                if self.ready.is_empty() && !self.hold_or_end().await {
                    let cancel = json!({"type":"response.cancel","response_id":id});
                    let _ = send(provided, &cancel).await;
                    return;
                }
                let (Some(grant), Some(route)) = (self.ready.pop(), self.route()) else {
                    return;
                };
                let watch = Watch::open(self.state.observer.as_ref(), API, &self.headers);
                watch.caller(&self.caller);
                let observed = watch.attempt(&grant.id, &self.alias, route, self.reserve);
                let charge = Charge::new(
                    self.state.ledger.clone(),
                    grant,
                    route.clone(),
                    self.reserve,
                    self.demand,
                    observed,
                )
                .on(&self.alias, &self.state.traffic);
                self.running.insert(id.to_owned(), (charge, watch));
                if self.ready.is_empty() && !self.hold_or_end().await {
                    // The answer that runs is the last one, so a pause must not start another.
                    let _ = send(provided, &silence(self.is_beta())).await;
                }
            }
            Some("response.done") => {
                if let Some((charge, watch)) = self.running.remove(id) {
                    settle(&charge, response);
                    watch.answered(StatusCode::OK);
                }
            }
            // Perhaps the refusal of an answer that the client asked for. Its reservation is then
            // one too many, which does no harm.
            Some("error") => self.asked = self.asked.saturating_sub(1),
            _ => {}
        }
    }

    /// Stops what still runs, and settles it.
    async fn finish(&mut self, provided: &mut Provided) {
        self.release("unused");
        for id in self.running.keys() {
            let cancel = json!({"type":"response.cancel","response_id":id});
            let _ = send(provided, &cancel).await;
        }
        let rest = async {
            while !self.running.is_empty() {
                let Some(Ok(message)) = provided.next().await else {
                    break;
                };
                let tungstenite::Message::Text(text) = message else {
                    continue;
                };
                let event: Value = serde_json::from_str(&text).unwrap_or_default();
                let id = event["response"]["id"].as_str().unwrap_or_default();
                if event["type"] == "response.done" {
                    if let Some((charge, watch)) = self.running.remove(id) {
                        settle(&charge, &event["response"]);
                        watch.answered(StatusCode::OK);
                    }
                }
            }
        };
        let _ = tokio::time::timeout(LAST_ANSWERS, rest).await;
        for (charge, watch) in std::mem::take(&mut self.running).into_values() {
            let _ = charge.settle("interrupted", None, Estimate::all(self.demand));
            watch.answered(StatusCode::OK);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The client may have left before the session began.
        self.release("unused");
    }
}

fn settle(charge: &Charge, response: &Value) {
    let outcome = match response["status"].as_str() {
        Some("failed") => "provider_error",
        Some("cancelled") => "interrupted",
        _ => "completed",
    };
    let has_cache_price = charge.route.prices.cache_read_micros_per_million.is_some();
    let usage = usage(&response["usage"], has_cache_price);
    if usage.is_none() && outcome == "provider_error" {
        let _ = charge.not_charged(outcome);
        return;
    }
    let _ = charge.settle(outcome, usage, Estimate::all(charge.demand));
}

/// Reads what an answer used. A route has one price for what comes from the cache, be it text or
/// audio; without it, cached audio costs as much as other audio. Cached images always do.
fn usage(usage: &Value, has_cache_price: bool) -> Option<Usage> {
    let (input, output) = (
        &usage["input_token_details"],
        &usage["output_token_details"],
    );
    let cached = &input["cached_tokens_details"];
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    let heard = count(&input["audio_tokens"]);
    let seen = count(&input["image_tokens"]);
    let said = count(&output["audio_tokens"]);
    let read_audio = if has_cache_price {
        count(&cached["audio_tokens"]).min(heard)
    } else {
        0
    };
    // What isn't audio or an image is text.
    let text = usage["input_tokens"].as_u64()?.saturating_sub(heard + seen);
    let read = count(&cached["text_tokens"]).min(text);
    Some(Usage {
        input: text - read,
        cache_read: read + read_audio,
        output: usage["output_tokens"].as_u64()?.saturating_sub(said),
        media: MediaUnits {
            image_input_tokens: seen,
            audio_input_tokens: heard - read_audio,
            audio_output_tokens: said,
            ..MediaUnits::default()
        },
        ..Usage::default()
    })
}

/// Checks the settings of a session or an answer, and keeps them within the route's limits.
fn check(
    settings: &mut Value,
    model: &str,
    most: u32,
    context: Option<u32>,
) -> Result<(), &'static str> {
    if !settings.is_object() {
        return Ok(());
    }
    if settings["type"] == "transcription"
        || !settings["input_audio_transcription"].is_null()
        || !settings["audio"]["input"]["transcription"].is_null()
    {
        return Err(
            "The transcription of what the user says runs another model, which this gateway \
             can't price here. Leave it out, and send the audio to /v1/audio/transcriptions.",
        );
    }
    if !settings["prompt"].is_null() {
        return Err("Stored prompts can change settings that this gateway can't see.");
    }
    if let Some(context) = context {
        // Shortening a conversation leaves the instructions and tools whole. A token has at least
        // one byte.
        if settings.to_string().len() as u64 > instructions_share(context) {
            return Err(
                "The instructions and tools are too long for the context_tokens of this route.",
            );
        }
        if !settings["truncation"].is_null() {
            settings["truncation"] = truncation(context);
        }
    }
    if !settings["model"].is_null() {
        settings["model"] = json!(model);
    }
    for field in ["max_output_tokens", "max_response_output_tokens"] {
        let limit = &settings[field];
        if !limit.is_null() && limit.as_u64().is_none_or(|limit| limit > most.into()) {
            settings[field] = json!(most);
        }
    }
    Ok(())
}

/// How much of a route's own context limit is for instructions and tools.
fn instructions_share(context: u32) -> u64 {
    u64::from(context) / 4
}

/// Makes OpenAI drop the oldest messages beyond the rest of the limit.
fn truncation(context: u32) -> Value {
    json!({"type":"retention_ratio","retention_ratio":0.8,
        "token_limits":{"post_instructions":u64::from(context) - instructions_share(context)}})
}

/// Tells the provider the limits that this route has of its own, because the model's may be
/// higher. The first version of the API has another name for one, and lacks the other.
fn limit_event(route: &RouteSettings, is_beta: bool) -> Option<Value> {
    let (most, context) = (route.max_output_tokens, route.context_tokens);
    let mut session = json!({});
    if let Some(most) = most {
        let name = if is_beta {
            "max_response_output_tokens"
        } else {
            "max_output_tokens"
        };
        session[name] = json!(most);
    }
    if let Some(context) = context.filter(|_| !is_beta) {
        session["truncation"] = truncation(context);
    }
    if session.as_object().is_some_and(serde_json::Map::is_empty) {
        return None;
    }
    if !is_beta {
        session["type"] = json!("realtime");
    }
    Some(json!({"type":"session.update","session":session}))
}

/// Stops the model from answering by itself when the user pauses.
fn silence(is_beta: bool) -> Value {
    let session = if is_beta {
        json!({"turn_detection":null})
    } else {
        json!({"type":"realtime","audio":{"input":{"turn_detection":null}}})
    };
    json!({"type":"session.update","session":session})
}

async fn send(provided: &mut Provided, event: &Value) -> Result<()> {
    let text = tungstenite::Message::text(event.to_string());
    Ok(provided.send(text).await?)
}

/// Sends an error of the gateway's own, in the form of OpenAI's.
async fn tell(client: &mut WebSocket, code: &str, message: &str, event: &Value) -> Result<()> {
    let id = uuid::Uuid::now_v7().simple();
    let event = json!({"type":"error","event_id":format!("event_{id}"),"error":{
        "type":"invalid_request_error","code":code,"message":message,"param":null,
        "event_id":event}});
    let text = Message::Text(event.to_string().into());
    Ok(client.send(text).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_is_split_by_kind_and_cache() {
        let reported = json!({"total_tokens":253,"input_tokens":132,"output_tokens":121,
            "input_token_details":{"text_tokens":119,"audio_tokens":13,"cached_tokens":64,
                "cached_tokens_details":{"text_tokens":60,"audio_tokens":4}},
            "output_token_details":{"text_tokens":30,"audio_tokens":91}});
        for (has_cache_price, read, heard) in [(true, 64, 9), (false, 60, 13)] {
            let found = usage(&reported, has_cache_price).unwrap();
            assert_eq!(
                (found.input, found.cache_read, found.output),
                (59, read, 30)
            );
            let media = found.media;
            assert_eq!(
                (media.audio_input_tokens, media.audio_output_tokens),
                (heard, 91)
            );
        }
        assert!(usage(&Value::Null, true).is_none());
    }

    #[test]
    fn settings_stay_within_the_route() {
        let mut fine = json!({"model":"dear","max_output_tokens":"inf","instructions":"Hi"});
        check(&mut fine, "cheap", 100, None).unwrap();
        assert_eq!(
            fine,
            json!({"model":"cheap","max_output_tokens":100,"instructions":"Hi"})
        );
        for mut wrong in [
            json!({"audio":{"input":{"transcription":{"model":"whisper-1"}}}}),
            json!({"input_audio_transcription":{"model":"whisper-1"}}),
            json!({"type":"transcription"}),
            json!({"prompt":{"id":"p"}}),
        ] {
            assert!(check(&mut wrong, "cheap", 100, None).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_shorter_context_is_kept() {
        let mut off = json!({"truncation":"disabled"});
        check(&mut off, "m", 100, Some(8_000)).unwrap();
        assert_eq!(
            off["truncation"]["token_limits"]["post_instructions"],
            6_000
        );
        let mut long = json!({"instructions":"a".repeat(2_000)});
        assert!(check(&mut long, "m", 100, Some(8_000)).is_err());
        assert!(check(&mut long, "m", 100, None).is_ok());
    }
}

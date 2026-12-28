//! Lets clients of Anthropic's Messages API and OpenAI's Responses API use a model whose provider
//! has neither. A request becomes a chat completion, which every route takes, and the answer goes
//! back in the format that the client asked in. OpenAI's own models can't reason and use tools in
//! chat completions, so there the chat completion becomes a response in turn.

mod bridge;
mod chat;
pub mod completions;
mod gemini;
mod messages;
mod responses;

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    config::{Api, CacheWrites, Provider, Route, RouteSettings, Usage, Wire},
    extras,
    platforms::Platform,
    provider::{self, Request, Step},
};

pub use bridge::tools_conflict;
pub use gemini::count_tokens as count_gemini_tokens;
pub use messages::count_tokens;

/// Whether a route can answer this API only by way of chat completions.
pub fn needed(api: Api, route: &RouteSettings) -> bool {
    match api {
        Api::Messages | Api::Responses => !route.supports(api),
        Api::Completions | Api::Gemini => true,
        _ => false,
    }
}

/// Whether chat completions for this route can go through OpenAI's own Responses API.
pub fn is_openai(route: &RouteSettings) -> bool {
    match route.provider {
        Provider::Openai => route.first_party(),
        Provider::Azure => {
            // Azure also hosts others' models, and not all of them have the Responses API.
            let model = route.price_as.as_deref().unwrap_or(&route.model);
            let model = model.to_ascii_lowercase();
            let parts: Vec<&str> = model.split(|c: char| !c.is_ascii_alphanumeric()).collect();
            // Short names are other words too, as in `voice-command`.
            let is_command = parts
                .windows(2)
                .any(|pair| pair[0] == "command" && ["a", "r", "r7b", "light"].contains(&pair[1]));
            !is_command
                && !parts.iter().any(|part| {
                    ["glm", "mai", "phi"].contains(part)
                        || ["phi3", "phi4", "glm4", "glm5"].contains(part)
                        || OTHERS_ON_AZURE.iter().any(|name| part.starts_with(name))
                })
        }
        _ => false,
    }
}

const OTHERS_ON_AZURE: [&str; 13] = [
    "claude",
    "codestral",
    "cohere",
    "deepseek",
    "gemma",
    "grok",
    "jamba",
    "kimi",
    "llama",
    "ministral",
    "mistral",
    "mixtral",
    "qwen",
];

/// Whether OpenAI may be what answers, also from behind a proxy. Only its own words in a refusal
/// tell.
pub fn may_be_openai(route: &RouteSettings) -> bool {
    is_openai(route) || route.provider == Provider::Openai
}

/// What to remember a refusal of tools by, if the request could go another way. Some models refuse
/// tools only with some efforts.
pub fn bridge_key(api: Api, body: &Value, route: &RouteSettings) -> Option<String> {
    let has_tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let can = match api {
        Api::Chat => bridge::can_bridge(body),
        // For OpenAI itself these go to the Responses API anyway.
        Api::Messages | Api::Gemini => needed(api, route) && !is_openai(route),
        _ => false,
    };
    if !has_tools || !can || !may_be_openai(route) {
        return None;
    }
    let efforts = [
        &body["reasoning_effort"],
        &body["output_config"]["effort"],
        &body["thinking"]["type"],
        &body["generationConfig"]["thinkingConfig"],
    ];
    let mut key = format!("{} {}", route.openai_root(), route.model);
    for effort in efforts.into_iter().filter(|effort| !effort.is_null()) {
        key += &format!(" {effort}");
    }
    Some(key)
}

/// Whether a chat completion asks for a search that OpenAI has only in the Responses API.
pub fn searches(body: &Value, route: &Route) -> bool {
    body["web_search_options"].is_object()
        && is_openai(route)
        && route.allows_web_search()
        && bridge::can_bridge(body)
}

/// The sampling settings that OpenAI's reasoning models may refuse.
pub const SAMPLING: [&str; 2] = ["temperature", "top_p"];

/// Settings that only steer the choice of words or its speed, or tell more about it. They are left
/// out for models without them.
pub const HARMLESS: [&str; 10] = [
    "logprobs",
    "top_logprobs",
    "prediction",
    "temperature",
    "top_p",
    "top_k",
    "seed",
    "logit_bias",
    "presence_penalty",
    "frequency_penalty",
];

/// The settings in a client's request that aren't in the one for the provider.
pub fn left_out(asked: &Value, sent: &Value) -> Option<String> {
    let missing =
        |field: &&str| !asked[*field].is_null() && asked[*field] != false && sent[*field].is_null();
    let mut fields: Vec<&str> = HARMLESS.into_iter().filter(missing).collect();
    // The project's own tier isn't used either, but nobody asks for `auto` to get one.
    let tier = asked["service_tier"].as_str();
    if tier.is_some_and(|tier| !["auto", "default"].contains(&tier))
        && asked["service_tier"] != sent["service_tier"]
    {
        fields.push("service_tier");
    }
    (!fields.is_empty()).then(|| fields.join(", "))
}

/// What to remember a refusal of a setting by. Some models take them only with some
/// efforts.
pub fn setting_key(body: &Value, route: &RouteSettings, field: &str) -> String {
    let effort = body["reasoning_effort"].as_str().unwrap_or_default();
    format!("{} {} {effort} {field}", route.openai_root(), route.model)
}

/// Which harmless setting OpenAI refused, if that is what this reply says.
pub fn unwanted_setting(reply: &Value, route: &RouteSettings) -> Option<&'static str> {
    let error = &reply["error"];
    let refused = ["unsupported_value", "unsupported_parameter"].map(Value::from);
    let says_so = may_be_openai(route) || route.platform() == Some(Platform::Replicate);
    if !says_so || !refused.contains(&error["code"]) {
        return None;
    }
    HARMLESS.into_iter().find(|field| error["param"] == **field)
}

/// Prepares a chat completion that the provider will see as a response.
pub fn prepare_bridged(api: Api, body: Value, route: &Route) -> Result<Request> {
    if api != Api::Chat {
        return prepare_for(api, &body, route, true);
    }
    let mut translation = Translation::new(Api::Chat, route);
    translation.sent = Api::Responses;
    bridge::prepare(body, route, translation)
}

pub fn prepare(api: Api, body: &Value, route: &Route) -> Result<Request> {
    prepare_for(api, body, route, is_openai(route))
}

fn prepare_for(api: Api, body: &Value, route: &Route, by_responses: bool) -> Result<Request> {
    ensure!(
        body[provider::COMPACT].is_null() && body["compaction"].is_null(),
        "this route's model can't compact a conversation. Use a model of OpenAI's for \
         /v1/responses/compact, and a Claude model for compaction in messages"
    );
    let (mut chat, mut translation) = match api {
        Api::Completions => {
            let mut chat = completions::to_chat(body, route)?;
            extras::apply_defaults(Api::Chat, &mut chat, route);
            let mut request = provider::prepare_for(Api::Chat, chat, route)?;
            let mut translation = Translation::new(api, route);
            translation.stops = completions::stops(body, route);
            request.translation = Some(translation);
            return Ok(request);
        }
        Api::Messages => messages::to_chat(body, route)?,
        Api::Gemini => gemini::to_chat(body, route)?,
        _ => responses::to_chat(body, route)?,
    };
    let (asked, field) = match api {
        Api::Messages => (body["max_tokens"].clone(), "max_tokens"),
        Api::Gemini => {
            let fields = chat.as_object_mut();
            let asked = fields.and_then(|fields| fields.remove("max_completion_tokens"));
            (asked.unwrap_or_default(), "maxOutputTokens")
        }
        _ => (body["max_output_tokens"].clone(), "max_output_tokens"),
    };
    // Agents ask for their model's full limit, which can be more than this one has left.
    let most = provider::default_output(&chat, route);
    match asked {
        Value::Null if api == Api::Messages => anyhow::bail!("max_tokens is required"),
        Value::Null => {}
        asked => {
            let asked = asked
                .as_u64()
                .filter(|tokens| *tokens > 0)
                .with_context(|| format!("invalid {field}"))?;
            chat["max_completion_tokens"] = json!(asked.min(most.into()));
        }
    }
    extras::apply_defaults(Api::Chat, &mut chat, route);
    let stream = chat["stream"] == true;
    if stream {
        chat["stream_options"] = json!({"include_usage":true});
    }
    if by_responses {
        translation.sent = Api::Responses;
        return bridge::prepare(chat, route, translation);
    }
    let mut request = provider::prepare_for(Api::Chat, chat, route)?;
    // OpenAI caches prompts by itself. Clients that count on it name a key.
    if body["prompt_cache_key"].is_string()
        && route.provider == Provider::Anthropic
        && route.first_party()
        && route.prices.cache_read_micros_per_million.is_some()
        && route.prices.cache_write_micros_per_million.is_some()
    {
        request.body["cache_control"] = json!({"type":"ephemeral"});
        request.demand.cache = CacheWrites::FiveMinutes;
    }
    request.translation = Some(translation);
    Ok(request)
}

/// Removes the reasoning of other models, which only this gateway can read, from a request to an
/// API that takes one as it is.
pub fn remove_sealed(body: &mut Value) {
    let ours = |item: &Value| {
        ["signature", "encrypted_content"]
            .iter()
            .any(|field| Sealed::is_in(&item[*field]))
    };
    if let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) {
        items.retain(|item| !ours(item));
    }
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        messages.retain_mut(|message| {
            let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = blocks.len();
            blocks.retain(|block| !ours(block));
            before == blocks.len() || !blocks.is_empty()
        });
    }
}

/// What a model thought, in the field where clients keep Claude's signature or OpenAI's encrypted
/// reasoning. Some models refuse a conversation in which their own is missing.
#[derive(Default, Deserialize, Serialize)]
struct Sealed {
    model: String,
    /// Where in a chat message the provider keeps it.
    field: String,
    text: String,
    /// Gemini's own signature of its first tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought: Option<String>,
    /// OpenAI's own reasoning, which it encrypted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    items: Vec<Value>,
}

/// The model that reasoning belongs to.
fn model_name(route: &RouteSettings) -> String {
    format!("{}/{}", route.provider.name(), route.model)
}

impl Sealed {
    const MARK: &str = "relayorb.";

    fn is_in(value: &Value) -> bool {
        value
            .as_str()
            .is_some_and(|text| text.starts_with(Self::MARK))
    }

    fn close(&self) -> String {
        let text = serde_json::to_vec(self).unwrap_or_default();
        format!("{}{}", Self::MARK, URL_SAFE_NO_PAD.encode(text))
    }

    /// Reads what this model thought earlier, and nothing of another model.
    fn open(value: &Value, model: &str) -> Option<Self> {
        let text = value.as_str()?.strip_prefix(Self::MARK)?;
        let sealed: Self = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(text).ok()?).ok()?;
        let is_known = ["", "reasoning", "reasoning_content"].contains(&&*sealed.field);
        (sealed.model == model && is_known).then_some(sealed)
    }
}

/// A tool as the client knows it. Chat completions have only functions with short names.
#[derive(Clone)]
struct Tool {
    name: String,
    namespace: Option<String>,
    /// Takes plain text, which travels as the only field of a function.
    custom: bool,
}

/// How much of a model's reasoning the client wants.
#[derive(Clone, Copy, PartialEq)]
enum Reasoning {
    Unwanted,
    Sealed,
    Shown,
}

/// What it takes to turn a chat completion into the answer to the original request.
#[derive(Clone)]
pub struct Translation {
    /// What the client speaks.
    api: Api,
    /// What the provider speaks.
    pub sent: Api,
    model: String,
    owner: String,
    /// By the names that the provider sees.
    tools: BTreeMap<String, Tool>,
    /// Where the answer is cut.
    stops: Vec<String>,
    one_call: bool,
    reasoning: Reasoning,
}

impl Translation {
    fn new(api: Api, route: &Route) -> Self {
        Self {
            api,
            sent: Api::Chat,
            model: route.model.clone(),
            owner: model_name(route),
            tools: BTreeMap::new(),
            stops: Vec::new(),
            one_call: false,
            reasoning: Reasoning::Unwanted,
        }
    }

    fn tool(&self, name: &str) -> Tool {
        self.tools.get(name).cloned().unwrap_or_else(|| Tool {
            name: name.to_owned(),
            namespace: None,
            custom: false,
        })
    }

    /// Whether the provider's reasoning goes to the client, to come back with the next request.
    fn keeps_reasoning(&self) -> bool {
        self.reasoning != Reasoning::Unwanted
    }

    /// Translates a complete answer.
    pub fn whole(&self, reply: &Value, usage: Option<Usage>) -> Option<Value> {
        let bridged;
        let completion = if self.sent == Api::Responses {
            bridged = bridge::completion(reply, usage, self.keeps_reasoning())?;
            &bridged
        } else {
            reply
        };
        match self.api {
            Api::Chat => return Some(completion.clone()),
            Api::Completions => {
                let mut answer = completions::from_chat(completion)?;
                completions::Stops::new(&self.stops).cut(&mut answer, true);
                return Some(answer);
            }
            _ => {}
        }
        let choice = completion["choices"].get(0)?;
        let mut message = choice["message"].clone();
        // Only calls in a stream say which one they are, and not all providers give IDs.
        let calls = message["tool_calls"].as_array_mut();
        for (index, call) in calls.into_iter().flatten().enumerate() {
            call["index"] = json!(index);
        }
        let mut answer = Answer::new(self.clone());
        let chunk = json!({"model":completion["model"],"choices":[
            {"delta":message,"finish_reason":choice["finish_reason"]}]});
        answer.read(&chunk);
        answer.finish(usage);
        Some(answer.writer.whole(&answer.blocks, &answer.end, usage))
    }

    /// The message of a provider's error, in words that make the client shorten its prompt.
    pub fn too_long(&self, message: &str) -> String {
        const KNOWN: &str = "prompt is too long";
        if self.api != Api::Messages || message.contains(KNOWN) {
            message.to_owned()
        } else {
            format!("{KNOWN}: {message}")
        }
    }
}

/// The name that belongs to an event of either API.
pub fn event_name(data: &str) -> String {
    #[derive(Deserialize)]
    struct Event {
        r#type: String,
    }
    serde_json::from_str(data).map_or_else(|_| "error".to_owned(), |event: Event| event.r#type)
}

/// A part of an answer.
enum Block {
    Reasoning { text: String, sealed: String },
    Text(String),
    Call(Call),
}

struct Call {
    index: Option<u64>,
    /// The provider's name for it. Some send none.
    sent_id: String,
    id: String,
    tool: Tool,
    arguments: String,
}

impl Call {
    /// The arguments as an object. A model can write anything.
    fn input(&self) -> Value {
        arguments_object(&self.arguments)
    }

    /// The text for a tool that takes plain text.
    fn text(&self) -> String {
        match &self.input()[chat::TEXT_FIELD] {
            Value::String(text) => text.clone(),
            _ => self.arguments.clone(),
        }
    }
}

/// Tool arguments as an object, with what isn't one kept in a field that says so.
fn arguments_object(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(arguments)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"INVALID_JSON":arguments}))
}

/// Why an answer ended.
#[derive(Clone, PartialEq)]
enum End {
    Turn,
    Tools,
    Length,
    Refusal,
    Stop(String),
}

/// Writes the parts of an answer in a client's format.
trait Writer: Send + Sync {
    fn start(&mut self, model: &str) -> Vec<Value>;
    fn open(&mut self, index: usize, block: &Block) -> Vec<Value>;
    fn delta(&mut self, index: usize, block: &Block, more: &str) -> Vec<Value>;
    fn close(&mut self, index: usize, block: &Block) -> Vec<Value>;
    fn finish(&mut self, blocks: &[Block], end: &End, usage: Option<Usage>) -> Vec<Value>;
    fn fail(&mut self, blocks: &[Block], message: &str, too_long: bool) -> Value;
    fn whole(&self, blocks: &[Block], end: &End, usage: Option<Usage>) -> Value;
}

/// Translates a stream from the provider's format to the client's.
pub struct Reply {
    bridge: Option<bridge::Reader>,
    /// Unset for clients of chat completions and of text completions.
    answer: Option<Answer>,
    text: Option<completions::Stops>,
    include_usage: bool,
}

impl Reply {
    pub fn new(translation: &Translation, include_usage: bool) -> Self {
        Self {
            bridge: (translation.sent == Api::Responses)
                .then(|| bridge::Reader::new(translation.keeps_reasoning())),
            answer: (!matches!(translation.api, Api::Chat | Api::Completions))
                .then(|| Answer::new(translation.clone())),
            text: (translation.api == Api::Completions)
                .then(|| completions::Stops::new(&translation.stops)),
            include_usage,
        }
    }

    pub fn step(&mut self, step: Step, usage: Option<Usage>) -> Step {
        let (events, is_last) = match step {
            Step::Data(events) => (events, false),
            Step::Done(events) => (events, true),
            Step::UpstreamError(data) => {
                let event: Value = serde_json::from_str(&data).unwrap_or_default();
                let error = if event["response"]["error"].is_object() {
                    &event["response"]
                } else {
                    &event
                };
                let message = provider::error_message(error)
                    .unwrap_or("The model provider returned an error.");
                return Step::UpstreamError(self.fail(message, provider::prompt_too_long(error)));
            }
        };
        let mut chunks: Vec<Value> = Vec::new();
        // The last event of a chat completion is only a marker.
        for event in events
            .iter()
            .filter_map(|data| serde_json::from_str(data).ok())
        {
            match &mut self.bridge {
                Some(bridge) => chunks.extend(bridge.read(&event)),
                None => chunks.push(event),
            }
        }
        let events = match (&mut self.answer, &self.bridge) {
            (Some(answer), _) => {
                chunks.iter().for_each(|chunk| answer.read(chunk));
                if is_last {
                    answer.finish(usage);
                }
                std::mem::take(&mut answer.events)
            }
            (None, bridge) => {
                if let (true, Some(bridge)) = (is_last && self.include_usage, bridge) {
                    chunks.extend(usage.map(|usage| bridge.usage(usage)));
                }
                if let Some(stops) = &mut self.text {
                    chunks = chunks.iter().filter_map(completions::from_chat).collect();
                    chunks.retain_mut(|chunk| stops.cut(chunk, false));
                }
                let done = is_last.then(|| "[DONE]".to_owned());
                chunks.iter().map(Value::to_string).chain(done).collect()
            }
        };
        if is_last {
            Step::Done(events)
        } else {
            Step::Data(events)
        }
    }

    /// The event that ends an answer which can't be completed.
    pub fn fail(&mut self, message: &str, too_long: bool) -> String {
        match &mut self.answer {
            Some(answer) => answer.fail(message, too_long),
            None => {
                let code = if too_long {
                    "context_length_exceeded"
                } else {
                    "provider_error"
                };
                json!({"error":{"code":code,"type":code,"message":message}}).to_string()
            }
        }
    }
}

/// An answer in the making. Clients expect one block at a time, so what arrives for a later tool
/// call waits until the one before is complete.
struct Answer {
    translation: Translation,
    writer: Box<dyn Writer>,
    blocks: Vec<Block>,
    is_open: bool,
    started: bool,
    waiting: Vec<Call>,
    calls: usize,
    /// Text that could be the start of a stop sequence, or is blank so far.
    held: String,
    end: End,
    sealed: Sealed,
    events: Vec<String>,
}

impl Answer {
    fn new(translation: Translation) -> Self {
        let writer: Box<dyn Writer> = match translation.api {
            Api::Messages => Box::new(messages::Writer::new(&translation)),
            Api::Gemini => Box::new(gemini::Writer::new(&translation)),
            _ => Box::new(responses::Writer::new(&translation)),
        };
        Self {
            sealed: Sealed::default(),
            translation,
            writer,
            blocks: Vec::new(),
            is_open: false,
            started: false,
            waiting: Vec::new(),
            calls: 0,
            held: String::new(),
            end: End::Turn,
            events: Vec::new(),
        }
    }

    /// The event that ends an answer which can't be completed.
    fn fail(&mut self, message: &str, too_long: bool) -> String {
        let message = if too_long {
            self.translation.too_long(message)
        } else {
            message.to_owned()
        };
        self.writer
            .fail(&self.blocks, &message, too_long)
            .to_string()
    }

    fn emit(&mut self, events: Vec<Value>) {
        self.events
            .extend(events.iter().map(serde_json::Value::to_string));
    }

    fn start(&mut self, model: &Value) {
        if !self.started {
            self.started = true;
            let model = model.as_str().unwrap_or(&self.translation.model).to_owned();
            let events = self.writer.start(&model);
            self.emit(events);
        }
    }

    fn read(&mut self, chunk: &Value) {
        self.start(&chunk["model"]);
        let Some(choice) = chunk["choices"].get(0) else {
            return;
        };
        let delta = &choice["delta"];
        for field in ["reasoning_content", "reasoning"] {
            if let Some(text) = delta[field].as_str().filter(|text| !text.is_empty()) {
                self.reasoning(field, text);
                break;
            }
        }
        if self.translation.sent == Api::Responses {
            for item in delta["reasoning_details"].as_array().into_iter().flatten() {
                self.open_reasoning();
                self.sealed.items.push(item.clone());
            }
        }
        match &delta["content"] {
            Value::String(text) => self.text(text),
            // Mistral's reasoning models send parts.
            Value::Array(parts) => {
                for part in parts {
                    self.text(part["text"].as_str().unwrap_or_default());
                }
            }
            _ => {}
        }
        if let Some(refusal) = delta["refusal"].as_str().filter(|text| !text.is_empty()) {
            self.text(refusal);
            self.end = End::Refusal;
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            self.call(call);
        }
        if self.end == End::Turn {
            self.end = match choice["finish_reason"].as_str() {
                Some("length") => End::Length,
                Some("content_filter") => End::Refusal,
                _ => End::Turn,
            };
        }
    }

    fn open(&mut self, block: Block) {
        self.close();
        let events = self.writer.open(self.blocks.len(), &block);
        self.blocks.push(block);
        self.is_open = true;
        self.emit(events);
    }

    fn close(&mut self) {
        if !std::mem::take(&mut self.is_open) {
            return;
        }
        if let Some(Block::Reasoning { sealed, .. }) = self.blocks.last_mut() {
            *sealed = self.sealed.close();
        }
        if let Some(block) = self.blocks.last() {
            let events = self.writer.close(self.blocks.len() - 1, block);
            self.emit(events);
        }
    }

    /// Adds to the open block.
    fn add(&mut self, more: &str) {
        let index = self.blocks.len().saturating_sub(1);
        let Some(block) = self.blocks.last_mut() else {
            return;
        };
        match block {
            Block::Text(text) | Block::Reasoning { text, .. } => text.push_str(more),
            Block::Call(call) => call.arguments.push_str(more),
        }
        let events = self.writer.delta(index, block, more);
        self.emit(events);
    }

    fn open_block(&self) -> Option<&Block> {
        self.blocks.last().filter(|_| self.is_open)
    }

    fn open_reasoning(&mut self) {
        if matches!(self.open_block(), Some(Block::Reasoning { .. })) {
            return;
        }
        self.finish_calls();
        self.flush_text();
        self.open(Block::Reasoning {
            text: String::new(),
            sealed: String::new(),
        });
        self.sealed = Sealed {
            model: self.translation.owner.clone(),
            ..Sealed::default()
        };
    }

    fn reasoning(&mut self, field: &str, text: &str) {
        if self.translation.reasoning == Reasoning::Unwanted || self.calls > 0 {
            return;
        }
        self.open_reasoning();
        field.clone_into(&mut self.sealed.field);
        self.sealed.text.push_str(text);
        if self.translation.reasoning == Reasoning::Shown {
            self.add(text);
        }
    }

    fn text(&mut self, text: &str) {
        if text.is_empty() || matches!(self.end, End::Stop(_)) {
            return;
        }
        self.held.push_str(text);
        let stops = &self.translation.stops;
        let met = stops
            .iter()
            .filter_map(|stop| Some((self.held.find(stop)?, stop)))
            .min_by_key(|(at, _)| *at);
        let ready = if let Some((at, stop)) = met {
            self.end = End::Stop(stop.clone());
            at
        } else {
            let partial = |at: &usize| stops.iter().any(|stop| stop.starts_with(&self.held[*at..]));
            self.held
                .char_indices()
                .map(|(at, _)| at)
                .find(partial)
                .unwrap_or(self.held.len())
        };
        let rest = self.held.split_off(ready);
        let ready = std::mem::replace(&mut self.held, rest);
        if matches!(self.end, End::Stop(_)) {
            self.held.clear();
        }
        self.write(ready);
    }

    fn write(&mut self, text: String) {
        if self.calls > 0 && !text.trim().is_empty() {
            // Rare, and only complete calls can come before it.
            self.finish_calls();
        }
        if matches!(self.open_block(), Some(Block::Text(_))) {
            if !text.is_empty() {
                self.add(&text);
            }
        } else if text.trim().is_empty() {
            // Claude refuses a conversation with a blank block.
            if !matches!(self.end, End::Stop(_)) {
                self.held.insert_str(0, &text);
            }
        } else {
            self.open(Block::Text(String::new()));
            self.add(&text);
        }
    }

    /// Writes held text that turned out to be only text.
    fn flush_text(&mut self) {
        let held = std::mem::take(&mut self.held);
        if !held.is_empty() {
            self.write(held);
            self.held.clear();
        }
    }

    fn call(&mut self, delta: &Value) {
        if matches!(self.end, End::Stop(_)) {
            return;
        }
        let function = &delta["function"];
        let (index, id) = (delta["index"].as_u64(), delta["id"].as_str().unwrap_or(""));
        let arguments = match &function["arguments"] {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            // Some local servers send the object itself.
            object => object.to_string(),
        };
        let same = |call: &Call| {
            if id.is_empty() || call.sent_id.is_empty() {
                index.is_none() || call.index == index
            } else {
                call.sent_id == id
            }
        };
        if let Some(call) = self.waiting.last_mut().filter(|call| same(call)) {
            call.arguments.push_str(&arguments);
            return;
        }
        if let Some(Block::Call(call)) = self.open_block() {
            if same(call) {
                if !arguments.is_empty() {
                    self.add(&arguments);
                }
                return;
            }
        }
        if let Some(call) = self.waiting.iter_mut().find(|call| same(call)) {
            call.arguments.push_str(&arguments);
            return;
        }
        let Some(name) = function["name"].as_str().filter(|name| !name.is_empty()) else {
            return;
        };
        self.calls += 1;
        if self.calls > 1 && self.translation.one_call {
            // The client can take only one, and this provider may not know that.
            self.calls -= 1;
            return;
        }
        self.flush_text();
        if self.calls == 1 {
            self.sign(&delta["extra_content"]["google"]["thought_signature"]);
        }
        let call = Call {
            index,
            sent_id: id.to_owned(),
            id: call_id(id),
            tool: self.translation.tool(name),
            arguments,
        };
        let is_busy = matches!(self.open_block(),
            Some(Block::Call(open)) if serde_json::from_str::<Value>(&open.arguments).is_err());
        if is_busy || !self.waiting.is_empty() {
            self.waiting.push(call);
        } else {
            self.open_call(call);
        }
    }

    /// Keeps Gemini's signature of a tool call, which it wants back.
    fn sign(&mut self, thought: &Value) {
        let Some(thought) = thought.as_str() else {
            return;
        };
        if self.translation.reasoning == Reasoning::Unwanted {
            return;
        }
        self.open_reasoning();
        self.sealed.thought = Some(thought.to_owned());
    }

    fn open_call(&mut self, mut call: Call) {
        let arguments = std::mem::take(&mut call.arguments);
        self.open(Block::Call(call));
        if !arguments.is_empty() {
            self.add(&arguments);
        }
    }

    fn finish_calls(&mut self) {
        for call in std::mem::take(&mut self.waiting) {
            self.open_call(call);
        }
    }

    fn finish(&mut self, usage: Option<Usage>) {
        self.start(&Value::Null);
        self.finish_calls();
        self.flush_text();
        self.close();
        if self.end == End::Turn && self.calls > 0 {
            self.end = End::Tools;
        }
        let events = self.writer.finish(&self.blocks, &self.end, usage);
        self.emit(events);
    }
}

/// An ID that both APIs accept.
fn call_id(id: &str) -> String {
    if id.is_empty() {
        return new_id("call");
    }
    id.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

fn new_id(kind: &str) -> String {
    format!("{kind}_{}", uuid::Uuid::new_v4().simple())
}

/// Whether this is a Claude model from before `effort`.
fn knows_only_budgets(model: &str) -> bool {
    let names = [
        "claude-3",
        "haiku-4",
        "sonnet-4-5",
        "opus-4-1",
        "opus-4-2025",
    ];
    names.iter().any(|name| model.contains(name))
}

/// Whether a Claude model thinks within a budget of tokens, and knows no `effort`.
pub fn claude_takes_budgets(route: &Route) -> bool {
    let model = route.price_as.as_deref().unwrap_or(&route.model);
    let model = model.to_ascii_lowercase();
    // Sonnet 3.7 was the first that thinks.
    knows_only_budgets(&model) && (!model.contains("claude-3") || model.contains("3-7"))
}

/// Whether a Claude model can decide for itself how much to think.
pub fn claude_decides(route: &Route) -> bool {
    let model = route.price_as.as_deref().unwrap_or(&route.model);
    let model = model.to_ascii_lowercase();
    !knows_only_budgets(&model) && !model.contains("opus-4-5")
}

/// The `reasoning_effort` that a model takes, as close as possible to the wanted one. Most
/// providers refuse a level they don't know, and some the field itself.
pub fn effort(route: &Route, wanted: Option<&str>) -> Option<&'static str> {
    let model = route
        .price_as
        .as_deref()
        .unwrap_or(&route.model)
        .to_ascii_lowercase();
    let low_to_high = match wanted {
        None | Some("none") => None,
        Some("minimal" | "low") => Some("low"),
        Some("medium") => Some("medium"),
        Some(_) => Some("high"),
    };
    let is_high = matches!(wanted, Some("xhigh" | "max"));
    if route.wire() == Wire::Anthropic {
        let has_no_xhigh = ["opus-4-5", "opus-4-6", "sonnet-4-6"];
        return if knows_only_budgets(&model) {
            None
        } else if is_high && !has_no_xhigh.iter().any(|name| model.contains(name)) {
            Some(if wanted == Some("max") {
                "max"
            } else {
                "xhigh"
            })
        } else {
            low_to_high
        };
    }
    if let Some(version) = openai_version(route) {
        // Chat models decide for themselves, and pro models know only the highest levels.
        let has = |part| model.split(['-', ':']).any(|other| other == part);
        if has("chat") {
            return None;
        }
        if has("pro") {
            let high = low_to_high.filter(|level| *level == "high");
            return if is_high && version >= (5, 2) {
                Some("xhigh")
            } else {
                high
            };
        }
        // Some always reason, and the least is what every one of them takes.
        return if is_high && version >= (5, 2) {
            Some("xhigh")
        } else {
            low_to_high.or(Some("low"))
        };
    }
    if is_openai(route) {
        return None;
    }
    let takes_it = match route.named().map(|named| named.name) {
        Some("deepseek") => return low_to_high.or(wanted.map(|_| "none")),
        Some("gemini") => true,
        Some("xai") => ["grok-4.3", "grok-4.5", "grok-4.6", "grok-4.7"]
            .iter()
            .any(|name| model.starts_with(name)),
        Some(_) => route.on_openrouter() || model.contains("gpt-oss"),
        None => route.provider == Provider::Vertex && model.contains("gemini"),
    };
    low_to_high.filter(|_| takes_it)
}

/// The version of a model of OpenAI's own that reasons. Those refuse sampling settings and stop
/// sequences.
/// Whether OpenAI's Responses API takes `temperature` and `top_p` for this model.
pub fn takes_sampling(route: &Route) -> bool {
    let model = route.price_as.as_deref().unwrap_or(&route.model);
    let is_reasoner =
        model.starts_with('o') && model[1..].starts_with(|c: char| c.is_ascii_digit());
    !is_openai(route) || openai_version(route).is_none() && !is_reasoner
}

fn openai_version(route: &Route) -> Option<(u32, u32)> {
    if !is_openai(route) {
        return None;
    }
    let model = route.price_as.as_deref().unwrap_or(&route.model);
    let version = model.to_ascii_lowercase();
    let version = version.strip_prefix("gpt-")?;
    let number = |text: &str| -> Option<u32> {
        let digits = text.split(|c: char| !c.is_ascii_digit()).next()?;
        digits.parse().ok()
    };
    let major = number(version)?;
    let minor = version
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .strip_prefix('.')
        .and_then(number);
    (major >= 5).then_some((major, minor.unwrap_or(0)))
}

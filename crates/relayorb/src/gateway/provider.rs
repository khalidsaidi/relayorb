use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use super::{
    config::{
        Api, CacheWrites, Demand, Provider, Route, RouteSettings, Usage, Wire, SEARCH_RESULT_TOKENS,
    },
    extras,
    media::MediaUnits,
    platforms,
    translate::{self, Translation},
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};

#[derive(Clone)]
pub struct Request {
    pub body: Value,
    pub stream: bool,
    pub include_usage: bool,
    /// The most this request can use, with input estimated high.
    pub demand: Demand,
    /// Set when the provider gets another format than the client's.
    pub translation: Option<Translation>,
    /// The name for the model in the answer, if it isn't the provider's.
    pub shown_as: Option<String>,
    /// The field with the output limit, if the client set none.
    pub default_limit: Option<&'static str>,
    /// The same without the hosted web search, if it has one that the client can do without. A
    /// search can read so much that the whole context window is held for it.
    pub without_search: Option<Box<Request>>,
    /// Whether this is such a request.
    pub is_without_search: bool,
    /// Whether OpenAI shortens the conversation instead of answering.
    pub compacts: bool,
}

/// Marks such a request on its way to `prepare`.
pub const COMPACT: &str = "relayorb_compact";

/// An answer that a short budget still covers has room for at least this many tokens.
const LEAST_OUTPUT: u32 = 4_096;

impl Request {
    fn flexible_limit(&self) -> Option<&'static str> {
        // Some models reason beyond the limit, and Claude's thinking has to fit into it.
        self.default_limit.filter(|field| {
            self.body[*field] == self.demand.output_tokens
                && self.body["thinking"]["type"] != "enabled"
                && self.demand.output_tokens > LEAST_OUTPUT
        })
    }

    /// The lowest demand that is still of use.
    pub fn shortest(&self) -> Option<Demand> {
        if let Some(other) = &self.without_search {
            return Some(other.shortest().unwrap_or(other.demand));
        }
        self.with_least_output()
    }

    fn with_least_output(&self) -> Option<Demand> {
        self.flexible_limit()
            .map(|_| self.demand.with_output(LEAST_OUTPUT))
    }

    /// The same request with the highest output limit that fits. It goes without the web search
    /// only if nothing else does.
    pub fn within(&self, fits: impl Fn(Demand) -> bool) -> Option<Self> {
        if !self.with_least_output().is_some_and(&fits) {
            if let Some(other) = &self.without_search {
                let mut other = (**other).clone();
                // What was settled about the answer since then.
                other.shown_as.clone_from(&self.shown_as);
                other.translation.clone_from(&self.translation);
                other.include_usage = self.include_usage;
                if fits(other.demand) {
                    return Some(other);
                }
                return other.within(fits);
            }
        }
        let field = self.flexible_limit()?;
        let demand = |output_tokens| self.demand.with_output(output_tokens);
        let (mut low, mut high) = (LEAST_OUTPUT, self.demand.output_tokens);
        while low < high {
            let middle = high - (high - low) / 2;
            if fits(demand(middle)) {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        let mut shorter = self.clone();
        shorter.body[field] = json!(low);
        shorter.demand = demand(low);
        Some(shorter)
    }
}

/// Names the model in an answer, or in one event of it.
pub fn name_model(answer: &mut Value, name: &str) {
    for place in ["/model", "/response/model", "/message/model"] {
        if let Some(model) = answer.pointer_mut(place).filter(|model| model.is_string()) {
            *model = json!(name);
        }
    }
}

const IGNORED_WHEN_EMPTY: [&str; 4] = ["refusal", "annotations", "audio", "function_call"];
const REASONING_FIELDS: [&str; 3] = ["reasoning", "reasoning_content", "reasoning_details"];

/// Bounds input tokens by the size of the JSON sent upstream. A text token covers at least one
/// byte, and the allowances cover the prompt text providers add for tools. Media whose token
/// count isn't bounded that way reserves the whole context window.
fn input_ceiling(body: &Value, route: &Route) -> u32 {
    input_bound(body, route)
        .and_then(|bound| u32::try_from(bound).ok())
        .unwrap_or(u32::MAX)
        .min(route.context_tokens)
}

/// Pictures and documents in a request, whose tokens don't follow from their size.
#[derive(Default)]
struct Media {
    images: u64,
    pages: u64,
    /// Tokens of the text on them.
    text: u64,
    /// Bytes of the request that aren't text.
    data: u64,
    /// Whether audio is counted apart, by its length.
    hears: bool,
    unbounded: bool,
}

impl Media {
    fn look(&mut self, value: &Value) {
        let fields = match value {
            Value::Array(items) => return items.iter().for_each(|item| self.look(item)),
            Value::Object(fields) => fields,
            _ => return,
        };
        // A tool's arguments can look like anything.
        let kind = fields.get("type").and_then(Value::as_str);
        if kind.is_some_and(|kind| kind.ends_with("tool_use")) {
            return;
        }
        let places = [
            &value["source"]["data"],
            &value["image_url"]["url"],
            &value["image_url"],
            &value["file"]["file_data"],
            &value["file_data"],
        ];
        let data = places.into_iter().find_map(Value::as_str);
        match kind {
            Some("image" | "image_url" | "input_image") => {
                self.images += 1;
                let is_inside =
                    |data: &&str| value["source"].is_object() || data.starts_with("data:");
                self.data += data.filter(is_inside).map_or(0, |data| data.len() as u64);
            }
            Some("document")
                if matches!(value["source"]["type"].as_str(), Some("text" | "content")) => {}
            Some("document" | "file" | "input_file") => {
                match data.and_then(|data| Some((data.len() as u64, measure(data)?))) {
                    Some((size, (pages, text))) => {
                        self.pages += pages;
                        self.text += text;
                        self.data += size;
                    }
                    None => self.unbounded = true,
                }
            }
            Some("input_audio") if self.hears => {
                let data = value["input_audio"]["data"].as_str();
                self.data += data.map_or(0, |data| data.len() as u64);
            }
            Some("container_upload" | "input_audio" | "input_video" | "item_reference") => {
                self.unbounded = true;
            }
            _ => {}
        }
        fields.values().for_each(|item| self.look(item));
    }
}

/// How many pages a PDF has that a request brings along.
pub fn pages_in(data: &str) -> Option<u64> {
    super::pdf::pages(&decoded(data)?)
}

fn decoded(data: &str) -> Option<Vec<u8>> {
    let data = match data.strip_prefix("data:") {
        Some(rest) => rest.split_once(";base64,")?.1,
        None => data,
    };
    STANDARD.decode(data).ok()
}

/// The pages of a PDF, and the most tokens that their text can be.
fn measure(data: &str) -> Option<(u64, u64)> {
    // A dense page. Some have more, and then each of their characters counts.
    const PAGE_TEXT_TOKENS: u64 = 8_000;
    let file = decoded(data)?;
    let pages = super::pdf::pages(&file)?;
    Some((
        pages,
        super::pdf::text(&file)?.max(pages * PAGE_TEXT_TOKENS),
    ))
}

/// The most input tokens a request can have, if its size says so.
fn input_bound(body: &Value, route: &Route) -> Option<u64> {
    const BUILT_IN_TOOLS_ALLOWANCE: u64 = 8_192;
    const CLAUDE_IMAGE_TOKENS: u64 = 4_784;
    // GPT-4o mini counts the most, with 5,667 for each of up to eight tiles.
    const OPENAI_IMAGE_TOKENS: u64 = 50_000;

    let mut media = Media {
        hears: route.prices.hears(),
        ..Media::default()
    };
    for field in ["messages", "system", "input"] {
        media.look(&body[field]);
    }
    // These add stored context whose size isn't visible in the request.
    media.unbounded |= [
        "previous_response_id",
        "conversation",
        "thread",
        "resumption",
    ]
    .iter()
    .any(|field| !body[*field].is_null());
    // Claude is the same model on every cloud, but a compatible server can run anything.
    let per_image = if route.wire() == Wire::Anthropic && route.other_url().is_none() {
        Some(CLAUDE_IMAGE_TOKENS)
    } else {
        translate::is_openai(route).then_some(OPENAI_IMAGE_TOKENS)
    };
    let has_media = media.images + media.pages > 0;
    if media.unbounded || has_media && per_image.is_none() {
        return None;
    }
    let per_image = per_image.unwrap_or(0);
    let built_in = body["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| !matches!(tool["type"].as_str(), None | Some("custom" | "function")))
    });
    let bound = (body.to_string().len() as u64).saturating_sub(media.data)
        + REQUEST_ALLOWANCE
        + media.images * per_image
        // Each page is read as text and as a picture.
        + media.text
        + media.pages * per_image
        + if built_in {
            BUILT_IN_TOOLS_ALLOWANCE
        } else {
            0
        };
    Some(bound)
}

/// Which files a route with listed prices takes. The list has text prices only.
#[derive(Clone, Copy, PartialEq)]
enum Files {
    /// Anything that isn't marked as audio or video.
    Unmarked,
    /// Images and documents sent as data. The server takes audio and video through the same
    /// fields, so a link could be either.
    Recognized,
    /// The same without PDFs. OpenRouter adds a fee per page when a model can't read them.
    Images,
}

impl Files {
    fn on(route: &Route) -> Self {
        if route.on_openrouter() {
            Self::Images
        } else if route.wire() == Wire::Openai
            && route.provider != Provider::Azure
            && !route.first_party()
        {
            Self::Recognized
        } else {
            Self::Unmarked
        }
    }

    fn allow_type(self, kind: &str) -> bool {
        let kind = kind.to_ascii_lowercase();
        match self {
            Self::Unmarked => !kind.contains("audio") && !kind.contains("video"),
            _ if kind == "application/pdf" => self == Self::Recognized,
            _ => kind.starts_with("image/") || kind.starts_with("text/"),
        }
    }

    fn allow_url(self, url: &str) -> bool {
        match url.split_once(':') {
            Some((scheme, data)) if scheme.eq_ignore_ascii_case("data") => {
                self.allow_type(data.split([',', ';']).next().unwrap_or_default())
            }
            // A link, an ID or plain base64, which don't say what the file is.
            _ => self == Self::Unmarked,
        }
    }
}

/// The output limit for a request that sets none. A server can refuse a request whose prompt and
/// limit together pass the context window, so a long prompt leaves less. Text and code have about
/// three to four bytes per token.
pub fn default_output(body: &Value, route: &Route) -> u32 {
    let context = u64::from(route.context_tokens);
    let input = input_bound(body, route).map_or(context / 2, |bound| bound / 3);
    // Never so little that a normal reply is cut off, unless the whole window is small.
    let left = context.saturating_sub(input).max(4_096.min(context / 4));
    route
        .max_output_tokens
        .min(u32::try_from(left).unwrap_or(u32::MAX))
}

/// The most output a request can be billed for. For some models the limit covers only the visible
/// answer: Grok 4.20 reasoned for 8,439 tokens under a limit of 50. Only the context window bounds
/// those.
fn output_ceiling(route: &Route, effort: &Value, limit: u32) -> u32 {
    let model = route.model.to_ascii_lowercase();
    let sold_as = route.price_as.as_deref().unwrap_or_default();
    // A route can also reach these through a base_url.
    let host = route.custom_host();
    let host = host.as_deref().and_then(super::providers::at_host);
    let is_at = |name| {
        let named = [route.named(), host];
        named.into_iter().flatten().any(|named| named.name == name)
    };
    // Alibaba Cloud bounds the reasoning of newer models only, and the list has just those.
    let unbounded = is_at("dashscope") && route.listing.is_none()
        || is_at("xai")
        // Others resell the same models.
        || model.contains("grok")
        || sold_as.to_ascii_lowercase().contains("grok");
    if unbounded && effort != "none" && !model.contains("non-reasoning") && !route.is_local() {
        route.context_tokens
    } else {
        limit
    }
}

/// Whether a request carries a file that may cost more than the listed text price.
#[cfg(test)]
fn has_unlisted_media(value: &Value, files: Files) -> bool {
    has_unpriced_media(value, files, false)
}

fn has_unpriced_media(value: &Value, files: Files, hears: bool) -> bool {
    let fields = match value {
        Value::Array(items) => {
            return items
                .iter()
                .any(|item| has_unpriced_media(item, files, hears))
        }
        Value::Object(fields) => fields,
        _ => return false,
    };
    let kind = fields.get("type").and_then(Value::as_str).unwrap_or("");
    // Only content parts have these fields. Tools, schemas and tool arguments can use any name.
    if kind.ends_with("tool_use") {
        return false;
    }
    if kind == "input_audio" && hears {
        return false;
    }
    if ["input_audio", "input_video", "audio_url", "video_url"].contains(&kind) {
        return true;
    }
    let nested = ["messages", "input", "content", "output", "source"]
        .iter()
        .filter_map(|name| fields.get(*name))
        .any(|nested| has_unpriced_media(nested, files, hears));
    let source = &value["source"];
    let mut parts = vec![&value["image_url"], &value["file"]];
    match kind {
        // The Responses API puts the file on the part itself.
        "input_file" | "input_image" => parts.push(value),
        // Claude's format.
        "image" | "document" => {
            if source["media_type"]
                .as_str()
                .is_some_and(|kind| !files.allow_type(kind))
            {
                return true;
            }
            parts.push(source);
        }
        _ => {}
    }
    nested
        || parts.into_iter().any(|part| {
            ["url", "file_data", "file_url", "file_id"]
                .iter()
                .map(|field| &part[*field])
                .chain([part])
                .filter_map(Value::as_str)
                .any(|url| !files.allow_url(url))
        })
}

/// The longest cache lifetime requested anywhere in the body.
fn cache_writes(value: &Value) -> CacheWrites {
    let nested = |values: &mut dyn Iterator<Item = &Value>| {
        let mut found = CacheWrites::Unspecified;
        for value in values {
            match cache_writes(value) {
                CacheWrites::OneHour => return CacheWrites::OneHour,
                CacheWrites::FiveMinutes => found = CacheWrites::FiveMinutes,
                CacheWrites::Unspecified => {}
            }
        }
        found
    };
    match value {
        Value::Array(items) => nested(&mut items.iter()),
        Value::Object(fields) => {
            let own = match fields.get("cache_control") {
                Some(control) if control["ttl"] == "1h" => return CacheWrites::OneHour,
                Some(Value::Object(_)) => CacheWrites::FiveMinutes,
                _ => CacheWrites::Unspecified,
            };
            match nested(&mut fields.values()) {
                CacheWrites::Unspecified => own,
                found => found,
            }
        }
        _ => CacheWrites::Unspecified,
    }
}

/// OpenAI's current models can write to the prompt cache without being asked.
fn openai_cache(route: &Route) -> CacheWrites {
    if route.first_party() || route.provider == Provider::Azure {
        CacheWrites::FiveMinutes
    } else {
        CacheWrites::Unspecified
    }
}

/// Caps hosted searches and returns how many a request may run.
fn search_limit(route: &Route, requested: &Value) -> Result<u32> {
    ensure!(
        route.allows_web_search(),
        "web search is off for this route"
    );
    at_most(route.max_web_searches, requested)
}

fn at_most(limit: u32, requested: &Value) -> Result<u32> {
    let requested = match requested {
        Value::Null => limit.into(),
        value => value.as_u64().context("invalid web search limit")?,
    };
    Ok(u32::try_from(requested).unwrap_or(u32::MAX).min(limit))
}

/// How often the model reads on after running code. Anthropic pauses an answer after as many
/// steps, and OpenAI is told to.
const CODE_ROUNDS: u32 = 10;

/// What Anthropic takes for a machine, which it bills for at least 5 minutes at $0.05 an hour.
const CLAUDE_MACHINE_MICROS: u64 = 4_167;

/// Where a model ran code, and the files that Claude made there.
#[derive(Default)]
pub struct Ran {
    pub machine: Option<String>,
    pub files: Vec<String>,
}

/// Looks for that in an answer or in an event of a stream.
pub fn ran(value: &Value) -> Option<Ran> {
    let part = &value["content_block"];
    let blocks = value["content"].as_array().into_iter().flatten();
    let files = blocks
        .chain([part])
        .filter(|block| is_code(&block["type"]))
        .filter_map(|block| block["content"]["content"].as_array())
        .flatten()
        .filter_map(|made| made["file_id"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    let items = value["output"].as_array().into_iter().flatten();
    let machine = [
        &value["container"]["id"],
        &value["delta"]["container"]["id"],
    ]
    .into_iter()
    .chain(
        items
            .chain([&value["item"]])
            .map(|item| &item["container_id"]),
    )
    .find_map(|id| id.as_str().map(str::to_owned));
    (machine.is_some() || !files.is_empty()).then_some(Ran { machine, files })
}

/// Whether a block of Claude's has the result of running code.
fn is_code(kind: &Value) -> bool {
    let kind = kind.as_str();
    kind.is_some_and(|kind| kind.ends_with("code_execution_tool_result"))
}

/// How long the price of a machine lasts.
pub fn machine_lasts(wire: Wire) -> Duration {
    Duration::from_secs(60 * if wire == Wire::Anthropic { 5 } else { 20 })
}

/// Lets a model run code at the provider if the owner wants that.
fn allow_code(route: &Route) -> Result<()> {
    ensure!(
        route.run_code,
        "running code at the provider is off for this route. The owner can turn it on with run_code"
    );
    Ok(())
}

/// What OpenAI takes for the machine of a code interpreter in 20 minutes.
fn machine_micros(tool: &Value) -> Result<u64> {
    let container = &tool["container"];
    ensure!(
        container["type"] == "auto",
        "the code interpreter needs a container of type auto"
    );
    match container["memory_limit"].as_str() {
        None if container["memory_limit"].is_null() => Ok(30_000),
        Some("1g") => Ok(30_000),
        Some("4g") => Ok(120_000),
        Some("16g") => Ok(480_000),
        Some("64g") => Ok(1_920_000),
        _ => bail!("the memory_limit of the code interpreter must be 1g, 4g, 16g or 64g"),
    }
}

/// Finds code interpreters among the tools, and what their machines cost.
fn find_code(tools: &Value, route: &Route) -> Result<u64> {
    let mut micros = 0;
    for tool in tools.as_array().into_iter().flatten() {
        if tool["type"] == "namespace" {
            micros += find_code(&tool["tools"], route)?;
        }
        if tool["type"] == "code_interpreter" {
            allow_code(route)?;
            micros += machine_micros(tool)?;
        }
    }
    Ok(micros)
}

/// The most results of a file search, which is OpenAI's default. They fit what is reserved for a
/// search's results.
const FILE_SEARCH_RESULTS: u64 = 20;

/// Keeps the file searches of a request within bounds, and reports whether there are any.
fn bound_file_search(tools: &mut Value, route: &Route) -> Result<bool> {
    let mut found = false;
    for tool in tools.as_array_mut().into_iter().flatten() {
        if tool["type"] == "namespace" {
            found |= bound_file_search(&mut tool["tools"], route)?;
        }
        if tool["type"] == "file_search" {
            ensure!(
                route.max_file_searches > 0,
                "file search is off for this route. The owner can turn it on with \
                 max_file_searches"
            );
            let asked = tool["max_num_results"].as_u64();
            let most = asked
                .unwrap_or(FILE_SEARCH_RESULTS)
                .min(FILE_SEARCH_RESULTS);
            tool["max_num_results"] = json!(most);
            found = true;
        }
    }
    Ok(found)
}

pub fn prepare_for(api: Api, body: Value, route: &Route) -> Result<Request> {
    ensure!(
        route.supports(api),
        "{}",
        match api {
            Api::Responses | Api::Embeddings if route.named().is_some() =>
                "this route's provider doesn't offer that API, or RelayOrb can't price it there",
            Api::Messages => "/v1/messages requires a Claude route",
            Api::Responses => "/v1/responses requires an openai or azure route",
            Api::Embeddings => "/v1/embeddings requires an openai or azure route",
            Api::Moderations =>
                "/v1/moderations requires a route to OpenAI, or to a server with it",
            Api::Search => "standalone search requires a route to OpenAI's own API",
            _ => "unsupported route",
        }
    );
    ensure!(
        route.context_tokens > 0 || matches!(api, Api::Search | Api::Moderations),
        "this route has no context_tokens, so it takes no text requests"
    );
    ensure!(
        !route.draws_for_google(),
        "this model makes images, which cost more than text. Use it with /v1/images/generations or \
         /v1/images/edits"
    );
    if matches!(api, Api::Chat | Api::Messages | Api::Responses) {
        ensure!(
            route.max_output_tokens > 0 && route.prices.has_output(),
            "this route has no max_output_tokens or no output price, so it can't write text"
        );
    }
    if route.listing.is_some() {
        let hears = api == Api::Chat && route.prices.hears();
        ensure!(
            !has_unpriced_media(&body, Files::Unmarked, hears),
            "this model has no price for audio or video. For audio, use a model that hears, such \
             as gpt-audio; or set this route's prices by hand"
        );
        let files = Files::on(route);
        ensure!(
            !has_unpriced_media(&body, files, hears),
            "on a route with listed prices, send {} as data URLs, because other files and links \
             can cost more; or set this route's prices by hand",
            if files == Files::Images {
                "images"
            } else {
                "images and documents"
            }
        );
    }
    if route.named().is_some() {
        // Few of them report these apart from cheaper writes.
        ensure!(
            cache_writes(&body) != CacheWrites::OneHour,
            "one-hour cache writes are not priced on this route"
        );
    }
    if let Some(platform) = route.platform() {
        platforms::check(platform, api, route, &body)?;
    }
    let mut request = match api {
        Api::Search => prepare_search(body, route),
        Api::Moderations => prepare_moderations(body, route),
        Api::Chat => prepare(body, route),
        Api::Responses => prepare_responses(body, route),
        Api::Embeddings => prepare_embeddings(body, route),
        Api::Messages => prepare_messages(body, route),
        _ => bail!("unsupported request"),
    }?;
    if route.listing.is_some() && route.on_openrouter() {
        // Hosts of one model can charge different prices. This skips the ones above the listed
        // price. The extra millionth of a dollar covers rounding.
        let dollars = |micros: i64| (micros + 1) as f64 / 1_000_000.0;
        let asked = route.provider_prices.as_deref().unwrap_or(&route.prices);
        request.body["provider"] = json!({"max_price": {
            "prompt": dollars(asked.input_micros_per_million),
            "completion": dollars(asked.output_micros_per_million),
            "request": 0,
        }});
    }
    Ok(request)
}

/// Fields of the OpenAI Responses API.
const RESPONSES_FIELDS: [&str; 32] = [
    "background",
    "background_options",
    "client_metadata",
    "context_management",
    "conversation",
    "include",
    "input",
    "instructions",
    "max_output_tokens",
    "max_tool_calls",
    "metadata",
    "model",
    "parallel_tool_calls",
    "previous_response_id",
    "prompt",
    "prompt_cache_key",
    "prompt_cache_options",
    "prompt_cache_retention",
    "reasoning",
    "safety_identifier",
    "service_tier",
    "store",
    "stream",
    "stream_options",
    "temperature",
    "text",
    "tool_choice",
    "tools",
    "top_logprobs",
    "top_p",
    "truncation",
    "user",
];

/// Fields of the Anthropic Messages API.
const MESSAGES_FIELDS: [&str; 23] = [
    "cache_control",
    "container",
    "context_management",
    "fallbacks",
    "inference_geo",
    "max_tokens",
    "mcp_servers",
    "messages",
    "metadata",
    "model",
    "output_config",
    "output_format",
    "service_tier",
    "speed",
    "stop_sequences",
    "stream",
    "system",
    "temperature",
    "thinking",
    "tool_choice",
    "tools",
    "top_k",
    "top_p",
];

/// Refuses fields that can make another server choose a dearer model or add fees. With listed
/// prices and on OpenRouter, only standard fields are known to be safe, and the server uses its
/// default service tier. Other servers with prices set by hand can take any field.
fn standard_fields(data: &mut Map<String, Value>, route: &Route, allowed: &[&str]) -> Result<()> {
    if route.first_party()
        || route.other_url().is_none() && route.named().is_none()
        || route.provider == Provider::Azure
    {
        return Ok(());
    }
    if route.listing.is_none() && !route.on_openrouter() {
        return Ok(());
    }
    for name in data.keys().map(String::as_str) {
        ensure!(
            allowed.contains(&name) || extras::passes(route, name),
            "{name} is not a standard field, and this gateway can't tell what it costs. The \
             owner of this route can allow it with extra_fields"
        );
    }
    data.remove("service_tier");
    Ok(())
}

fn is_search(tool: &Value) -> bool {
    let kind = tool["type"].as_str().unwrap_or_default();
    kind.starts_with("web_search")
}

/// Whether a request has no use without the hosted web search.
fn insists_on_search(data: &Map<String, Value>) -> bool {
    let nothing = Value::Null;
    let choice = data.get("tool_choice").unwrap_or(&nothing);
    let tools = data.get("tools").and_then(Value::as_array);
    is_search(choice) || tools.is_some_and(|tools| tools.iter().all(is_search))
}

fn offers_search(data: &Map<String, Value>) -> bool {
    let items = data.get("input").and_then(Value::as_array);
    let later = items.into_iter().flatten().map(|item| &item["tools"]);
    data.get("tools")
        .into_iter()
        .chain(later)
        .filter_map(Value::as_array)
        .flatten()
        .any(is_search)
}

fn leave_out_search(data: &mut Map<String, Value>) {
    let mut lists: Vec<&mut Value> = Vec::new();
    for (name, value) in data.iter_mut() {
        match name.as_str() {
            "tools" => lists.push(value),
            "input" => {
                let items = value.as_array_mut().into_iter().flatten();
                lists.extend(items.filter_map(|item| item.get_mut("tools")));
            }
            _ => {}
        }
    }
    for tools in lists.into_iter().filter_map(Value::as_array_mut) {
        tools.retain(|tool| !is_search(tool));
    }
}

/// Prepares a request that shortens a conversation. It costs what its tokens cost.
fn prepare_compaction(body: Value, route: &Route) -> Result<Request> {
    ensure!(
        matches!(route.provider, Provider::Openai | Provider::Azure),
        "only OpenAI's own models can compact a conversation here"
    );
    ensure!(
        body["previous_response_id"].is_null(),
        "send the conversation to compact as input, not as previous_response_id"
    );
    let mut request = prepare_responses(body, route)?;
    // This endpoint takes no others.
    let known = [
        "image",
        "input",
        "instructions",
        "model",
        "prompt_cache_key",
        "prompt_cache_options",
        "prompt_cache_retention",
        "service_tier",
    ];
    if let Some(fields) = request.body.as_object_mut() {
        fields.retain(|name, _| known.contains(&name.as_str()));
    }
    request.compacts = true;
    request.stream = false;
    request.default_limit = None;
    request.without_search = None;
    Ok(request)
}

/// Prepares an OpenAI Responses request. Like native Anthropic requests, fields pass through
/// unless they would add charges that token prices don't cover.
fn prepare_responses(mut body: Value, route: &Route) -> Result<Request> {
    let mark = body.as_object_mut().and_then(|data| data.remove(COMPACT));
    if mark.is_some() {
        return prepare_compaction(body, route);
    }
    translate::remove_sealed(&mut body);
    let default_output = default_output(&body, route);
    let data = body.as_object_mut().context("expected a JSON object")?;
    standard_fields(data, route, &RESPONSES_FIELDS)?;
    let stream = optional_bool(data.get("stream"), false)?;
    ensure!(
        !optional_bool(data.get("background"), false)?,
        "background needs stored_responses, which an admin can turn on in the config, and can't \
         have store turned off. Or stream the response"
    );
    ensure!(
        data.get("context_management")
            .is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty)),
        "OpenAI doesn't say what compacting within a response costs. Send the conversation to \
         /v1/responses/compact instead"
    );
    ensure!(
        data.get("background_options").is_none_or(Value::is_null),
        "background_options is not priced by this gateway"
    );
    ensure!(
        data.get("prompt_cache_options")
            .is_none_or(|options| options["ttl"].is_null() || options["ttl"] == "30m"),
        "that prompt cache lifetime is not priced by this gateway"
    );
    ensure!(
        data.get("prompt").is_none_or(Value::is_null),
        "stored prompts can add tools that this gateway can't see or price"
    );
    // Codex offers the hosted search in every request, and works without it.
    let mut spared = None;
    if !insists_on_search(data) {
        if !route.allows_web_search() {
            leave_out_search(data);
        } else if offers_search(data) {
            let mut other = data.clone();
            leave_out_search(&mut other);
            spared = Some(Value::Object(other));
        }
    }
    let without_search = spared
        .map(|body| prepare_responses(body, route))
        .transpose()?
        .map(|mut request| {
            request.is_without_search = true;
            Box::new(request)
        });
    // Only OpenAI knows what Codex tells about itself here.
    if !route.first_party() && !extras::passes(route, "client_metadata") {
        data.remove("client_metadata");
    }
    let mut search = false;
    let mut file_search = false;
    let mut machines = 0;
    if let Some(tools) = data.get_mut("tools").filter(|value| !value.is_null()) {
        file_search = bound_file_search(tools, route)?;
        search = priced_tools(tools)?;
        machines = find_code(tools, route)?;
    }
    // Input items can add tools partway through a conversation.
    for item in data
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if item["tools"].is_array() {
            file_search |= bound_file_search(&mut item["tools"], route)?;
        }
        if item.get("tools").is_some_and(|tools| !tools.is_null()) {
            search |= priced_tools(&item["tools"])?;
            machines += find_code(&item["tools"], route)?;
        }
    }
    let mut web_searches = 0;
    let mut media = MediaUnits::default();
    if machines > 0 {
        // The limit is for all hosted tools together.
        let asked = data.get("max_tool_calls").unwrap_or(&Value::Null);
        let mut most = at_most(CODE_ROUNDS, asked)?;
        if search {
            web_searches = search_limit(route, asked)?;
            most = most.min(web_searches);
        }
        if file_search {
            most = most.min(route.max_file_searches);
            web_searches = most;
        }
        media.machine_micros = machines;
        // With a search among them, that is what each call reserves, because it costs more.
        media.tool_rounds = u64::from(most - web_searches.min(most));
        media.tool_tokens = SEARCH_RESULT_TOKENS;
        data.insert("max_tool_calls".into(), json!(most));
    } else if search || file_search {
        // The provider applies this limit to all hosted tools, and these are the only ones here.
        let asked = data.get("max_tool_calls").unwrap_or(&Value::Null);
        web_searches = match (search, file_search) {
            (true, false) => search_limit(route, asked)?,
            (false, _) => at_most(route.max_file_searches, asked)?,
            (true, true) => search_limit(route, asked)?.min(route.max_file_searches),
        };
        data.insert("max_tool_calls".into(), json!(web_searches));
    }
    let is_limited = !data.get("max_output_tokens").is_none_or(Value::is_null);
    let max_output = match data
        .get("max_output_tokens")
        .filter(|value| !value.is_null())
    {
        Some(value) => value
            .as_u64()
            .filter(|tokens| *tokens > 0)
            .context("invalid max_output_tokens")?
            .min(route.max_output_tokens.into()),
        None => default_output.into(),
    };
    data.insert("max_output_tokens".into(), json!(max_output));
    data.insert("model".into(), json!(route.model));
    choose_tier(data, route);
    Ok(Request {
        demand: Demand {
            input_tokens: input_ceiling(&body, route),
            output_tokens: output_ceiling(
                route,
                &body["reasoning"]["effort"],
                u32::try_from(max_output).context("max_output_tokens is out of range")?,
            ),
            cache: openai_cache(route),
            web_searches,
            media,
        },
        body,
        stream,
        include_usage: false,
        translation: None,
        shown_as: None,
        default_limit: (!is_limited).then_some("max_output_tokens"),
        without_search,
        is_without_search: false,
        compacts: false,
    })
}

/// Keeps a service tier whose price is known. Otherwise the project's own setting could choose a
/// dearer one, so OpenAI is told to use the default.
fn choose_tier(data: &mut Map<String, Value>, route: &Route) {
    if !(route.first_party() || route.provider == Provider::Azure) {
        return;
    }
    let is_priced = data
        .get("service_tier")
        .and_then(Value::as_str)
        .is_some_and(|tier| route.tier_prices(&route.prices, tier).is_some());
    if !is_priced {
        data.insert("service_tier".into(), json!("default"));
    }
}

/// Prices a search that runs outside a model response. Each query costs one search. Opening
/// pages is free, and the client pays for the text when it sends it to a model.
fn prepare_search(mut body: Value, route: &Route) -> Result<Request> {
    let queries = body["commands"]
        .as_object()
        .context("commands is required")?
        .iter()
        .filter(|(name, _)| name.ends_with("_query"))
        .map(|(_, queries)| queries.as_array().map_or(1, Vec::len))
        .sum::<usize>();
    // Every query is reserved, so the route's cap matters only when it turns search off.
    search_limit(route, &Value::Null)?;
    body["model"] = json!(route.model);
    Ok(Request {
        demand: Demand {
            input_tokens: 0,
            output_tokens: 0,
            cache: CacheWrites::Unspecified,
            web_searches: u32::try_from(queries).context("too many searches")?,
            media: MediaUnits::default(),
        },
        body,
        stream: false,
        include_usage: false,
        translation: None,
        shown_as: None,
        default_limit: None,
        without_search: None,
        is_without_search: false,
        compacts: false,
    })
}

/// Accepts tools the client runs and web search, and reports whether search is among them.
/// Other hosted tools carry fees this gateway doesn't track.
fn priced_tools(tools: &Value) -> Result<bool> {
    let mut search = false;
    for tool in tools.as_array().context("invalid tools")? {
        let kind = tool["type"].as_str().context("tool type is required")?;
        let client_side = match kind {
            "function" | "custom" | "apply_patch" | "local_shell" | "tool_search" => true,
            // Reserved like a web search, which costs more.
            "file_search" => true,
            // Has a check and a price of its own.
            "code_interpreter" => true,
            "shell" => tool["environment"]["type"] == "local",
            "namespace" => {
                search |= priced_tools(&tool["tools"])?;
                true
            }
            // Preview versions have a different fee for some models.
            _ if kind.starts_with("web_search") && !kind.contains("preview") => {
                ensure!(
                    tool["return_token_budget"] != "unlimited",
                    "an unlimited web search token budget can't be reserved"
                );
                search = true;
                true
            }
            _ => false,
        };
        ensure!(
            client_side,
            "the {kind} hosted tool is not priced by this gateway"
        );
    }
    Ok(search)
}

fn prepare_embeddings(mut body: Value, route: &Route) -> Result<Request> {
    let data = body.as_object_mut().context("expected a JSON object")?;
    ensure!(
        data.keys().all(
            |key| ["input", "model", "dimensions", "encoding_format", "user"]
                .contains(&key.as_str())
                || route.format().is_some()
        ),
        "unsupported request field for embeddings"
    );
    // Mistral also takes images and audio here, which cost more than their size suggests.
    let is_text = |item: &Value| {
        !item.is_object()
            && item
                .as_array()
                .is_none_or(|parts| parts.iter().all(Value::is_number))
    };
    ensure!(
        route.named().is_none()
            || data
                .get("input")
                .and_then(Value::as_array)
                .is_none_or(|items| items.iter().all(is_text)),
        "only text can be embedded on this route"
    );
    let batch = match data.get("input") {
        Some(Value::String(text)) if !text.is_empty() => 1,
        Some(Value::Array(items)) if !items.is_empty() => items.len() as u64,
        _ => bail!("input must be a nonempty string or array"),
    };
    data.insert("model".into(), json!(route.model));
    // context_tokens limits one input, and a request can carry many.
    let bytes = body["input"].to_string().len() as u64;
    let ceiling = bytes + batch * 8;
    Ok(Request {
        demand: Demand {
            input_tokens: u32::try_from(ceiling).context("input is too large")?,
            output_tokens: 0,
            cache: CacheWrites::Unspecified,
            web_searches: 0,
            media: MediaUnits::default(),
        },
        body,
        stream: false,
        include_usage: false,
        translation: None,
        shown_as: None,
        default_limit: None,
        without_search: None,
        is_without_search: false,
        compacts: false,
    })
}

const MODERATOR: &str = "omni-moderation-latest";

/// Checks a text against OpenAI's rules, which is free there. Others bill the text like a prompt.
fn prepare_moderations(mut body: Value, route: &Route) -> Result<Request> {
    let data = body.as_object_mut().context("expected a JSON object")?;
    for name in data.keys() {
        ensure!(
            ["input", "model"].contains(&name.as_str()) || extras::passes(route, name),
            "unsupported request field {name} for moderations"
        );
    }
    ensure!(
        data.get("input").is_some_and(|input| !input.is_null()),
        "input is required"
    );
    let is_moderator = |model: &str| model.contains("moderation");
    // The route may be there for chats, and OpenAI has one model for this.
    let asked = data.get("model").and_then(Value::as_str);
    let model = if !route.first_party() || is_moderator(&route.model) {
        route.model.clone()
    } else {
        asked
            // `openai/omni-moderation-latest` is the gateway's name for it.
            .and_then(|model| model.rsplit('/').next())
            .filter(|model| is_moderator(model))
            .unwrap_or(MODERATOR)
            .to_owned()
    };
    data.insert("model".into(), json!(model));
    let bytes = body["input"].to_string().len();
    let input_tokens = if route.first_party() {
        0
    } else {
        u32::try_from(bytes).context("input is too large")?
    };
    Ok(Request {
        demand: Demand {
            input_tokens,
            output_tokens: 0,
            cache: CacheWrites::Unspecified,
            web_searches: 0,
            media: MediaUnits::default(),
        },
        body,
        stream: false,
        include_usage: false,
        translation: None,
        shown_as: None,
        default_limit: None,
        without_search: None,
        is_without_search: false,
        compacts: false,
    })
}

/// Prepares a native Anthropic request. Fields pass through unchanged unless they would add
/// charges that the route's token prices don't cover.
pub fn prepare_messages(mut body: Value, route: &Route) -> Result<Request> {
    target_messages(&mut body, route)?;
    translate::remove_sealed(&mut body);
    let data = body.as_object_mut().context("expected a JSON object")?;
    standard_fields(data, route, &MESSAGES_FIELDS)?;
    let stream = optional_bool(data.get("stream"), false)?;
    // Agents ask for their model's full output limit, so apply the route's cap instead of
    // refusing. The response then ends with the usual max_tokens stop reason.
    let max_output = data
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
        .context("max_tokens is required")?
        .min(route.max_output_tokens.into());
    let max_output = u32::try_from(max_output).context("max_tokens is out of range")?;
    let asked = data.get("max_tokens").and_then(Value::as_u64);
    if let Some(budget) = data
        .get_mut("thinking")
        .and_then(|thinking| thinking.get_mut("budget_tokens"))
    {
        // It fitted into the client's own limit, so it shrinks along with that. Claude wants at
        // least 1,024 tokens to think, and the answer needs room too.
        let most = u64::from(max_output - max_output.min(4_096).min(max_output / 2));
        let is_too_long = budget
            .as_u64()
            .is_some_and(|budget| budget >= max_output.into() && Some(budget) < asked);
        if is_too_long && most >= 1_024 {
            *budget = json!(most);
        }
    }
    ensure!(
        data.get("thinking")
            .and_then(|thinking| thinking["budget_tokens"].as_u64())
            .is_none_or(|budget| budget < max_output.into()),
        "the thinking budget must be below this route's max_output_tokens of {}",
        route.max_output_tokens
    );
    data.insert("max_tokens".into(), json!(max_output));
    ensure!(
        data.get("speed")
            .is_none_or(|speed| speed.is_null() || speed == "standard"),
        "fast mode is not priced by this gateway"
    );
    ensure!(
        data.get("inference_geo")
            .is_none_or(|geo| geo.is_null() || geo == "global"),
        "regional inference is not priced by this gateway"
    );
    for field in ["container", "mcp_servers", "fallbacks"] {
        // A machine of an earlier answer costs no more than a new one. Skills would add to it.
        let goes_on = field == "container" && route.run_code;
        ensure!(
            data.get(field)
                .is_none_or(|value| goes_on && value.is_string()
                    || value.is_null()
                    || value.as_array().is_some_and(Vec::is_empty)),
            "{field} is not priced by this gateway"
        );
    }
    ensure!(
        data.get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| !messages.is_empty()),
        "messages must be a nonempty array"
    );
    let edits = data.get("context_management");
    let edits = edits.and_then(|value| value["edits"].as_array());
    let compacts = edits.into_iter().flatten().any(|edit| {
        let kind = edit["type"].as_str();
        kind.is_some_and(|kind| kind.starts_with("compact"))
    });
    let mut web_searches = 0;
    let mut media = MediaUnits::default();
    // Newer web tools run code of their own, for free.
    let (mut runs_code, mut has_free_code) = (false, false);
    for tool in data
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let kind = tool["type"].as_str().unwrap_or("custom").to_owned();
        ensure!(
            !["advisor", "mcp_toolset"]
                .iter()
                .any(|prefix| kind.starts_with(prefix)),
            "the {kind} server tool is not priced by this gateway"
        );
        let filters = |basic: &str| {
            let direct = tool["allowed_callers"] == json!(["direct"]);
            kind.starts_with("web_") && !kind.ends_with(basic) && !direct
        };
        if kind.starts_with("code_execution") {
            allow_code(route)?;
            runs_code = true;
        }
        if kind.starts_with("web_search_") {
            has_free_code |= kind != "web_search_20250305";
        }
        if kind.starts_with("web_fetch") {
            ensure!(
                route.max_web_fetches > 0,
                "web fetch is off for this route. The owner can turn it on with max_web_fetches"
            );
            let is_dynamic = filters("20250910");
            has_free_code |= kind != "web_fetch_20250910";
            let limit = at_most(route.max_web_fetches, &tool["max_uses"])?;
            let tokens = match &tool["max_content_tokens"] {
                Value::Null => SEARCH_RESULT_TOKENS,
                asked => asked.as_u64().context("invalid max_content_tokens")?,
            };
            // No model can read more than it has room for.
            let tokens = tokens.min(route.context_tokens.into());
            tool["max_uses"] = json!(limit);
            tool["max_content_tokens"] = json!(tokens);
            media.tool_tokens = media.tool_tokens.max(tokens);
            media.tool_rounds += u64::from(if is_dynamic {
                limit.max(CODE_ROUNDS)
            } else {
                limit
            });
        }
        // Another server can have paid tools of its own.
        ensure!(
            (route.listing.is_none() && !route.on_openrouter())
                || route.other_url().is_none()
                || [
                    "custom",
                    "bash_",
                    "text_editor_",
                    "memory_",
                    "computer_",
                    "tool_search_",
                    "web_search_2"
                ]
                .iter()
                .any(|prefix| kind.starts_with(prefix)),
            "the {kind} tool is not priced by this gateway"
        );
        if kind.starts_with("web_search") {
            let limit = search_limit(route, &tool["max_uses"])?;
            tool["max_uses"] = json!(limit);
            web_searches += limit;
        }
    }
    if runs_code {
        media.tool_rounds = media.tool_rounds.max(CODE_ROUNDS.into());
        media.tool_tokens = media.tool_tokens.max(SEARCH_RESULT_TOKENS);
        if !has_free_code {
            media.machine_micros = CLAUDE_MACHINE_MICROS;
        }
    }
    let mut output_tokens = max_output;
    if compacts {
        // Claude can write a summary before each step, and reads it instead of the rest.
        let steps = 1 + media.tool_rounds + u64::from(web_searches);
        media.tool_rounds += steps;
        media.tool_tokens = media.tool_tokens.max(max_output.into());
        let steps = u32::try_from(steps).unwrap_or(u32::MAX);
        output_tokens = max_output.saturating_mul(steps.saturating_add(1));
    }
    if route.first_party() {
        data.insert("service_tier".into(), json!("standard_only"));
    }
    if route.cache_prompt && !data.contains_key("cache_control") {
        data.insert("cache_control".into(), json!({"type":"ephemeral"}));
    }
    Ok(Request {
        demand: Demand {
            input_tokens: input_ceiling(&body, route),
            output_tokens,
            cache: cache_writes(&body),
            web_searches,
            media,
        },
        body,
        stream,
        include_usage: false,
        translation: None,
        shown_as: None,
        default_limit: None,
        without_search: None,
        is_without_search: false,
        compacts: false,
    })
}

/// Points a native request at the route's model.
pub fn target_messages(body: &mut Value, route: &RouteSettings) -> Result<()> {
    body.as_object_mut()
        .context("expected a JSON object")?
        .insert("model".into(), json!(route.model));
    Ok(())
}

/// OpenAI's limit for `n`.
const MOST_ANSWERS: u32 = 128;

pub fn prepare(mut body: Value, route: &Route) -> Result<Request> {
    let default_output = default_output(&body, route);
    let data = body.as_object_mut().context("expected a JSON object")?;
    let thinking = data.remove("thinking").filter(|value| !value.is_null());
    let allowed = [
        "model",
        "messages",
        "stream",
        "stream_options",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "stop",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "response_format",
        "reasoning_effort",
        "frequency_penalty",
        "presence_penalty",
        "seed",
        "user",
        "logit_bias",
        "logprobs",
        "top_logprobs",
        "verbosity",
    ];
    // Of Claude and of servers that say so. OpenAI refuses it.
    let top_k = data
        .remove("top_k")
        .filter(|value| !value.is_null())
        .filter(|_| route.wire() == Wire::Anthropic || extras::passes(route, "top_k"));
    // OpenAI's own records, caches and speeds. The answer is the same without them, and other
    // servers can refuse them.
    let of_openai = [
        "metadata",
        "prediction",
        "prompt_cache_key",
        "prompt_cache_options",
        "prompt_cache_retention",
        "safety_identifier",
        "service_tier",
        "store",
    ];
    let is_openai =
        route.first_party() && route.wire() == Wire::Openai || route.provider == Provider::Azure;
    if !is_openai {
        data.retain(|key, _| {
            !of_openai.contains(&key.as_str()) || extras::passes(route, key.as_str())
        });
    }
    // OpenAI refuses metadata for an answer that it doesn't keep, where it has no use.
    if data.get("store") != Some(&json!(true)) {
        data.remove("metadata");
    }
    data.retain(|key, value| !value.is_null() || allowed.contains(&key.as_str()));
    let speaks = speech(data, route)?;
    let search = data
        .get("web_search_options")
        .is_some_and(Value::is_object)
        .then(|| data.remove("web_search_options"))
        .flatten();
    let web_searches = match &search {
        None => 0,
        Some(_) => {
            ensure!(
                route.wire() == Wire::Anthropic && route.allows_web_search(),
                "web_search_options needs a model of OpenAI or Claude that may search, or a \
                 search service. OpenAI's models don't search together with stop, seed, n, \
                 penalties, logprobs or audio"
            );
            search_limit(route, &Value::Null)?
        }
    };
    let answers = match data.remove("n") {
        None | Some(Value::Null) => 1,
        Some(n) => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=MOST_ANSWERS).contains(n))
            .with_context(|| format!("n must be from 1 to {MOST_ANSWERS}"))?,
    };
    ensure!(
        answers == 1 || route.wire() == Wire::Openai,
        "Claude gives one answer to a request. Leave out n, and send the request again for more"
    );
    if let Some(other) = data.keys().find(|key| {
        let key = key.as_str();
        let is_speech = speaks && ["modalities", "audio"].contains(&key);
        !(is_speech
            || allowed.contains(&key)
            || of_openai.contains(&key)
            || extras::passes(route, key))
    }) {
        bail!(
            "this gateway doesn't support {other} in chat completions. Leave it out, or ask the \
             owner of this route to allow it with extra_fields"
        );
    }
    if let Some(value) = top_k {
        // Other servers have values of their own, such as -1 for none.
        ensure!(
            value.as_u64().is_some() || route.wire() != Wire::Anthropic,
            "invalid top_k"
        );
        data.insert("top_k".into(), value);
    }
    ensure!(
        data.get("prompt_cache_options")
            .is_none_or(|options| options["ttl"].is_null() || options["ttl"] == "30m"),
        "that prompt cache lifetime is not priced by this gateway"
    );
    let stream = optional_bool(data.get("stream"), false)?;
    let include_usage = match data.remove("stream_options") {
        Some(Value::Object(options)) => {
            ensure!(
                stream && options.keys().all(|key| key == "include_usage"),
                "unsupported stream options"
            );
            optional_bool(options.get("include_usage"), false)?
        }
        Some(Value::Null) | None => false,
        _ => bail!("invalid stream options"),
    };
    let mut limit = |name| data.remove(name).filter(|value| !value.is_null());
    let (limit, legacy_limit) = (limit("max_completion_tokens"), limit("max_tokens"));
    ensure!(
        limit.is_none() || legacy_limit.is_none(),
        "send only one output limit"
    );
    let limit = limit.or(legacy_limit);
    let limited = limit.is_some();
    let max_output = if let Some(value) = limit {
        value
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .filter(|tokens| *tokens > 0)
            .context("the output limit must be a positive number of tokens")?
            // As in the other APIs, an answer that reaches the route's cap says that it was cut off.
            .min(route.max_output_tokens)
    } else {
        default_output
    };
    // Marks for Claude's cache, which clients also send to other models.
    let is_claude = route.model.to_ascii_lowercase().contains("claude");
    if route.wire() == Wire::Openai && !route.on_openrouter() && !is_claude {
        for field in ["messages", "tools"] {
            let items = data.get_mut(field).and_then(Value::as_array_mut);
            for item in items.into_iter().flatten() {
                let parts = item.get_mut("content").and_then(Value::as_array_mut);
                for part in parts.into_iter().flatten().filter_map(Value::as_object_mut) {
                    part.remove("cache_control");
                }
                if let Some(item) = item.as_object_mut() {
                    item.remove("cache_control");
                    if let Some(Value::Object(function)) = item.get_mut("function") {
                        function.remove("cache_control");
                    }
                }
            }
        }
    }
    for message in data
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        // SDKs echo assistant messages back with these keys present but empty.
        message.retain(|key, value| {
            // The sources of an earlier answer are for people.
            let empty = value.is_null()
                || value.as_array().is_some_and(Vec::is_empty)
                || key == "annotations";
            !(empty && IGNORED_WHEN_EMPTY.contains(&key.as_str())
                || route.wire() == Wire::Anthropic && REASONING_FIELDS.contains(&key.as_str()))
        });
        // An earlier spoken answer, of which OpenAI wants only the ID.
        if let Some(audio) = message.get_mut("audio") {
            *audio = json!({"id":audio["id"]});
        }
    }
    let messages = data
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| !messages.is_empty())
        .context("messages must be a nonempty array")?;
    let mut heard = 0;
    for message in messages {
        let fields = message.as_object().context("invalid message")?;
        heard += audio_tokens(message, route)?;
        ensure!(
            fields.keys().all(|key| [
                "role",
                "content",
                "name",
                "tool_calls",
                "tool_call_id",
                "cache_control",
                "audio"
            ]
            .contains(&key.as_str())
                || REASONING_FIELDS.contains(&key.as_str())),
            "unsupported message field"
        );
        let role = message["role"]
            .as_str()
            .context("message role is required")?;
        ensure!(
            ["system", "developer", "user", "assistant", "tool"].contains(&role),
            "unsupported message role"
        );
        if message["content"].is_null() {
            ensure!(
                role == "assistant"
                    && !(message["tool_calls"].is_null() && message["audio"].is_null()),
                "message content is required"
            );
        } else if role == "user" {
            user_content(&message["content"], route.wire() == Wire::Anthropic)?;
        } else {
            text(&message["content"])?;
        }
        if let Some(calls) = fields.get("tool_calls").filter(|calls| !calls.is_null()) {
            ensure!(
                role == "assistant",
                "only assistant messages can contain tool calls"
            );
            for call in calls.as_array().context("invalid tool calls")? {
                to_claude_tool_use(call)?;
            }
        }
        if role == "tool" {
            string(&message["tool_call_id"], "tool_call_id")?;
        }
        if route.wire() == Wire::Anthropic {
            ensure!(
                message["name"].is_null(),
                "named messages are unsupported on Claude routes"
            );
        }
    }
    if let Some(tools) = data.get("tools").filter(|value| !value.is_null()) {
        for tool in tools.as_array().context("invalid tools")? {
            ensure!(
                tool["type"] == "function",
                "only client-side function tools are supported"
            );
            string(&tool["function"]["name"], "function name")?;
        }
    }
    for field in ["temperature", "top_p"] {
        if let Some(value) = data.get(field).filter(|value| !value.is_null()) {
            ensure!(value.as_f64().is_some(), "invalid sampling setting");
        }
    }
    optional_bool(data.get("parallel_tool_calls"), true)?;

    let mut most_output = max_output;
    let mut limit_field = None;
    let predicted = data.get("prediction").map(|text| text.to_string().len());
    let wire = match route.wire() {
        Wire::Openai => {
            data.insert("model".into(), json!(route.model));
            if answers > 1 {
                data.insert("n".into(), json!(answers));
            }
            if is_openai {
                choose_tier(data, route);
            }
            if let Some(bytes) = predicted.filter(|_| is_openai && !limited) {
                // OpenAI takes no limit next to a prediction, and bills the parts of it that the
                // answer didn't use. Only the model's own limit is left, which the price list has.
                let own = match route.settings().max_output_tokens {
                    None => route.max_output_tokens,
                    Some(_) => route.context_tokens,
                };
                most_output = own.saturating_add(u32::try_from(bytes).unwrap_or(u32::MAX));
            } else if is_openai {
                data.insert("max_completion_tokens".into(), json!(max_output));
                limit_field = Some("max_completion_tokens");
            } else if limited
                || !route.has_no_limits()
                || route.settings().max_output_tokens.is_some()
            {
                // Compatible servers widely accept only the original name for the output limit.
                // OpenAI's newer models refuse that one, also behind a proxy.
                let name = route.model.rsplit('/').next().unwrap_or_default();
                let newer = ["gpt-5", "gpt-6", "o1", "o3", "o4"];
                let usual = match newer.iter().any(|start| name.starts_with(start)) {
                    true => "max_completion_tokens",
                    false => "max_tokens",
                };
                let field = route.named().map_or(usual, |named| named.limit);
                data.insert(field.into(), json!(max_output));
                limit_field = Some(field);
            }
            if stream && route.named().is_none_or(|named| named.stream_options) {
                data.insert("stream_options".into(), json!({"include_usage": true}));
            }
            body
        }
        Wire::Anthropic => {
            let mut body = claude_body(data, route, max_output, stream)?;
            think(data, thinking, &mut body, route);
            if let Some(options) = &search {
                let mut tool = json!({"type":"web_search_20250305","name":"web_search",
                    "max_uses":web_searches});
                if let Some(place) = place(options) {
                    tool["user_location"] = place;
                }
                match body["tools"].as_array_mut() {
                    Some(tools) => tools.push(tool),
                    None => body["tools"] = json!([tool]),
                }
            }
            extras::add_passed(data, &mut body, route);
            limit_field = Some("max_tokens");
            body
        }
    };
    let effort = &wire["reasoning_effort"];
    // OpenAI bills the prompt once. Another server could run it for every answer.
    let prompts = if is_openai { 1 } else { answers };
    let output_tokens = output_ceiling(route, effort, most_output).saturating_mul(answers);
    Ok(Request {
        demand: Demand {
            input_tokens: input_ceiling(&wire, route).saturating_mul(prompts),
            output_tokens,
            cache: match route.wire() {
                Wire::Openai if route.named().is_none() => openai_cache(route),
                _ => cache_writes(&wire),
            },
            web_searches,
            media: MediaUnits {
                audio_input_tokens: heard * u64::from(prompts),
                // Any part of the answer can be speech.
                audio_output_tokens: if speaks { output_tokens.into() } else { 0 },
                ..MediaUnits::default()
            },
        },
        body: wire,
        stream,
        include_usage,
        translation: None,
        shown_as: None,
        default_limit: limit_field.filter(|_| !limited),
        without_search: None,
        is_without_search: false,
        compacts: false,
    })
}

/// Where someone searches from, as both OpenAI's and Claude's search tools take it.
pub fn place(options: &Value) -> Option<Value> {
    let mut place = options.pointer("/user_location/approximate")?.clone();
    place.as_object_mut()?.retain(|_, value| value.is_string());
    place["type"] = json!("approximate");
    Some(place)
}

/// A source in the form of chat completions, for the text between two places.
pub fn cited(source: &Value, start: usize, end: usize) -> Value {
    json!({"type":"url_citation","url_citation":{"start_index":start,"end_index":end,
        "title":source["title"],"url":source["url"]}})
}

/// What goes between the text before a search and the one after it.
const AFTER_SEARCH: &str = "\n\n";

/// Whether an answer is to be spoken. Takes `modalities` away if it asks for text only.
fn speech(data: &mut Map<String, Value>, route: &Route) -> Result<bool> {
    let modalities = data.get("modalities").and_then(Value::as_array);
    let speaks = modalities.is_some_and(|kinds| kinds.contains(&json!("audio")));
    if !speaks {
        if data.get("modalities") == Some(&json!(["text"])) {
            data.remove("modalities");
            data.remove("audio");
        }
        return Ok(false);
    }
    ensure!(
        data["modalities"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().all(|kind| kind == "text" || kind == "audio")),
        "modalities can be text and audio"
    );
    ensure!(
        route.wire() == Wire::Openai && route.prices.speaks(),
        "this route has no price for spoken answers. Use a model that speaks, such as gpt-audio, \
         or send the text to /v1/audio/speech"
    );
    Ok(true)
}

/// The most tokens of audio that a message brings along.
fn audio_tokens(message: &Value, route: &Route) -> Result<u64> {
    let mut tokens = 0;
    if let Some(earlier) = message.get("audio") {
        string(&earlier["id"], "ID of an earlier spoken answer")?;
        // It was an answer of this model.
        tokens += u64::from(route.max_output_tokens);
    }
    for part in message["content"].as_array().into_iter().flatten() {
        if part["type"] != "input_audio" {
            continue;
        }
        let data = string(&part["input_audio"]["data"], "audio data")?;
        let file = decoded(data).context("audio data must be base64")?;
        // OpenAI's models bill 10 tokens for a second of audio, and Gemini 32.
        let rate = if translate::is_openai(route) { 20 } else { 40 };
        tokens += super::audio::seconds(&file)? * rate + 20;
    }
    ensure!(
        tokens == 0 || route.wire() == Wire::Anthropic || route.prices.hears(),
        "this route has no price for audio in messages. Use a model that hears, such as \
         gpt-audio, or send the audio to /v1/audio/transcriptions"
    );
    Ok(tokens)
}

fn optional_bool(value: Option<&Value>, default: bool) -> Result<bool> {
    value
        .filter(|value| !value.is_null())
        .map_or(Ok(default), |value| {
            value.as_bool().context("expected a boolean request option")
        })
}

fn string<'a>(value: &'a Value, label: &str) -> Result<&'a str> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .with_context(|| format!("missing or invalid {label}"))
}

fn text(value: &Value) -> Result<String> {
    if let Some(text) = value.as_str() {
        return Ok(text.to_owned());
    }
    let mut joined = String::new();
    for part in value
        .as_array()
        .context("only text message content is supported")?
    {
        ensure!(
            part["type"] == "text",
            "only text message content is supported"
        );
        joined.push_str(
            part["text"]
                .as_str()
                .context("invalid text content block")?,
        );
    }
    Ok(joined)
}

/// Keeps a mark for Claude's prompt cache, which clients of chat completions put on a part.
fn cached(mut block: Value, part: &Value) -> Value {
    if part["cache_control"].is_object() {
        block["cache_control"] = part["cache_control"].clone();
    }
    block
}

/// Text as Claude's blocks. They stay apart only where a mark for its cache does.
fn text_blocks(content: &Value) -> Result<Vec<Value>> {
    let marked = |part: &Value| part["cache_control"].is_object();
    let whole = text(content)?;
    let parts = content.as_array().filter(|parts| parts.iter().any(marked));
    let Some(parts) = parts else {
        let is_empty = whole.is_empty();
        return Ok((!is_empty)
            .then(|| json!({"type":"text","text":whole}))
            .into_iter()
            .collect());
    };
    let parts = parts.iter().filter(|part| part["text"] != "");
    Ok(parts
        .map(|part| cached(json!({"type":"text","text":part["text"]}), part))
        .collect())
}

/// Checks a file in a message, and writes it as Claude has it.
fn file_block(part: &Value, for_claude: bool) -> Result<Value> {
    let file = &part["file"];
    let block = if let Some(data) = file["file_data"].as_str() {
        let (kind, data) = data
            .strip_prefix("data:")
            .and_then(|data| data.split_once(";base64,"))
            .context("file_data must be a data URL, as in data:application/pdf;base64,...")?;
        if !for_claude {
            return Ok(Value::Null);
        }
        if kind == "application/pdf" {
            json!({"type":"document","source":{"type":"base64","media_type":kind,"data":data}})
        } else if kind.starts_with("image/") {
            json!({"type":"image","source":{"type":"base64","media_type":kind,"data":data}})
        } else {
            let text = STANDARD.decode(data).ok();
            let text = text
                .and_then(|text| String::from_utf8(text).ok())
                .with_context(|| {
                    format!("Claude can't read files of the type {kind}. Send a PDF or text")
                })?;
            let source = json!({"type":"text","media_type":"text/plain","data":text});
            json!({"type":"document","source":source})
        }
    } else if let Some(url) = file["file_url"].as_str() {
        ensure!(
            for_claude,
            "send the file itself in file_data, because this model can't open links"
        );
        ensure!(url.starts_with("https://"), "file URLs must use https");
        json!({"type":"document","source":{"type":"url","url":url}})
    } else {
        ensure!(file["file_id"].is_string(), "a file needs file_data");
        ensure!(
            !for_claude,
            "a file_id works only with the provider that has the file. Send the file in file_data"
        );
        return Ok(Value::Null);
    };
    let mut block = block;
    if let Some(name) = file["filename"]
        .as_str()
        .filter(|_| block["type"] == "document")
    {
        block["title"] = json!(name);
    }
    Ok(block)
}

/// Converts user content to Claude blocks, which also validates it for either provider.
fn user_content(value: &Value, for_claude: bool) -> Result<Vec<Value>> {
    let Some(parts) = value.as_array() else {
        return text_blocks(value);
    };
    let mut blocks = Vec::new();
    for part in parts {
        let block = match part["type"].as_str() {
            Some("text") => {
                let text = part["text"]
                    .as_str()
                    .context("invalid text content block")?;
                if text.is_empty() {
                    continue;
                }
                json!({"type":"text","text":text})
            }
            Some("image_url") => {
                let url = string(&part["image_url"]["url"], "image URL")?;
                let source = if let Some(data) = url.strip_prefix("data:") {
                    let (media_type, data) = data
                        .split_once(";base64,")
                        .context("image data URLs must use base64")?;
                    json!({"type":"base64","media_type":media_type,"data":data})
                } else {
                    ensure!(url.starts_with("https://"), "image URLs must use https");
                    json!({"type":"url","url":url})
                };
                json!({"type":"image","source":source})
            }
            Some("file") => file_block(part, for_claude)?,
            Some("input_audio") if !for_claude => continue,
            Some("input_audio") => bail!("Claude takes no audio. Send it to another model"),
            _ => bail!("only text, images, audio and files are supported in messages"),
        };
        blocks.push(cached(block, part));
    }
    Ok(blocks)
}

fn to_claude_tool_use(call: &Value) -> Result<Value> {
    ensure!(call["type"] == "function", "unsupported tool call type");
    let function = &call["function"];
    let arguments = function["arguments"]
        .as_str()
        .context("missing or invalid tool arguments")?;
    // A call of a tool without parameters can come as an empty text.
    let input: Value = match arguments.trim() {
        "" => json!({}),
        arguments => serde_json::from_str(arguments)
            .map_err(|_| anyhow!("tool arguments must contain JSON"))?,
    };
    ensure!(input.is_object(), "tool arguments must be a JSON object");
    Ok(
        json!({"type":"tool_use","id":string(&call["id"],"tool call ID")?,
        "name":string(&function["name"],"function name")?,"input":input}),
    )
}

/// Claude 4.7 and later refuse `temperature` and `top_p`, so they are left out for them, like
/// `seed`. A name without a version is taken for a new model.
pub fn claude_takes_sampling(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    let Some((_, name)) = model.rsplit_once("claude-") else {
        // Another maker's model behind Anthropic's API.
        return true;
    };
    // Dates and Bedrock's v1:0 aren't versions.
    let mut numbers = name
        .split(['-', '.', '@', ':'])
        .skip_while(|part| part.parse::<u32>().is_err())
        .map_while(|part| part.parse::<u32>().ok().filter(|number| *number < 100));
    match (numbers.next(), numbers.next()) {
        (Some(major), minor) => (major, minor.unwrap_or(0)) < (4, 7),
        (None, _) => false,
    }
}

const ONLY_JSON: &str = "Answer with a single JSON object and nothing else: no introduction, no \
                         explanation and no Markdown code fence.";

/// Whether a request asks Claude for nothing but JSON.
pub fn wants_only_json(claude: &Value) -> bool {
    let system = claude["system"].as_array();
    system.is_some_and(|parts| parts.last().is_some_and(|part| part["text"] == ONLY_JSON))
}

/// Lets through the first JSON object of a text that comes in parts, without what is around it.
#[derive(Default)]
struct OnlyJson {
    /// What came before the object, for a text that has none.
    before: String,
    depth: u32,
    in_text: bool,
    escaped: bool,
    begun: bool,
}

impl OnlyJson {
    fn push(&mut self, part: &str) -> String {
        let mut out = String::new();
        for sign in part.chars() {
            if !self.begun {
                if sign != '{' {
                    self.before.push(sign);
                    continue;
                }
                self.begun = true;
            } else if self.depth == 0 {
                break;
            }
            out.push(sign);
            if self.in_text {
                match sign {
                    _ if self.escaped => self.escaped = false,
                    '\\' => self.escaped = true,
                    '"' => self.in_text = false,
                    _ => {}
                }
                continue;
            }
            match sign {
                '"' => self.in_text = true,
                '{' | '[' => self.depth += 1,
                '}' | ']' => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
        out
    }

    /// The text as it was, when it had no object, such as a refusal.
    fn rest(&mut self) -> String {
        match self.begun {
            true => String::new(),
            false => std::mem::take(&mut self.before),
        }
    }
}

/// Has Claude think as a chat completion asks for: with Claude's own `thinking`, or with a
/// What a client hears when a provider's stream ends too early.
pub fn cut_off(api: Api) -> Value {
    let message = "The model provider's answer was cut off. Try again.";
    match api {
        Api::Messages => json!({"type":"error","error":{"type":"api_error","message":message}}),
        Api::Responses => json!({"type":"error","code":"upstream_connection","message":message,
            "param":null}),
        Api::Gemini => json!({"error":{"code":502,"status":"UNAVAILABLE","message":message}}),
        _ => json!({"error":{"message":message,"type":"upstream_connection",
            "code":"upstream_connection"}}),
    }
}

/// `reasoning_effort` for a model that knows only budgets.
fn think(data: &Map<String, Value>, asked: Option<Value>, body: &mut Value, route: &Route) {
    const LEAST: u64 = 1_024;
    let budget = match data.get("reasoning_effort").and_then(Value::as_str) {
        Some("minimal" | "low") => LEAST,
        Some("medium") => 2_048,
        Some("high" | "xhigh" | "max") => 4_096,
        _ => 0,
    };
    // A forced tool leaves no room for thoughts.
    let is_forced = ["any", "tool"]
        .iter()
        .any(|kind| body["tool_choice"]["type"] == *kind);
    let by_effort = budget > 0
        && body["output_config"]["effort"].is_null()
        && translate::claude_takes_budgets(route);
    let mut wanted = match asked {
        Some(asked) => asked,
        None if by_effort => json!({"type":"enabled","budget_tokens":budget}),
        // Newer models think by themselves, and leave out what they thought unless asked for it.
        None if budget > 0 && translate::claude_decides(route) && !is_forced => {
            json!({"type":"adaptive","display":"summarized"})
        }
        None => return,
    };
    if wanted["type"] == "enabled" {
        // Claude wants its earlier thoughts back between a tool's call and its result, and chat
        // completions have no place for them.
        let messages = body["messages"].as_array();
        let last = messages.and_then(|messages| messages.last());
        let is_result = last
            .and_then(|last| last["content"].as_array())
            .is_some_and(|parts| parts.iter().any(|part| part["type"] == "tool_result"));
        // Part of the limit has to be left for the answer.
        let most = body["max_tokens"].as_u64().unwrap_or(0);
        let budget = wanted["budget_tokens"].as_u64().unwrap_or(LEAST);
        let budget = budget.min(most.saturating_sub(LEAST.min(most / 2)));
        if is_result || is_forced || budget < LEAST {
            return;
        }
        wanted["budget_tokens"] = json!(budget);
    }
    if wanted["type"] != "disabled" {
        if let Some(fields) = body.as_object_mut() {
            fields.remove("temperature");
            fields.remove("top_p");
            fields.remove("top_k");
        }
    }
    body["thinking"] = wanted;
}

fn claude_body(
    data: &Map<String, Value>,
    route: &Route,
    limit: u32,
    stream: bool,
) -> Result<Value> {
    let mut messages: Vec<Value> = Vec::new();
    let mut system: Vec<Value> = Vec::new();
    let input = data["messages"]
        .as_array()
        .context("messages must be an array")?;
    for message in input {
        let role = message["role"]
            .as_str()
            .context("message role is required")?;
        let content = &message["content"];
        if ["system", "developer"].contains(&role) {
            ensure!(
                messages.is_empty(),
                "Claude requires system messages before the conversation"
            );
            let mut blocks = text_blocks(content)?;
            if let Some(last) = blocks.pop() {
                blocks.push(cached(last, message));
            }
            system.extend(blocks);
            continue;
        }
        let mut blocks = Vec::new();
        let target_role = if role == "tool" {
            blocks.push(json!({"type":"tool_result","tool_use_id":message["tool_call_id"],"content":text(content)?}));
            let marked = content
                .as_array()
                .and_then(|parts| parts.iter().rfind(|part| part["cache_control"].is_object()));
            blocks = blocks
                .into_iter()
                .map(|block| cached(block, marked.unwrap_or(&Value::Null)))
                .collect();
            "user"
        } else {
            if role == "user" {
                blocks = user_content(content, true)?;
            } else if !content.is_null() {
                blocks = text_blocks(content)?;
            }
            if let Some(calls) = message["tool_calls"].as_array() {
                for call in calls {
                    blocks.push(to_claude_tool_use(call)?);
                }
            }
            role
        };
        ensure!(!blocks.is_empty(), "Claude message content cannot be empty");
        if let Some(last) = blocks.pop() {
            blocks.push(cached(last, message));
        }
        if let Some(previous) = messages
            .last_mut()
            .filter(|previous| previous["role"] == target_role)
        {
            previous["content"]
                .as_array_mut()
                .expect("message contains content blocks")
                .extend(blocks);
        } else {
            messages.push(json!({"role":target_role,"content":blocks}));
        }
    }
    let mut body =
        json!({"model":route.model,"messages":messages,"max_tokens":limit,"stream":stream});
    if route.cache_prompt {
        body["cache_control"] = json!({"type":"ephemeral"});
    }
    // Claude has nothing like seed, logit_bias, logprobs and the penalties. A client that sends
    // them to every model still gets its answer, with a header that says what was left out.
    if let Some(user) = data.get("user").filter(|value| !value.is_null()) {
        body["metadata"] = json!({"user_id":string(user, "user")?});
    }
    let mut output = Map::new();
    if let Some(effort) = data
        .get("reasoning_effort")
        .filter(|value| !value.is_null())
    {
        let effort = effort.as_str().unwrap_or_default();
        ensure!(
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"].contains(&effort),
            "that reasoning_effort is unsupported on Claude routes"
        );
        if let Some(effort) = translate::effort(route, Some(effort)) {
            output.insert("effort".into(), json!(effort));
        }
    }
    if let Some(format) = data.get("response_format").filter(|value| !value.is_null()) {
        match format["type"].as_str() {
            Some("text") => {}
            Some("json_schema") => {
                let schema = &format["json_schema"]["schema"];
                ensure!(schema.is_object(), "response_format needs a JSON schema");
                output.insert(
                    "format".into(),
                    json!({"type":"json_schema","schema":schema}),
                );
            }
            // Claude has no such mode. It's asked for JSON, and only that is passed on.
            Some("json_object") => system.push(json!({"type":"text","text":ONLY_JSON})),
            _ => bail!("unsupported response_format"),
        }
    }
    if !output.is_empty() {
        body["output_config"] = Value::Object(output);
    }
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if claude_takes_sampling(&route.model) {
        for key in ["temperature", "top_p", "top_k"] {
            if let Some(setting) = data.get(key).filter(|value| !value.is_null()) {
                body[key] = setting.clone();
            }
        }
    }
    if let Some(stop) = data.get("stop").filter(|value| !value.is_null()) {
        body["stop_sequences"] = if stop.is_string() {
            json!([stop])
        } else {
            stop.clone()
        };
    }
    if let Some(tools) = data
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
    {
        let converted: Vec<_> = tools
            .iter()
            .map(|tool| {
                let function = &tool["function"];
                let mut definition =
                    json!({"name":function["name"],"input_schema":{"type":"object"}});
                if !function["parameters"].is_null() {
                    definition["input_schema"] = function["parameters"].clone();
                }
                if !function["description"].is_null() {
                    definition["description"] = function["description"].clone();
                }
                if !function["strict"].is_null() {
                    definition["strict"] = function["strict"].clone();
                }
                let marked = [tool, function]
                    .into_iter()
                    .find(|it| it["cache_control"].is_object());
                cached(definition, marked.unwrap_or(&Value::Null))
            })
            .collect();
        body["tools"] = json!(converted);
        let choice = data.get("tool_choice").unwrap_or(&Value::Null);
        let mut choice = match choice.as_str() {
            Some("auto") | None if choice.is_null() || choice == "auto" => json!({"type":"auto"}),
            Some("required") => json!({"type":"any"}),
            Some("none") => json!({"type":"none"}),
            None if choice["type"] == "function" => {
                json!({"type":"tool","name":string(&choice["function"]["name"],"function name")?})
            }
            _ => bail!("invalid tool choice for Claude"),
        };
        if choice["type"] != "none"
            && data.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false)
        {
            choice["disable_parallel_tool_use"] = json!(true);
        }
        body["tool_choice"] = choice;
    } else {
        ensure!(
            data.get("tool_choice")
                .is_none_or(|value| value.is_null() || value == "none"),
            "tool_choice requires tools"
        );
    }
    Ok(body)
}

/// Reads the usage from a complete response or a final streaming event's response object.
pub fn reported_usage(wire: Wire, api: Api, response: &Value) -> Option<Usage> {
    let raw = &response["usage"];
    match wire {
        Wire::Openai => {
            let (input, output, details) = if api == Api::Responses {
                ("input_tokens", "output_tokens", "input_tokens_details")
            } else {
                (
                    "prompt_tokens",
                    "completion_tokens",
                    "prompt_tokens_details",
                )
            };
            let heard = raw[details]["audio_tokens"].as_u64().unwrap_or(0);
            let said = raw[details
                .replace("input", "output")
                .replace("prompt", "completion")]["audio_tokens"]
                .as_u64()
                .unwrap_or(0);
            let cached = raw[details]["cached_tokens"].as_u64().unwrap_or(0);
            let written = raw[details]["cache_write_tokens"].as_u64().unwrap_or(0);
            let input = raw[input].as_u64()?;
            let output = match raw[output].as_u64() {
                None if matches!(api, Api::Embeddings | Api::Moderations) => 0,
                output => output?,
            };
            // Some servers leave hidden reasoning out of the output count but not the total.
            let beyond_input = raw["total_tokens"]
                .as_u64()
                .and_then(|total| total.checked_sub(input))
                .unwrap_or(0);
            Some(Usage {
                input: input
                    .checked_sub(cached)?
                    .checked_sub(written)?
                    .saturating_sub(heard),
                cache_read: cached,
                cache_write: written,
                cache_write_1h: 0,
                output: output.max(beyond_input).saturating_sub(said),
                web_searches: response["tool_usage"]["web_search"]["num_requests"]
                    .as_u64()
                    .unwrap_or_else(|| {
                        let items = response["output"].as_array().into_iter().flatten();
                        items
                            .filter(|item| {
                                item["type"] == "web_search_call"
                                    && item["action"]["type"] == "search"
                            })
                            .count() as u64
                    }),
                media: MediaUnits {
                    file_searches: response["output"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|item| item["type"] == "file_search_call")
                        .count() as u64,
                    code_runs: response["output"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|item| item["type"] == "code_interpreter_call")
                        .count() as u64,
                    audio_input_tokens: heard,
                    audio_output_tokens: said,
                    ..MediaUnits::default()
                },
            })
        }
        Wire::Anthropic => {
            raw["input_tokens"].as_u64()?;
            raw["output_tokens"].as_u64()?;
            // The totals leave out what it took to summarize the conversation.
            let steps = raw["iterations"].as_array().into_iter().flatten();
            let summaries = steps.filter(|step| step["type"] == "compaction");
            let parts: Vec<&Value> = std::iter::once(raw).chain(summaries).collect();
            let sum = |find: &dyn Fn(&Value) -> &Value| {
                let counts = parts.iter().map(|part| find(part).as_u64().unwrap_or(0));
                counts.fold(0, u64::saturating_add)
            };
            let written = sum(&|part| &part["cache_creation_input_tokens"]);
            let one_hour = sum(&|part| &part["cache_creation"]["ephemeral_1h_input_tokens"]);
            Some(Usage {
                input: sum(&|part| &part["input_tokens"]),
                cache_read: sum(&|part| &part["cache_read_input_tokens"]),
                cache_write: written.checked_sub(one_hour)?,
                cache_write_1h: one_hour,
                output: sum(&|part| &part["output_tokens"]),
                web_searches: raw["server_tool_use"]["web_search_requests"]
                    .as_u64()
                    .unwrap_or(0),
                media: MediaUnits {
                    // The usage doesn't have them.
                    code_runs: response["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|block| is_code(&block["type"]))
                        .count() as u64,
                    ..MediaUnits::default()
                },
            })
        }
    }
}

pub fn client_usage(usage: Usage) -> Value {
    let input = usage.total_input();
    let mut shown = json!({"prompt_tokens":input,"completion_tokens":usage.output,
        "total_tokens":input.saturating_add(usage.output),
        "prompt_tokens_details":{"cached_tokens":usage.cache_read}});
    let written = usage.cache_write.saturating_add(usage.cache_write_1h);
    if written > 0 {
        shown["prompt_tokens_details"]["cache_write_tokens"] = json!(written);
    }
    shown
}

/// Adds how many of the tokens Claude spent on thinking, if it says so.
fn with_thoughts(mut usage: Value, claude: &Value) -> Value {
    let thoughts = &claude["output_tokens_details"]["thinking_tokens"];
    if thoughts.is_u64() {
        usage["completion_tokens_details"] = json!({"reasoning_tokens":thoughts});
    }
    usage
}

fn finish_reason(reason: &Value) -> Value {
    match reason.as_str() {
        Some("max_tokens" | "model_context_window_exceeded") => json!("length"),
        Some("tool_use") => json!("tool_calls"),
        Some("refusal") => json!("content_filter"),
        Some(_) => json!("stop"),
        None => Value::Null,
    }
}

pub fn claude_completion(value: &Value, usage: Option<Usage>, only_json: bool) -> Result<Value> {
    let (mut content, mut thoughts) = (String::new(), String::new());
    let mut tools = Vec::new();
    let mut annotations = Vec::new();
    let parts = value["content"]
        .as_array()
        .context("missing Claude content")?;
    for part in parts {
        match part["type"].as_str() {
            Some("text") => {
                let start = content.chars().count();
                content.push_str(part["text"].as_str().context("missing Claude text")?);
                let end = content.chars().count();
                let sources = part["citations"].as_array().into_iter().flatten();
                let sources = sources.filter(|source| source["url"].is_string());
                annotations.extend(sources.map(|source| cited(source, start, end)));
            }
            Some("web_search_tool_result") if !content.is_empty() => {
                content.push_str(AFTER_SEARCH);
            }
            Some("thinking") => thoughts.push_str(part["thinking"].as_str().unwrap_or_default()),
            Some("tool_use") => tools.push(json!({"id":part["id"],"type":"function",
                "function":{"name":part["name"],"arguments":part["input"].to_string()}})),
            _ => {}
        }
    }
    if only_json {
        let mut json = OnlyJson::default();
        content = json.push(&content) + &json.rest();
    }
    let mut message = json!({"role":"assistant","content":content});
    if !annotations.is_empty() {
        message["annotations"] = json!(annotations);
    }
    if !thoughts.is_empty() {
        message["reasoning_content"] = json!(thoughts);
    }
    if !tools.is_empty() {
        if content.is_empty() {
            message["content"] = Value::Null;
        }
        message["tool_calls"] = json!(tools);
    }
    Ok(json!({
        "id":value["id"],"object":"chat.completion","created":crate::store::now_ms()/1000,
        "model":value["model"],"choices":[{"index":0,"message":message,"finish_reason":finish_reason(&value["stop_reason"])}],
        "usage":usage.map(|usage| with_thoughts(client_usage(usage), &value["usage"]))
    }))
}

pub enum Step {
    Data(Vec<String>),
    Done(Vec<String>),
    UpstreamError(String),
}

pub struct Stream {
    wire: Wire,
    api: Api,
    include_usage: bool,
    usage: Option<Usage>,
    claude_usage: Map<String, Value>,
    claude_id: Value,
    claude_model: Value,
    created: i64,
    tools: BTreeMap<u64, usize>,
    saw_final: bool,
    output: Output,
    /// The service tier that OpenAI used.
    tier: Value,
    response_id: Option<String>,
    ran: Option<Ran>,
    only_json: Option<OnlyJson>,
    /// Characters of the answer so far, those before the current text, and its sources.
    written: usize,
    block_start: usize,
    sources: Vec<Value>,
}

/// The text of an error, in any of the shapes providers use.
pub fn error_message(reply: &Value) -> Option<&str> {
    [
        "/error/message",
        "/0/error/message",
        "/errors/0/message",
        "/message",
        "/Message",
        "/detail",
        "/detail/message",
        "/detail/0/msg",
        "/err_msg",
        "/error",
    ]
    .iter()
    .find_map(|path| reply.pointer(path)?.as_str())
}

/// Whether another model, with a larger context, could take the request that this one refused.
pub fn prompt_too_long(reply: &Value) -> bool {
    let text = error_message(reply).unwrap_or_default();
    reply["error"]["code"] == "context_length_exceeded"
        || [
            "maximum context length",
            "prompt is too long",
            "reduce the length of the messages",
            "input is too long",
            "exceeds the maximum number of tokens",
            "context window",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
}

/// Whether a provider's rules, and not the request, are why it wouldn't answer. Another model can
/// have other rules.
pub fn against_policy(reply: &Value) -> bool {
    let text = error_message(reply)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let error = &reply["error"];
    let codes = [&error["code"], &error["type"], &error["innererror"]["code"]];
    [
        "content_policy_violation",
        "content_filter",
        "moderation_blocked",
        "ResponsibleAIPolicyViolation",
    ]
    .iter()
    .any(|code| codes.iter().any(|found| *found == code))
        || [
            "content policy",
            "content management policy",
            "content filtering policy",
            "violating our usage policy",
            "rejected by our safety system",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
}

/// What a stream has shown so far, for estimating the cost of one that stops early.
struct Output {
    audio_bytes: u64,
    received_bytes: u64,
    web_searches: u32,
    /// Uses of the provider's other tools.
    tool_rounds: u64,
    code_runs: u64,
    /// Time spent on output the provider doesn't send, such as reasoning.
    hidden: Duration,
    hidden_since: Option<Instant>,
    /// Whether the model may write something that it doesn't send.
    thinks: bool,
}

/// Whether a model may reason about a request, which costs output that nobody sees.
pub fn thinks(route: &Route, body: &Value) -> bool {
    let effort = body["reasoning_effort"].as_str();
    let effort = effort.or(body["reasoning"]["effort"].as_str());
    let name = route.model.rsplit('/').next().unwrap_or_default();
    let name = name.to_ascii_lowercase();
    let never = ["gpt-3.5", "gpt-4", "llama-3", "meta-llama-3", "mixtral"];
    effort != Some("none") && !never.iter().any(|start| name.starts_with(start))
}

/// Input tokens that providers may add to a request.
const REQUEST_ALLOWANCE: u64 = 2_048;

/// High estimates for a request whose usage never arrived.
pub struct Estimate {
    /// Set when the provider already reported the input.
    pub input: Option<Usage>,
    pub output_tokens: u64,
    pub audio_tokens: u64,
    pub web_searches: u32,
    pub tool_rounds: u64,
}

impl Estimate {
    /// The most that a prompt probably had. What was held for it also covers what a provider may
    /// add for tools and formats, which is rarely much.
    pub fn likely_input(held: u32) -> u32 {
        const USUAL: u32 = 256;
        held.saturating_sub(REQUEST_ALLOWANCE as u32 - USUAL)
            .max(held.min(USUAL))
    }

    /// Everything that was held, for a request that may still be running at the provider.
    pub fn all(demand: Demand) -> Self {
        Self {
            input: None,
            output_tokens: demand.output_tokens.into(),
            audio_tokens: demand.media.audio_output_tokens,
            web_searches: demand.web_searches,
            tool_rounds: demand.media.tool_rounds,
        }
    }

    /// For a request that produced nothing readable since it was sent. Any searches it was
    /// allowed may have run.
    pub fn hidden(route: &Route, started: Instant, demand: Demand) -> Self {
        Self {
            input: None,
            output_tokens: hidden_tokens(route, started.elapsed()),
            audio_tokens: demand.media.audio_output_tokens,
            web_searches: demand.web_searches,
            tool_rounds: demand.media.tool_rounds,
        }
    }
}

fn hidden_tokens(route: &Route, time: Duration) -> u64 {
    u64::try_from(time.as_millis())
        .unwrap_or(u64::MAX)
        .saturating_mul(route.hidden_tokens_per_second())
        / 1_000
}

impl Output {
    fn set_hidden(&mut self, hidden: bool) {
        match (hidden, self.hidden_since) {
            (true, None) if self.thinks => self.hidden_since = Some(Instant::now()),
            (false, Some(since)) => {
                self.hidden += since.elapsed();
                self.hidden_since = None;
            }
            _ => {}
        }
    }

    fn tokens(&self, route: &Route) -> u64 {
        let open = self
            .hidden_since
            .map_or(Duration::ZERO, |since| since.elapsed());
        // A token has three to four bytes in most texts, and one or two in unusual ones.
        self.received_bytes
            .div_ceil(2)
            .saturating_add(hidden_tokens(route, self.hidden + open))
    }
}

/// Total length of the generated strings in a value.
fn text_bytes(value: &Value) -> u64 {
    match value {
        Value::String(text) => text.len() as u64,
        Value::Array(items) => items.iter().map(text_bytes).sum(),
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| !["type", "signature"].contains(&key.as_str()))
            .map(|(_, value)| text_bytes(value))
            .sum(),
        _ => 0,
    }
}

impl Stream {
    /// `started` is when the request was sent.
    pub fn new(wire: Wire, api: Api, include_usage: bool, started: Instant, thinks: bool) -> Self {
        Self {
            wire,
            api,
            include_usage,
            usage: None,
            claude_usage: Map::new(),
            claude_id: Value::Null,
            claude_model: Value::Null,
            created: crate::store::now_ms() / 1000,
            tools: BTreeMap::new(),
            saw_final: false,
            tier: Value::Null,
            response_id: None,
            ran: None,
            only_json: None,
            written: 0,
            block_start: 0,
            sources: Vec::new(),
            output: Output {
                tool_rounds: 0,
                code_runs: 0,
                audio_bytes: 0,
                received_bytes: 0,
                web_searches: 0,
                hidden: Duration::ZERO,
                hidden_since: thinks.then_some(started),
                thinks,
            },
        }
    }

    pub fn only_json(mut self, only: bool) -> Self {
        self.only_json = only.then(OnlyJson::default);
        self
    }

    /// A part of Claude's text for the client.
    fn text(&mut self, text: &str) -> Option<String> {
        let text = match &mut self.only_json {
            Some(json) => json.push(text),
            None => text.to_owned(),
        };
        self.written += text.chars().count();
        (!text.is_empty()).then(|| self.chunk(json!({"content":text}), Value::Null))
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// The ID of a response, once.
    pub fn take_response_id(&mut self) -> Option<String> {
        self.response_id.take()
    }

    /// Where a model ran code since the last time.
    pub fn take_ran(&mut self) -> Option<Ran> {
        self.ran.take()
    }

    pub fn tier(&self) -> &Value {
        &self.tier
    }

    /// Whether the model has written anything yet.
    pub fn has_output(&self) -> bool {
        self.output.received_bytes > 0
    }

    pub fn estimate(&self, route: &Route) -> Estimate {
        Estimate {
            input: self.claude_usage(),
            output_tokens: self.output.tokens(route),
            // OpenAI bills 20 tokens for a second, which comes as 48,000 bytes in base64.
            audio_tokens: self.output.audio_bytes / 1_600,
            web_searches: self.output.web_searches,
            tool_rounds: self.output.tool_rounds,
        }
    }

    fn claude_usage(&self) -> Option<Usage> {
        if self.wire != Wire::Anthropic {
            return None;
        }
        let mut usage = reported_usage(self.wire, self.api, &json!({"usage":self.claude_usage}))?;
        usage.media.code_runs = self.output.code_runs;
        Some(usage)
    }

    fn track_output(&mut self, event: &Value) {
        let output = &mut self.output;
        match (self.wire, self.api) {
            (Wire::Anthropic, _) => match event["type"].as_str() {
                // Claude reports its input here, before generating anything.
                Some("message_start") => {
                    output.hidden = Duration::ZERO;
                    output.hidden_since = None;
                }
                Some("content_block_start") => {
                    let block = &event["content_block"];
                    // Thinking text may be withheld or summarized.
                    output.set_hidden(block["type"] == "thinking");
                    output.received_bytes += text_bytes(&block["text"])
                        + text_bytes(&block["data"])
                        + text_bytes(&block["name"]);
                    output.code_runs += u64::from(is_code(&block["type"]));
                    if block["type"] == "server_tool_use" {
                        if block["name"] == "web_search" {
                            output.web_searches += 1;
                        } else {
                            output.tool_rounds += 1;
                        }
                    }
                }
                Some("content_block_delta") => {
                    output.received_bytes += text_bytes(&event["delta"]);
                }
                Some("content_block_stop") => output.set_hidden(false),
                _ => {}
            },
            (Wire::Openai, Api::Responses) => match event["type"].as_str() {
                Some("response.output_item.added") => {
                    let kind = &event["item"]["type"];
                    output.set_hidden(kind == "reasoning");
                    let searches = kind == "web_search_call" || kind == "file_search_call";
                    output.web_searches += u32::from(searches);
                    output.tool_rounds += u64::from(kind == "code_interpreter_call");
                }
                Some("response.output_item.done") => {
                    // The model may reason again before the next item appears.
                    output.set_hidden(true);
                }
                Some(kind) if kind.ends_with(".delta") => {
                    output.received_bytes += text_bytes(&event["delta"]);
                }
                _ => {}
            },
            (Wire::Openai, _) => {
                for choice in event["choices"].as_array().into_iter().flatten() {
                    let bytes = choice["delta"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter(|(key, _)| !["role", "audio"].contains(&key.as_str()))
                        .map(|(_, value)| text_bytes(value))
                        .sum::<u64>();
                    let spoken = &choice["delta"]["audio"];
                    let bytes = bytes + text_bytes(&spoken["transcript"]);
                    output.audio_bytes += text_bytes(&spoken["data"]);
                    if bytes > 0 {
                        output.received_bytes += bytes;
                        output.set_hidden(false);
                    }
                }
            }
        }
    }

    pub fn read(&mut self, data: String) -> Result<Step> {
        if self.wire == Wire::Openai && data == "[DONE]" {
            return Ok(Step::Done(vec![data]));
        }
        let value: Value =
            serde_json::from_str(&data).map_err(|_| anyhow!("invalid upstream SSE payload"))?;
        if matches!(self.api, Api::Messages | Api::Responses) {
            self.ran = ran(&value);
        }
        for part in [&value, &value["response"]] {
            if part["service_tier"].is_string() {
                self.tier = part["service_tier"].clone();
            }
        }
        if self.api == Api::Responses {
            self.track_output(&value);
            if value["type"] == "response.created" {
                self.response_id = value["response"]["id"].as_str().map(str::to_owned);
            }
            if let Some(usage) = reported_usage(self.wire, self.api, &value["response"]) {
                self.usage = Some(usage);
            }
            return Ok(match value["type"].as_str() {
                Some("response.completed" | "response.incomplete") => Step::Done(vec![data]),
                Some("response.failed" | "error") => Step::UpstreamError(data),
                _ => Step::Data(vec![data]),
            });
        }
        if !value["error"].is_null() {
            return Ok(Step::UpstreamError(data));
        }
        self.track_output(&value);
        if self.wire == Wire::Openai {
            if let Some(usage) = reported_usage(self.wire, self.api, &value) {
                self.usage = Some(usage);
                if !self.include_usage && value["choices"].as_array().is_some_and(Vec::is_empty) {
                    return Ok(Step::Data(Vec::new()));
                }
            }
            return Ok(Step::Data(vec![data]));
        }

        if self.api == Api::Messages {
            match value["type"].as_str() {
                Some("message_start") => self.merge_usage(&value["message"]["usage"]),
                Some("message_delta") => {
                    self.merge_usage(&value["usage"]);
                    if value["usage"]["output_tokens"].is_u64() {
                        self.usage = self.claude_usage();
                    }
                }
                Some("message_stop") => return Ok(Step::Done(vec![data])),
                _ => {}
            }
            return Ok(Step::Data(vec![data]));
        }

        let mut output = Vec::new();
        match value["type"].as_str() {
            Some("message_start") => {
                self.claude_id = value["message"]["id"].clone();
                self.claude_model = value["message"]["model"].clone();
                self.merge_usage(&value["message"]["usage"]);
                output.push(self.chunk(json!({"role":"assistant","content":""}), Value::Null));
            }
            Some("content_block_start") => {
                let block = &value["content_block"];
                self.block_start = self.written;
                if block["type"] == "web_search_tool_result" && self.written > 0 {
                    output.extend(self.text(AFTER_SEARCH));
                } else if block["type"] == "tool_use" {
                    let index = value["index"]
                        .as_u64()
                        .context("missing Claude tool block index")?;
                    let tool_index = self.tools.len();
                    self.tools.insert(index, tool_index);
                    output.push(self.chunk(json!({"tool_calls":[{"index":tool_index,
                        "id":block["id"],"type":"function","function":{"name":block["name"],"arguments":""}}]}), Value::Null));
                } else if let Some(text) = block["text"].as_str().filter(|text| !text.is_empty()) {
                    output.extend(self.text(text));
                }
            }
            Some("content_block_delta") => {
                let delta = &value["delta"];
                if delta["citation"]["url"].is_string() {
                    self.sources.push(delta["citation"].clone());
                } else if let Some(text) = delta["text"].as_str() {
                    output.extend(self.text(text));
                } else if let Some(thought) = delta["thinking"].as_str() {
                    let delta = json!({"reasoning_content":thought});
                    output.push(self.chunk(delta, Value::Null));
                } else if let Some(arguments) = delta["partial_json"].as_str() {
                    // Claude's own search isn't a call that the client answers.
                    let index = value["index"].as_u64();
                    if let Some(index) = index.and_then(|index| self.tools.get(&index)) {
                        let call = json!({"index":index,"function":{"arguments":arguments}});
                        output.push(self.chunk(json!({"tool_calls":[call]}), Value::Null));
                    }
                }
            }
            Some("content_block_stop") if !self.sources.is_empty() => {
                let (start, end) = (self.block_start, self.written);
                let sources = std::mem::take(&mut self.sources);
                let sources: Vec<_> = sources.iter().map(|it| cited(it, start, end)).collect();
                output.push(self.chunk(json!({"annotations":sources}), Value::Null));
            }
            Some("message_delta") => {
                self.merge_usage(&value["usage"]);
                let reason = finish_reason(&value["delta"]["stop_reason"]);
                if !reason.is_null() {
                    self.saw_final = value["usage"]["output_tokens"].is_u64();
                    let rest = self.only_json.as_mut().map(OnlyJson::rest);
                    if let Some(rest) = rest.filter(|rest| !rest.is_empty()) {
                        output.push(self.chunk(json!({"content":rest}), Value::Null));
                    }
                    output.push(self.chunk(json!({}), reason));
                }
                if self.saw_final {
                    self.usage = self.claude_usage();
                }
            }
            Some("message_stop") => {
                if let Some(usage) = self.usage.filter(|_| self.include_usage) {
                    let mut chunk = self.envelope();
                    chunk["usage"] = with_thoughts(client_usage(usage), &json!(self.claude_usage));
                    output.push(chunk.to_string());
                }
                output.push("[DONE]".into());
                return Ok(Step::Done(output));
            }
            _ => {}
        }
        Ok(Step::Data(output))
    }

    fn merge_usage(&mut self, usage: &Value) {
        if let Some(values) = usage.as_object() {
            self.claude_usage.extend(
                values
                    .iter()
                    .filter(|(_, value)| !value.is_null())
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }
    }

    fn envelope(&self) -> Value {
        json!({"id":self.claude_id,"object":"chat.completion.chunk","created":self.created,
            "model":self.claude_model,"choices":[]})
    }

    fn chunk(&self, delta: Value, reason: Value) -> String {
        let mut chunk = self.envelope();
        chunk["choices"] = json!([{"index":0,"delta":delta,"finish_reason":reason}]);
        if self.include_usage {
            chunk["usage"] = Value::Null;
        }
        chunk.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_that_may_cost_more_than_text_is_recognized() {
        let image = |url: &str| {
            json!({"messages":[{"role":"user","content":[
            {"type":"image_url","image_url":{"url":url}}]}]})
        };
        for (url, always, strict) in [
            ("data:image/png;base64,AA", false, false),
            ("DATA:image/png;base64,AA", false, false),
            ("data:Audio/mp3;base64,AA", true, true),
            ("Data:video/mp4,AA", true, true),
            ("data:;base64,AA", false, true),
            ("https://example.com/talk.mp3", false, true),
            ("gs://bucket/talk", false, true),
        ] {
            assert_eq!(
                has_unlisted_media(&image(url), Files::Unmarked),
                always,
                "{url}"
            );
            assert_eq!(
                has_unlisted_media(&image(url), Files::Recognized),
                strict,
                "{url}"
            );
        }
        let file = json!({"messages":[{"content":[{"type":"file",
            "file":{"filename":"a.pdf","file_data":"data:application/pdf;base64,AA"}}]}]});
        assert!(!has_unlisted_media(&file, Files::Recognized));
        assert!(has_unlisted_media(&file, Files::Images));
        let claude = |kind: &str, source: Value| {
            json!({"messages":[{"content":[
            {"type":kind,"source":source}]}]})
        };
        let pdf = claude(
            "document",
            json!({"type":"base64","media_type":"application/pdf","data":"AA"}),
        );
        assert!(
            !has_unlisted_media(&pdf, Files::Unmarked) && has_unlisted_media(&pdf, Files::Images)
        );
        let picture = claude(
            "image",
            json!({"type":"base64","media_type":"image/png","data":"AA"}),
        );
        assert!(!has_unlisted_media(&picture, Files::Images));
        // The arguments of a tool call can look like anything.
        let call = json!({"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t",
            "name":"n","input":{"content":[{"type":"audio_url","file":{"url":"x"}}]}}]}]});
        assert!(!has_unlisted_media(&call, Files::Images));
        let part = |part: Value| json!({"input":[{"role":"user","content":[part]}]});
        let audio = part(json!({"type":"input_file","file_data":"data:audio/mp3;base64,AA"}));
        assert!(has_unlisted_media(&audio, Files::Unmarked));
        for (field, url) in [
            ("file_url", "https://example.com/talk.mp3"),
            ("file_id", "file-1"),
        ] {
            let linked = part(json!({"type":"input_file",field:url}));
            assert!(
                has_unlisted_media(&linked, Files::Recognized)
                    && !has_unlisted_media(&linked, Files::Unmarked)
            );
        }
        // A tool's result can hold files too.
        let result = json!({"input":[{"type":"function_call_output","call_id":"c","output":[
            {"type":"input_file","file_url":"https://example.com/talk.mp3"}]}]});
        assert!(has_unlisted_media(&result, Files::Recognized));
        let picture = part(json!({"type":"input_image","image_url":"data:image/png;base64,AA"}));
        assert!(!has_unlisted_media(&picture, Files::Recognized));
        // A tool may use these names for anything.
        let tool = json!({"tools":[{"parameters":{"properties":{"image_url":{"type":"audio_url"}}}}],
            "messages":[{"content":"see https://example.com/talk.mp3"}]});
        assert!(!has_unlisted_media(&tool, Files::Recognized));
    }
}

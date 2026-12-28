//! Requests for images, speech, transcription and reranking: the most that each can cost, and
//! what it did cost.

use std::{io, sync::Arc};

use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::{Body, Bytes},
    http::{header, HeaderValue, StatusCode},
    response::{sse::Event, IntoResponse, Response, Sse},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{
    audio,
    config::{Api, CacheWrites, Demand, Provider, Route, Usage},
    extras,
    guard::{self, Guard},
    http::{error, internal},
    media::{MediaPrices, MediaUnits},
    platforms,
    provider::{self, Estimate, Request},
    specialists::{self, Format, USUAL_SIZE},
    translate,
    uploads::Upload,
    upstream::{events, Charge},
};

const IMAGE_FIELDS: [&str; 16] = [
    "background",
    "complexity",
    "input_fidelity",
    "model",
    "moderation",
    "n",
    "output_compression",
    "output_format",
    "partial_images",
    "prompt",
    "quality",
    "response_format",
    "safety_identifier",
    "size",
    "stream",
    "style",
];
const SPEECH_FIELDS: [&str; 8] = [
    "input",
    "instructions",
    "model",
    "response_format",
    "sample_rate",
    "speed",
    "stream_format",
    "voice",
];
const TRANSCRIPTION_FIELDS: [&str; 11] = [
    "chunking_strategy",
    "include",
    "keywords",
    "language",
    "languages",
    "model",
    "prompt",
    "response_format",
    "stream",
    "temperature",
    "timestamp_granularities",
];
const RERANK_FIELDS: [&str; 11] = [
    "documents",
    "max_chunks_per_doc",
    "max_tokens_per_doc",
    "model",
    "priority",
    "query",
    "rank_fields",
    "relevant_spans",
    "return_documents",
    "top_n",
    "truncation",
];

const OCR_FIELDS: [&str; 15] = [
    "bbox_annotation_format",
    "confidence_scores_granularity",
    "document",
    "document_annotation_format",
    "document_annotation_prompt",
    "extract_footer",
    "extract_header",
    "id",
    "image_limit",
    "image_min_size",
    "include_blocks",
    "include_image_base64",
    "model",
    "pages",
    "table_format",
];

/// What is held for a document when the client doesn't say which pages to read.
const MOST_PAGES: u64 = 1_000;

/// Input tokens of one image. No page publishes a limit for the current GPT Image models, which
/// billed at most 1,521 for images of any size in December 2026. Earlier ones could reach 7,400.
const IMAGE_INPUT_TOKENS: u64 = 10_000;
/// Output tokens of an image that is streamed before the final one is ready.
const PARTIAL_IMAGE_TOKENS: u64 = 100;

/// Bounds a request by the highest price that its choices allow, and refuses what has no bound.
pub fn prepare(api: Api, mut body: Value, files: &[Upload], route: &Route) -> Result<Request> {
    if let Some(format) = route.format_for(api) {
        // It's written again when it is sent. Here it shows what the provider can't do.
        specialists::request(format, api, route, &body, files)?;
        let media = route.prices.media.as_deref();
        let by_size = media.is_some_and(|media| !media.micros_per_image.contains_key("any"));
        let has_no_size = matches!(&body["size"], Value::Null) || body["size"] == "auto";
        if format == Format::Fal && route.listing.is_some() && by_size && has_no_size {
            body["size"] = json!(USUAL_SIZE);
        }
    }
    if translate::needed(api, route) {
        return translate::prepare(api, &body, route);
    }
    if !api.is_media() {
        return provider::prepare_for(api, body, route);
    }
    if let Some(platform) = route.platform().filter(|_| route.supports(api)) {
        let media = route.prices.media.as_deref();
        let by_size = media.is_some_and(|media| !media.micros_per_image.contains_key("any"));
        let has_no_size = matches!(&body["size"], Value::Null) || body["size"] == "auto";
        if platform == platforms::Platform::Flux && by_size && has_no_size {
            body["size"] = json!(USUAL_SIZE);
        }
        platforms::check(platform, api, route, &body)?;
    }
    ensure!(
        route.supports(api),
        "{}",
        match api {
            Api::Rerank | Api::RerankV2 =>
                "reranking requires an openai route with the base_url of a server that offers it",
            Api::Ocr => "reading documents requires a mistral route",
            _ => "images and audio require an openai or azure route",
        }
    );
    let nothing = MediaPrices::default();
    let prices = route.prices.media.as_deref().unwrap_or(&nothing);
    let data = body.as_object_mut().context("expected a JSON object")?;
    data.insert("model".into(), json!(route.model));
    let (demand, stream, include_usage) = match api {
        Api::Images | Api::ImageEdits => images(api, data, files, prices, route)?,
        Api::Speech => speech(data, prices, route)?,
        Api::Transcriptions | Api::Translations => transcription(data, files, prices, route)?,
        Api::Rerank | Api::RerankV2 => rerank(data, prices, route)?,
        Api::Ocr => ocr(data, prices, route)?,
        _ => bail!("unsupported request"),
    };
    Ok(Request {
        body,
        stream,
        include_usage,
        demand,
        translation: None,
        shown_as: None,
        default_limit: None,
        without_search: None,
        is_without_search: false,
        compacts: false,
    })
}

/// The demand, whether the reply is a stream, and whether the client reads its events.
type Bounds = (Demand, bool, bool);

fn demand(input: u64, output: u64, media: MediaUnits) -> Result<Demand> {
    Ok(Demand {
        input_tokens: u32::try_from(input).context("the request is too large")?,
        output_tokens: u32::try_from(output).context("the request is too large")?,
        cache: CacheWrites::Unspecified,
        web_searches: 0,
        media,
    })
}

/// Refuses fields that could cost something this gateway can't see. A server with prices set by
/// hand can take any field.
fn known_fields(data: &Map<String, Value>, allowed: &[&str], route: &Route) -> Result<()> {
    // The checks here look for plain names, and a server may read `n[]` as `n`.
    const LISTS: [&str; 4] = [
        "include[]",
        "keywords[]",
        "languages[]",
        "timestamp_granularities[]",
    ];
    for name in data.keys().filter(|name| name.contains('[')) {
        ensure!(
            LISTS.contains(&name.as_str()) || name.starts_with("chunking_strategy["),
            "write the form field {name} without brackets"
        );
    }
    if !route.first_party() && route.provider != Provider::Azure && route.listing.is_none() {
        return Ok(());
    }
    for (name, value) in data {
        // Forms write lists and objects as `name[]` and `name[field]`.
        let name = name.split('[').next().unwrap_or_default();
        ensure!(
            value.is_null()
                || name == "user"
                || allowed.contains(&name)
                || extras::passes(route, name),
            "{name} is not supported by this gateway, which can't tell what it costs"
        );
    }
    Ok(())
}

/// A whole number, which a form sends as text.
fn whole(data: &Map<String, Value>, name: &str) -> Result<Option<u64>> {
    let number = match data.get(name) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) => text.parse().ok(),
        Some(value) => value.as_u64(),
    };
    ensure!(number.is_some(), "{name} must be a whole number");
    Ok(number)
}

fn flag(data: &Map<String, Value>, name: &str) -> Result<bool> {
    match data.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("true") => Ok(true),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("false") => Ok(false),
        _ => bail!("{name} must be true or false"),
    }
}

/// A named option. None means the provider chooses.
fn choice<'a>(data: &'a Map<String, Value>, name: &str) -> Result<Option<&'a str>> {
    match data.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str()).filter(|text| *text != "auto")),
        _ => bail!("{name} must be text"),
    }
}

fn required<'a>(data: &'a Map<String, Value>, name: &str) -> Result<&'a str> {
    data.get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .with_context(|| format!("{name} is required"))
}

fn images(
    api: Api,
    data: &Map<String, Value>,
    files: &[Upload],
    prices: &MediaPrices,
    route: &Route,
) -> Result<Bounds> {
    let mut allowed = IMAGE_FIELDS.to_vec();
    if api == Api::ImageEdits {
        allowed.extend(["images", "mask"]);
    }
    known_fields(data, &allowed, route)?;
    let count = whole(data, "n")?.unwrap_or(1);
    ensure!((1..=10).contains(&count), "n must be from 1 to 10");
    let format = choice(data, "output_format")?;
    ensure!(
        format.is_none_or(|format| ["png", "jpeg", "webp"].contains(&format)),
        "only png, jpeg and webp images have a price that is known beforehand"
    );
    let (quality, size) = (choice(data, "quality")?, choice(data, "size")?);
    let mut sources = files.len() as u64;
    if api == Api::ImageEdits {
        for file in files {
            ensure!(
                ["image", "image[]", "mask"].contains(&file.field.as_str()),
                "unexpected file {}",
                file.field
            );
        }
        let listed = data.get("images").and_then(Value::as_array);
        let mask = data.get("mask").filter(|mask| !mask.is_null());
        for image in listed.into_iter().flatten().chain(mask) {
            // A file ID could name a file of another key.
            ensure!(
                image["image_url"].is_string() && image["file_id"].is_null(),
                "send images as files or with image_url"
            );
            sources += 1;
        }
        ensure!((1..=17).contains(&sources), "send from 1 to 16 images");
    }
    let stream = flag(data, "stream")?;
    // Each image has an event of its own at the end.
    ensure!(
        !stream || count == 1,
        "ask for one image at a time when streaming"
    );
    if route.format_for(api) == Some(Format::Google) {
        let tier = specialists::google_size(size)?.1;
        let each = *prices.image_output_tokens.get(tier).with_context(|| {
            let sizes: Vec<&str> = prices
                .image_output_tokens
                .keys()
                .map(String::as_str)
                .collect();
            format!(
                "this route has no image_output_tokens for {tier}. It has {}",
                sizes.join(", ")
            )
        })?;
        let media = MediaUnits {
            image_input_tokens: sources * IMAGE_INPUT_TOKENS,
            image_output_tokens: each.into(),
            images: 1,
            ..MediaUnits::default()
        };
        // What it thinks before it draws costs as much as text.
        let text = required(data, "prompt")?.len() as u64 + 512 + sources * 64;
        return Ok((
            demand(text, route.max_output_tokens.into(), media)?,
            false,
            true,
        ));
    }
    let whole_images = prices.image_output_micros_per_million.is_none();
    if whole_images {
        let media = MediaUnits {
            images: count,
            image_micros: prices.image_price(quality, size)?,
            ..MediaUnits::default()
        };
        return Ok((demand(0, 0, media)?, stream, true));
    }
    let partial = whole(data, "partial_images")?.unwrap_or(0);
    ensure!(partial <= 3, "partial_images must be from 0 to 3");
    let each = prices.most_image_tokens(quality, size)? + partial * PARTIAL_IMAGE_TOKENS;
    let prompt = required(data, "prompt")?.len() as u64;
    let media = MediaUnits {
        image_input_tokens: sources * IMAGE_INPUT_TOKENS * count,
        image_output_tokens: each * count,
        images: count,
        ..MediaUnits::default()
    };
    // The provider adds a few tokens of its own to the prompt, and some for each image.
    let text = (prompt + 512 + sources * 64) * count;
    Ok((demand(text, 0, media)?, stream, true))
}

fn speech(data: &mut Map<String, Value>, prices: &MediaPrices, route: &Route) -> Result<Bounds> {
    known_fields(data, &SPEECH_FIELDS, route)?;
    let input = required(data, "input")?;
    let wants_events = choice(data, "stream_format")? == Some("sse");
    if prices.characters_micros_per_million.is_some() {
        let media = MediaUnits {
            // At least as many as any way of counting characters gives.
            characters: input.encode_utf16().count() as u64,
            ..MediaUnits::default()
        };
        return Ok((demand(0, 0, media)?, wants_events, wants_events));
    }
    ensure!(
        prices.audio_output_micros_per_million.is_some(),
        "this route has no price for speech"
    );
    let instructions = choice(data, "instructions")?.unwrap_or_default().len();
    let media = MediaUnits {
        // No page publishes a limit. The most in tests was 9 tokens for each byte of a longer
        // text and 50 for a single letter, also when asked to speak slowly with long pauses.
        audio_output_tokens: 500 + 20 * input.len() as u64,
        ..MediaUnits::default()
    };
    let text = (input.len() + instructions + 64) as u64;
    // Only the stream of events reports the tokens.
    data.insert("stream_format".into(), json!("sse"));
    Ok((demand(text, 0, media)?, true, wants_events))
}

fn transcription(
    data: &Map<String, Value>,
    files: &[Upload],
    prices: &MediaPrices,
    route: &Route,
) -> Result<Bounds> {
    known_fields(data, &TRANSCRIPTION_FIELDS, route)?;
    ensure!(
        data.get("url").is_none_or(Value::is_null),
        "send the audio as a file, because this gateway can't measure a link"
    );
    let [file] = files else {
        bail!("send one audio file in the form field `file`");
    };
    ensure!(
        file.field == "file",
        "send the audio in the form field `file`"
    );
    let seconds = audio::seconds(&file.data)?;
    let stream = flag(data, "stream")?;
    if prices.audio_micros_per_hour.is_some() {
        let media = MediaUnits {
            audio_seconds: seconds,
            ..MediaUnits::default()
        };
        return Ok((demand(0, 0, media)?, stream, true));
    }
    ensure!(
        prices.audio_input_micros_per_million.is_some() && route.max_output_tokens > 0,
        "this route has no price for audio, or no max_output_tokens"
    );
    let text: usize = data.values().map(|value| value.to_string().len()).sum();
    // The provider can transcribe a long file in parts, each with the model's full output.
    let parts = if data.keys().any(|name| name.starts_with("chunking")) {
        seconds.div_ceil(30)
    } else {
        1
    };
    let media = MediaUnits {
        // The models bill 10 tokens for a second of audio.
        audio_input_tokens: seconds * 20 + 20,
        ..MediaUnits::default()
    };
    let output = parts * u64::from(route.max_output_tokens);
    Ok((
        demand((text as u64 + 64) * parts, output, media)?,
        stream,
        true,
    ))
}

/// The tokens in a part of a long document, which counts as a document of its own.
const PART: u64 = 500;

/// How many searches are billed for ranking these documents, each with up to 100 of them.
/// The query and the documents are in tokens.
fn searches(route: &Route, query: u64, sizes: &[u64]) -> u64 {
    let parts: u64 = match route.format_for(Api::Rerank) {
        // Google counts what was sent.
        Some(Format::GoogleRanking) => sizes.len() as u64,
        _ => {
            // A part holds the query too, and a long query leaves room for some of the document.
            let room = PART.saturating_sub(query).max(PART / 2);
            sizes.iter().map(|size| size.div_ceil(room)).sum()
        }
    };
    parts.div_ceil(100)
}

/// The searches of a request that was answered, when the answer doesn't say.
fn likely_searches(route: &Route, asked: &Value) -> u64 {
    // English has more than four letters for a token, and other scripts at least two bytes.
    let tokens = |text: &str| {
        let ascii = text.bytes().filter(u8::is_ascii).count();
        (ascii / 4 + (text.len() - ascii) / 2) as u64
    };
    let documents = asked["documents"].as_array().into_iter().flatten();
    let sizes: Vec<u64> = documents
        .map(|document| tokens(&document.to_string()).max(1))
        .collect();
    searches(
        route,
        tokens(asked["query"].as_str().unwrap_or_default()),
        &sizes,
    )
}

fn rerank(data: &Map<String, Value>, prices: &MediaPrices, route: &Route) -> Result<Bounds> {
    known_fields(data, &RERANK_FIELDS, route)?;
    let query = required(data, "query")?.len() as u64;
    let documents = data
        .get("documents")
        .and_then(Value::as_array)
        .filter(|documents| !documents.is_empty())
        .context("documents must be a nonempty array")?;
    let mut sizes = Vec::new();
    for document in documents {
        let text = document.is_string()
            || document
                .as_object()
                .is_some_and(|fields| !fields.is_empty() && fields.values().all(Value::is_string));
        ensure!(
            text && document["image"].is_null(),
            "documents must be text, or objects with text fields"
        );
        sizes.push(document.to_string().len() as u64);
    }
    let Some(_) = prices.rerank_micros_per_search else {
        // The query is read again with every part of a document.
        let read = |size: u64| size + size.div_ceil(PART) * (query + 16);
        let tokens = sizes.into_iter().map(read).sum::<u64>() + 64;
        return Ok((demand(tokens, 0, MediaUnits::default())?, false, false));
    };
    let media = MediaUnits {
        // A token has at least one byte.
        reranks: searches(route, query, &sizes),
        ..MediaUnits::default()
    };
    Ok((demand(0, 0, media)?, false, false))
}

/// How many pages a request names, as `[0, 2]` or as `"0,2-4"`.
fn pages(asked: &Value) -> Result<Option<u64>> {
    const WRONG: &str = "pages must be a list of numbers, or text such as 0,2-4";
    let count = match asked {
        Value::Null => None,
        Value::Array(list) => {
            ensure!(list.iter().all(Value::is_u64), WRONG);
            Some(list.len() as u64)
        }
        Value::String(text) if text.trim().is_empty() => None,
        Value::String(text) => {
            let mut count = 0_u64;
            for part in text.split(',') {
                let (first, last) = part.split_once('-').unwrap_or((part, part));
                let (first, last): (u64, u64) = (
                    first.trim().parse().context(WRONG)?,
                    last.trim().parse().context(WRONG)?,
                );
                let more = last.checked_sub(first).context(WRONG)?;
                count = count.saturating_add(more).saturating_add(1);
            }
            Some(count)
        }
        _ => bail!(WRONG),
    };
    // An empty list may mean all of them.
    Ok(count.filter(|count| *count > 0))
}

/// Whether an address is of a kind of picture that can't have pages, as a PDF or a TIFF can.
fn has_one_page(url: &str) -> bool {
    const KINDS: [&str; 7] = ["png", "jpeg", "jpg", "webp", "gif", "bmp", "avif"];
    let url = url.to_ascii_lowercase();
    if let Some(kind) = url.strip_prefix("data:image/") {
        return KINDS.contains(&kind.split([';', ',']).next().unwrap_or_default());
    }
    let path = reqwest::Url::parse(&url).map(|url| url.path().to_owned());
    path.is_ok_and(|path| {
        path.rsplit_once('.')
            .is_some_and(|(_, kind)| KINDS.contains(&kind))
    })
}

fn ocr(data: &Map<String, Value>, prices: &MediaPrices, route: &Route) -> Result<Bounds> {
    known_fields(data, &OCR_FIELDS, route)?;
    let document = &data.get("document").context("document is required")?;
    let kind = document["type"].as_str().unwrap_or_default();
    // Files belong to the provider's account, which all keys share.
    ensure!(
        document["file_id"].is_null() && kind != "file",
        "send the document as document_url or image_url, which can hold the file itself as \
         data:application/pdf;base64,..."
    );
    let image = &document["image_url"];
    let is_image = !image.is_null();
    ensure!(
        is_image == document["document_url"].is_null(),
        "document needs either a document_url or an image_url"
    );
    let annotated = ["bbox_annotation_format", "document_annotation_format"]
        .iter()
        .any(|name| data.get(*name).is_some_and(|format| !format.is_null()));
    let price = if annotated {
        prices.micros_per_annotated_page
    } else {
        prices.micros_per_page
    };
    let price = price.with_context(|| {
        format!(
            "this route has no price for reading documents{}",
            if annotated { " with annotations" } else { "" }
        )
    })?;
    let asked = pages(data.get("pages").unwrap_or(&Value::Null))?;
    let inside = document["document_url"].as_str();
    let inside = inside
        .filter(|url| url.starts_with("data:"))
        .and_then(provider::pages_in);
    let media = MediaUnits {
        pages: match image.as_str().or(image["url"].as_str()) {
            Some(url) if has_one_page(url) => 1,
            _ => asked
                .unwrap_or(MOST_PAGES)
                .min(inside.unwrap_or(MOST_PAGES)),
        },
        page_micros: u64::try_from(price).context("invalid price of a page")?,
        ..MediaUnits::default()
    };
    Ok((demand(0, 0, media)?, false, false))
}

/// What a finished reply says it used, or what is known without it.
pub fn usage(api: Api, route: &Route, demand: &Demand, reply: &Value) -> Option<Usage> {
    let nothing = MediaPrices::default();
    let prices = route.prices.media.as_deref().unwrap_or(&nothing);
    let raw = &reply["usage"];
    let amount = |value: &Value| value.as_f64().map(|amount| amount.max(0.0).ceil() as u64);
    let known = |media| {
        Some(Usage {
            media,
            ..Usage::default()
        })
    };
    match api {
        Api::Images | Api::ImageEdits => {
            let images = match &reply["data"] {
                Value::Array(images) => images.len() as u64,
                _ => demand.media.images.max(1),
            };
            if prices.image_output_micros_per_million.is_none() {
                return known(MediaUnits {
                    images,
                    ..demand.media
                });
            }
            let (input, output) = (
                amount(&raw["input_tokens"])?,
                amount(&raw["output_tokens"])?,
            );
            let from_images = amount(&raw["input_tokens_details"]["image_tokens"]).unwrap_or(0);
            let text = amount(&raw["output_tokens_details"]["text_tokens"]).unwrap_or(0);
            Some(Usage {
                input: input.checked_sub(from_images)?,
                output: text,
                media: MediaUnits {
                    image_input_tokens: from_images,
                    image_output_tokens: output.checked_sub(text)?,
                    images,
                    ..MediaUnits::default()
                },
                ..Usage::default()
            })
        }
        Api::Speech if prices.characters_micros_per_million.is_some() => known(demand.media),
        Api::Speech => Some(Usage {
            input: amount(&raw["input_tokens"])?,
            media: MediaUnits {
                audio_output_tokens: amount(&raw["output_tokens"])?,
                ..MediaUnits::default()
            },
            ..Usage::default()
        }),
        Api::Transcriptions | Api::Translations if prices.audio_micros_per_hour.is_some() => {
            known(MediaUnits {
                audio_seconds: amount(&raw["seconds"]).unwrap_or(demand.media.audio_seconds),
                ..MediaUnits::default()
            })
        }
        Api::Transcriptions | Api::Translations => {
            let input = amount(&raw["input_tokens"])?;
            let text = amount(&raw["input_token_details"]["text_tokens"]).unwrap_or(0);
            Some(Usage {
                input: text,
                output: amount(&raw["output_tokens"])?,
                media: MediaUnits {
                    audio_input_tokens: input.checked_sub(text)?,
                    ..MediaUnits::default()
                },
                ..Usage::default()
            })
        }
        Api::Rerank | Api::RerankV2 => {
            let billed = &reply["meta"]["billed_units"];
            if prices.rerank_micros_per_search.is_some() {
                return known(MediaUnits {
                    // OpenRouter has them with the rest of the usage.
                    reranks: amount(&billed["search_units"])
                        .or_else(|| amount(&raw["search_units"]))?,
                    ..MediaUnits::default()
                });
            }
            // Jina and others report usage as OpenAI's embeddings do.
            Some(Usage {
                input: amount(&billed["input_tokens"])
                    .or_else(|| amount(&raw["total_tokens"]))
                    .or_else(|| amount(&raw["prompt_tokens"]))?,
                ..Usage::default()
            })
        }
        Api::Ocr => {
            let listed = reply["pages"].as_array().map(|pages| pages.len() as u64);
            known(MediaUnits {
                pages: amount(&reply["usage_info"]["pages_processed"]).or(listed)?,
                ..demand.media
            })
        }
        _ => None,
    }
}

/// Passes on a successful reply and settles its cost.
pub async fn respond(
    response: reqwest::Response,
    charge: Charge,
    prepared: &Request,
    api: Api,
    guard: Option<&Arc<Guard>>,
) -> Response {
    // Only these answers are texts.
    let has_text = matches!(api, Api::Transcriptions | Api::Translations | Api::Ocr);
    let guard = guard.filter(|_| has_text);
    let mut content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let kind = content_type.to_str().unwrap_or_default().to_owned();
    if kind.starts_with("text/event-stream") {
        if api == Api::Speech && !prepared.include_usage {
            return sound(response, charge, &prepared.body);
        }
        return stream(response, charge, api, guard.cloned());
    }
    let known = usage(api, &charge.route, &charge.demand, &Value::Null);
    let estimate = || Estimate::hidden(&charge.route, charge.started, charge.demand);
    if api == Api::Speech {
        // The cost is certain before the sound has arrived.
        if charge.settle("completed", known, estimate()).is_err() {
            return internal(api);
        }
        let body = Body::from_stream(response.bytes_stream());
        return ([(header::CONTENT_TYPE, content_type)], body).into_response();
    }
    let Ok(mut bytes) = response.bytes().await else {
        if charge.settle("interrupted", known, estimate()).is_err() {
            return internal(api);
        }
        return error(
            api,
            StatusCode::BAD_GATEWAY,
            "upstream_body",
            "The model provider response was interrupted.",
        );
    };
    // Subtitles and plain text say nothing about usage.
    let mut reply = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let format = charge.route.format_for(api);
    if let Some(format) = format {
        reply = specialists::answer(format, api, reply);
    }
    let ranks = matches!(api, Api::Rerank | Api::RerankV2);
    if ranks && reply.is_object() && format.is_some_and(|format| format != Format::Voyage) {
        specialists::ranked(&prepared.body, &mut reply);
        reply["model"] = json!(charge.route.model);
    }
    let mut used = usage(api, &charge.route, &charge.demand, &reply);
    let mut estimated = estimate();
    if ranks && used.is_none() {
        let media = charge.route.prices.media.as_deref();
        let by_search = media.is_some_and(|media| media.rerank_micros_per_search.is_some());
        let likely = by_search.then(|| Usage {
            media: MediaUnits {
                reranks: likely_searches(&charge.route, &prepared.body)
                    .min(charge.demand.media.reranks),
                ..MediaUnits::default()
            },
            ..Usage::default()
        });
        // Google charges for the documents that were sent. Elsewhere it depends on their length.
        match format {
            Some(Format::GoogleRanking) => used = likely,
            _ => estimated.input = likely,
        }
    }
    if charge.settle("completed", used, estimated).is_err() {
        return internal(api);
    }
    if format.is_some() {
        let (text, kind) = match api {
            Api::Transcriptions => specialists::written(&prepared.body, reply),
            _ => (reply.to_string(), "application/json"),
        };
        content_type = HeaderValue::from_static(kind);
        reply = match kind {
            "application/json" => serde_json::from_str(&text).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        bytes = text.into();
    }
    if let Some(guard) = guard {
        let checked = match reply.is_object() {
            true => {
                let mut reply = reply;
                let checked = guard.answer(&mut reply).await;
                bytes = reply.to_string().into();
                checked
            }
            false => {
                let mut text = String::from_utf8_lossy(&bytes).into_owned();
                let checked = guard.answer_text(&mut text).await;
                bytes = text.into();
                checked
            }
        };
        charge.guarded(guard);
        if let Err(stop) = checked {
            return error(api, stop.status(), stop.code, &stop.message);
        }
    }
    ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
}

/// Reads a stream to its end, also when the client has gone, because the provider bills the
/// whole work and reports it last. Each event goes to `pass_on` after its usage is settled.
async fn follow(
    response: reqwest::Response,
    charge: Charge,
    api: Api,
    mut pass_on: impl AsyncFnMut(String, &Value, String),
) -> Result<()> {
    let mut events = events(response, charge.route.provider);
    let mut settled = false;
    let estimate = || Estimate::hidden(&charge.route, charge.started, charge.demand);
    while let Some(Ok((name, data))) = events.next().await {
        let value = serde_json::from_str(&data).unwrap_or(Value::Null);
        let kind = value["type"].as_str().unwrap_or_default();
        let last = kind.ends_with(".completed") || kind.ends_with(".done");
        if !settled && last {
            let used = usage(api, &charge.route, &charge.demand, &value);
            charge.settle("completed", used, estimate())?;
            settled = true;
        } else if !settled && !value["error"].is_null() {
            charge.settle("provider_error", None, estimate())?;
            settled = true;
        }
        pass_on(name, &value, data).await;
    }
    if !settled {
        charge.settle("interrupted", None, estimate())?;
        bail!("the stream was interrupted");
    }
    Ok(())
}

fn stream(
    response: reqwest::Response,
    charge: Charge,
    api: Api,
    guard: Option<Arc<Guard>>,
) -> Response {
    let (send, receive) = mpsc::channel::<Result<Event, io::Error>>(4);
    tokio::spawn(async move {
        let client = send.clone();
        let noted = guard.as_ref().map(|_| charge.notes());
        let mut checker = guard.clone().map(|guard| guard::Stream::new(guard, api));
        let mut stopped = false;
        let followed = follow(response, charge, api, async move |name, _, data| {
            if stopped {
                return;
            }
            let mut events = vec![data];
            if let Some(checker) = &mut checker {
                let (checked, stop) = checker.step(events).await;
                events = checked;
                stopped = stop.is_some();
                events.extend(stop.map(|stop| checker.refusal(&stop)));
            }
            for data in events {
                let event = Event::default().data(data);
                let event = if name == "message" {
                    event
                } else {
                    event.event(&name)
                };
                let _ = client.send(Ok(event)).await;
            }
        });
        let followed = followed.await;
        if let (Some(note), Some(guard)) = (noted, &guard) {
            note(guard);
        }
        if let Err(err) = followed {
            let _ = send.send(Err(io::Error::other(err.to_string()))).await;
        }
    });
    Sse::new(ReceiverStream::new(receive)).into_response()
}

/// Turns speech events back into the sound file that the client asked for.
fn sound(response: reqwest::Response, charge: Charge, body: &Value) -> Response {
    let content_type = match body["response_format"].as_str() {
        Some("opus") => "audio/ogg",
        Some("aac") => "audio/aac",
        Some("flac") => "audio/flac",
        Some("wav") => "audio/wav",
        Some("pcm") => "audio/pcm",
        _ => "audio/mpeg",
    };
    let (send, receive) = mpsc::channel::<Result<Bytes, io::Error>>(4);
    tokio::spawn(async move {
        let client = send.clone();
        let followed = follow(response, charge, Api::Speech, async move |_, value, _| {
            let piece = value["audio"].as_str().map(|audio| STANDARD.decode(audio));
            let piece = match piece {
                Some(Ok(piece)) => Ok(piece.into()),
                None if value["error"].is_null() => return,
                _ => Err(io::Error::other("the model provider failed")),
            };
            let _ = client.send(piece).await;
        });
        if let Err(err) = followed.await {
            let _ = send.send(Err(io::Error::other(err.to_string()))).await;
        }
    });
    let body = Body::from_stream(ReceiverStream::new(receive));
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

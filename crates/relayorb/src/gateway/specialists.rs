//! Providers of speech, images and embeddings that have formats of their own. Clients keep using OpenAI's
//! endpoints, and the requests and answers are rewritten on the way.

use anyhow::{bail, ensure, Context, Result};
use axum::http::HeaderValue;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Map, Value};

use super::{
    audio,
    config::{Api, RouteSettings},
    extras,
    media::dimensions,
    uploads::Upload,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Assemblyai,
    Voyage,
    Deepgram,
    Elevenlabs,
    Fal,
    Recraft,
    /// Images of Google's, which its API in OpenAI's format has no exact costs for.
    Google,
    /// Reranking at providers whose other models have OpenAI's or Anthropic's format.
    BedrockRanking,
    DeepinfraRanking,
    GoogleRanking,
}

/// What a route of Deepgram's has after a model that hears several languages in one recording,
/// which costs more.
const MULTILINGUAL: &str = ":multilingual";

const OPENAI_VOICES: [(&str, &str); 13] = [
    // To the voices that every ElevenLabs account has.
    ("alloy", "SAz9YHcvj6GT2YYXdXww"),
    ("ash", "TX3LPaxmHKxFdv7VOQHJ"),
    ("ballad", "JBFqnCBsd6RMkjVDRZzb"),
    ("cedar", "nPczCjzI2devNBz1zQrb"),
    ("coral", "cgSgspJ2msm6clMCkdW9"),
    ("echo", "iP95p4xoKVk53GoZ742B"),
    ("fable", "Xb7hH8MSUJpSbSDYk0k2"),
    ("marin", "hpp4J3VqNfWAUOO0d1Us"),
    ("nova", "EXAVITQu4vr4xnSDxMaL"),
    ("onyx", "pNInz6obpgDQGcFmaJgB"),
    ("sage", "XrExE9yKIg1WjnnlVkGX"),
    ("shimmer", "FGY2WhTYpPnrIDTdsKH5"),
    ("verse", "onwK4e9ZLuTAKqWW03F9"),
];

/// A request in the provider's own format.
pub struct Sent {
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Content,
}

pub enum Content {
    Json(Value),
    Form(Value, Vec<Upload>),
    File(Upload),
}

impl Format {
    pub fn offers(self, api: Api) -> bool {
        match self {
            Self::Assemblyai => api == Api::Transcriptions,
            Self::Voyage => matches!(api, Api::Embeddings | Api::Rerank | Api::RerankV2),
            Self::Deepgram | Self::Elevenlabs => {
                matches!(api, Api::Speech | Api::Transcriptions)
            }
            Self::Fal | Self::Recraft => api == Api::Images,
            Self::Google => matches!(api, Api::Images | Api::ImageEdits),
            Self::BedrockRanking | Self::DeepinfraRanking | Self::GoogleRanking => {
                matches!(api, Api::Rerank | Api::RerankV2)
            }
        }
    }

    /// What it is for, in the message to a client that asks for something else.
    pub fn purpose(self) -> &'static str {
        match self {
            Self::Assemblyai => "transcription",
            Self::Voyage => "embeddings and reranking",
            Self::Deepgram | Self::Elevenlabs => "speech and transcription",
            Self::Fal | Self::Recraft | Self::Google => "making images",
            Self::BedrockRanking | Self::DeepinfraRanking | Self::GoogleRanking => "reranking",
        }
    }

    /// A path that costs nothing and refuses a wrong key.
    pub fn key_check(self) -> Option<&'static str> {
        match self {
            Self::Deepgram => Some("/projects"),
            Self::Elevenlabs => Some("/models"),
            Self::Recraft => Some("/users/me"),
            _ => None,
        }
    }

    pub fn key_header(self, key: &HeaderValue) -> Result<(&'static str, HeaderValue)> {
        let after = |scheme: &[u8]| HeaderValue::from_bytes(&[scheme, key.as_bytes()].concat());
        let (name, mut value) = match self {
            Self::Assemblyai => ("authorization", key.clone()),
            Self::Voyage
            | Self::Recraft
            | Self::BedrockRanking
            | Self::DeepinfraRanking
            | Self::GoogleRanking => ("authorization", after(b"Bearer ")?),
            Self::Fal => ("authorization", after(b"Key ")?),
            Self::Deepgram => ("authorization", after(b"Token ")?),
            Self::Elevenlabs => ("xi-api-key", key.clone()),
            Self::Google => ("x-goog-api-key", key.clone()),
        };
        value.set_sensitive(true);
        Ok((name, value))
    }
}

/// Writes a request in OpenAI's format in the provider's, or says what the provider lacks.
pub fn request(
    format: Format,
    api: Api,
    route: &RouteSettings,
    body: &Value,
    files: &[Upload],
) -> Result<Sent> {
    let fields = body.as_object().context("expected a JSON object")?;
    let mut asked = Asked {
        fields: fields.clone(),
        route,
    };
    asked.take("model");
    asked.take("user");
    match (format, api) {
        (Format::Assemblyai, Api::Transcriptions) => assemblyai_transcription(asked, files),
        (Format::Voyage, Api::Embeddings) => voyage_embeddings(asked),
        (Format::Voyage, Api::Rerank | Api::RerankV2) => voyage_rerank(asked),
        (Format::Deepgram, Api::Speech) => deepgram_speech(asked),
        (Format::Deepgram, Api::Transcriptions) => deepgram_transcription(asked, files),
        (Format::Elevenlabs, Api::Speech) => elevenlabs_speech(asked),
        (Format::Elevenlabs, Api::Transcriptions) => elevenlabs_transcription(asked, files),
        (Format::Fal, Api::Images) => fal_image(asked),
        (Format::Recraft, Api::Images) => recraft_image(asked),
        (Format::Google, Api::Images | Api::ImageEdits) => google_image(asked, files),
        (
            Format::BedrockRanking | Format::DeepinfraRanking | Format::GoogleRanking,
            Api::Rerank | Api::RerankV2,
        ) => ranking(format, asked),
        _ => bail!("{} is for {}", route.provider.title(), format.purpose()),
    }
}

/// The fields of a request that nobody has read yet.
struct Asked<'a> {
    fields: Map<String, Value>,
    route: &'a RouteSettings,
}

impl Asked<'_> {
    /// An empty value is the same as none.
    fn take(&mut self, name: &str) -> Option<Value> {
        let value = self.fields.shift_remove(name)?;
        let is_empty =
            value.is_null() || value == "" || value.as_array().is_some_and(Vec::is_empty);
        (!is_empty).then_some(value)
    }

    fn text(&mut self, name: &str) -> Result<Option<String>> {
        self.take(name)
            .map(|value| {
                let text = value.as_str().map(str::to_owned);
                text.with_context(|| format!("{name} must be text"))
            })
            .transpose()
    }

    /// The provider's own fields that the owner of the route allows. Anything else that is left is
    /// something the provider can't do.
    fn rest(self) -> Result<Map<String, Value>> {
        for (name, value) in &self.fields {
            ensure!(
                extras::passes(self.route, name) || value.is_null(),
                "{} doesn't take {name} from this gateway",
                self.route.provider.title()
            );
        }
        let sent = self.fields.into_iter();
        Ok(sent.filter(|(_, value)| !value.is_null()).collect())
    }

    /// The same as text for a query.
    fn rest_as_query(self, query: &mut Vec<(String, String)>) -> Result<()> {
        for (name, value) in self.rest()? {
            let values = match value {
                Value::Array(values) => values,
                value => vec![value],
            };
            for value in values {
                let text = value.as_str().map(str::to_owned);
                query.push((name.clone(), text.unwrap_or_else(|| value.to_string())));
            }
        }
        Ok(())
    }
}

fn with(mut fields: Map<String, Value>, more: Value) -> Value {
    if let Value::Object(more) = more {
        fields.extend(more.into_iter().filter(|(_, value)| !value.is_null()));
    }
    Value::Object(fields)
}

fn voyage_embeddings(mut asked: Asked) -> Result<Sent> {
    let input = asked.take("input").context("input is required")?;
    let is_text = input.is_string()
        || input
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string));
    ensure!(is_text, "Voyage AI embeds text, not tokens. Send strings");
    let size = asked.take("dimensions");
    // Numbers are what it sends when nobody asks.
    let encoding = asked.take("encoding_format").filter(|kind| kind != "float");
    let mut own = Map::new();
    for name in [
        "input_type",
        "output_dimension",
        "output_dtype",
        "truncation",
    ] {
        own.extend(asked.take(name).map(|value| (name.to_owned(), value)));
    }
    let model = asked.route.model.clone();
    own.extend(asked.rest()?);
    let body =
        json!({"model":model,"input":input,"output_dimension":size,"encoding_format":encoding});
    Ok(Sent {
        path: "/embeddings".to_owned(),
        query: Vec::new(),
        body: Content::Json(with(own, body)),
    })
}

/// The documents to rank, as plain texts.
fn texts(asked: &mut Asked) -> Result<Vec<String>> {
    let documents = asked.take("documents");
    let documents = documents
        .as_ref()
        .and_then(Value::as_array)
        .context("documents must be a nonempty array")?;
    let text = |document: &Value| match document {
        Value::String(text) => Some(text.clone()),
        document => document["text"].as_str().map(str::to_owned),
    };
    let documents: Option<Vec<String>> = documents.iter().map(text).collect();
    let title = asked.route.provider.title();
    documents.with_context(|| format!("{title} reranks documents that are texts"))
}

/// A request to rank texts, at providers that answer with scores alone. `ranked` adds the texts.
fn ranking(format: Format, mut asked: Asked) -> Result<Sent> {
    let documents = texts(&mut asked)?;
    let query = asked.text("query")?.context("query is required")?;
    let top = asked.take("top_n");
    ensure!(
        top.as_ref().is_none_or(|top| top.as_u64() > Some(0)),
        "top_n must be a whole number above 0"
    );
    asked.take("return_documents");
    let route = asked.route;
    let rest = asked.rest()?;
    let body = match format {
        Format::BedrockRanking => {
            ensure!(
                route.base_url.is_some() || route.key_variable().is_none(),
                "Amazon's API keys for Bedrock don't work for reranking. Use AWS credentials: leave \
                 key_env out of this route"
            );
            // Amazon wants no more results than documents.
            let top = top.and_then(|top| top.as_u64());
            let top = top.map(|top| top.min(documents.len() as u64));
            let sources = documents.into_iter().map(|text| {
                json!({"type":"INLINE","inlineDocumentSource":
                    {"type":"TEXT","textDocument":{"text":text}}})
            });
            let mut model = json!({"modelArn":route.ranking_model()});
            if !rest.is_empty() {
                model["additionalModelRequestFields"] = Value::Object(rest);
            }
            let mut settings = json!({"modelConfiguration":model});
            if let Some(top) = top {
                settings["numberOfResults"] = json!(top);
            }
            json!({"queries":[{"type":"TEXT","textQuery":{"text":query}}],
                "sources":sources.collect::<Vec<_>>(),
                "rerankingConfiguration":{"type":"BEDROCK_RERANKING_MODEL",
                    "bedrockRerankingConfiguration":settings}})
        }
        Format::GoogleRanking => {
            let records = documents.into_iter().enumerate();
            let records =
                records.map(|(index, text)| json!({"id":index.to_string(),"content":text}));
            let body = json!({"model":route.model.trim_start_matches("google/"),"query":query,"topN":top,
                "records":records.collect::<Vec<_>>(),"ignoreRecordDetailsInResponse":true});
            with(rest, body)
        }
        // It wants a query for every document.
        _ => with(
            rest,
            json!({"queries":vec![query; documents.len()],"documents":documents}),
        ),
    };
    Ok(Sent {
        path: String::new(),
        query: Vec::new(),
        body: Content::Json(body),
    })
}

/// Finishes the answer of `ranking` with what the client asked for.
pub fn ranked(asked: &Value, reply: &mut Value) {
    let Some(results) = reply["results"].as_array_mut() else {
        return;
    };
    if let Some(top) = asked["top_n"].as_u64() {
        results.truncate(usize::try_from(top).unwrap_or(usize::MAX));
    }
    if asked["return_documents"] != true {
        return;
    }
    for result in results {
        let index = result["index"].as_u64().unwrap_or(u64::MAX);
        let document = &asked["documents"][usize::try_from(index).unwrap_or(usize::MAX)];
        let text = document.as_str().or(document["text"].as_str());
        result["document"] = json!({"text":text});
    }
}

fn voyage_rerank(mut asked: Asked) -> Result<Sent> {
    let documents = texts(&mut asked)?;
    let mut body = json!({"model":asked.route.model,"documents":documents});
    for (name, own) in [
        ("query", "query"),
        ("top_n", "top_k"),
        ("return_documents", "return_documents"),
        ("truncation", "truncation"),
    ] {
        if let Some(value) = asked.take(name) {
            body[own] = value;
        }
    }
    Ok(Sent {
        path: "/rerank".to_owned(),
        query: Vec::new(),
        body: Content::Json(with(asked.rest()?, body)),
    })
}

/// Reads the settings of speech that both providers lack.
fn only_sound(asked: &mut Asked) -> Result<()> {
    let title = asked.route.provider.title();
    ensure!(
        asked
            .text("stream_format")?
            .is_none_or(|kind| kind == "audio"),
        "{title} streams the sound itself, not events. Leave out stream_format"
    );
    ensure!(
        asked.take("instructions").is_none(),
        "{title} takes no instructions on how to speak"
    );
    Ok(())
}

/// The part of a Deepgram voice's name that decides its price.
fn family(voice: &str) -> &str {
    if voice.starts_with("aura-2-") {
        return "aura-2";
    }
    voice.split('-').next().unwrap_or_default()
}

fn deepgram_speech(mut asked: Asked) -> Result<Sent> {
    only_sound(&mut asked)?;
    let input = asked.text("input")?.context("input is required")?;
    // Its models are voices. OpenAI's clients always name a voice, so theirs mean the route's.
    let mut model = asked.route.model.clone();
    if let Some(voice) = asked.text("voice")? {
        if !OPENAI_VOICES.iter().any(|(name, _)| *name == voice) {
            ensure!(
                voice.contains('-') && family(&voice) == family(&model),
                "voice must be another voice like the route's {model}, or be left out"
            );
            model = voice;
        }
    }
    let format = asked.text("response_format")?;
    let format: &[(&str, &str)] = match format.as_deref().unwrap_or("mp3") {
        "mp3" => &[("encoding", "mp3")],
        "opus" => &[("encoding", "opus"), ("container", "ogg")],
        "aac" => &[("encoding", "aac")],
        "flac" => &[("encoding", "flac")],
        "wav" => &[("encoding", "linear16"), ("container", "wav")],
        "pcm" => &[("encoding", "linear16"), ("container", "none")],
        other => bail!("Deepgram has no {other}. Use mp3, opus, aac, flac, wav or pcm"),
    };
    let mut query = vec![("model".to_owned(), model)];
    query.extend(
        format
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    if let Some(speed) = asked
        .take("speed")
        .filter(|speed| speed.as_f64() != Some(1.0))
    {
        query.push(("speed".to_owned(), speed.to_string()));
    }
    asked.rest_as_query(&mut query)?;
    Ok(Sent {
        path: "/speak".to_owned(),
        query,
        body: Content::Json(json!({"text":input})),
    })
}

/// Reads the settings of a transcription that both providers lack, and returns the file.
fn only_words(asked: &mut Asked, files: &[Upload]) -> Result<Upload> {
    let title = asked.route.provider.title();
    let format = asked.text("response_format")?;
    ensure!(
        format.is_none_or(|kind| FORMATS.contains(&kind.as_str())),
        "response_format can be {}",
        FORMATS.join(", ")
    );
    ensure!(
        asked.take("prompt").is_none(),
        "{title} takes no prompt for a transcription"
    );
    let streams = asked.take("stream");
    ensure!(
        streams.is_none_or(|value| value == false || value == "false"),
        "{title} can't stream a transcription here. Leave out stream"
    );
    // The answer has what this asks for.
    for name in ["timestamp_granularities", "timestamp_granularities[]"] {
        asked.take(name);
    }
    files.first().cloned().context("send one audio file")
}

const FORMATS: [&str; 5] = ["json", "text", "verbose_json", "srt", "vtt"];

fn deepgram_transcription(mut asked: Asked, files: &[Upload]) -> Result<Sent> {
    let file = only_words(&mut asked, files)?;
    // It has no such setting, and no other changes the words less.
    asked.take("temperature");
    let apart = asked.take("multichannel");
    ensure!(
        apart.is_none_or(|value| value == false || value == "false"),
        "multichannel costs more for each channel, and the answer has room for one"
    );
    let model = &asked.route.model;
    let several = model.strip_suffix(MULTILINGUAL);
    let mut query = vec![
        ("model".to_owned(), several.unwrap_or(model).to_owned()),
        ("smart_format".to_owned(), "true".to_owned()),
    ];
    let language = asked.text("language")?;
    ensure!(
        several.is_some() || asked.route.prices.is_some() || language.as_deref() != Some("multi"),
        "several languages in one recording cost more. Use the model {}{MULTILINGUAL}",
        asked.route.model
    );
    query.push(match (several, language) {
        (Some(_), _) => ("language".to_owned(), "multi".to_owned()),
        (None, Some(language)) => ("language".to_owned(), language),
        (None, None) => ("detect_language".to_owned(), "true".to_owned()),
    });
    asked.rest_as_query(&mut query)?;
    Ok(Sent {
        path: "/listen".to_owned(),
        query,
        body: Content::File(file),
    })
}

fn elevenlabs_speech(mut asked: Asked) -> Result<Sent> {
    only_sound(&mut asked)?;
    let input = asked.text("input")?.context("input is required")?;
    let voice = asked.text("voice")?.context("voice is required")?;
    let known = OPENAI_VOICES.iter().find(|(name, _)| *name == voice);
    let voice = known.map_or(voice.as_str(), |(_, id)| id);
    ensure!(
        voice.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "voice must be the ID of an ElevenLabs voice, or a voice of OpenAI's such as alloy"
    );
    let format = asked.text("response_format")?;
    let format = match format.as_deref().unwrap_or("mp3") {
        "mp3" => "mp3_44100_128",
        "opus" => "opus_48000_64",
        "pcm" => "pcm_24000",
        "wav" => "wav_24000",
        other => bail!("ElevenLabs has no {other}. Use mp3, opus, wav or pcm"),
    };
    let mut body = json!({"text":input,"model_id":asked.route.model});
    let mut settings = asked.take("voice_settings").unwrap_or(json!({}));
    if let Some(speed) = asked
        .take("speed")
        .filter(|speed| speed.as_f64() != Some(1.0))
    {
        ensure!(settings.is_object(), "voice_settings must be an object");
        settings["speed"] = speed;
    }
    if settings != json!({}) {
        body["voice_settings"] = settings;
    }
    Ok(Sent {
        path: format!("/text-to-speech/{voice}"),
        query: vec![("output_format".to_owned(), format.to_owned())],
        body: Content::Json(with(asked.rest()?, body)),
    })
}

fn elevenlabs_transcription(mut asked: Asked, files: &[Upload]) -> Result<Sent> {
    let file = only_words(&mut asked, files)?;
    let body = json!({
        "model_id":asked.route.model,
        "language_code":asked.take("language"),
        "temperature":asked.take("temperature"),
        // OpenAI's models write only what is said.
        "tag_audio_events":false,
    });
    Ok(Sent {
        path: "/speech-to-text".to_owned(),
        query: Vec::new(),
        body: Content::Form(with(asked.rest()?, body), vec![file]),
    })
}

/// The model goes in a header, which `upstream` adds.
fn assemblyai_transcription(mut asked: Asked, files: &[Upload]) -> Result<Sent> {
    let format = asked.fields.get("response_format").and_then(Value::as_str);
    let timed = format.is_some_and(|format| ["verbose_json", "srt", "vtt"].contains(&format));
    let mut file = only_words(&mut asked, files)?;
    // It has no such setting, and no other changes the words less.
    asked.take("temperature");
    let mut config = json!({});
    if let Some(language) = asked.text("language")? {
        config["language_codes"] = json!([language]);
    }
    if timed {
        config["timestamps"] = json!(true);
    }
    let config = with(asked.rest()?, config).to_string();
    let settings = Upload {
        field: "config".to_owned(),
        filename: String::new(),
        content_type: Some("application/json".to_owned()),
        data: config.into(),
    };
    file.field = "audio".to_owned();
    // It goes by the type, and clients often send a general one.
    file.content_type = Some(audio::content_type(&file.data).to_owned());
    Ok(Sent {
        path: "/transcribe".to_owned(),
        query: Vec::new(),
        body: Content::Form(json!({}), vec![settings, file]),
    })
}

/// Leaves out what only asks for the usual image.
fn only_image(asked: &mut Asked) {
    for (name, usual) in [
        ("quality", &["auto", "standard"][..]),
        ("style", &["natural", "vivid"]),
        ("background", &["auto"]),
        ("moderation", &["auto", "low"]),
        ("size", &["auto"]),
    ] {
        let is_usual = |value: &Value| value.as_str().is_some_and(|text| usual.contains(&text));
        if asked.fields.get(name).is_some_and(is_usual) {
            asked.fields.shift_remove(name);
        }
    }
    if asked.fields.get("stream") == Some(&json!(false)) {
        asked.fields.shift_remove("stream");
    }
}

/// The size of an image when a client names none, because a listed price can depend on it.
pub const USUAL_SIZE: &str = "1024x1024";

fn fal_image(mut asked: Asked) -> Result<Sent> {
    only_image(&mut asked);
    let model = asked.route.model.clone();
    ensure!(
        model.split('/').all(|part| {
            let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
            !part.is_empty() && !part.starts_with('.') && part.bytes().all(is_plain)
        }),
        "{model} is no model of fal's"
    );
    let mut body = json!({"prompt":asked.text("prompt")?.context("prompt is required")?});
    if let Some(size) = asked.text("size")? {
        let (width, height) =
            dimensions(&size).with_context(|| format!("size {size} isn't a width and height"))?;
        body["image_size"] = json!({"width":width,"height":height});
    }
    if let Some(count) = asked.take("n").filter(|count| *count != 1) {
        body["num_images"] = count;
    }
    if let Some(format) = asked.take("output_format") {
        body["output_format"] = format;
    }
    if asked.text("response_format")?.as_deref() == Some("b64_json") {
        // The image comes in the answer instead of a link.
        body["sync_mode"] = json!(true);
    }
    Ok(Sent {
        path: format!("/{model}"),
        query: Vec::new(),
        body: Content::Json(with(asked.rest()?, body)),
    })
}

/// The shape and the resolution that Google has for a size. It takes no pixels.
pub fn google_size(size: Option<&str>) -> Result<(Option<&'static str>, &'static str)> {
    const SHAPES: [(&str, f64, f64); 10] = [
        ("1:1", 1.0, 1.0),
        ("2:3", 2.0, 3.0),
        ("3:2", 3.0, 2.0),
        ("3:4", 3.0, 4.0),
        ("4:3", 4.0, 3.0),
        ("4:5", 4.0, 5.0),
        ("5:4", 5.0, 4.0),
        ("9:16", 9.0, 16.0),
        ("16:9", 16.0, 9.0),
        ("21:9", 21.0, 9.0),
    ];
    let size = size.unwrap_or("auto");
    if size == "auto" {
        return Ok((None, "1K"));
    }
    if let Some(tier) = ["512", "1K", "2K", "4K", "8K"]
        .into_iter()
        .find(|tier| *tier == size)
    {
        return Ok((None, tier));
    }
    let (width, height) = dimensions(size).with_context(|| {
        format!("size {size} isn't a width and height, such as 1536x1024, or 1K, 2K or 4K")
    })?;
    let shape = width as f64 / height as f64;
    let off = |(_, width, height): &(&str, f64, f64)| (shape / (width / height)).ln().abs();
    let nearest = SHAPES
        .iter()
        .min_by(|one, other| off(one).total_cmp(&off(other)));
    let nearest = nearest
        .filter(|nearest| off(nearest) < 0.1)
        .with_context(|| {
            format!(
                "Google has no images shaped like {size}. Try 1024x1024, 1536x1024 or 1024x1536"
            )
        })?;
    let tiers = [
        (400_000, "512"),
        (1_700_000, "1K"),
        (6_800_000, "2K"),
        (27_000_000, "4K"),
    ];
    let fits = tiers.iter().find(|(most, _)| width * height <= *most);
    let tier = fits.map_or("8K", |(_, tier)| *tier);
    Ok((Some(nearest.0), tier))
}

fn google_image(mut asked: Asked, files: &[Upload]) -> Result<Sent> {
    let background = asked
        .text("background")?
        .filter(|background| background != "auto");
    let size = asked.text("size")?;
    only_image(&mut asked);
    let count = asked.take("n").unwrap_or(json!(1));
    ensure!(
        count == 1,
        "Google makes one image for each request, so leave out n"
    );
    let format = asked.text("response_format")?;
    ensure!(
        format.is_none_or(|format| format == "b64_json"),
        "Google sends images in the answer, not as links. Use response_format b64_json"
    );
    let mut parts = vec![json!({"text":asked.text("prompt")?.context("prompt is required")?})];
    for file in files {
        ensure!(
            file.field != "mask",
            "Google takes no mask from this gateway"
        );
        let kind = file.content_type.as_deref().unwrap_or("image/png");
        parts.push(json!({"inlineData":{"mimeType":kind,"data":STANDARD.encode(&file.data)}}));
    }
    ensure!(
        asked.take("mask").is_none(),
        "Google takes no mask from this gateway"
    );
    for image in asked
        .take("images")
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let url = image["image_url"].as_str().unwrap_or_default();
        let (kind, data) = url
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,"))
            .context("send images to Google as files or data URLs, not as links")?;
        parts.push(json!({"inlineData":{"mimeType":kind,"data":data}}));
    }
    let (shape, tier) = google_size(size.as_deref())?;
    let mut image = json!({});
    if let Some(shape) = shape {
        image["aspectRatio"] = json!(shape);
    }
    // Some models have only the usual one, and refuse the field.
    if tier != "1K" {
        image["imageSize"] = json!(tier);
    }
    if let Some(background) = background {
        image["background"] = json!(background.to_ascii_uppercase());
    }
    let body = json!({"contents":[{"role":"user","parts":parts}],
        "generationConfig":{"responseModalities":["TEXT","IMAGE"],"imageConfig":image}});
    Ok(Sent {
        path: String::new(),
        query: Vec::new(),
        body: Content::Json(with(asked.rest()?, body)),
    })
}

/// Google's images in OpenAI's format, with what they cost.
fn google_images(reply: &Value) -> Value {
    let candidates = reply["candidates"].as_array().into_iter().flatten();
    let parts = candidates.flat_map(|one| one["content"]["parts"].as_array().into_iter().flatten());
    // It may sketch while it thinks. The last of the sketches comes again as the answer.
    let parts: Vec<&Value> = parts.filter(|part| part["thought"] != true).collect();
    let text: String = parts
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    let images: Vec<Value> = (parts.iter())
        .filter(|part| part["inlineData"]["data"].is_string())
        .map(|part| {
            let mut image = json!({"b64_json":part["inlineData"]["data"]});
            if !text.is_empty() {
                image["revised_prompt"] = json!(text);
            }
            image
        })
        .collect();
    let used = &reply["usageMetadata"];
    let amount = |value: &Value| value.as_u64().unwrap_or(0);
    let of_images = |details: &Value| -> Option<u64> {
        let details = details.as_array()?.iter();
        let images = details.filter(|part| part["modality"] == "IMAGE");
        Some(images.map(|part| amount(&part["tokenCount"])).sum())
    };
    let mut answer = json!({"created":crate::store::now_ms() / 1_000,"data":images});
    if let Some(kind) = parts
        .iter()
        .find_map(|part| part["inlineData"]["mimeType"].as_str())
    {
        answer["output_format"] = json!(kind.trim_start_matches("image/"));
    }
    if images.is_empty() {
        let candidate = &reply["candidates"][0];
        let reasons = [
            &candidate["finishMessage"],
            &json!(text),
            &candidate["finishReason"],
            &reply["promptFeedback"]["blockReason"],
        ];
        let mut reason = reasons.into_iter().filter_map(Value::as_str);
        answer["refusal"] = json!(reason.find(|reason| !reason.is_empty()));
    }
    if used["promptTokenCount"].is_u64() {
        let input = amount(&used["promptTokenCount"]);
        let answered = amount(&used["candidatesTokenCount"]);
        let from_images = of_images(&used["promptTokensDetails"])
            .unwrap_or(0)
            .min(input);
        // Without details, the dearer price counts.
        let drawn = of_images(&used["candidatesTokensDetails"])
            .unwrap_or(answered)
            .min(answered);
        let written = answered - drawn + amount(&used["thoughtsTokenCount"]);
        answer["usage"] = json!({"input_tokens":input,"output_tokens":drawn + written,
            "total_tokens":input + drawn + written,
            "input_tokens_details":{"image_tokens":from_images,"text_tokens":input - from_images},
            "output_tokens_details":{"image_tokens":drawn,"text_tokens":written}});
    }
    answer
}

fn recraft_image(mut asked: Asked) -> Result<Sent> {
    only_image(&mut asked);
    let mut body = json!({"model":asked.route.model});
    for name in ["prompt", "n", "size", "response_format"] {
        if let Some(value) = asked.take(name) {
            body[name] = value;
        }
    }
    if let Some(style) = asked.text("style")? {
        // Vector styles cost more, and their names don't always say what they are.
        let plain = [
            "photorealism",
            "illustration",
            "realistic_image",
            "digital_illustration",
        ];
        let name = style.to_ascii_lowercase();
        ensure!(
            asked.route.model.ends_with("_vector")
                || asked.route.prices.is_some()
                || plain.contains(&name.as_str())
                || name == "recraft v3 raw",
            "the style {style} can cost more. Use a model whose name ends in _vector, or set the \
             route's own prices"
        );
        body["style"] = json!(style);
    }
    Ok(Sent {
        path: "/images/generations".to_owned(),
        query: Vec::new(),
        body: Content::Json(with(asked.rest()?, body)),
    })
}

fn fal_images(mut reply: Value) -> Value {
    let one = reply["image"].take();
    let images = match reply["images"].take() {
        Value::Array(images) => images,
        _ if one.is_object() => vec![one],
        _ => return reply,
    };
    let images: Vec<Value> = images
        .iter()
        .map(|image| {
            let url = image["url"].as_str().unwrap_or_default();
            // `data:image/png;base64,` comes before the image itself.
            match url
                .strip_prefix("data:")
                .and_then(|rest| rest.split_once(','))
            {
                Some((_, data)) => json!({"b64_json":data}),
                None => json!({"url":url}),
            }
        })
        .collect();
    json!({"created":crate::store::now_ms() / 1_000,"data":images})
}

/// Writes an answer of the provider in OpenAI's format. That of a transcription has everything
/// that `written` can need.
pub fn answer(format: Format, api: Api, mut reply: Value) -> Value {
    match (format, api) {
        (Format::Assemblyai, _) => {
            let Some(text) = reply["text"].as_str() else {
                return reply;
            };
            let gap = if text.contains(' ') { " " } else { "" };
            let mut words: Vec<Word> = Vec::new();
            let mut before = String::new();
            for word in reply["words"].as_array().into_iter().flatten() {
                let said = word["text"].as_str().unwrap_or_default();
                let (Some(start), Some(end)) = (word["start"].as_f64(), word["end"].as_f64())
                else {
                    // Words that couldn't be placed in time go with the one before.
                    match words.last_mut() {
                        Some(last) => last.text += &format!("{gap}{said}"),
                        None => before += &format!("{said}{gap}"),
                    }
                    continue;
                };
                words.push(Word {
                    text: std::mem::take(&mut before) + said,
                    gap: if words.is_empty() { "" } else { gap }.to_owned(),
                    start: start / 1_000.0,
                    end: end / 1_000.0,
                });
            }
            let seconds = reply["audio_duration_ms"].as_f64().map(|ms| ms / 1_000.0);
            transcript(text, None, &json!(seconds), &words)
        }
        (Format::Voyage, Api::Embeddings) => {
            let total = reply["usage"]["total_tokens"].clone();
            if !total.is_null() {
                reply["usage"]["prompt_tokens"] = total;
            }
            reply
        }
        (Format::BedrockRanking, _) => match reply["results"].as_array() {
            Some(results) => {
                let results = results.iter().map(|result| {
                    json!({"index":result["index"],"relevance_score":result["relevanceScore"]})
                });
                json!({"object":"list","results":results.collect::<Vec<_>>()})
            }
            None => reply,
        },
        (Format::GoogleRanking, _) => match reply["records"].as_array() {
            Some(records) => {
                let results = records.iter().map(|record| {
                    let index = record["id"].as_str().and_then(|id| id.parse::<u64>().ok());
                    json!({"index":index,"relevance_score":record["score"]})
                });
                json!({"object":"list","results":results.collect::<Vec<_>>()})
            }
            None => reply,
        },
        (Format::DeepinfraRanking, _) => {
            let Some(scores) = reply["scores"].as_array() else {
                return reply;
            };
            let mut scores: Vec<(usize, f64)> = (scores.iter().enumerate())
                .map(|(index, score)| (index, score.as_f64().unwrap_or_default()))
                .collect();
            scores.sort_by(|one, other| other.1.total_cmp(&one.1));
            let results = scores
                .into_iter()
                .map(|(index, score)| json!({"index":index,"relevance_score":score}));
            let tokens = &reply["input_tokens"];
            json!({"object":"list","results":results.collect::<Vec<_>>(),
                "usage":{"prompt_tokens":tokens,"total_tokens":tokens}})
        }
        (Format::Voyage, _) => {
            let mut results = reply["data"].take();
            for result in results.as_array_mut().into_iter().flatten() {
                if result["document"].is_string() {
                    result["document"] = json!({"text":result["document"].take()});
                }
            }
            json!({"object":"list","model":reply["model"],"results":results,"usage":reply["usage"]})
        }
        (Format::Fal, _) => fal_images(reply),
        (Format::Recraft, _) => reply,
        (Format::Google, _) => google_images(&reply),
        (Format::Deepgram, _) => {
            let channel = &reply["results"]["channels"][0];
            let heard = &channel["alternatives"][0];
            let Some(text) = heard["transcript"].as_str() else {
                return reply;
            };
            // Some languages have no spaces between words.
            let gap = if text.contains(' ') { " " } else { "" };
            let mut words = Vec::new();
            for word in heard["words"].as_array().into_iter().flatten() {
                let written = word["punctuated_word"].as_str().or(word["word"].as_str());
                words.push(Word {
                    text: written.unwrap_or_default().to_owned(),
                    gap: if words.is_empty() { "" } else { gap }.to_owned(),
                    start: word["start"].as_f64().unwrap_or_default(),
                    end: word["end"].as_f64().unwrap_or_default(),
                });
            }
            let language = [&channel["detected_language"], &heard["languages"][0]];
            let language = language.into_iter().find(|language| language.is_string());
            transcript(text, language, &reply["metadata"]["duration"], &words)
        }
        (Format::Elevenlabs, _) => {
            let Some(text) = reply["text"].as_str() else {
                return reply;
            };
            let mut words: Vec<Word> = Vec::new();
            let mut gap = String::new();
            for part in reply["words"].as_array().into_iter().flatten() {
                let written = part["text"].as_str().unwrap_or_default();
                if part["type"] == "spacing" {
                    gap.push_str(written);
                    continue;
                }
                words.push(Word {
                    text: written.to_owned(),
                    gap: std::mem::take(&mut gap),
                    start: part["start"].as_f64().unwrap_or_default(),
                    end: part["end"].as_f64().unwrap_or_default(),
                });
            }
            let language = Some(&reply["language_code"]).filter(|code| code.is_string());
            transcript(text, language, &reply["audio_duration_secs"], &words)
        }
    }
}

struct Word {
    text: String,
    /// What is between it and the word before.
    gap: String,
    start: f64,
    end: f64,
}

fn transcript(text: &str, language: Option<&Value>, seconds: &Value, words: &[Word]) -> Value {
    let timed = |word: &Word| json!({"word":word.text,"start":word.start,"end":word.end});
    let mut reply = json!({"text":text,"task":"transcribe","language":language,"duration":seconds,
        "segments":segments(words),"words":words.iter().map(timed).collect::<Vec<_>>()});
    if let Some(seconds) = seconds.as_f64() {
        reply["usage"] = json!({"type":"duration","seconds":seconds.max(0.0).ceil() as u64});
    }
    reply
}

/// Pieces that fit on a screen as subtitles: up to a sentence each.
fn segments(words: &[Word]) -> Vec<Value> {
    const LONGEST: f64 = 7.0;
    const PAUSE: f64 = 1.0;
    let mut pieces: Vec<(f64, f64, String)> = Vec::new();
    let mut ended = true;
    for word in words {
        match pieces.last_mut() {
            Some((start, end, text))
                if !ended && word.start - *end < PAUSE && word.end - *start <= LONGEST =>
            {
                *end = word.end;
                text.push_str(&word.gap);
                text.push_str(&word.text);
            }
            _ => pieces.push((word.start, word.end, word.text.clone())),
        }
        ended = word.text.ends_with(['.', '?', '!', '。', '？', '！']);
    }
    let pieces = pieces.into_iter().enumerate();
    pieces
        .map(|(id, (start, end, text))| json!({"id":id,"start":start,"end":end,"text":text}))
        .collect()
}

/// The transcript in the form that the client asked for, with its content type.
pub fn written(asked: &Value, mut reply: Value) -> (String, &'static str) {
    const TEXT: &str = "text/plain; charset=utf-8";
    let subtitles = |mark: char| {
        let mut out = String::new();
        for (index, piece) in reply["segments"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let time = |name: &str| clock(piece[name].as_f64().unwrap_or_default(), mark);
            if mark == ',' {
                out += &format!("{}\n", index + 1);
            }
            let text = piece["text"].as_str().unwrap_or_default();
            out += &format!("{} --> {}\n{text}\n\n", time("start"), time("end"));
        }
        out
    };
    match asked["response_format"].as_str().unwrap_or("json") {
        "text" => (
            format!("{}\n", reply["text"].as_str().unwrap_or_default()),
            TEXT,
        ),
        "srt" => (subtitles(','), TEXT),
        "vtt" => (format!("WEBVTT\n\n{}", subtitles('.')), TEXT),
        kind => {
            if let Some(fields) = reply.as_object_mut() {
                let wants = |what: &str| {
                    ["timestamp_granularities", "timestamp_granularities[]"]
                        .iter()
                        .any(|name| match &asked[*name] {
                            Value::Array(all) => all.iter().any(|one| one == what),
                            one => one == what,
                        })
                };
                if kind != "verbose_json" {
                    fields.retain(|name, _| ["text", "usage"].contains(&name.as_str()));
                } else if !wants("word") {
                    fields.shift_remove("words");
                } else if !wants("segment") {
                    fields.shift_remove("segments");
                }
            }
            (reply.to_string(), "application/json")
        }
    }
}

fn clock(seconds: f64, mark: char) -> String {
    let all = (seconds.max(0.0) * 1_000.0).round() as u64;
    let (whole, part) = (all / 1_000, all % 1_000);
    let (hours, minutes) = (whole / 3_600, whole / 60 % 60);
    format!("{hours:02}:{minutes:02}:{:02}{mark}{part:03}", whole % 60)
}

#[cfg(test)]
#[path = "specialists_tests.rs"]
mod tests;

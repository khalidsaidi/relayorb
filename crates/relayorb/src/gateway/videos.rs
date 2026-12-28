//! Videos. Making one takes minutes, so the answer to a request is a job in the format of OpenAI's
//! videos API, whichever provider does the work. The most that it can cost is held in the ledger
//! until the provider is done, however often the gateway restarts.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::Body,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};

use super::{
    batches::{
        answer, choose, fail_held, find_caller, hold, not_found, page, unavailable, Sending, Window,
    },
    config::{micros, Api, CacheWrites, Demand, Prices, Route, RouteSettings, Usage},
    db::{args, Db, Row},
    extras,
    guard::Stop,
    http::{
        database, error, guard_for, internal, read_input, refuse, refuse_noted, unlimited,
        with_request_id, Gateway,
    },
    labels,
    ledger::{self, Finish},
    media::{dimensions, is_resolution, MediaPrices, MediaUnits},
    observe::Watch,
    specialists::Format,
    uploads::{Refusal, Upload, MIB},
    upstream,
};
use crate::store::now_ms;

const API: Api = Api::Videos;
/// A picture to begin with.
const MAX_BODY: usize = 25 * MIB;
const INTERVAL_MS: i64 = 30_000;
/// After this long, a provider that doesn't know a video any more has lost it.
const LOST_MS: i64 = 3_600_000;
/// No provider takes this long. One that never says how it went must not hold money forever.
const LONGEST_MS: i64 = 48 * 3_600_000;
/// What OpenAI's clients get if they name no length.
const USUAL_SECONDS: u32 = 4;
/// What a model of Google's may think before it starts.
const MOST_THOUGHTS: u32 = 8_192;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/videos", unlimited(get(list).post(create)))
        .route("/videos/{id}", get(retrieve).delete(remove))
        .route("/videos/{id}/content", get(content))
}

/// Whose format a route's videos are asked for in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Maker {
    Xai,
    Fal,
    Google,
}

impl Maker {
    fn of(route: &RouteSettings) -> Option<Self> {
        if route.format() == Some(Format::Fal) {
            return Some(Self::Fal);
        }
        match route.provider.name() {
            "xai" => Some(Self::Xai),
            "gemini" => Some(Self::Google),
            _ => None,
        }
    }

    fn root(self, route: &RouteSettings) -> String {
        let root = route.openai_root();
        match self {
            Self::Xai => root,
            // Its other address answers only when the work is done.
            Self::Fal if root == "https://fal.run" => "https://queue.fal.run".to_owned(),
            Self::Fal => root,
            Self::Google => root.trim_end_matches("/openai").to_owned(),
        }
    }

    fn start(self, route: &RouteSettings) -> String {
        let root = self.root(route);
        match self {
            Self::Xai => format!("{root}/videos/generations"),
            Self::Fal => format!("{root}/{}", route.model),
            Self::Google => format!("{root}/interactions"),
        }
    }

    /// Where a video that was begun is.
    fn place(self, route: &RouteSettings, id: &str) -> String {
        let root = self.root(route);
        match self {
            Self::Xai => format!("{root}/videos/{id}"),
            Self::Fal => {
                // `fal-ai/wan/v2.7/text-to-video` is a part of the app `fal-ai/wan`.
                let app: Vec<&str> = route.model.split('/').take(2).collect();
                format!("{root}/{}/requests/{id}", app.join("/"))
            }
            Self::Google => format!("{root}/interactions/{id}"),
        }
    }
}

/// Whether a route makes videos.
pub fn offers(route: &Route) -> bool {
    let media = route.prices.media.as_deref();
    Maker::of(route).is_some() && media.is_some_and(|media| media.makes_videos())
}

/// A request for a video, priced and written for its provider.
struct Plan {
    body: Value,
    demand: Demand,
    seconds: u32,
    size: Option<String>,
}

/// The picture that a video starts with, as an address or as data.
fn picture(body: &mut Value, files: &[Upload]) -> Result<Option<String>> {
    let named = body
        .as_object_mut()
        .and_then(|fields| fields.shift_remove("input_reference"));
    if let Some(file) = files.first() {
        ensure!(
            files.len() == 1 && file.field == "input_reference",
            "send one picture, as input_reference"
        );
        let kind = match &file.data[..] {
            [0x89, b'P', b'N', b'G', ..] => "image/png",
            [0xff, 0xd8, ..] => "image/jpeg",
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
            _ => bail!("input_reference must be a PNG, JPEG or WebP picture"),
        };
        return Ok(Some(format!(
            "data:{kind};base64,{}",
            STANDARD.encode(&file.data)
        )));
    }
    let named = match named {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(address)) => address,
        Some(object) => object["image_url"]
            .as_str()
            .context("send input_reference as a file or with an image_url")?
            .to_owned(),
    };
    ensure!(
        named.starts_with("https://") || named.starts_with("data:image/"),
        "image_url must begin with https:// or data:image/"
    );
    Ok(Some(named))
}

/// The resolution and shape that a size such as `1280x720` stands for.
fn shape(size: &str) -> Result<(String, String)> {
    let (width, height) =
        dimensions(size).with_context(|| format!("size {size} isn't a width and height"))?;
    let resolution = match width.min(height) {
        2160 => "4k".to_owned(),
        side @ (360 | 480 | 720 | 1080) => format!("{side}p"),
        _ => bail!(
            "size {size} isn't one that models make. The shorter side can be 360, 480, 720, 1080 \
             or 2160"
        ),
    };
    let shapes = [
        (1, 1),
        (16, 9),
        (9, 16),
        (4, 3),
        (3, 4),
        (3, 2),
        (2, 3),
        (21, 9),
    ];
    // 854x480 is as good as 16:9.
    let fits = |(wide, high): &&(u64, u64)| {
        (width * high).abs_diff(height * wide) * 100 <= height * wide * 2
    };
    let (wide, high) = shapes
        .iter()
        .find(fits)
        .with_context(|| format!("size {size} has a shape that models don't make"))?;
    Ok((resolution, format!("{wide}:{high}")))
}

/// Whether text next to a video has a price. Without one, that of the video is the whole price.
fn counts_tokens(prices: &Prices) -> bool {
    prices.input_rate().is_some() && prices.output_rate().is_some()
}

fn plan(body: Value, picture: Option<&str>, route: &Route) -> Result<Plan> {
    let maker = Maker::of(route).context("this route makes no videos")?;
    let nothing = MediaPrices::default();
    let prices = route.prices.media.as_deref().unwrap_or(&nothing);
    let Value::Object(mut fields) = body else {
        bail!("expected a JSON object or a form");
    };
    let mut take = |name: &str| {
        let value = fields.shift_remove(name);
        value.filter(|value| !value.is_null() && *value != "")
    };
    take("model");
    take("user");
    let text = |name: &str, value: Option<Value>| -> Result<Option<String>> {
        value
            .map(|value| {
                let text = value.as_str().map(str::to_owned);
                text.with_context(|| format!("{name} must be text"))
            })
            .transpose()
    };
    let prompt = text("prompt", take("prompt"))?;
    ensure!(
        prompt.is_some() || picture.is_some() && maker != Maker::Google,
        "prompt is required"
    );
    // OpenAI's clients send the number as text.
    let length = take("seconds").or(take("duration"));
    let has_unit = length.as_ref().and_then(Value::as_str);
    // Some models at fal take only `8s`.
    let has_unit = has_unit.is_some_and(|text| text.ends_with('s')) || route.model.contains("/veo");
    let seconds = match length {
        None => Some(USUAL_SECONDS),
        Some(Value::String(text)) => text.trim_end_matches('s').parse().ok(),
        Some(value) => value.as_u64().and_then(|seconds| seconds.try_into().ok()),
    };
    let seconds = seconds
        .filter(|seconds| (1..=60).contains(seconds))
        .context("seconds must be a whole number from 1 to 60")?;
    let size = text("size", take("size"))?.filter(|size| size != "auto");
    let (mut resolution, mut aspect) = match &size {
        Some(size) => {
            let (resolution, aspect) = shape(size)?;
            (Some(resolution), Some(aspect))
        }
        None => (None, None),
    };
    // Those who know the provider can say it in its words.
    if let Some(own) = text("resolution", take("resolution"))? {
        ensure!(
            is_resolution(&own),
            "resolution is one such as 720p, 1080p or 4k"
        );
        resolution = Some(own);
    }
    if let Some(own) = text("aspect_ratio", take("aspect_ratio"))? {
        aspect = Some(own);
    }
    let (resolution, price) = prices.video_price(resolution.as_deref())?;
    let media = MediaUnits {
        video_seconds: seconds.into(),
        video_micros: price,
        pictures: picture.is_some().into(),
        ..MediaUnits::default()
    };
    let (mut input_tokens, mut output_tokens) = (0, 0);
    if maker == Maker::Google && counts_tokens(&route.prices) {
        let words = prompt.as_ref().map_or(0, String::len) + 512;
        input_tokens = u32::try_from(words)? + if picture.is_some() { 4_096 } else { 0 };
        output_tokens = MOST_THOUGHTS;
    }
    let mut sent = Map::new();
    for (name, value) in fields {
        ensure!(
            extras::passes(route, &name) || value.is_null(),
            "{} doesn't take {name} from this gateway",
            route.provider.title()
        );
        sent.insert(name, value);
    }
    let own = match maker {
        Maker::Xai => json!({"model":route.model,"prompt":prompt,"duration":seconds,
            "resolution":resolution,"aspect_ratio":aspect,
            "image":picture.map(|url| json!({"url":url}))}),
        // Its models take the length as text, and most others would refuse a number.
        Maker::Fal => json!({"prompt":prompt,
            "duration":format!("{seconds}{}", if has_unit { "s" } else { "" }),
            "resolution":resolution,"aspect_ratio":aspect,"image_url":picture}),
        Maker::Google => {
            let mut input = vec![json!({"type":"text","text":prompt})];
            if let Some(url) = picture {
                let data = url
                    .strip_prefix("data:")
                    .and_then(|rest| rest.split_once(";base64,"));
                input.push(match data {
                    Some((kind, data)) => json!({"type":"image","mime_type":kind,"data":data}),
                    None => json!({"type":"image","uri":url}),
                });
            }
            let mut format = json!({"type":"video","duration":format!("{seconds}s")});
            for (name, value) in [("resolution", &resolution), ("aspect_ratio", &aspect)] {
                if let Some(value) = value {
                    format[name] = json!(value);
                }
            }
            json!({"model":route.model,"input":input,"response_format":format,
                "background":true,"store":true})
        }
    };
    if let Value::Object(own) = own {
        sent.extend(own.into_iter().filter(|(_, value)| !value.is_null()));
    }
    Ok(Plan {
        body: Value::Object(sent),
        demand: Demand {
            input_tokens,
            output_tokens,
            cache: CacheWrites::Unspecified,
            web_searches: 0,
            media,
        },
        seconds,
        size: size.or(resolution),
    })
}

/// How a video is coming along.
#[derive(Debug, PartialEq)]
enum Progress {
    Running(u64),
    Done {
        /// Where it is. Nothing if it's in the provider's own answer.
        url: Option<String>,
        seconds: Option<u64>,
        /// Tokens read and written besides the video, or nothing if the answer doesn't say.
        tokens: Option<(u64, u64)>,
    },
    Failed {
        why: String,
        is_billed: bool,
    },
}

/// Reads what xAI says about a video.
fn from_xai(reply: &Value) -> Progress {
    let is_billed = reply["usage"]["cost_in_usd_ticks"]
        .as_u64()
        .is_some_and(|ticks| ticks > 0);
    match reply["status"].as_str() {
        Some("done") => {
            let video = &reply["video"];
            let url = video["url"].as_str().filter(|url| !url.is_empty());
            match url {
                Some(url) => Progress::Done {
                    url: Some(url.to_owned()),
                    seconds: whole_seconds(&video["duration"]),
                    tokens: Some((0, 0)),
                },
                None => Progress::Failed {
                    why: "The provider's moderation held the video back.".to_owned(),
                    is_billed: true,
                },
            }
        }
        Some(status @ ("failed" | "expired")) => {
            let why = reply["error"]["message"].as_str().unwrap_or(match status {
                "expired" => "The video is no longer there.",
                _ => "The provider couldn't make the video.",
            });
            Progress::Failed {
                why: why.to_owned(),
                is_billed: is_billed || status == "expired",
            }
        }
        _ => Progress::Running(reply["progress"].as_u64().unwrap_or(0).min(99)),
    }
}

/// Reads an interaction of Google's.
fn from_google(reply: &Value) -> Progress {
    match reply["status"].as_str() {
        Some("completed" | "incomplete") => {
            let Some(video) = google_video(reply) else {
                return Progress::Failed {
                    why: "The model answered without a video.".to_owned(),
                    is_billed: true,
                };
            };
            let usage = &reply["usage"];
            let parts = usage["output_tokens_by_modality"].as_array();
            let shown = parts.into_iter().flatten();
            let of_video = shown
                .filter(|part| part["modality"] == "video")
                .find_map(|part| part["tokens"].as_u64());
            let count = |name: &str| usage[name].as_u64();
            let tokens = of_video.and_then(|of_video| {
                let written = count("total_output_tokens")?.saturating_sub(of_video);
                let thought = count("total_thought_tokens").unwrap_or(0);
                Some((count("total_input_tokens")?, written + thought))
            });
            Progress::Done {
                url: video["uri"].as_str().map(str::to_owned),
                seconds: None,
                tokens,
            }
        }
        Some(status @ ("failed" | "cancelled" | "requires_action" | "requires_continuation")) => {
            let why = reply["error"]["message"].as_str();
            let why = why.unwrap_or("The provider couldn't make the video.");
            Progress::Failed {
                why: why.to_owned(),
                is_billed: status != "failed" && status != "cancelled",
            }
        }
        _ => Progress::Running(0),
    }
}

fn google_video(reply: &Value) -> Option<&Value> {
    let steps = reply["steps"].as_array()?.iter();
    steps
        .filter(|step| step["type"] == "model_output")
        .flat_map(|step| step["content"].as_array().into_iter().flatten())
        .rfind(|part| part["type"] == "video")
}

fn whole_seconds(value: &Value) -> Option<u64> {
    value
        .as_f64()
        .filter(|seconds| *seconds > 0.0)
        // Files are often a few frames longer than what is charged for.
        .map(|seconds| (seconds.round() as u64).max(1))
}

/// A video at a provider, and the key that pays for it.
struct Video {
    id: String,
    app: String,
    route: String,
    settings: RouteSettings,
    /// The ledger row that holds the reservation.
    request_id: String,
    reserve: i64,
    created_ms: i64,
    /// Its name at the provider.
    theirs: String,
    /// What was asked for, which its price depends on.
    units: Units,
    url: Option<String>,
    object: Value,
    settled: bool,
}

/// What a price needs to know, as it's kept in the ledger.
#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
struct Units {
    seconds: u64,
    micros: u64,
    pictures: u64,
}

const COLUMNS: &str = "id, app, route, settings, request_id, reserved_micros, created_ms, \
                       provider_id, units, url, object, settled_ms IS NOT NULL";

impl Video {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            app: row.get(1)?,
            route: row.get(2)?,
            settings: serde_json::from_str(&row.get::<String>(3)?)?,
            request_id: row.get(4)?,
            reserve: row.get(5)?,
            created_ms: row.get(6)?,
            theirs: row.get(7)?,
            units: serde_json::from_str(&row.get::<String>(8)?)?,
            url: row.get(9)?,
            object: serde_json::from_str(&row.get::<String>(10)?)?,
            settled: row.get(11)?,
        })
    }

    fn save(&self, db: &mut Db) -> Result<()> {
        db.execute(
            "INSERT INTO gateway_videos (id, app, route, settings, request_id, reserved_micros,
                created_ms, provider_id, units, object, checked_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?7)",
            args![
                &self.id,
                &self.app,
                &self.route,
                serde_json::to_string(&self.settings)?,
                &self.request_id,
                self.reserve,
                self.created_ms,
                &self.theirs,
                serde_json::to_string(&self.units)?,
                self.object.to_string(),
            ],
        )?;
        ledger::hold_for_batch(db, &self.request_id, &self.id)
    }

    fn update(&self, db: &mut Db) -> Result<()> {
        db.execute(
            "UPDATE gateway_videos SET object=?2, url=?3, settled_ms=?4
             WHERE id=?1 AND settled_ms IS NULL",
            args![
                &self.id,
                self.object.to_string(),
                self.url.clone(),
                self.settled.then(now_ms)
            ],
        )?;
        Ok(())
    }

    async fn ask(&self, state: &Gateway, method: Method, url: &str) -> Result<reqwest::Response> {
        let none = HeaderMap::new();
        let sent = upstream::call(state, &self.settings, method, url, &none, |ask| ask).await;
        sent.map_err(|err| anyhow::anyhow!(err.reason()))
    }

    /// Asks the provider how it's coming along. Nothing means that it doesn't know the video.
    async fn progress(&self, state: &Gateway) -> Result<Option<Progress>> {
        let maker = Maker::of(&self.settings).context("this route makes no videos")?;
        let place = maker.place(&self.settings, &self.theirs);
        let url = match maker {
            Maker::Fal => format!("{place}/status"),
            _ => place.clone(),
        };
        let reply = self.ask(state, Method::GET, &url).await?;
        let status = reply.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        ensure!(status.is_success(), "the provider answered {status}");
        let reply: Value = reply.json().await?;
        Ok(Some(match maker {
            Maker::Xai => from_xai(&reply),
            Maker::Google => from_google(&reply),
            Maker::Fal => match reply["status"].as_str() {
                Some("COMPLETED") => {
                    let failed = |why: Option<&str>| {
                        let why = why.unwrap_or("The provider couldn't make the video.");
                        Ok(Some(Progress::Failed {
                            why: why.to_owned(),
                            is_billed: false,
                        }))
                    };
                    if let Some(why) = reply.get("error").filter(|why| !why.is_null()) {
                        return failed(why.as_str());
                    }
                    let result = self.ask(state, Method::GET, &place).await?;
                    let status = result.status();
                    // It says so if it couldn't use the request. Anything else is about this call,
                    // and the video may well be there.
                    if matches!(status.as_u16(), 400 | 422) {
                        let said: Value = result.json().await.unwrap_or_default();
                        let why = said["detail"][0]["msg"].as_str();
                        return failed(why.or(said["detail"].as_str()));
                    }
                    ensure!(status.is_success(), "the provider answered {status}");
                    let result: Value = result.json().await?;
                    match result["video"]["url"].as_str() {
                        // The length of the file can be off a little from what is charged for.
                        Some(url) => Progress::Done {
                            url: Some(url.to_owned()),
                            seconds: None,
                            tokens: Some((0, 0)),
                        },
                        None => return failed(result["error"].as_str()),
                    }
                }
                _ => Progress::Running(0),
            },
        }))
    }

    /// Brings this up to date, and settles its cost once the provider is done.
    async fn refresh(&mut self, state: &Gateway) -> Result<()> {
        if self.settled {
            return Ok(());
        }
        let age = now_ms() - self.created_ms;
        // A provider that doesn't answer must not hold up the others.
        let progress = tokio::time::timeout(Duration::from_secs(60), self.progress(state)).await;
        let progress = progress.unwrap_or_else(|_| bail!("the provider doesn't answer"));
        let found = match progress {
            Ok(found) => found,
            Err(_) if age > LONGEST_MS => None,
            Err(err) => return Err(err),
        };
        let lost = Progress::Failed {
            why: "The provider lost the video.".to_owned(),
            is_billed: true,
        };
        let progress = match found {
            Some(Progress::Running(_)) if age > LONGEST_MS => lost,
            Some(progress) => progress,
            None if age > LOST_MS => lost,
            None => bail!("the provider doesn't know it"),
        };
        let mut usage = Usage {
            media: MediaUnits {
                video_seconds: self.units.seconds,
                video_micros: self.units.micros,
                pictures: self.units.pictures,
                ..MediaUnits::default()
            },
            ..Usage::default()
        };
        let mut is_known = true;
        let outcome = match progress {
            Progress::Running(percent) => {
                self.object["status"] = json!("in_progress");
                self.object["progress"] = json!(percent);
                let (ledger, copy) = (state.ledger.clone(), self.copy());
                return database(move || ledger.write(move |db| copy.update(db))).await;
            }
            Progress::Done {
                url,
                seconds,
                tokens,
            } => {
                self.url = url;
                self.object["status"] = json!("completed");
                self.object["progress"] = json!(100);
                if let Some(seconds) = seconds {
                    usage.media.video_seconds = seconds;
                    self.object["seconds"] = json!(seconds.to_string());
                }
                match tokens {
                    Some((read, written)) => (usage.input, usage.output) = (read, written),
                    None => is_known = false,
                }
                "completed"
            }
            Progress::Failed { why, is_billed } => {
                self.object["status"] = json!("failed");
                self.object["error"] = json!({"code":"video_failed","message":why});
                if is_billed {
                    is_known = false;
                } else {
                    usage = Usage::default();
                }
                "video_failed"
            }
        };
        self.object["completed_at"] = json!(now_ms() / 1_000);
        let prices = self
            .settings
            .prices
            .as_ref()
            .context("a video has a price")?;
        if !counts_tokens(prices) {
            (usage.input, usage.output) = (0, 0);
        }
        let mut cost = prices.cost(usage)?;
        if !is_known {
            cost = cost.max(self.reserve);
        }
        let outcome = match outcome {
            "completed" if !is_known => "completed_estimate",
            "completed" if cost > self.reserve => "over_reservation",
            "video_failed" if !is_known => "video_failed_estimate",
            outcome => outcome,
        };
        let finish = Finish {
            id: self.request_id.clone(),
            outcome,
            usage: Some(usage),
            tokens: 0,
            cost,
            counts_for: Vec::new(),
        };
        self.settled = true;
        let (ledger, copy) = (state.ledger.clone(), self.copy());
        let payer = database(move || {
            ledger.write(move |db| {
                // Another gateway or request may have settled it first. Then this changes nothing.
                let payer = ledger::settle_batch(db, &finish, !is_known)?;
                copy.update(db)?;
                Ok(payer)
            })
        })
        .await?;
        if let Some((team, user)) = payer {
            let watch = Watch::open(state.observer.as_ref(), API, &HeaderMap::new());
            watch.payer(&self.app, team, user);
            let id = &self.request_id;
            let attempt = watch.attempt(id, &self.route, &self.settings, self.reserve);
            attempt.status(200);
            attempt.settled(outcome, Some(usage), cost);
            watch.answered(StatusCode::OK);
        }
        Ok(())
    }

    /// What `update` writes.
    fn copy(&self) -> Self {
        Self {
            id: self.id.clone(),
            app: String::new(),
            route: String::new(),
            settings: self.settings.clone(),
            request_id: String::new(),
            theirs: String::new(),
            url: self.url.clone(),
            object: self.object.clone(),
            ..*self
        }
    }
}

async fn create(State(state): State<Arc<Gateway>>, request: Request) -> Response {
    let headers = request.headers().clone();
    let mut caller = match find_caller(&state, &headers, API).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let mut held = state.uploads.hold(&caller.name);
    let (mut body, files) = match read_input(request, MAX_BODY, &mut held).await {
        Ok(read) => read,
        Err(refusal) => return refuse(&state, API, &caller, refusal),
    };
    labels::read_body(API, &mut body, &mut caller);
    let wrong = |err: anyhow::Error| Refusal::invalid(format!("{err:#}"));
    let picture = match picture(&mut body, &files) {
        Ok(picture) => picture,
        Err(err) => return refuse(&state, API, &caller, wrong(err)),
    };
    let Some(model) = body["model"].as_str().map(str::to_owned) else {
        let refusal = Refusal::invalid("Choose a model.");
        return refuse(&state, API, &caller, refusal);
    };
    let live = state.live();
    let stopped = |stop: Stop, notes: Option<Value>| {
        let refusal = Refusal {
            status: stop.status(),
            code: stop.code,
            message: stop.message,
        };
        refuse_noted(&state, API, &caller, refusal, notes.as_ref())
    };
    let guard = guard_for(&state, &live, &caller, &headers, model.clone(), &mut body);
    let notes = match guard {
        Err(stop) => return stopped(stop, None),
        Ok(None) => None,
        Ok(Some(guard)) => match guard.request(&mut body).await {
            Ok(()) => guard.notes(),
            Err(stop) => return stopped(stop, guard.notes()),
        },
    };
    let planned = choose(&state, &caller, &model, &caller.tags, offers)
        .and_then(|found| {
            found.with_context(|| format!("{model} has no route to a provider of videos"))
        })
        .and_then(|(alias, route)| {
            let plan = plan(body, picture.as_deref(), &route)?;
            let reserve = micros(route.prices.exact_reserve(plan.demand)?)?;
            Ok((alias, route, plan, reserve))
        });
    let (alias, route, plan, reserve) = match planned {
        Ok(planned) => planned,
        Err(err) => return refuse_noted(&state, API, &caller, wrong(err), notes.as_ref()),
    };
    let maker = Maker::of(&route);
    let settings = RouteSettings {
        prices: Some(route.prices.clone()),
        ..RouteSettings::clone(&route)
    };
    let sending = Sending {
        route: alias,
        settings,
        reserve,
        notes,
        api: API,
    };
    // The video must be recorded even if the client disconnects.
    let work = async move {
        let request_id = match hold(&state, &headers, &caller, &sending).await {
            Ok(id) => id,
            Err(refused) => return refused,
        };
        let url = maker.map(|maker| maker.start(&sending.settings));
        let sent = upstream::call(
            &state,
            &sending.settings,
            Method::POST,
            &url.unwrap_or_default(),
            &headers,
            |request| request.json(&plan.body),
        )
        .await;
        let status = sent.as_ref().ok().map(reqwest::Response::status);
        let not_sent = matches!(sent, Err(upstream::SendError::NotSent(_)));
        let theirs = answer(sent, API).await.map(|reply| {
            let id = [&reply["request_id"], &reply["id"]];
            let id = id.into_iter().find_map(Value::as_str);
            // It becomes a part of an address.
            let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
            id.filter(|id| !id.starts_with('.') && id.bytes().all(is_plain))
                .map(str::to_owned)
        });
        let theirs = match theirs {
            Ok(Some(id)) => id,
            other => {
                let refused = other.err();
                let failed = (status, not_sent, refused);
                return fail_held(&state, &headers, &caller, &sending, &request_id, failed);
            }
        };
        let now = now_ms();
        let id = format!("video_{}", uuid::Uuid::now_v7().simple());
        let object = json!({"id":id,"object":"video","model":model,"status":"queued","progress":0,
            "created_at":now / 1_000,"completed_at":null,"expires_at":null,
            "seconds":plan.seconds.to_string(),"size":plan.size,"error":null});
        let media = plan.demand.media;
        let video = Video {
            id,
            app: caller.name.clone(),
            route: sending.route,
            settings: sending.settings,
            request_id: request_id.clone(),
            reserve,
            created_ms: now,
            theirs,
            units: Units {
                seconds: media.video_seconds,
                micros: media.video_micros,
                pictures: media.pictures,
            },
            url: None,
            object: object.clone(),
            settled: false,
        };
        let ledger = state.ledger.clone();
        match database(move || ledger.write(move |db| video.save(db))).await {
            Ok(()) => with_request_id(Json(object).into_response(), &request_id),
            Err(_) => internal(API),
        }
    };
    tokio::spawn(work).await.unwrap_or_else(|_| internal(API))
}

/// Finds a key's video and brings it up to date.
async fn current(state: &Gateway, headers: &HeaderMap, id: String) -> Result<Video, Response> {
    let caller = find_caller(state, headers, API).await?;
    let ledger = state.ledger.clone();
    let read = move |db: &mut Db| {
        let sql = format!("SELECT {COLUMNS} FROM gateway_videos WHERE id=?1 AND app=?2");
        let found = db.query(&sql, args![id, caller.name])?;
        found.first().map(Video::from_row).transpose()
    };
    let mut video = match database(move || ledger.read(read)).await {
        Ok(Some(video)) => video,
        Ok(None) => return Err(not_found(API, "video")),
        Err(_) => return Err(internal(API)),
    };
    let before = video.object.clone();
    if let Err(err) = video.refresh(state).await {
        eprintln!("Video {} keeps its reservation for now: {err:#}", video.id);
        // The client must not see it as ready before it's settled.
        video.object = before;
        video.settled = false;
    }
    Ok(video)
}

async fn retrieve(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match current(&state, &headers, id).await {
        Ok(video) => Json(video.object).into_response(),
        Err(response) => response,
    }
}

async fn list(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(window): Query<Window>,
) -> Response {
    match find_caller(&state, &headers, API).await {
        Ok(caller) => page(&state, "gateway_videos", &caller.name, "1=1", window, 100).await,
        Err(response) => response,
    }
}

async fn remove(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let video = match current(&state, &headers, id).await {
        Ok(video) => video,
        Err(response) => return response,
    };
    if !video.settled {
        return error(
            API,
            StatusCode::CONFLICT,
            "video_running",
            "This video isn't finished yet, and is paid for in any case.",
        );
    }
    // Only Google keeps what clients can take away.
    if Maker::of(&video.settings) == Some(Maker::Google) {
        let place = Maker::Google.place(&video.settings, &video.theirs);
        let gone = video.ask(&state, Method::DELETE, &place).await;
        let is_gone = gone.is_ok_and(|reply| {
            reply.status().is_success() || reply.status() == StatusCode::NOT_FOUND
        });
        if !is_gone {
            return unavailable(API);
        }
    }
    let (ledger, id) = (state.ledger.clone(), video.id.clone());
    let forget = move |db: &mut Db| {
        db.execute("DELETE FROM gateway_videos WHERE id=?1", args![id])?;
        Ok(())
    };
    match database(move || ledger.write(forget)).await {
        Ok(()) => {
            Json(json!({"id":video.id,"object":"video.deleted","deleted":true})).into_response()
        }
        Err(_) => internal(API),
    }
}

#[derive(serde::Deserialize)]
struct Wanted {
    variant: Option<String>,
}

/// Fetches a file of Google's. The key goes to nobody else, wherever the address leads.
async fn google_file(state: &Gateway, video: &Video, url: &str) -> Result<reqwest::Response> {
    let origin = |url: &str| anyhow::Ok(reqwest::Url::parse(url)?.origin());
    let own = origin(&video.settings.openai_root())?;
    let mut url = url.to_owned();
    for _ in 0..4 {
        let reply = if origin(&url)? == own {
            video.ask(state, Method::GET, &url).await?
        } else {
            ensure!(
                url.starts_with("https://"),
                "the file isn't at a safe place"
            );
            state.patient_client.get(&url).send().await?
        };
        let next = reply.headers().get(header::LOCATION);
        let next = next.filter(|_| reply.status().is_redirection());
        let Some(next) = next else {
            return Ok(reply);
        };
        url = reply.url().join(next.to_str()?)?.into();
    }
    bail!("the file moves around")
}

/// Passes on the video itself.
async fn content(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(wanted): Query<Wanted>,
) -> Response {
    let video = match current(&state, &headers, id).await {
        Ok(video) => video,
        Err(response) => return response,
    };
    let refused = |status, code, message: &str| error(API, status, code, message);
    if wanted.variant.is_some_and(|variant| variant != "video") {
        return refused(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Only the video itself is there, not a thumbnail or a spritesheet.",
        );
    }
    if !video.settled || video.object["status"] != "completed" {
        return refused(
            StatusCode::CONFLICT,
            "video_not_ready",
            "There is no video yet. GET /v1/videos/{id} says how it's coming along.",
        );
    }
    let is_google = Maker::of(&video.settings) == Some(Maker::Google);
    let found = match (&video.url, is_google) {
        (Some(url), true) => google_file(&state, &video, url).await,
        (Some(url), false) => {
            // It's a public address, which must not get the provider's key.
            let mut ask = state.patient_client.get(url);
            if let Some(range) = headers.get(header::RANGE) {
                ask = ask.header(header::RANGE, range);
            }
            ask.send().await.map_err(Into::into)
        }
        (None, _) => {
            let place = Maker::Google.place(&video.settings, &video.theirs);
            let reply = async {
                let reply = video.ask(&state, Method::GET, &place).await?;
                let reply: Value = reply.error_for_status()?.json().await?;
                let data = google_video(&reply).and_then(|video| video["data"].as_str());
                anyhow::Ok(STANDARD.decode(data.context("the video is gone")?)?)
            };
            return match reply.await {
                Ok(bytes) => ([(header::CONTENT_TYPE, "video/mp4")], bytes).into_response(),
                Err(_) => unavailable(API),
            };
        }
    };
    let Ok(found) = found else {
        return unavailable(API);
    };
    let status = found.status();
    if [
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::GONE,
    ]
    .contains(&status)
    {
        return refused(
            StatusCode::GONE,
            "video_expired",
            "The provider doesn't have this video any more. They keep one only for a while.",
        );
    }
    if !status.is_success() {
        return unavailable(API);
    }
    let mut response = Response::builder().status(status);
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(value) = found.headers().get(&name) {
            response = response.header(name, value);
        }
    }
    // Some places say only that it's bytes.
    let kind = found.headers().get(header::CONTENT_TYPE);
    let kind = kind.and_then(|kind| kind.to_str().ok());
    let kind = kind.filter(|kind| kind.starts_with("video/"));
    response
        .header(header::CONTENT_TYPE, kind.unwrap_or("video/mp4"))
        .body(Body::from_stream(found.bytes_stream()))
        .unwrap_or_else(|_| internal(API))
}

/// Follows all videos for as long as the gateway runs, whether or not a client asks about them.
pub async fn follow(state: Arc<Gateway>) {
    loop {
        // A busy ledger only delays this until the next pass.
        let mut work = tokio::task::JoinSet::new();
        for mut video in due(&state).await.unwrap_or_default() {
            if work.len() >= 16 {
                work.join_next().await;
            }
            let state = state.clone();
            work.spawn(async move {
                if let Err(err) = video.refresh(&state).await {
                    eprintln!("Video {} keeps its reservation for now: {err:#}", video.id);
                }
            });
        }
        while work.join_next().await.is_some() {}
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

/// Takes the videos that nobody has asked about lately, so that several gateways don't all ask.
async fn due(state: &Gateway) -> Result<Vec<Video>> {
    let ledger = state.ledger.clone();
    let now = now_ms();
    let find = move |db: &mut Db| {
        let sql = format!(
            "SELECT {COLUMNS} FROM gateway_videos
             WHERE settled_ms IS NULL AND checked_ms <= ?1 ORDER BY checked_ms LIMIT 100"
        );
        let found = db.query(&sql, args![now - INTERVAL_MS])?;
        let videos: Vec<Video> = found.iter().map(Video::from_row).collect::<Result<_>>()?;
        let seen: BTreeSet<&String> = videos.iter().map(|video| &video.id).collect();
        for id in seen {
            db.execute(
                "UPDATE gateway_videos SET checked_ms=?2 WHERE id=?1",
                args![id, now],
            )?;
        }
        Ok(videos)
    };
    database(move || {
        // Most of the time there are none, which takes no lock to see.
        let sql = "SELECT EXISTS(SELECT 1 FROM gateway_videos WHERE settled_ms IS NULL)";
        if !ledger.read(move |db| db.query_one(sql, args![])?.get::<bool>(0))? {
            return Ok(Vec::new());
        }
        ledger.write(find)
    })
    .await
}

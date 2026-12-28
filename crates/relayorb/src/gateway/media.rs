//! Prices and quantities of images, audio and reranking.

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::config::dollars;

/// What a route charges for things other than text tokens. A request that needs a price that
/// isn't set here is refused.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MediaPrices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output_micros_per_million: Option<i64>,
    /// Output tokens of a 1024x1024 image for each quality, which bound those of other sizes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_output_tokens: BTreeMap<String, u32>,
    /// Prices of whole images by quality, size or both, such as `hd 1024x1792`. `any` fits every
    /// image.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub micros_per_image: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_input_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_output_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub characters_micros_per_million: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_micros_per_hour: Option<i64>,
    /// Shorter audio is billed as this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_audio_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank_micros_per_search: Option<i64>,
    /// Prices of a second of video by resolution, such as `720p`. `any` fits every video.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub micros_per_video_second: BTreeMap<String, i64>,
    /// What a picture costs that a video starts with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micros_per_video_picture: Option<i64>,
    /// What reading a page of a document costs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micros_per_page: Option<i64>,
    /// The same when the answer also has fields that the client describes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micros_per_annotated_page: Option<i64>,
}

/// How much of everything but text a request can use, or did use.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct MediaUnits {
    #[serde(skip_serializing_if = "is_zero")]
    pub image_input_tokens: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub image_output_tokens: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub audio_input_tokens: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub audio_output_tokens: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub images: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub characters: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub audio_seconds: u64,
    /// Units that rerank models bill, each a query with up to 100 documents.
    #[serde(skip_serializing_if = "is_zero")]
    pub reranks: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub video_seconds: u64,
    /// Pictures that videos start with.
    #[serde(skip_serializing_if = "is_zero")]
    pub pictures: u64,
    /// Pages of documents that were read.
    #[serde(skip_serializing_if = "is_zero")]
    pub pages: u64,
    #[serde(skip)]
    pub page_micros: u64,
    /// The price of each second of video.
    #[serde(skip)]
    pub video_micros: u64,
    /// The price of each image, on routes that charge for whole images.
    #[serde(skip)]
    pub image_micros: u64,
    /// Searches of vector stores by a model, which have a fee of their own.
    #[serde(skip)]
    pub file_searches: u64,
    /// How often a model may read on after a provider's tool other than search, and the most
    /// tokens that it gets each time.
    #[serde(skip)]
    pub tool_rounds: u64,
    #[serde(skip)]
    pub tool_tokens: u64,
    /// How often a model ran code at the provider.
    #[serde(skip)]
    pub code_runs: u64,
    /// What the machine for that code costs.
    #[serde(skip)]
    pub machine_micros: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl MediaUnits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn tokens(&self) -> u64 {
        self.image_input_tokens
            .saturating_add(self.image_output_tokens)
            .saturating_add(self.audio_input_tokens)
            .saturating_add(self.audio_output_tokens)
    }

    pub fn plus(self, other: Self) -> Self {
        let add = u64::saturating_add;
        Self {
            image_input_tokens: add(self.image_input_tokens, other.image_input_tokens),
            image_output_tokens: add(self.image_output_tokens, other.image_output_tokens),
            audio_input_tokens: add(self.audio_input_tokens, other.audio_input_tokens),
            audio_output_tokens: add(self.audio_output_tokens, other.audio_output_tokens),
            images: add(self.images, other.images),
            characters: add(self.characters, other.characters),
            audio_seconds: add(self.audio_seconds, other.audio_seconds),
            reranks: add(self.reranks, other.reranks),
            video_seconds: add(self.video_seconds, other.video_seconds),
            pictures: add(self.pictures, other.pictures),
            pages: add(self.pages, other.pages),
            page_micros: self.page_micros.max(other.page_micros),
            video_micros: self.video_micros.max(other.video_micros),
            image_micros: self.image_micros.max(other.image_micros),
            file_searches: add(self.file_searches, other.file_searches),
            tool_rounds: add(self.tool_rounds, other.tool_rounds),
            tool_tokens: self.tool_tokens.max(other.tool_tokens),
            code_runs: add(self.code_runs, other.code_runs),
            machine_micros: add(self.machine_micros, other.machine_micros),
        }
    }
}

/// Lists what isn't zero, for people.
impl std::fmt::Display for MediaUnits {
    fn fmt(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
        let shown: Vec<String> = [
            (self.images, "images"),
            (self.image_input_tokens, "image input tokens"),
            (self.image_output_tokens, "image output tokens"),
            (self.audio_seconds, "seconds of audio"),
            (self.audio_input_tokens, "audio input tokens"),
            (self.audio_output_tokens, "audio output tokens"),
            (self.characters, "characters"),
            (self.reranks, "rerank searches"),
            (self.video_seconds, "seconds of video"),
            (self.pages, "pages"),
        ]
        .iter()
        .filter(|(amount, _)| *amount > 0)
        .map(|(amount, what)| format!("{amount} {what}"))
        .collect();
        out.write_str(&shown.join("  "))
    }
}

/// Pixels of the largest image that the GPT Image models make.
const MAX_PIXELS: u64 = 8_294_400;

/// The width and height in a size such as `1024x1536`.
pub fn dimensions(size: &str) -> Option<(u64, u64)> {
    let (width, height) = size.split_once('x')?;
    let side = |text: &str| text.parse::<u32>().ok().filter(|side| *side > 0);
    Some((side(width)?.into(), side(height)?.into()))
}

/// Whether this is how resolutions of videos are written, such as `720p` and `4k`. Only one
/// spelling is taken, so that none misses its price.
pub fn is_resolution(name: &str) -> bool {
    let number = name.strip_suffix('p').or(name.strip_suffix('k'));
    number.is_some_and(|number| {
        !number.is_empty()
            && !number.starts_with('0')
            && number.len() <= 4
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

impl MediaPrices {
    /// The most output tokens of one image. Tokens grow with the size along a line that OpenAI's
    /// image guide publishes: in proportion to two million plus the number of pixels.
    pub fn most_image_tokens(&self, quality: Option<&str>, size: Option<&str>) -> Result<u64> {
        let square = match quality {
            Some(quality) => *self
                .image_output_tokens
                .get(quality)
                .with_context(|| format!("this model has no price for quality {quality}"))?,
            None => *self
                .image_output_tokens
                .values()
                .max()
                .context("this route has no image_output_tokens to bound an image's cost")?,
        };
        let pixels = match size {
            Some(size) => {
                let (width, height) = dimensions(size)
                    .with_context(|| format!("size {size} isn't a width and height"))?;
                let pixels = width * height;
                ensure!(pixels <= MAX_PIXELS, "size {size} is too large");
                pixels
            }
            None => MAX_PIXELS,
        };
        // OpenAI rounds up twice for some models, which a few tokens cover.
        Ok((u64::from(square) * (2_000_000 + pixels)).div_ceil(2_000_000 + 1024 * 1024) + 8)
    }

    /// The highest price of one whole image that these choices allow.
    pub fn image_price(&self, quality: Option<&str>, size: Option<&str>) -> Result<u64> {
        let fits = |entry: &str| {
            entry.split(' ').all(|word| {
                let choice = if dimensions(word).is_some() {
                    size
                } else {
                    quality
                };
                word == "any" || choice.is_none_or(|choice| choice == word)
            })
        };
        let price = self
            .micros_per_image
            .iter()
            .filter(|(entry, _)| fits(entry))
            .map(|(_, price)| *price)
            .max()
            .with_context(|| match self.micros_per_image.is_empty() {
                true => "this model makes no images, or has no price for them",
                false => "this route has no price for that image size and quality",
            })?;
        u64::try_from(price).context("invalid image price")
    }

    pub fn makes_videos(&self) -> bool {
        !self.micros_per_video_second.is_empty()
    }

    /// The resolution to ask a provider for, if it has a choice, and the price of a second.
    pub fn video_price(&self, asked: Option<&str>) -> Result<(Option<String>, u64)> {
        const USUAL: &str = "720p";
        let prices = &self.micros_per_video_second;
        let any = prices.get("any");
        let cheapest = || prices.iter().min_by_key(|(_, price)| **price);
        let resolution = match asked {
            Some(asked) => Some(asked),
            None if prices.contains_key(USUAL) => Some(USUAL),
            // The provider's own choice could be one with a higher price.
            None if any.is_some() => (prices.len() > 1).then_some(USUAL),
            None => cheapest().map(|(name, _)| name.as_str()),
        };
        let own = resolution.and_then(|resolution| {
            let other_name = match resolution {
                "4k" => "2160p",
                "2160p" => "4k",
                same => same,
            };
            prices.get(resolution).or(prices.get(other_name))
        });
        let price = own.or(any).with_context(|| {
            let known: Vec<&str> = prices.keys().map(String::as_str).collect();
            let known = known.join(", ");
            let resolution = resolution.unwrap_or("videos");
            format!("this model has no price for {resolution}. It has prices for {known}")
        })?;
        let price = u64::try_from(*price).context("invalid video price")?;
        Ok((resolution.map(str::to_owned), price))
    }

    fn rates(&self) -> BTreeMap<String, i64> {
        let mut rates: BTreeMap<String, i64> = [
            (
                "image input, per million tokens",
                self.image_input_micros_per_million,
            ),
            (
                "image output, per million tokens",
                self.image_output_micros_per_million,
            ),
            (
                "audio input, per million tokens",
                self.audio_input_micros_per_million,
            ),
            (
                "audio output, per million tokens",
                self.audio_output_micros_per_million,
            ),
            ("per million characters", self.characters_micros_per_million),
            ("per hour of audio", self.audio_micros_per_hour),
            ("per rerank search", self.rerank_micros_per_search),
            (
                "per picture a video starts with",
                self.micros_per_video_picture,
            ),
            ("per page", self.micros_per_page),
            (
                "per page with fields of your own",
                self.micros_per_annotated_page,
            ),
        ]
        .into_iter()
        .filter_map(|(label, rate)| Some((label.to_owned(), rate?)))
        .collect();
        for (entry, price) in &self.micros_per_image {
            rates.insert(format!("per {entry} image"), *price);
        }
        for (entry, price) in &self.micros_per_video_second {
            let kind = if entry == "any" { "" } else { entry };
            rates.insert(
                format!("per second of {kind} video").replace("  ", " "),
                *price,
            );
        }
        rates
    }

    /// Numbers that set how much of a price applies.
    fn sizes(&self) -> BTreeMap<String, i64> {
        let mut sizes: BTreeMap<String, i64> = self
            .image_output_tokens
            .iter()
            .map(|(quality, tokens)| {
                let label = format!("output tokens for a {quality} 1024x1024 image");
                (label, i64::from(*tokens))
            })
            .collect();
        if let Some(seconds) = self.minimum_audio_seconds {
            sizes.insert(
                "seconds of audio billed at least".to_owned(),
                seconds.into(),
            );
        }
        sizes
    }

    /// Every value with its unit, for people.
    pub fn labeled(&self) -> BTreeMap<String, String> {
        let rates = self.rates().into_iter();
        let rates = rates.map(|(label, rate)| (label, dollars(rate)));
        let sizes = self.sizes().into_iter();
        rates
            .chain(sizes.map(|(label, size)| (label, size.to_string())))
            .collect()
    }

    /// Whether a value that both have differs by more than `factor` times.
    pub fn moved_beyond(&self, other: &Self, factor: i64) -> bool {
        let far = |was: &BTreeMap<String, i64>, now: &BTreeMap<String, i64>| {
            was.iter().any(|(label, was)| {
                now.get(label).is_some_and(|now| {
                    let (was, now) = (i128::from(*was), i128::from(*now));
                    was > now * i128::from(factor) || now > was * i128::from(factor)
                })
            })
        };
        far(&self.rates(), &other.rates()) || far(&self.sizes(), &other.sizes())
    }

    /// The higher of each value.
    pub fn higher(&self, other: &Self) -> Self {
        fn merged<T: Copy + Ord>(
            one: &BTreeMap<String, T>,
            two: &BTreeMap<String, T>,
        ) -> BTreeMap<String, T> {
            let mut most = one.clone();
            for (key, value) in two {
                let entry = most.entry(key.clone()).or_insert(*value);
                *entry = (*entry).max(*value);
            }
            most
        }
        let rate = |field: fn(&Self) -> Option<i64>| field(self).max(field(other));
        Self {
            image_input_micros_per_million: rate(|prices| prices.image_input_micros_per_million),
            image_output_micros_per_million: rate(|prices| prices.image_output_micros_per_million),
            image_output_tokens: merged(&self.image_output_tokens, &other.image_output_tokens),
            micros_per_image: merged(&self.micros_per_image, &other.micros_per_image),
            audio_input_micros_per_million: rate(|prices| prices.audio_input_micros_per_million),
            audio_output_micros_per_million: rate(|prices| prices.audio_output_micros_per_million),
            characters_micros_per_million: rate(|prices| prices.characters_micros_per_million),
            audio_micros_per_hour: rate(|prices| prices.audio_micros_per_hour),
            minimum_audio_seconds: self.minimum_audio_seconds.max(other.minimum_audio_seconds),
            rerank_micros_per_search: rate(|prices| prices.rerank_micros_per_search),
            micros_per_video_second: merged(
                &self.micros_per_video_second,
                &other.micros_per_video_second,
            ),
            micros_per_video_picture: rate(|prices| prices.micros_per_video_picture),
            micros_per_page: rate(|prices| prices.micros_per_page),
            micros_per_annotated_page: rate(|prices| prices.micros_per_annotated_page),
        }
    }

    pub fn validate(&self, allow_free: bool) -> Result<()> {
        let rates = self.rates();
        ensure!(!rates.is_empty(), "media prices need at least one price");
        ensure!(
            rates.values().all(|rate| *rate >= i64::from(!allow_free)),
            "media prices must be positive"
        );
        ensure!(
            self.image_output_tokens.values().all(|tokens| *tokens > 0),
            "image_output_tokens must be positive"
        );
        ensure!(
            self.micros_per_video_second
                .keys()
                .all(|name| name == "any" || is_resolution(name)),
            "micros_per_video_second has prices by resolution, such as 720p, 1080p or 4k, or any"
        );
        Ok(())
    }

    /// In millionths of a micro.
    pub fn cost(&self, units: MediaUnits) -> Result<i128> {
        let mut total = 0;
        for (amount, rate, what) in [
            (
                units.image_input_tokens,
                self.image_input_micros_per_million,
                "image input",
            ),
            (
                units.image_output_tokens,
                self.image_output_micros_per_million,
                "image output",
            ),
            (
                units.audio_input_tokens,
                self.audio_input_micros_per_million,
                "audio input",
            ),
            (
                units.audio_output_tokens,
                self.audio_output_micros_per_million,
                "audio output",
            ),
            (
                units.characters,
                self.characters_micros_per_million,
                "characters",
            ),
        ] {
            if amount > 0 {
                let rate = rate.with_context(|| format!("this route has no price for {what}"))?;
                total += i128::from(amount) * i128::from(rate);
            }
        }
        if units.audio_seconds > 0 {
            ensure!(
                self.audio_micros_per_hour.is_some()
                    || self.audio_input_micros_per_million.is_some(),
                "this route has no price for audio input"
            );
            let rate = self.audio_micros_per_hour.unwrap_or(0);
            let seconds = units
                .audio_seconds
                .max(self.minimum_audio_seconds.unwrap_or(0).into());
            total += (i128::from(seconds) * i128::from(rate) * 1_000_000 + 3_599) / 3_600;
        }
        if units.reranks > 0 {
            let rate = self
                .rerank_micros_per_search
                .context("this route has no price for reranking")?;
            total += i128::from(units.reranks) * i128::from(rate) * 1_000_000;
        }
        // Not every provider takes something for these.
        let picture = self.micros_per_video_picture.unwrap_or(0);
        total += i128::from(units.pictures) * i128::from(picture) * 1_000_000;
        total += i128::from(units.pages) * i128::from(units.page_micros) * 1_000_000;
        total += i128::from(units.machine_micros) * 1_000_000;
        total += i128::from(units.video_seconds) * i128::from(units.video_micros) * 1_000_000;
        Ok(total + i128::from(units.images) * i128::from(units.image_micros) * 1_000_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn per_token(quality: &str, tokens: u32) -> MediaPrices {
        MediaPrices {
            image_output_tokens: [(quality.to_owned(), tokens)].into(),
            ..MediaPrices::default()
        }
    }

    #[test]
    fn image_tokens_are_bounded_for_every_size() {
        // OpenAI's calculator: a grid by quality, scaled by the pixels.
        let calculator = |(grid, factor): (f64, f64), width: u64, height: u64| {
            let (long, short) = (width.max(height), width.min(height));
            let narrow = (grid * short as f64 / long as f64).round();
            let tokens = grid * narrow * (2_000_000 + width * height) as f64 / 4_000_000.0;
            (tokens.ceil() * factor).ceil() as u64
        };
        for (grid, square) in [
            ((16.0, 1.0), 196),
            ((24.0, 1.0), 439),
            ((48.0, 1.0), 1_756),
            ((96.0, 1.0), 7_024),
            ((16.0, 4.2), 824),
            ((24.0, 3.3), 1_449),
        ] {
            let prices = per_token("some", square);
            for width in (256..=3_840).step_by(16) {
                for height in (256..=3_840).step_by(16) {
                    let long = width.max(height);
                    if width * height > MAX_PIXELS || long > 3 * width.min(height) {
                        continue;
                    }
                    let size = format!("{width}x{height}");
                    let bound = prices.most_image_tokens(Some("some"), Some(&size)).unwrap();
                    let tokens = calculator(grid, width, height);
                    assert!(bound >= tokens, "{size}: {bound} < {tokens}");
                    let any = prices.most_image_tokens(None, None).unwrap();
                    assert!(any >= bound);
                }
            }
        }
        let prices = per_token("low", 196);
        assert!(prices.most_image_tokens(Some("high"), None).is_err());
        assert!(prices.most_image_tokens(None, Some("9000x9000")).is_err());
        assert!(prices.most_image_tokens(None, Some("big")).is_err());
    }

    #[test]
    fn whole_images_cost_the_highest_price_they_could() {
        let prices = MediaPrices {
            micros_per_image: [
                ("standard 1024x1024".to_owned(), 40_000),
                ("hd 1024x1024".to_owned(), 80_000),
                ("hd 1024x1792".to_owned(), 120_000),
            ]
            .into(),
            ..MediaPrices::default()
        };
        let price = |quality, size| prices.image_price(quality, size).ok();
        assert_eq!(price(Some("standard"), Some("1024x1024")), Some(40_000));
        assert_eq!(price(None, Some("1024x1024")), Some(80_000));
        assert_eq!(price(Some("hd"), None), Some(120_000));
        assert_eq!(price(None, None), Some(120_000));
        assert_eq!(price(Some("standard"), Some("1024x1792")), None);
    }

    #[test]
    fn short_audio_costs_the_minimum() {
        let prices = MediaPrices {
            audio_micros_per_hour: Some(40_000),
            minimum_audio_seconds: Some(10),
            ..MediaPrices::default()
        };
        let cost = |audio_seconds| {
            let units = MediaUnits {
                audio_seconds,
                ..MediaUnits::default()
            };
            prices.cost(units).unwrap()
        };
        assert_eq!(cost(3), cost(10));
        assert_eq!(cost(3_600), 40_000 * 1_000_000);
        let missing = MediaUnits {
            characters: 1,
            ..MediaUnits::default()
        };
        assert!(prices.cost(missing).is_err());
    }
}

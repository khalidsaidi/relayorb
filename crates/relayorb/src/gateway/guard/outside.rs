//! Checks that other programs make: your own service, Presidio, or one of a cloud's.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use futures_util::{future::BoxFuture, stream, FutureExt, StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::settings::{Action, Guardrail, IfDown, Kind};
use crate::gateway::{
    cloud::{AwsAccount, GoogleTokens, ToSign},
    config,
    mcp::settings::fill,
};
use crate::store::now_ms;

pub mod hosted;

/// How long a text that passed isn't sent again. Every turn of a conversation repeats the ones
/// before it.
const REMEMBER: Duration = Duration::from_secs(3_600);
const MOST_REMEMBERED: usize = 50_000;
/// Texts longer than this are checked in parts, in bytes.
const PART: usize = 60_000;
/// Bedrock takes 25,000 characters at a time.
const BEDROCK_PART: usize = 24_000;
const MOST_AT_ONCE: usize = 8;

/// A kind of data at a place in a text.
#[derive(Debug, PartialEq)]
pub struct Found {
    pub start: usize,
    pub end: usize,
    pub kind: String,
}

#[derive(Debug)]
pub enum Verdict {
    Fine,
    Blocked(String),
    Changed(Vec<String>),
    /// What Presidio found in each text.
    Found(Vec<Vec<Found>>),
}

/// Whose request it is.
#[derive(Clone, Debug, Default)]
pub struct Who {
    pub key: String,
    pub team: Option<String>,
    pub user: Option<String>,
    pub model: String,
    pub id: String,
}

pub struct Outside {
    settings: Guardrail,
    url: String,
    headers: HeaderMap,
    aws: Option<AwsAccount>,
    google: Option<GoogleTokens>,
    passed: Mutex<HashMap<[u8; 32], Instant>>,
}

/// Whose words a text has.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Prompt,
    /// Instructions of whoever runs the app, in which data is hidden and nothing else matters.
    Operator,
    Answer,
}

impl Side {
    fn letter(self) -> &'static str {
        match self {
            Self::Prompt => "q",
            Self::Operator => "o",
            Self::Answer => "a",
        }
    }
}

impl Outside {
    /// Whether what its variables hold has changed. What can't be read any more stays as it was.
    pub fn has_new_key(&self) -> bool {
        Self::new(&self.settings).is_ok_and(|now| {
            let same_account = match (&self.aws, &now.aws) {
                (Some(before), Some(now)) => before.is_same(now),
                _ => true,
            };
            now.headers != self.headers || !same_account
        })
    }

    pub fn new(settings: &Guardrail) -> Result<Self> {
        let mut headers = HeaderMap::new();
        for (name, value) in &settings.headers {
            let mut value = HeaderValue::from_str(&fill(value)?)?;
            value.set_sensitive(true);
            headers.insert(HeaderName::try_from(name.as_str())?, value);
        }
        let variable = settings.key_env.as_deref().or_else(|| {
            match settings.kind {
                // Without an address of its own, this is OpenAI.
                Kind::Moderation if settings.url.is_none() => Some("OPENAI_API_KEY"),
                Kind::Lakera => Some("LAKERA_API_KEY"),
                Kind::AzureContentSafety => Some("CONTENT_SAFETY_KEY"),
                _ => None,
            }
        });
        if let Some(variable) = variable {
            let key = config::secret(variable)?;
            let (name, value) = match settings.kind {
                Kind::AzureContentSafety => (
                    HeaderName::from_static("ocp-apim-subscription-key"),
                    key.clone(),
                ),
                _ => (header::AUTHORIZATION, format!("Bearer {key}")),
            };
            let mut value = HeaderValue::from_str(&value)?;
            value.set_sensitive(true);
            headers.insert(name, value);
            if settings.kind == Kind::Service {
                // Some services look here.
                let mut value = HeaderValue::from_str(&key)?;
                value.set_sensitive(true);
                headers.insert("x-api-key", value);
            }
        }
        let url = match (&settings.url, settings.kind) {
            (Some(url), Kind::Presidio) if !url.ends_with("/analyze") => {
                format!("{}/analyze", url.trim_end_matches('/'))
            }
            (url, Kind::Bedrock) => {
                let region = settings.region.as_deref().unwrap_or_default();
                let base = match url {
                    Some(url) => url.trim_end_matches('/').to_owned(),
                    None => format!("https://bedrock-runtime.{region}.amazonaws.com"),
                };
                format!(
                    "{base}/guardrail/{}/version/{}/apply",
                    settings.guardrail_id.as_deref().unwrap_or_default(),
                    settings.version.as_deref().unwrap_or("DRAFT")
                )
            }
            (_, Kind::Lakera | Kind::AzureContentSafety | Kind::ModelArmor) => {
                hosted::address(settings)
            }
            (Some(url), _) => url.clone(),
            (None, _) => "https://api.openai.com/v1/moderations".to_owned(),
        };
        let signs = settings.kind == Kind::Bedrock && variable.is_none();
        Ok(Self {
            aws: signs
                .then(|| AwsAccount::from_env(reqwest::Client::new()))
                .transpose()?,
            google: (settings.kind == Kind::ModelArmor && variable.is_none())
                .then(|| GoogleTokens::from_env(reqwest::Client::new()))
                .transpose()?,
            settings: settings.clone(),
            url,
            headers,
            passed: Mutex::default(),
        })
    }

    fn mark(&self, who: &Who, side: Side, text: &str) -> [u8; 32] {
        let mut hash = Sha256::new();
        // A service may treat keys differently.
        let key = if self.settings.kind == Kind::Service {
            &who.key
        } else {
            ""
        };
        for part in [key, side.letter(), text] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        hash.finalize().into()
    }

    /// Checks texts. Those that passed before aren't sent again.
    pub async fn check(
        &self,
        client: &reqwest::Client,
        who: &Who,
        side: Side,
        texts: &[String],
        before: &str,
    ) -> Verdict {
        let marks: Vec<[u8; 32]> = texts
            .iter()
            .map(|text| self.mark(who, side, text))
            .collect();
        let is_new = {
            let passed = self.passed.lock().unwrap_or_else(PoisonError::into_inner);
            marks
                .iter()
                .zip(texts)
                .map(|(mark, text)| {
                    !text.trim().is_empty()
                        && passed.get(mark).is_none_or(|at| at.elapsed() >= REMEMBER)
                })
                .collect::<Vec<_>>()
        };
        let new: Vec<&String> = texts
            .iter()
            .zip(&is_new)
            .filter_map(|(text, new)| new.then_some(text))
            .collect();
        if new.is_empty() {
            return Verdict::Fine;
        }
        let limit = Duration::from_secs(self.settings.timeout_seconds.unwrap_or(10).into());
        let asked = tokio::time::timeout(limit, self.ask(client, who, side, &new, before));
        let verdict = match asked
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")))
        {
            Ok(verdict) => verdict,
            Err(err) => {
                eprintln!("relayorb gateway: a guardrail's service can't be used: {err:#}");
                return match self.settings.if_down.unwrap_or_default() {
                    IfDown::Allow => Verdict::Fine,
                    IfDown::Block => Verdict::Blocked(String::new()),
                };
            }
        };
        // Puts what was found in the new ones back in line with all of them.
        let mut places = is_new
            .iter()
            .enumerate()
            .filter_map(|(place, new)| new.then_some(place));
        match verdict {
            Verdict::Changed(changed) => {
                let mut all = texts.to_vec();
                for (place, text) in places.zip(changed) {
                    all[place] = text;
                }
                Verdict::Changed(all)
            }
            Verdict::Found(found) => {
                let mut all: Vec<Vec<Found>> = texts.iter().map(|_| Vec::new()).collect();
                let mut fine = Vec::new();
                for (place, found) in places.by_ref().zip(found) {
                    if found.is_empty() {
                        fine.push(marks[place]);
                    }
                    all[place] = found;
                }
                self.remember(fine);
                Verdict::Found(all)
            }
            Verdict::Fine => {
                self.remember(places.map(|place| marks[place]).collect());
                Verdict::Fine
            }
            blocked => blocked,
        }
    }

    fn remember(&self, marks: Vec<[u8; 32]>) {
        let mut passed = self.passed.lock().unwrap_or_else(PoisonError::into_inner);
        if passed.len() + marks.len() > MOST_REMEMBERED {
            passed.retain(|_, at| at.elapsed() < REMEMBER / 4);
            if passed.len() > MOST_REMEMBERED / 2 {
                passed.clear();
            }
        }
        passed.extend(marks.into_iter().map(|mark| (mark, Instant::now())));
    }

    async fn ask(
        &self,
        client: &reqwest::Client,
        who: &Who,
        side: Side,
        texts: &[&String],
        before: &str,
    ) -> Result<Verdict> {
        let answer = side == Side::Answer;
        match self.settings.kind {
            Kind::Moderation => self.moderate(client, texts).await,
            Kind::Lakera | Kind::AzureContentSafety | Kind::ModelArmor => {
                self.hosted(client, side, texts).await
            }
            Kind::Presidio => {
                let mut asked: Vec<BoxFuture<Result<Vec<Found>>>> = Vec::new();
                for text in texts {
                    asked.push(self.analyze(client, text).boxed());
                }
                let found = stream::iter(asked)
                    .buffered(MOST_AT_ONCE)
                    .try_collect()
                    .await?;
                Ok(Verdict::Found(found))
            }
            Kind::Bedrock => {
                let mut asked: Vec<BoxFuture<Result<Verdict>>> = Vec::new();
                for text in texts {
                    asked.push(self.bedrock(client, answer, text).boxed());
                }
                let verdicts: Vec<Verdict> = stream::iter(asked)
                    .buffered(MOST_AT_ONCE)
                    .try_collect()
                    .await?;
                let mut all: Vec<String> = texts.iter().map(|text| (*text).clone()).collect();
                let mut is_changed = false;
                for (place, verdict) in verdicts.into_iter().enumerate() {
                    match verdict {
                        Verdict::Changed(mut changed) => {
                            all[place] = changed.remove(0);
                            is_changed = true;
                        }
                        Verdict::Blocked(why) => return Ok(Verdict::Blocked(why)),
                        _ => {}
                    }
                }
                Ok(if is_changed {
                    Verdict::Changed(all)
                } else {
                    Verdict::Fine
                })
            }
            _ => self.service(client, who, answer, texts, before).await,
        }
    }

    async fn post<T: for<'de> Deserialize<'de>>(
        &self,
        client: &reqwest::Client,
        body: &Value,
    ) -> Result<T> {
        self.post_to(client, &self.url, body).await
    }

    async fn post_to<T: for<'de> Deserialize<'de>>(
        &self,
        client: &reqwest::Client,
        place: &str,
        body: &Value,
    ) -> Result<T> {
        let body = serde_json::to_vec(body)?;
        let mut headers = self.headers.clone();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Some(aws) = &self.aws {
            let url = reqwest::Url::parse(place)?;
            let region = self.settings.region.as_deref().unwrap_or_default();
            let request = ToSign {
                method: "POST",
                url: &url,
                region,
                service: "bedrock",
                body: &body,
                more: &[],
            };
            headers.extend(aws.keys().await?.sign(&request, now_ms())?);
        }
        if let Some(google) = &self.google {
            headers.insert(header::AUTHORIZATION, google.authorization().await?);
        }
        let send = || {
            client
                .post(place)
                .headers(headers.clone())
                .body(body.clone())
                .send()
        };
        let response = match send().await {
            // It may have closed a connection that was idle.
            Err(err) if !err.is_timeout() => send().await,
            sent => sent,
        };
        let response = response.map_err(|err| {
            anyhow::anyhow!(
                "no answer ({})",
                if err.is_connect() {
                    "not reachable"
                } else {
                    "connection lost"
                }
            )
        })?;
        let status = response.status();
        ensure!(status.is_success(), "it answered with status {status}");
        response
            .json()
            .await
            .ok()
            .context("its answer isn't what was expected")
    }

    /// The same exchange as LiteLLM's generic guardrail API, so that services for one work with
    /// the other.
    async fn service(
        &self,
        client: &reqwest::Client,
        who: &Who,
        answer: bool,
        texts: &[&String],
        before: &str,
    ) -> Result<Verdict> {
        #[derive(Deserialize)]
        struct Reply {
            action: String,
            #[serde(default)]
            blocked_reason: Option<String>,
            #[serde(default)]
            texts: Option<Vec<String>>,
        }
        let mut body = json!({
            "texts": texts,
            "input_type": if answer { "response" } else { "request" },
            "model": who.model,
            "litellm_call_id": who.id,
            "request_data": {
                "user_api_key_alias": who.key,
                "user_api_key_team_id": who.team,
                "user_api_key_team_alias": who.team,
                "user_api_key_user_id": who.user,
            },
            "additional_provider_specific_params": self.settings.settings,
        });
        if !before.is_empty() {
            body["text_before"] = json!(before);
        }
        let reply: Reply = self.post(client, &body).await?;
        match reply.action.to_ascii_uppercase().as_str() {
            "NONE" | "ALLOW" => Ok(Verdict::Fine),
            "BLOCKED" | "BLOCK" => {
                let reason = reply.blocked_reason.unwrap_or_default();
                let reason: String = reason
                    .chars()
                    .filter(|letter| !letter.is_control())
                    .take(500)
                    .collect();
                Ok(Verdict::Blocked(if reason.is_empty() {
                    "It isn't allowed.".to_owned()
                } else {
                    reason
                }))
            }
            "GUARDRAIL_INTERVENED" | "REPLACE" => {
                let changed = reply
                    .texts
                    .context("it wants to change the texts, but sent none")?;
                ensure!(
                    changed.len() == texts.len(),
                    "it sent {} texts for {}",
                    changed.len(),
                    texts.len()
                );
                Ok(Verdict::Changed(changed))
            }
            other => bail!(
                "it answered with the unknown action {}",
                other.chars().take(40).collect::<String>()
            ),
        }
    }

    async fn bedrock(&self, client: &reqwest::Client, answer: bool, text: &str) -> Result<Verdict> {
        #[derive(Deserialize)]
        struct Reply {
            action: String,
            #[serde(default)]
            outputs: Vec<Output>,
            #[serde(default)]
            assessments: Value,
        }
        #[derive(Deserialize)]
        struct Output {
            text: String,
        }
        let (mut all, mut is_changed) = (String::new(), false);
        for (_, part) in parts(text, BEDROCK_PART) {
            let body = json!({
                "source": if answer { "OUTPUT" } else { "INPUT" },
                "content": [{"text":{"text":part}}],
            });
            let reply: Reply = self.post(client, &body).await?;
            if reply.action != "GUARDRAIL_INTERVENED" {
                all.push_str(part);
                continue;
            }
            let (mut hidden, mut blocked) = (Vec::new(), Vec::new());
            interventions(&reply.assessments, &mut hidden, &mut blocked);
            // Hidden data comes back as `{EMAIL}`. Otherwise the output is a message that says no.
            match reply.outputs.into_iter().next() {
                Some(output) if blocked.is_empty() && !hidden.is_empty() => {
                    all.push_str(&output.text);
                    is_changed = true;
                }
                _ => {
                    blocked.sort();
                    blocked.dedup();
                    return Ok(Verdict::Blocked(match blocked.is_empty() {
                        true => "Bedrock's guardrail refused it.".to_owned(),
                        false => format!("Bedrock's guardrail found {}.", blocked.join(", ")),
                    }));
                }
            }
        }
        Ok(match is_changed {
            true => Verdict::Changed(vec![all]),
            false => Verdict::Fine,
        })
    }

    async fn moderate(&self, client: &reqwest::Client, texts: &[&String]) -> Result<Verdict> {
        #[derive(Deserialize)]
        struct Reply {
            results: Vec<Judged>,
        }
        #[derive(Deserialize)]
        struct Judged {
            flagged: bool,
            categories: HashMap<String, bool>,
            #[serde(default)]
            category_scores: HashMap<String, f64>,
        }
        let model = self
            .settings
            .model
            .as_deref()
            .unwrap_or("omni-moderation-latest");
        let parts: Vec<&str> = texts
            .iter()
            .flat_map(|text| parts(text, PART))
            .map(|(_, part)| part)
            .collect();
        let bodies: Vec<Value> = parts
            .chunks(16)
            .map(|parts| json!({"model":model,"input":parts}))
            .collect();
        let mut asked: Vec<BoxFuture<Result<Reply>>> = Vec::new();
        for body in &bodies {
            asked.push(self.post(client, body).boxed());
        }
        let replies: Vec<Reply> = stream::iter(asked)
            .buffered(MOST_AT_ONCE)
            .try_collect()
            .await?;
        let mut wrong: Vec<String> = Vec::new();
        for judged in replies.into_iter().flat_map(|reply| reply.results) {
            if self.settings.thresholds.is_empty() {
                if judged.flagged {
                    wrong.extend(
                        judged
                            .categories
                            .into_iter()
                            .filter(|(_, yes)| *yes)
                            .map(|(name, _)| name),
                    );
                }
            } else {
                for (name, limit) in &self.settings.thresholds {
                    if judged
                        .category_scores
                        .get(name)
                        .is_some_and(|score| score >= limit)
                    {
                        wrong.push(name.clone());
                    }
                }
            }
        }
        wrong.sort();
        wrong.dedup();
        Ok(match wrong.is_empty() {
            true => Verdict::Fine,
            false => Verdict::Blocked(format!("Moderation found {}.", wrong.join(", "))),
        })
    }

    async fn analyze(&self, client: &reqwest::Client, text: &str) -> Result<Vec<Found>> {
        #[derive(Deserialize)]
        struct Entity {
            entity_type: String,
            start: usize,
            end: usize,
            score: f64,
        }
        let mut all = Vec::new();
        for (offset, part) in parts(text, PART) {
            let mut body = json!({"text":part,
                "language":self.settings.language.as_deref().unwrap_or("en")});
            if let Some(score) = self.settings.minimum_score {
                body["score_threshold"] = json!(score);
            }
            if !self.settings.only.is_empty() {
                let wanted: Vec<&String> = self
                    .settings
                    .only
                    .iter()
                    .chain(self.settings.actions.keys())
                    .collect();
                body["entities"] = json!(wanted);
            }
            let mut entities: Vec<Entity> = self.post(client, &body).await?;
            entities.retain(|entity| self.settings.action_for(&entity.entity_type) != Action::Off);
            // It counts letters, not bytes. Where two overlap, the surer one wins.
            let places: Vec<usize> = part
                .char_indices()
                .map(|(at, _)| at)
                .chain([part.len()])
                .collect();
            entities.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then((b.end - b.start).cmp(&(a.end - a.start)))
            });
            let mut taken: Vec<Found> = Vec::new();
            for entity in entities {
                let (Some(start), Some(end)) = (places.get(entity.start), places.get(entity.end))
                else {
                    continue;
                };
                let (start, end) = (offset + start, offset + end);
                if start < end
                    && taken
                        .iter()
                        .all(|other| end <= other.start || other.end <= start)
                {
                    taken.push(Found {
                        start,
                        end,
                        kind: entity.entity_type,
                    });
                }
            }
            taken.sort_by_key(|found| found.start);
            all.extend(taken);
        }
        Ok(all)
    }
}

/// Everything in Bedrock's assessments that it hid or blocked, by name. The action `NONE` means that
/// a check only reports.
fn interventions(value: &Value, hidden: &mut Vec<String>, blocked: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                interventions(item, hidden, blocked);
            }
        }
        Value::Object(fields) => {
            let name = ["name", "type"]
                .iter()
                .find_map(|field| fields.get(*field)?.as_str())
                .unwrap_or("something")
                .to_ascii_lowercase()
                .replace('_', " ");
            match fields.get("action").and_then(Value::as_str) {
                Some("ANONYMIZED") => hidden.push(name),
                Some("BLOCKED") => blocked.push(name),
                _ => {
                    for item in fields.values() {
                        interventions(item, hidden, blocked);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Cuts a text at spaces into parts of at most `size` bytes, with their places.
fn parts(text: &str, size: usize) -> Vec<(usize, &str)> {
    let (mut parts, mut start) = (Vec::new(), 0);
    while text.len() - start > size {
        let mut end = start + size;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if let Some(space) = text[start..end]
            .rfind(char::is_whitespace)
            .filter(|at| *at > size / 2)
        {
            end = start + space;
        }
        parts.push((start, &text[start..end]));
        start = end;
    }
    parts.push((start, &text[start..]));
    parts
}

#[cfg(test)]
mod tests {
    use super::parts;

    #[test]
    fn long_texts_are_cut_between_words() {
        let text = "word ".repeat(30);
        let cut = parts(&text, 32);
        assert!(cut
            .iter()
            .all(|(at, part)| part.len() <= 32 && text[*at..].starts_with(part)));
        assert_eq!(cut.iter().map(|(_, part)| *part).collect::<String>(), text);
        assert_eq!(parts("ééé", 3), [(0, "é"), (2, "é"), (4, "é")]);
    }
}

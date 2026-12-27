//! Complete responses kept for keys that opt in: in memory, and also in the ledger's database or
//! in Redis when several gateways share them.

mod redis;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use axum::{body::Bytes, http::HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    config::{self, Api, Config},
    db::{args, Db},
    ledger::Ledger,
    upstream::CacheSlot,
};
use crate::{message::canonical_json, store::now_ms};
use redis::Redis;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 4 * 1024 * 1024;
/// How many answers the ledger's database keeps.
const MOST_SHARED: i64 = 100_000;
/// How many earlier questions a new one is compared with.
const MOST_NEAR: usize = 500;
/// The longest question that is compared with others.
const LONGEST_QUESTION: usize = 16_000;

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_cache (
        id BLOB PRIMARY KEY,
        bucket BLOB,
        vector BLOB,
        expires_ms INTEGER NOT NULL,
        entry BLOB NOT NULL
    );
    CREATE INDEX IF NOT EXISTS gateway_cache_expires ON gateway_cache(expires_ms);
    CREATE INDEX IF NOT EXISTS gateway_cache_bucket ON gateway_cache(bucket, expires_ms)
        WHERE bucket IS NOT NULL;";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Store {
    /// Each gateway remembers its own answers until it stops.
    #[default]
    Memory,
    /// The ledger's database, so gateways that share a ledger share answers too.
    Ledger,
    Redis,
}

/// Where answers are kept. Keys still choose with `cache_ttl_seconds` whether theirs are.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub store: Store,
    /// The variable with the address of Redis, such as `rediss://user:password@host:6380/0`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis_url_env: Option<String>,
    /// A route for embeddings. With it, keys that have a `cache_similarity` also get the answer to
    /// an earlier question that means the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic_route: Option<String>,
}

impl Settings {
    pub fn validate(&self, config: &Config) -> Result<()> {
        ensure!(
            (self.store == Store::Redis) == self.redis_url_env.is_some(),
            "cache needs redis_url_env if store is redis, and only then"
        );
        if let Some(name) = &self.semantic_route {
            let route = config.routes.get(name);
            let route = route.with_context(|| {
                format!("cache.semantic_route names {name}, which is no route in this file")
            })?;
            ensure!(
                route.supports(Api::Embeddings),
                "cache.semantic_route names {name}, which can't make embeddings"
            );
        }
        Ok(())
    }
}

pub type Key = [u8; 32];
/// The key of an answer, with what its question means.
type Question = (Key, Arc<[f32]>);

#[derive(Clone, Debug)]
pub struct Entry {
    pub content_type: HeaderValue,
    pub body: Bytes,
    pub route: String,
    /// The settings that the model didn't take.
    pub left_out: Option<String>,
    saved_ms: i64,
    expires_ms: i64,
}

/// What an entry has besides its body, as shared stores keep it.
#[derive(Deserialize, Serialize)]
struct Head {
    content_type: String,
    route: String,
    left_out: Option<String>,
    saved_ms: i64,
    expires_ms: i64,
}

impl Entry {
    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&Head {
            content_type: self.content_type.to_str()?.to_owned(),
            route: self.route.clone(),
            left_out: self.left_out.clone(),
            saved_ms: self.saved_ms,
            expires_ms: self.expires_ms,
        })?;
        bytes.push(b'\n');
        bytes.extend_from_slice(&self.body);
        Ok(bytes)
    }

    fn decode(bytes: Vec<u8>) -> Result<Self> {
        let bytes = Bytes::from(bytes);
        let end = bytes.iter().position(|byte| *byte == b'\n');
        let end = end.context("a cached answer has no head")?;
        let head: Head = serde_json::from_slice(&bytes[..end])?;
        Ok(Self {
            content_type: HeaderValue::from_str(&head.content_type)?,
            body: bytes.slice(end + 1..),
            route: head.route,
            left_out: head.left_out,
            saved_ms: head.saved_ms,
            expires_ms: head.expires_ms,
        })
    }

    fn is_fresh(&self, max_age: Option<Duration>) -> bool {
        let now = now_ms();
        self.expires_ms > now
            && max_age
                .is_none_or(|most| u128::from(now.abs_diff(self.saved_ms)) <= most.as_millis())
    }
}

/// A question as a point among others with the same settings and the same conversation so far.
#[derive(Clone)]
pub struct Near {
    pub bucket: Key,
    pub vector: Arc<[f32]>,
}

impl Near {
    /// Vectors of the same length one make their product the cosine.
    pub fn new(bucket: Key, mut vector: Vec<f32>) -> Option<Self> {
        let length = vector.iter().map(|part| part * part).sum::<f32>().sqrt();
        if !length.is_normal() {
            return None;
        }
        for part in &mut vector {
            *part /= length;
        }
        Some(Self {
            bucket,
            vector: vector.into(),
        })
    }

    fn likeness(&self, other: &[f32]) -> f64 {
        if self.vector.len() != other.len() {
            return 0.0;
        }
        let pairs = self.vector.iter().zip(other);
        pairs.map(|(a, b)| f64::from(*a) * f64::from(*b)).sum()
    }

    fn bytes(&self) -> Vec<u8> {
        let parts = self.vector.iter();
        parts.flat_map(|part| part.to_le_bytes()).collect()
    }

    /// The nearest of the earlier questions that is near enough.
    fn nearest(&self, all: impl Iterator<Item = (Key, Vec<f32>)>, least: f64) -> Option<Key> {
        all.map(|(id, vector)| (id, self.likeness(&vector)))
            .filter(|(_, likeness)| *likeness >= least)
            .max_by(|(_, one), (_, other)| one.total_cmp(other))
            .map(|(id, _)| id)
    }
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    let parts = bytes.chunks_exact(4);
    parts
        .map(|part| f32::from_le_bytes([part[0], part[1], part[2], part[3]]))
        .collect()
}

#[derive(Default)]
struct Entries {
    map: HashMap<Key, Entry>,
    /// The questions of those entries that have a vector.
    near: HashMap<Key, Vec<Question>>,
    bytes: usize,
}

enum Shared {
    Ledger(Ledger),
    Redis(Arc<Redis>),
}

#[derive(Default)]
pub struct Cache {
    entries: Mutex<Entries>,
    shared: Option<Shared>,
    swept_ms: AtomicI64,
}

/// Identifies a request within one app. Apps never see each other's responses.
pub fn key(app: &str, api: Api, beta: &str, body: &Value) -> Key {
    let mut hash = Sha256::new();
    for part in [app, &format!("{api:?}"), beta, &canonical_json(body)] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

/// Tells requests apart by more than what the client sent.
pub fn with(key: &Key, more: &str) -> Key {
    let mut hash = Sha256::new();
    hash.update(key);
    hash.update(more);
    hash.finalize().into()
}

/// Takes the last question out of a request. What is left has to be the same for two questions to
/// be compared, so the instructions, the tools and the conversation so far never differ.
pub fn question(api: Api, body: &Value) -> Option<(String, Value)> {
    let list = match api {
        Api::Chat | Api::Messages => "messages",
        Api::Responses => "input",
        _ => return None,
    };
    let mut rest = body.clone();
    let place = match &mut rest[list] {
        text @ Value::String(_) => text,
        Value::Array(messages) => {
            let last = messages.last_mut().filter(|last| last["role"] == "user")?;
            match &mut last["content"] {
                text @ Value::String(_) => text,
                Value::Array(parts) => {
                    let mut texts = parts.iter_mut().filter(|part| part["text"].is_string());
                    let only = texts.next()?;
                    if texts.next().is_some() {
                        return None;
                    }
                    &mut only["text"]
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    let Value::String(text) = std::mem::take(place) else {
        return None;
    };
    let fits = !text.trim().is_empty() && text.len() <= LONGEST_QUESTION;
    fits.then_some((text, rest))
}

impl Cache {
    pub fn new(settings: Option<&Settings>, ledger: &Ledger) -> Result<Self> {
        let shared = match settings.map(|settings| (settings.store, &settings.redis_url_env)) {
            Some((Store::Ledger, _)) => Some(Shared::Ledger(ledger.clone())),
            Some((Store::Redis, Some(variable))) => {
                let redis = Redis::new(&config::secret(variable)?)
                    .with_context(|| format!("the address in {variable}"))?;
                Some(Shared::Redis(Arc::new(redis)))
            }
            _ => None,
        };
        Ok(Self {
            shared,
            ..Self::default()
        })
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The answer to exactly this request, if one is no older than `max_age`.
    pub async fn get(&self, key: &Key, max_age: Option<Duration>) -> Option<Entry> {
        let fresh = |entry: &Entry| entry.is_fresh(max_age);
        if let Some(entry) = self.entries().map.get(key).filter(|entry| fresh(entry)) {
            return Some(entry.clone());
        }
        let bytes = match self.shared.as_ref()? {
            Shared::Ledger(ledger) => {
                let args = args![key, now_ms()];
                let found = ledger.peek(move |db| {
                    db.query(
                        "SELECT entry FROM gateway_cache WHERE id=?1 AND expires_ms>?2",
                        args,
                    )?
                    .first()
                    .map(|row| row.get::<Vec<u8>>(0))
                    .transpose()
                });
                found.await
            }
            Shared::Redis(redis) => redis.get(key).await,
        };
        let entry = bytes
            .and_then(|bytes| bytes.map(Entry::decode).transpose())
            .inspect_err(|err| complain(&format!("{err:#}")))
            .ok()??;
        if !fresh(&entry) {
            return None;
        }
        self.remember(*key, entry.clone(), None);
        Some(entry)
    }

    /// The answer to an earlier question that means the same.
    pub async fn similar(
        &self,
        near: &Near,
        least: f64,
        max_age: Option<Duration>,
    ) -> Option<Entry> {
        let here = {
            let entries = self.entries();
            let all = entries.near.get(&near.bucket).into_iter().flatten();
            let known = all.filter(|(id, _)| {
                let entry = entries.map.get(id);
                entry.is_some_and(|entry| entry.is_fresh(max_age))
            });
            near.nearest(known.map(|(id, vector)| (*id, vector.to_vec())), least)
        };
        if let Some(id) = here {
            return self.get(&id, max_age).await;
        }
        let found = match self.shared.as_ref()? {
            Shared::Ledger(ledger) => {
                let args = args![&near.bucket, now_ms(), MOST_NEAR as u64];
                let found = ledger.peek(move |db| {
                    db.query(
                        "SELECT id, vector FROM gateway_cache
                         WHERE bucket=?1 AND bucket IS NOT NULL AND expires_ms>?2
                         ORDER BY expires_ms DESC LIMIT ?3",
                        args,
                    )?
                    .iter()
                    .map(|row| Ok((row.get(0)?, row.get(1)?)))
                    .collect::<Result<Vec<(Vec<u8>, Vec<u8>)>>>()
                });
                found.await
            }
            Shared::Redis(redis) => redis.near(&near.bucket).await,
        };
        let found = found
            .inspect_err(|err| complain(&format!("{err:#}")))
            .ok()?;
        let all = found
            .into_iter()
            .filter_map(|(id, vector)| Some((Key::try_from(id).ok()?, floats(&vector))));
        let id = near.nearest(all, least)?;
        self.get(&id, max_age).await
    }

    /// Remembers an answer. Gateways that share it see it a moment later.
    pub fn insert(&self, slot: CacheSlot, content_type: HeaderValue, body: Bytes) {
        if body.len() > MAX_ENTRY_BYTES || !slot.keep {
            return;
        }
        let now = now_ms();
        let ttl = i64::try_from(slot.ttl.as_millis()).unwrap_or(i64::MAX);
        let entry = Entry {
            content_type,
            body,
            route: slot.route,
            left_out: slot.left_out,
            saved_ms: now,
            expires_ms: now.saturating_add(ttl),
        };
        self.share(slot.key, &entry, slot.near.as_ref(), slot.ttl);
        self.remember(slot.key, entry, slot.near);
    }

    fn share(&self, key: Key, entry: &Entry, near: Option<&Near>, ttl: Duration) {
        let Some(shared) = &self.shared else {
            return;
        };
        let Ok(bytes) = entry.encode() else {
            return;
        };
        let near = near.map(|near| (near.bucket, near.bytes()));
        match shared {
            Shared::Ledger(ledger) => {
                let now = now_ms();
                let sweep = now - self.swept_ms.load(Ordering::Relaxed) > 60_000;
                if sweep {
                    self.swept_ms.store(now, Ordering::Relaxed);
                }
                let (bucket, vector) = near.unzip();
                let bucket = bucket.map(|bucket| bucket.to_vec());
                let args = args![&key, bucket, vector, entry.expires_ms, bytes];
                let saving = ledger.keep(move |db| {
                    db.execute(
                        "INSERT INTO gateway_cache (id, bucket, vector, expires_ms, entry)
                         VALUES (?1,?2,?3,?4,?5) ON CONFLICT (id) DO UPDATE SET
                            bucket=excluded.bucket, vector=excluded.vector,
                            expires_ms=excluded.expires_ms, entry=excluded.entry",
                        args,
                    )?;
                    if sweep {
                        tidy(db, now)?;
                    }
                    Ok(())
                });
                if let Err(err) = saving {
                    complain(&format!("{err:#}"));
                }
            }
            Shared::Redis(redis) => {
                let redis = redis.clone();
                tokio::spawn(async move {
                    if let Err(err) = redis.put(&key, bytes, near, ttl).await {
                        complain(&format!("{err:#}"));
                    }
                });
            }
        }
    }

    fn remember(&self, key: Key, entry: Entry, near: Option<Near>) {
        let mut entries = self.entries();
        let entries = &mut *entries;
        let now = now_ms();
        entries.bytes += entry.body.len();
        if let Some(old) = entries.map.insert(key, entry) {
            entries.bytes -= old.body.len();
        }
        if let Some(near) = near {
            let all = entries.near.entry(near.bucket).or_default();
            all.retain(|(id, _)| *id != key && entries.map.contains_key(id));
            if all.len() >= MOST_NEAR {
                all.remove(0);
            }
            all.push((key, near.vector));
        }
        let before = entries.map.len();
        if entries.bytes > MAX_BYTES || entries.map.len() > 10_000 {
            entries.map.retain(|_, entry| entry.expires_ms > now);
            entries.bytes = entries.map.values().map(|entry| entry.body.len()).sum();
        }
        while entries.bytes > MAX_BYTES || entries.map.len() > 10_000 {
            let soonest = entries
                .map
                .iter()
                .min_by_key(|(_, entry)| entry.expires_ms)
                .map(|(key, _)| *key);
            match soonest.and_then(|key| entries.map.remove(&key)) {
                Some(old) => entries.bytes -= old.body.len(),
                None => break,
            }
        }
        if entries.map.len() < before {
            let map = &entries.map;
            entries.near.retain(|_, all| {
                all.retain(|(id, _)| map.contains_key(id));
                !all.is_empty()
            });
        }
    }
}

/// Removes what has expired, and the oldest answers if there are very many.
fn tidy(db: &mut Db, now: i64) -> Result<()> {
    db.execute("DELETE FROM gateway_cache WHERE expires_ms<?1", args![now])?;
    db.execute(
        "DELETE FROM gateway_cache WHERE expires_ms < (SELECT MIN(expires_ms) FROM (
            SELECT expires_ms FROM gateway_cache ORDER BY expires_ms DESC LIMIT ?1) AS newest)",
        args![MOST_SHARED],
    )?;
    Ok(())
}

/// Says in the log that a shared cache is in trouble, at most once a minute. Requests go on
/// without it.
fn complain(reason: &str) {
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = now_ms();
    if now - LAST.load(Ordering::Relaxed) > 60_000 {
        LAST.store(now, Ordering::Relaxed);
        eprintln!("relayorb gateway: the shared cache doesn't work now: {reason}");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn slot(id: u8, ttl: Duration, near: Option<Near>) -> CacheSlot {
        CacheSlot {
            scope: String::new(),
            key: [id; 32],
            ttl,
            route: "r".to_owned(),
            left_out: None,
            near,
            keep: true,
        }
    }

    #[test]
    fn keys_separate_apps_and_ignore_field_order() {
        let one = json!({"model":"m","messages":[1]});
        let same: Value = serde_json::from_str(r#"{"messages":[1],"model":"m"}"#).unwrap();
        assert_eq!(
            key("a", Api::Chat, "", &one),
            key("a", Api::Chat, "", &same)
        );
        assert_ne!(key("a", Api::Chat, "", &one), key("b", Api::Chat, "", &one));
        assert_ne!(
            key("a", Api::Chat, "", &one),
            key("a", Api::Messages, "", &one)
        );
        assert_ne!(
            key("a", Api::Chat, "", &one),
            key("a", Api::Chat, "x", &one)
        );
    }

    #[tokio::test]
    async fn entries_expire_and_stay_within_the_size_limit() {
        let cache = Cache::default();
        let kind = HeaderValue::from_static("text/plain");
        let put = |id: u8, seconds, size| {
            let slot = slot(id, Duration::from_secs(seconds), None);
            cache.insert(slot, kind.clone(), vec![0; size].into());
        };
        put(0, 0, 1);
        assert!(cache.get(&[0; 32], None).await.is_none());
        put(1, 60, MAX_ENTRY_BYTES + 1);
        assert!(cache.get(&[1; 32], None).await.is_none());
        for id in 2..40 {
            put(id, 60 + u64::from(id), MAX_ENTRY_BYTES);
        }
        assert!(cache.get(&[2; 32], None).await.is_none());
        assert!(cache.get(&[39; 32], None).await.is_some());
        let entries = cache.entries();
        assert!(entries.bytes <= MAX_BYTES);
        assert_eq!(entries.bytes, entries.map.len() * MAX_ENTRY_BYTES);
    }

    #[tokio::test]
    async fn the_nearest_question_of_the_same_kind_answers() {
        let cache = Cache::default();
        let kind = HeaderValue::from_static("text/plain");
        let near = |bucket: u8, vector: [f32; 2]| Near::new([bucket; 32], vector.to_vec()).unwrap();
        for (id, vector) in [(1, [1.0, 0.0]), (2, [0.9, 0.5]), (3, [0.0, 1.0])] {
            let slot = slot(id, Duration::from_secs(60), Some(near(7, vector)));
            cache.insert(slot, kind.clone(), vec![id].into());
        }
        let find = async |bucket, vector, least| {
            let found = cache.similar(&near(bucket, vector), least, None).await;
            found.map(|entry| entry.body[0])
        };
        assert_eq!(find(7, [2.0, 0.1], 0.95).await, Some(1));
        assert_eq!(find(7, [0.9, 0.45], 0.95).await, Some(2));
        assert_eq!(find(7, [-1.0, 0.0], 0.95).await, None);
        assert_eq!(find(8, [1.0, 0.0], 0.95).await, None);
        assert!(Near::new([0; 32], vec![0.0, 0.0]).is_none());
    }

    #[test]
    fn only_the_last_question_may_differ() {
        let ask = |system: &str, text: &str| {
            json!({"model":"m","messages":[{"role":"system","content":system},
                {"role":"user","content":text}]})
        };
        let (one, rest) = question(Api::Chat, &ask("a", "How tall is it?")).unwrap();
        assert_eq!(one, "How tall is it?");
        assert_eq!(
            question(Api::Chat, &ask("a", "What height?")).unwrap().1,
            rest
        );
        assert_ne!(
            question(Api::Chat, &ask("b", "What height?")).unwrap().1,
            rest
        );
        // An answer to a tool isn't a question, and neither is an image.
        let tool = json!({"messages":[{"role":"tool","content":"4"}]});
        assert!(question(Api::Chat, &tool).is_none());
        let image = |url: &str| {
            json!({"messages":[{"role":"user","content":[{"type":"text","text":"What is this?"},
                {"type":"image_url","image_url":{"url":url}}]}]})
        };
        let (_, rest) = question(Api::Chat, &image("one")).unwrap();
        assert_ne!(question(Api::Chat, &image("two")).unwrap().1, rest);
        assert_eq!(
            question(Api::Responses, &json!({"input":"hi"})).unwrap().0,
            "hi"
        );
    }

    #[test]
    fn an_entry_survives_a_shared_store() {
        let entry = Entry {
            content_type: HeaderValue::from_static("text/event-stream"),
            body: Bytes::from_static(b"data: 1\n\ndata: 2\n\n"),
            route: "main".to_owned(),
            left_out: Some("top_p".to_owned()),
            saved_ms: 1,
            expires_ms: 2,
        };
        let back = Entry::decode(entry.encode().unwrap()).unwrap();
        assert_eq!(back.body, entry.body);
        assert_eq!((back.route, back.left_out), (entry.route, entry.left_out));
        assert!(Entry::decode(b"nothing".to_vec()).is_err());
    }
}

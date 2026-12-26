//! Complete responses kept in memory for apps that opt in.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{body::Bytes, http::HeaderValue};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::config::Api;
use crate::message::canonical_json;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 4 * 1024 * 1024;

pub type Key = [u8; 32];

#[derive(Clone)]
pub struct Entry {
    pub content_type: HeaderValue,
    pub body: Bytes,
    pub route: String,
    /// The settings that the model didn't take.
    pub left_out: Option<String>,
    expires: Instant,
}

#[derive(Default)]
struct Entries {
    map: HashMap<Key, Entry>,
    bytes: usize,
}

#[derive(Default)]
pub struct Cache(Mutex<Entries>);

/// Identifies a request within one app. Apps never see each other's responses.
pub fn key(app: &str, api: Api, beta: &str, body: &Value) -> Key {
    let mut hash = Sha256::new();
    for part in [app, &format!("{api:?}"), beta, &canonical_json(body)] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

impl Cache {
    pub fn get(&self, key: &Key) -> Option<Entry> {
        let entries = self.0.lock().expect("cache lock");
        entries
            .map
            .get(key)
            .filter(|entry| entry.expires > Instant::now())
            .cloned()
    }

    pub fn insert(
        &self,
        key: Key,
        ttl: Duration,
        route: &str,
        left_out: Option<String>,
        content_type: HeaderValue,
        body: Bytes,
    ) {
        if body.len() > MAX_ENTRY_BYTES {
            return;
        }
        let mut entries = self.0.lock().expect("cache lock");
        let entries = &mut *entries;
        let now = Instant::now();
        let added = body.len();
        let entry = Entry {
            content_type,
            body,
            route: route.to_owned(),
            left_out,
            expires: now + ttl,
        };
        entries.bytes += added;
        if let Some(old) = entries.map.insert(key, entry) {
            entries.bytes -= old.body.len();
        }
        if entries.bytes > MAX_BYTES || entries.map.len() > 10_000 {
            entries.map.retain(|_, entry| entry.expires > now);
            entries.bytes = entries.map.values().map(|entry| entry.body.len()).sum();
        }
        while entries.bytes > MAX_BYTES || entries.map.len() > 10_000 {
            let soonest = entries
                .map
                .iter()
                .min_by_key(|(_, entry)| entry.expires)
                .map(|(key, _)| *key);
            match soonest.and_then(|key| entries.map.remove(&key)) {
                Some(old) => entries.bytes -= old.body.len(),
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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

    #[test]
    fn entries_expire_and_stay_within_the_size_limit() {
        let cache = Cache::default();
        let kind = HeaderValue::from_static("text/plain");
        let put = |id: u8, ttl, size| {
            cache.insert([id; 32], ttl, "r", None, kind.clone(), vec![0; size].into());
        };
        put(0, Duration::ZERO, 1);
        assert!(cache.get(&[0; 32]).is_none());
        put(1, Duration::from_secs(60), MAX_ENTRY_BYTES + 1);
        assert!(cache.get(&[1; 32]).is_none());
        for id in 2..40 {
            put(id, Duration::from_secs(60 + u64::from(id)), MAX_ENTRY_BYTES);
        }
        assert!(cache.get(&[2; 32]).is_none());
        assert!(cache.get(&[39; 32]).is_some());
        let entries = cache.0.lock().unwrap();
        assert!(entries.bytes <= MAX_BYTES);
        assert_eq!(entries.bytes, entries.map.len() * MAX_ENTRY_BYTES);
    }
}

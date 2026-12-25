//! Keys created while the gateway runs. The ledger keeps only their digests.

use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use uuid::Uuid;

use super::{
    config::{digest, App},
    ledger::Ledger,
};
use crate::store::now_ms;

#[derive(Serialize)]
pub struct KeyRecord {
    pub name: String,
    pub settings: App,
    pub created_ms: i64,
    pub expires_ms: Option<i64>,
    pub revoked_ms: Option<i64>,
}

/// A name may appear in URLs and logs, so it stays simple.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

pub fn generate() -> String {
    format!("rk-{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

impl Ledger {
    /// Stores a new key and returns it. It can't be read back later.
    pub fn create_key(&self, name: &str, app: &App, expires_ms: Option<i64>) -> Result<String> {
        ensure!(
            valid_name(name),
            "a key name needs 1 to 64 letters, digits, dots, dashes or underscores"
        );
        let key = generate();
        let added = self.connection().execute(
            "INSERT INTO gateway_keys (name, digest, settings, created_ms, expires_ms)
             VALUES (?1,?2,?3,?4,?5) ON CONFLICT (name) DO NOTHING",
            params![
                name,
                digest(&key),
                serde_json::to_string(app)?,
                now_ms(),
                expires_ms
            ],
        )?;
        // Names stay taken after revocation, so a new key can't inherit old spending.
        ensure!(added == 1, "the key name {name} was already used");
        Ok(key)
    }

    pub fn update_key(&self, name: &str, app: &App) -> Result<()> {
        let changed = self.connection().execute(
            "UPDATE gateway_keys SET settings=?2 WHERE name=?1 AND revoked_ms IS NULL",
            params![name, serde_json::to_string(app)?],
        )?;
        ensure!(changed == 1, "no active key named {name}");
        Ok(())
    }

    pub fn revoke_key(&self, name: &str) -> Result<()> {
        let changed = self.connection().execute(
            "UPDATE gateway_keys SET revoked_ms=?2 WHERE name=?1 AND revoked_ms IS NULL",
            params![name, now_ms()],
        )?;
        ensure!(changed == 1, "no active key named {name}");
        Ok(())
    }

    pub fn keys(&self) -> Result<Vec<KeyRecord>> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT name, settings, created_ms, expires_ms, revoked_ms
             FROM gateway_keys ORDER BY created_ms, name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                KeyRecord {
                    name: row.get(0)?,
                    settings: App::default(),
                    created_ms: row.get(2)?,
                    expires_ms: row.get(3)?,
                    revoked_ms: row.get(4)?,
                },
            ))
        })?;
        rows.map(|row| {
            let (settings, mut record) = row?;
            record.settings = serde_json::from_str(&settings)?;
            Ok(record)
        })
        .collect()
    }

    /// Looks up an active key by the digest of what the client sent.
    pub fn authenticate(&self, digest: &[u8; 32]) -> Result<Option<(String, App)>> {
        let found: Option<(String, String)> = self
            .connection()
            .query_row(
                "SELECT name, settings FROM gateway_keys WHERE digest=?1 AND revoked_ms IS NULL
                 AND (expires_ms IS NULL OR expires_ms > ?2)",
                params![digest, now_ms()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        found
            .map(|(name, settings)| Ok((name, serde_json::from_str(&settings)?)))
            .transpose()
    }
}

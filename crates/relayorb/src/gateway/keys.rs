//! Keys created while the gateway runs. The ledger keeps only their digests.

use anyhow::{ensure, Result};
use serde::Serialize;
use uuid::Uuid;

use super::{
    config::{digest, App},
    db::args,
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
        let args = args![
            name,
            &digest(&key),
            serde_json::to_string(app)?,
            now_ms(),
            expires_ms
        ];
        let added = self.write(|db| {
            db.execute(
                "INSERT INTO gateway_keys (name, digest, settings, created_ms, expires_ms)
                 VALUES (?1,?2,?3,?4,?5) ON CONFLICT (name) DO NOTHING",
                args,
            )
        })?;
        // Names stay taken after revocation, so a new key can't inherit old spending.
        ensure!(added == 1, "the key name {name} was already used");
        Ok(key)
    }

    pub fn update_key(&self, name: &str, app: &App) -> Result<()> {
        let args = args![name, serde_json::to_string(app)?];
        let changed = self.write(|db| {
            db.execute(
                "UPDATE gateway_keys SET settings=?2 WHERE name=?1 AND revoked_ms IS NULL",
                args,
            )
        })?;
        ensure!(changed == 1, "no active key named {name}");
        Ok(())
    }

    pub fn revoke_key(&self, name: &str) -> Result<()> {
        let args = args![name, now_ms()];
        let changed = self.write(|db| {
            db.execute(
                "UPDATE gateway_keys SET revoked_ms=?2 WHERE name=?1 AND revoked_ms IS NULL",
                args,
            )
        })?;
        ensure!(changed == 1, "no active key named {name}");
        Ok(())
    }

    pub fn keys(&self) -> Result<Vec<KeyRecord>> {
        self.read(|db| {
            db.query(
                "SELECT name, settings, created_ms, expires_ms, revoked_ms
                 FROM gateway_keys ORDER BY created_ms, name",
                args![],
            )?
            .iter()
            .map(|row| {
                Ok(KeyRecord {
                    name: row.get(0)?,
                    settings: serde_json::from_str(&row.get::<String>(1)?)?,
                    created_ms: row.get(2)?,
                    expires_ms: row.get(3)?,
                    revoked_ms: row.get(4)?,
                })
            })
            .collect()
        })
    }
}

//! Keys created while the gateway runs. The ledger keeps only their digests.

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use uuid::Uuid;

use super::{
    config::{digest, App},
    db::{args, Db},
    ledger::Ledger,
    people::{check_owner, record, Actor},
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

/// A name appears in URLs and logs, so it stays simple.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

pub fn generate() -> String {
    format!("rk-{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// Every key ever made, oldest first.
pub fn list(db: &mut Db) -> Result<Vec<KeyRecord>> {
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
}

impl Ledger {
    /// Stores a new key and returns it. It can't be read back later. `check` runs in the same
    /// transaction.
    pub fn create_key(
        &self,
        actor: &Actor,
        name: &str,
        app: &App,
        expires_ms: Option<i64>,
        check: impl FnOnce(&mut Db) -> Result<()> + Send + 'static,
    ) -> Result<String> {
        ensure!(
            valid_name(name),
            "a key name needs 1 to 64 letters, digits, dots, dashes or underscores"
        );
        let key = generate();
        let digest = digest(&key);
        let (name, app) = (name.to_owned(), app.clone());
        self.write_as(actor, move |db, actor| {
            check(db)?;
            check_owner(db, &name, &app)?;
            let added = db.execute(
                "INSERT INTO gateway_keys (name, digest, settings, created_ms, expires_ms, by_member)
                 VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT (name) DO NOTHING",
                args![
                    &name,
                    &digest,
                    serde_json::to_string(&app)?,
                    now_ms(),
                    expires_ms,
                    by_member(actor)
                ],
            )?;
            // Names stay taken after revocation, so a new key can't inherit old spending.
            ensure!(added == 1, "the key name {name} was already used");
            let detail = serde_json::json!({"after":app,"expires_ms":expires_ms});
            record(db, actor.name(), "key.add", &name, &detail)
        })?;
        Ok(key)
    }

    /// Changes a key's settings. `change` gets the current ones.
    pub fn update_key(
        &self,
        actor: &Actor,
        name: &str,
        change: impl FnOnce(&mut Db, App) -> Result<App> + Send + 'static,
    ) -> Result<()> {
        let name = name.to_owned();
        self.write_as(actor, move |db, actor| {
            let before = active(db, &name)?;
            let after = change(db, before.clone())?;
            check_owner(db, &name, &after)?;
            db.execute(
                "UPDATE gateway_keys SET settings=?2 WHERE name=?1",
                args![&name, serde_json::to_string(&after)?],
            )?;
            if before.limits().budgets() != after.limits().budgets() {
                db.execute(
                    "UPDATE gateway_keys SET by_member=?2 WHERE name=?1",
                    args![&name, by_member(actor)],
                )?;
            }
            let detail = serde_json::json!({"before":before,"after":after});
            record(db, actor.name(), "key.change", &name, &detail)
        })
    }

    /// Replaces a key's secret. Its settings and spending stay.
    pub fn rotate_key(&self, actor: &Actor, name: &str) -> Result<String> {
        let key = generate();
        let digest = digest(&key);
        let name = name.to_owned();
        self.write_as(actor, move |db, actor| {
            let key = managed(db, actor, &name)?;
            // Whoever rotates a key gets to use it.
            ensure!(
                actor.is_admin() || key.user.as_ref().is_none_or(|user| actor.is(user)),
                "only an admin or its user can rotate this key; you can revoke it"
            );
            db.execute(
                "UPDATE gateway_keys SET digest=?2 WHERE name=?1",
                args![&name, &digest],
            )?;
            record(
                db,
                actor.name(),
                "key.rotate",
                &name,
                &serde_json::json!({}),
            )
        })?;
        Ok(key)
    }

    pub fn revoke_key(&self, actor: &Actor, name: &str) -> Result<()> {
        let name = name.to_owned();
        self.write_as(actor, move |db, actor| {
            managed(db, actor, &name)?;
            db.execute(
                "UPDATE gateway_keys SET revoked_ms=?2 WHERE name=?1",
                args![&name, now_ms()],
            )?;
            record(
                db,
                actor.name(),
                "key.revoke",
                &name,
                &serde_json::json!({}),
            )
        })
    }

    pub fn keys(&self) -> Result<Vec<KeyRecord>> {
        self.read(list)
    }
}

/// What to remember about whoever sets a key's own budget.
fn by_member(actor: &Actor) -> Option<i64> {
    (!actor.is_admin()).then_some(1)
}

/// Refuses a key that the actor doesn't manage as if it didn't exist.
fn managed(db: &mut Db, actor: &Actor, name: &str) -> Result<App> {
    let key = active(db, name)?;
    ensure!(actor.manages_key(&key), "no active key is named {name}");
    Ok(key)
}

/// The settings of a key that hasn't been revoked.
fn active(db: &mut Db, name: &str) -> Result<App> {
    let found = db.query(
        "SELECT settings FROM gateway_keys WHERE name=?1 AND revoked_ms IS NULL",
        args![name],
    )?;
    let row = found
        .first()
        .with_context(|| format!("no active key is named {name}"))?;
    Ok(serde_json::from_str(&row.get::<String>(0)?)?)
}

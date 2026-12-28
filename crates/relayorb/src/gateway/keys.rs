//! Keys created while the gateway runs. The ledger keeps only their digests.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
    config::{digest, App, Limits},
    db::{args, Db},
    ledger::Ledger,
    mcp,
    people::{check_owner, record, Actor, Role, User},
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

/// Checks a key that someone chose instead of a random one.
pub fn check_chosen(key: &str) -> Result<()> {
    let kinds: std::collections::BTreeSet<u8> = key.bytes().collect();
    ensure!(
        (32..=512).contains(&key.len())
            && key.bytes().all(|byte| byte.is_ascii_graphic())
            && kinds.len() >= 8,
        "a key that you choose needs 32 to 512 letters, digits or symbols, without spaces, and has \
         to be hard to guess"
    );
    Ok(())
}

/// The digest of a key that no other key had, not even one that was revoked.
fn unused(db: &mut Db, key: &str) -> Result<[u8; 32]> {
    let digest = digest(key);
    let used = db.query("SELECT 1 FROM gateway_keys WHERE digest=?1", args![&digest])?;
    ensure!(used.is_empty(), "this key was already used; choose another");
    Ok(digest)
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
    /// Stores a new key and returns it. It can't be read back later. `chosen` replaces the random
    /// one. `check` runs in the same transaction.
    pub fn create_key(
        &self,
        actor: &Actor,
        name: &str,
        app: &App,
        expires_ms: Option<i64>,
        chosen: Option<String>,
        check: impl FnOnce(&mut Db) -> Result<()> + Send + 'static,
    ) -> Result<String> {
        ensure!(
            valid_name(name),
            "a key name needs 1 to 64 letters, digits, dots, dashes or underscores"
        );
        let is_chosen = chosen.is_some();
        let key = chosen.unwrap_or_else(generate);
        check_chosen(&key)?;
        let (name, app, secret) = (name.to_owned(), app.clone(), key.clone());
        self.write_as(actor, move |db, actor| {
            ensure!(
                !is_chosen || actor.is_admin(),
                "only an admin can choose what a key is"
            );
            check(db)?;
            let digest = unused(db, &secret)?;
            check_owner(db, &name, &app)?;
            let added = db.execute(
                "INSERT INTO gateway_keys (name, digest, settings, created_ms, expires_ms, granted)
                 VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT (name) DO NOTHING",
                args![
                    &name,
                    &digest,
                    serde_json::to_string(&app)?,
                    now_ms(),
                    expires_ms,
                    grant(actor.is_admin().then(|| app.limits()))?
                ],
            )?;
            // Names stay taken after revocation, so a new key can't inherit old spending.
            ensure!(added == 1, "the key name {name} was already used");
            if app.user.as_deref().is_some_and(|user| !actor.is(user)) {
                remember_cap(db, actor, &name, Some(app.limits()))?;
            }
            let detail = serde_json::json!({"after":app,"expires_ms":expires_ms});
            record(db, actor.name(), "key.add", &name, &detail)
        })?;
        Ok(key)
    }

    /// Changes a key's settings. `change` gets the current ones. An admin who `sets_budget`
    /// stands by the key's budget, also if it stays the same.
    pub fn update_key(
        &self,
        actor: &Actor,
        name: &str,
        sets_budget: bool,
        change: impl FnOnce(&mut Db, App) -> Result<App> + Send + 'static,
    ) -> Result<()> {
        let name = name.to_owned();
        self.write_as(actor, move |db, actor| {
            let before = active(db, &name)?;
            let after = change(db, before.clone())?;
            check_owner(db, &name, &after)?;
            hold_cap(db, actor, &name, &before, &after)?;
            db.execute(
                "UPDATE gateway_keys SET settings=?2 WHERE name=?1",
                args![&name, serde_json::to_string(&after)?],
            )?;
            let differs = before.limits().budgets() != after.limits().budgets();
            if actor.is_admin() && (sets_budget || differs) {
                db.execute(
                    "UPDATE gateway_keys SET granted=?2 WHERE name=?1",
                    args![&name, grant(Some(after.limits()))?],
                )?;
            }
            let detail = serde_json::json!({"before":before,"after":after});
            record(db, actor.name(), "key.change", &name, &detail)
        })
    }

    /// Replaces a key's secret. Its settings and spending stay.
    pub fn rotate_key(&self, actor: &Actor, name: &str, chosen: Option<String>) -> Result<String> {
        let is_chosen = chosen.is_some();
        let key = chosen.unwrap_or_else(generate);
        check_chosen(&key)?;
        let (name, secret) = (name.to_owned(), key.clone());
        self.write_as(actor, move |db, actor| {
            ensure!(
                !is_chosen || actor.is_admin(),
                "only an admin can choose what a key is"
            );
            let digest = unused(db, &secret)?;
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
            mcp::oauth::forget_owner(db, &format!("key:{name}"))?;
            record(
                db,
                actor.name(),
                "key.revoke",
                &name,
                &serde_json::json!({}),
            )
        })
    }

    /// The digest of each key that still works, by its name.
    pub fn key_digests(&self) -> Result<Vec<(String, String)>> {
        self.read(|db| {
            let sql = "SELECT name, digest FROM gateway_keys WHERE revoked_ms IS NULL";
            let rows = db.query(sql, args![])?;
            let read =
                |row: &super::db::Row| Ok((row.get(0)?, hex::encode(row.get::<Vec<u8>>(1)?)));
            rows.iter().map(read).collect()
        })
    }

    pub fn keys(&self) -> Result<Vec<KeyRecord>> {
        self.read(list)
    }
}

/// Limits that an admin or lead set on someone's key, which that person can only lower.
#[derive(Serialize, Deserialize)]
struct Cap {
    by: String,
    limits: Limits,
}

fn remember_cap(db: &mut Db, actor: &Actor, name: &str, limits: Option<Limits>) -> Result<()> {
    let cap = limits.filter(Limits::any).map(|limits| Cap {
        by: actor.name().to_owned(),
        limits: Limits {
            temporary_budget: None,
            ..limits
        },
    });
    let cap = cap.map(|cap| serde_json::to_string(&cap)).transpose()?;
    db.execute(
        "UPDATE gateway_keys SET cap=?2 WHERE name=?1",
        args![name, cap],
    )?;
    Ok(())
}

/// Keeps the owner of a key within the limits that others set on it, and remembers new ones.
fn hold_cap(db: &mut Db, actor: &Actor, name: &str, before: &App, after: &App) -> Result<()> {
    let limits = Limits {
        temporary_budget: None,
        ..after.limits()
    };
    let was = Limits {
        temporary_budget: None,
        ..before.limits()
    };
    if limits == was {
        return Ok(());
    }
    // Nobody is above themselves, except an admin.
    let is_own = before.user.as_deref().is_some_and(|user| actor.is(user));
    let leads = before.team.as_ref().is_some_and(|team| actor.leads(team));
    if actor.is_admin() || leads && !is_own {
        let has_owner = before.user.is_some() && !is_own;
        return remember_cap(db, actor, name, has_owner.then_some(limits));
    }
    let row = db.query_one("SELECT cap FROM gateway_keys WHERE name=?1", args![name])?;
    if let Some(cap) = row.get::<Option<String>>(0)? {
        let cap: Cap = serde_json::from_str(&cap)?;
        ensure!(
            limits.tighter(&cap.limits) == limits,
            "{} set the limits of this key. You can lower them, and only an admin or a lead can \
             raise them",
            cap.by
        );
    }
    Ok(())
}

/// The budgets of its own that an admin gave a key, as stored. None if a member made the key.
pub fn grant(limits: Option<Limits>) -> Result<String> {
    Ok(serde_json::to_string(
        &limits.map(|limits| limits.budgets()),
    )?)
}

/// Whether a key's budgets are no more than what was granted, and whether that was any budget.
pub fn compare(granted: &str, limits: &Limits) -> Result<(bool, bool)> {
    let granted: Option<[Option<i64>; 4]> = serde_json::from_str(granted)?;
    let Some(granted) = granted else {
        return Ok((false, false));
    };
    let within = granted
        .iter()
        .zip(limits.budgets())
        .all(|(most, now)| most.is_none_or(|most| now.is_some_and(|now| now <= most)));
    Ok((within, granted.iter().any(Option::is_some)))
}

/// Whether the person or command behind an entry in the audit log was an admin at that time.
fn was_admin(db: &mut Db, actor: &str, entry: &str) -> Result<bool> {
    let roles = db.query(
        "SELECT detail, CASE WHEN id < ?2 THEN 1 ELSE 0 END FROM gateway_audit
         WHERE target=?1 AND action IN ('user.add','user.change') ORDER BY id",
        args![actor, entry],
    )?;
    let mut role = None;
    for row in &roles {
        let detail: Value = serde_json::from_str(&row.get::<String>(0)?)?;
        if row.get::<i64>(1)? == 1 {
            role = Some(detail["after"]["role"].clone());
        } else {
            // The first change after the entry also says what was there before.
            role = role.or_else(|| Some(detail["before"]["role"].clone()));
            break;
        }
    }
    if let Some(role) = role.filter(|role| !role.is_null()) {
        return Ok(serde_json::from_value::<Role>(role)? == Role::Admin);
    }
    let now = db.query(
        "SELECT settings FROM gateway_groups WHERE kind='user' AND name=?1",
        args![actor],
    )?;
    // Only users have entries here. The admin key and the command line are not among them.
    now.first().map_or(Ok(true), |row| {
        let user: User = serde_json::from_str(&row.get::<String>(0)?)?;
        Ok(user.role == Role::Admin)
    })
}

/// Works out from the audit log what admins gave the keys that an earlier version made.
pub fn fill_grants(db: &mut Db) -> Result<()> {
    let open = db.query(
        "SELECT name, settings FROM gateway_keys WHERE granted IS NULL AND revoked_ms IS NULL",
        args![],
    )?;
    if open.is_empty() {
        return Ok(());
    }
    for row in open {
        let name: String = row.get(0)?;
        let now: App = serde_json::from_str(&row.get::<String>(1)?)?;
        let changes = db.query(
            "SELECT actor, detail, id FROM gateway_audit
             WHERE target=?1 AND action IN ('key.add','key.change') ORDER BY id",
            args![&name],
        )?;
        // An imported key has no entry of its own. An operator made it.
        let mut granted = Some(now.limits());
        for (place, change) in changes.iter().enumerate() {
            let detail: Value = serde_json::from_str(&change.get::<String>(1)?)?;
            let limits = |side: &str| -> Result<Option<Limits>> {
                let app: Option<App> = serde_json::from_value(detail[side].clone())?;
                Ok(app.map(|app| app.limits()))
            };
            let (before, after) = (limits("before")?, limits("after")?);
            if place == 0 {
                granted = before.clone();
            }
            let differs = before.map(|limits| limits.budgets())
                != after.as_ref().map(|limits| limits.budgets());
            if differs && was_admin(db, &change.get::<String>(0)?, &change.get::<String>(2)?)? {
                granted = after;
            }
        }
        db.execute(
            "UPDATE gateway_keys SET granted=?2 WHERE name=?1",
            args![&name, grant(granted)?],
        )?;
    }
    Ok(())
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

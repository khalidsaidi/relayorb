//! Teams, users, their sessions, and the record of who changed what.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::{
    config::{digest, App, Config, Limits},
    db::{args, Db, Value},
    keys::{generate, KeyRecord},
    ledger::{self, Ledger, Scope, Totals},
};
use crate::store::now_ms;

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_groups (
        kind TEXT NOT NULL,
        name TEXT NOT NULL,
        settings TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        removed_ms INTEGER,
        PRIMARY KEY (kind, name)
    );
    CREATE TABLE IF NOT EXISTS gateway_sessions (
        digest BLOB PRIMARY KEY,
        kind TEXT NOT NULL,
        member TEXT NOT NULL,
        expires_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS gateway_audit (
        id TEXT PRIMARY KEY,
        at_ms INTEGER NOT NULL,
        actor TEXT NOT NULL,
        action TEXT NOT NULL,
        target TEXT NOT NULL,
        detail TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS gateway_audit_time ON gateway_audit(at_ms DESC);";

const SESSION_MS: i64 = 12 * 3_600_000;
const LINK_MS: i64 = 24 * 3_600_000;

/// What a user may do in the dashboard and its API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Manages everything.
    Admin,
    /// Sees everything and changes nothing.
    Viewer,
    /// Manages their own keys, and the teams they lead.
    #[default]
    Member,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamRole {
    /// Manages the team's members and keys, but not its limits.
    Lead,
    #[default]
    Member,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Team {
    pub limits: Limits,
    /// Routes and pools that the team's keys may use. Empty means all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_routes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct User {
    pub role: Role,
    pub limits: Limits,
    /// Routes and pools that this user's keys may use. Empty means all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_routes: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub teams: BTreeMap<String, TeamRole>,
    /// Stops the user's keys and sessions without deleting anything.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

/// Limits on everything that goes through the gateway.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Whole {
    pub limits: Limits,
}

/// Something with limits that keys can belong to.
pub trait Group:
    Clone + Default + PartialEq + Serialize + DeserializeOwned + Send + 'static
{
    const KIND: &'static str;
    fn scope(name: &str) -> Scope;
    /// Checks a change. Routes that were there before may have left the config since.
    fn check(&self, name: &str, before: Option<&Self>, config: &Config) -> Result<()>;
}

pub(super) fn check_routes(routes: &[String], known: &[String], config: &Config) -> Result<()> {
    let added: Vec<String> = routes
        .iter()
        .filter(|route| !known.contains(route))
        .cloned()
        .collect();
    match config.unknown_route(&added) {
        Some(route) => bail!("no route or pool is named {route}"),
        None => Ok(()),
    }
}

fn check_limits(limits: &Limits) -> Result<()> {
    ensure!(
        limits.are_valid(),
        "limits must be above zero; leave one out for no limit"
    );
    Ok(())
}

impl Group for Team {
    const KIND: &'static str = "team";
    fn scope(name: &str) -> Scope {
        Scope::Team(name.to_owned())
    }
    fn check(&self, name: &str, before: Option<&Self>, config: &Config) -> Result<()> {
        ensure!(
            super::keys::valid_name(name),
            "a team name needs 1 to 64 letters, digits, dots, dashes or underscores"
        );
        check_limits(&self.limits)?;
        let known = before.map_or(&[][..], |before| &before.allowed_routes);
        check_routes(&self.allowed_routes, known, config)
    }
}

impl Group for User {
    const KIND: &'static str = "user";
    fn scope(name: &str) -> Scope {
        Scope::User(name.to_owned())
    }
    fn check(&self, name: &str, before: Option<&Self>, config: &Config) -> Result<()> {
        ensure!(
            valid_user(name),
            "a user needs an email address or a name of up to 128 letters, digits and . _ - + @"
        );
        check_limits(&self.limits)?;
        // The next sign-in would make them an admin again.
        let demoted = before.is_none_or(|before| before.role == Role::Admin)
            && self.role != Role::Admin
            && config.sso.as_ref().is_some_and(|sso| sso.makes_admin(name));
        ensure!(
            !demoted,
            "{name} is an admin because sso.admins in the config file lists them; keep that role, or \
             take them out there first"
        );
        let known = before.map_or(&[][..], |before| &before.allowed_routes);
        check_routes(&self.allowed_routes, known, config)
    }
}

impl Group for Whole {
    const KIND: &'static str = "all";
    fn scope(_: &str) -> Scope {
        Scope::Everything
    }
    fn check(&self, _: &str, _: Option<&Self>, _: &Config) -> Result<()> {
        check_limits(&self.limits)
    }
}

fn valid_user(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+@".contains(&byte))
        // One person must not become two by typing their address differently.
        && name == name.to_ascii_lowercase()
}

/// A group with its balances.
#[derive(Serialize)]
pub struct GroupRecord<G> {
    pub name: String,
    #[serde(flatten)]
    pub settings: G,
    pub created_ms: i64,
    #[serde(flatten)]
    pub totals: Totals,
}

#[derive(Serialize)]
pub struct AuditRow {
    pub id: String,
    pub at_ms: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: serde_json::Value,
}

/// Records a change in the same transaction that makes it.
pub fn record(
    db: &mut Db,
    actor: &str,
    action: &str,
    target: &str,
    detail: &impl Serialize,
) -> Result<()> {
    db.execute(
        "INSERT INTO gateway_audit VALUES (?1,?2,?3,?4,?5,?6)",
        args![
            uuid::Uuid::now_v7().to_string(),
            now_ms(),
            actor,
            action,
            target,
            serde_json::to_string(detail)?
        ],
    )?;
    Ok(())
}

pub fn group<G: Group>(db: &mut Db, name: &str) -> Result<Option<G>> {
    db.query(
        "SELECT settings FROM gateway_groups WHERE kind=?1 AND name=?2 AND removed_ms IS NULL",
        args![G::KIND, name],
    )?
    .first()
    .map(|row| Ok(serde_json::from_str(&row.get::<String>(0)?)?))
    .transpose()
}

fn put<G: Group>(db: &mut Db, name: &str, settings: &G) -> Result<()> {
    // Someone who comes back continues with what they had spent, so removing and adding a user or
    // team doesn't renew a budget.
    db.execute(
        "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,?4)
         ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings, removed_ms=NULL",
        args![G::KIND, name, serde_json::to_string(settings)?, now_ms()],
    )?;
    Ok(())
}

/// Revokes keys and says how many there were.
fn revoke(db: &mut Db, matches: impl Fn(&App) -> bool) -> Result<Vec<String>> {
    let gone: Vec<String> = super::keys::list(db)?
        .into_iter()
        .filter(|key| key.revoked_ms.is_none() && matches(&key.settings))
        .map(|key| key.name)
        .collect();
    let now = now_ms();
    db.execute_many(
        "UPDATE gateway_keys SET revoked_ms=?2 WHERE name=?1",
        gone.iter().map(|name| args![name, now]).collect(),
    )?;
    Ok(gone)
}

/// Checks who a key belongs to, and that some budget covers it.
pub fn check_owner(db: &mut Db, name: &str, app: &App) -> Result<()> {
    let mut budgets = app.limits().budgets().to_vec();
    if let Some(team) = &app.team {
        let team: Team = group(db, team)?.with_context(|| format!("no team is named {team}"))?;
        budgets.extend(team.limits.budgets());
    }
    if let Some(name) = &app.user {
        let user: User = group(db, name)?.with_context(|| format!("no user is named {name}"))?;
        if let Some(team) = &app.team {
            ensure!(
                user.teams.contains_key(team),
                "user {name} isn't a member of team {team}"
            );
        }
        budgets.extend(user.limits.budgets());
    }
    let whole: Whole = group(db, "")?.unwrap_or_default();
    budgets.extend(whole.limits.budgets());
    ensure!(
        budgets.iter().any(Option::is_some),
        "key {name} needs a lifetime, daily, weekly or monthly budget, or a team or user with one"
    );
    Ok(())
}

/// Checks that an actor may hand out a key with these settings. Members can't grant themselves
/// money: their keys must draw on a budget that an admin gave them or their team.
pub fn check_grant(db: &mut Db, actor: &Actor, before: Option<&App>, app: &App) -> Result<()> {
    if actor.is_admin() {
        return Ok(());
    }
    ensure!(
        actor.manages_key(app),
        "you can make keys for yourself and for teams you lead"
    );
    // Someone else's name on a key would spend that person's budget.
    ensure!(
        app.user.as_ref().is_none_or(|user| actor.is(user))
            || before.is_some_and(|before| before.user == app.user && before.team == app.team),
        "only an admin can make keys for another person; leave the user out"
    );
    let mut budgets = Vec::new();
    if let Some(team) = &app.team {
        ensure!(actor.belongs_to(team), "you aren't a member of team {team}");
        let team: Team = group(db, team)?.unwrap_or_default();
        budgets.extend(team.limits.budgets());
    }
    if let Some(user) = &app.user {
        let user: User = group(db, user)?.unwrap_or_default();
        budgets.extend(user.limits.budgets());
    }
    ensure!(
        budgets.iter().any(Option::is_some),
        "ask an admin for a budget first, or choose a team that has one"
    );
    Ok(())
}

/// Adds or changes a user, and stops their keys in teams that they left.
fn change_user(
    db: &mut Db,
    actor: &str,
    config: &Config,
    name: &str,
    change: impl FnOnce(Option<User>) -> Result<User>,
) -> Result<()> {
    let before: Option<User> = group(db, name)?;
    let is_new = before.is_none();
    let after = change(before.clone())?;
    after.check(name, before.as_ref(), config)?;
    for team in after.teams.keys() {
        ensure!(
            group::<Team>(db, team)?.is_some(),
            "no team is named {team}"
        );
    }
    if before.as_ref() == Some(&after) {
        return Ok(());
    }
    put(db, name, &after)?;
    let revoked = revoke(db, |app| {
        app.user.as_deref() == Some(name)
            && app
                .team
                .as_ref()
                .is_some_and(|team| !after.teams.contains_key(team))
    })?;
    if after.disabled {
        end_sessions(db, name)?;
    }
    record(
        db,
        actor,
        if is_new { "user.add" } else { "user.change" },
        name,
        &serde_json::json!({"before":before,"after":after,"revoked_keys":revoked}),
    )
}

/// Starts a dashboard session for a user who may have one.
fn start_session(db: &mut Db, digest: &[u8; 32], member: &str, how: &str) -> Result<()> {
    let user: Option<User> = group(db, member)?;
    ensure!(
        user.is_some_and(|user| !user.disabled),
        "{member}'s access was turned off."
    );
    db.execute(
        "DELETE FROM gateway_sessions WHERE expires_ms < ?1",
        args![now_ms()],
    )?;
    session(db, digest, "session", member, SESSION_MS)?;
    let detail = serde_json::json!({"with":how});
    record(db, member, "session.start", member, &detail)
}

impl Ledger {
    /// Adds a group, or replaces its settings. `change` gets the current ones.
    pub fn save_group<G: Group>(
        &self,
        actor: &Actor,
        config: &Config,
        name: &str,
        change: impl FnOnce(Option<G>) -> Result<G> + Send + 'static,
    ) -> Result<()> {
        let (name, config) = (name.to_owned(), config.clone());
        self.write_as(actor, move |db, actor| {
            let before: Option<G> = group(db, &name)?;
            let is_new = before.is_none();
            let after = change(before.clone())?;
            after.check(&name, before.as_ref(), &config)?;
            if before.as_ref() == Some(&after) {
                return Ok(());
            }
            put(db, &name, &after)?;
            let action = match (G::KIND, is_new) {
                (Whole::KIND, _) => "limits.change".to_owned(),
                (kind, true) => format!("{kind}.add"),
                (kind, false) => format!("{kind}.change"),
            };
            record(
                db,
                actor.name(),
                &action,
                &name,
                &serde_json::json!({"before":before,"after":after}),
            )
        })
    }

    /// Adds or changes a user. Keys in teams that the user has left stop working.
    pub fn save_user(
        &self,
        actor: &Actor,
        config: &Config,
        name: &str,
        change: impl FnOnce(Option<User>) -> Result<User> + Send + 'static,
    ) -> Result<()> {
        let (name, config) = (name.to_owned(), config.clone());
        self.write_as(actor, move |db, actor| {
            change_user(db, actor.name(), &config, &name, change)
        })
    }

    /// Lets in someone whom the sign-in provider vouched for, and returns the session's secret.
    /// `change` gets their current settings, if they have any.
    pub fn sign_in_with_sso(
        &self,
        config: &Config,
        name: &str,
        change: impl FnOnce(Option<User>) -> Result<User> + Send + 'static,
    ) -> Result<String> {
        const HOW: &str = "single sign-on";
        let secret = generate();
        let (digest, name, config) = (digest(&secret), name.to_owned(), config.clone());
        self.write(move |db| {
            let removed = db.query(
                "SELECT 1 FROM gateway_groups
                 WHERE kind=?1 AND name=?2 AND removed_ms IS NOT NULL",
                args![User::KIND, &name],
            )?;
            ensure!(
                removed.is_empty(),
                "An admin removed {name}. Ask an admin to add you again."
            );
            change_user(db, HOW, &config, &name, change)?;
            start_session(db, &digest, &name, HOW)
        })?;
        Ok(secret)
    }

    pub fn has_group<G: Group>(&self, name: &str) -> Result<bool> {
        let name = name.to_owned();
        self.read(move |db| Ok(group::<G>(db, &name)?.is_some()))
    }

    /// Removes a team or user and revokes its keys. What it spent stays in the ledger.
    pub fn remove_group<G: Group>(&self, actor: &Actor, name: &str) -> Result<()> {
        let name = name.to_owned();
        self.write_as(actor, move |db, actor| {
            let changed = db.execute(
                "UPDATE gateway_groups SET removed_ms=?3
                 WHERE kind=?1 AND name=?2 AND removed_ms IS NULL",
                args![G::KIND, &name, now_ms()],
            )?;
            ensure!(changed == 1, "no {} is named {name}", G::KIND);
            let team = G::KIND == Team::KIND;
            let revoked = revoke(db, |app| {
                let owner = if team { &app.team } else { &app.user };
                owner.as_ref() == Some(&name)
            })?;
            if team {
                for (member, mut user, _) in groups::<User>(db)? {
                    if user.teams.remove(&name).is_some() {
                        put(db, &member, &user)?;
                    }
                }
            } else {
                end_sessions(db, &name)?;
            }
            record(
                db,
                actor.name(),
                &format!("{}.remove", G::KIND),
                &name,
                &serde_json::json!({"revoked_keys":revoked}),
            )
        })
    }

    pub fn groups<G: Group>(&self) -> Result<Vec<GroupRecord<G>>> {
        self.read(|db| {
            let found = groups::<G>(db)?;
            let scopes: Vec<_> = found.iter().map(|(name, ..)| G::scope(name)).collect();
            let totals = ledger::totals(db, &scopes, now_ms())?;
            Ok(found
                .into_iter()
                .zip(totals)
                .map(|((name, settings, created_ms), totals)| GroupRecord {
                    name,
                    settings,
                    created_ms,
                    totals,
                })
                .collect())
        })
    }

    /// The limits on the whole gateway, with what it has spent.
    pub fn whole(&self) -> Result<(Whole, Totals)> {
        self.read(|db| {
            let whole = group(db, "")?.unwrap_or_default();
            Ok((
                whole,
                ledger::totals(db, &[Scope::Everything], now_ms())?.swap_remove(0),
            ))
        })
    }

    /// Changes, newest first.
    pub fn audit(&self, before_ms: Option<i64>, limit: u32) -> Result<Vec<AuditRow>> {
        self.read(move |db| {
            db.query(
                "SELECT id, at_ms, actor, action, target, detail FROM gateway_audit
                 WHERE at_ms < ?1 ORDER BY at_ms DESC, id DESC LIMIT ?2",
                args![before_ms.unwrap_or(i64::MAX), limit],
            )?
            .iter()
            .map(|row| {
                Ok(AuditRow {
                    id: row.get(0)?,
                    at_ms: row.get(1)?,
                    actor: row.get(2)?,
                    action: row.get(3)?,
                    target: row.get(4)?,
                    detail: serde_json::from_str(&row.get::<String>(5)?)?,
                })
            })
            .collect()
        })
    }

    /// Makes a secret that signs a user in once.
    pub fn sign_in_link(&self, actor: &Actor, member: &str) -> Result<String> {
        let secret = generate();
        let (digest, member) = (digest(&secret), member.to_owned());
        self.write_as(actor, move |db, actor| {
            let user: User =
                group(db, &member)?.with_context(|| format!("no user is named {member}"))?;
            ensure!(!user.disabled, "user {member} is disabled");
            session(db, &digest, "link", &member, LINK_MS)?;
            record(
                db,
                actor.name(),
                "user.link",
                &member,
                &serde_json::json!({"valid_hours":LINK_MS / 3_600_000}),
            )
        })?;
        Ok(secret)
    }

    /// Uses up a sign-in link and returns the secret of the session it starts. None if the link
    /// doesn't work any more.
    pub fn sign_in_with_link(&self, link: &str) -> Result<Option<String>> {
        let (link, secret) = (digest(link), generate());
        let digest = digest(&secret);
        let started = self.write(move |db| {
            let used = db.query(
                "DELETE FROM gateway_sessions WHERE digest=?1 AND kind='link' AND expires_ms > ?2
                 RETURNING member",
                args![&link, now_ms()],
            )?;
            let Some(member) = used.first().map(|row| row.get::<String>(0)).transpose()? else {
                return Ok(false);
            };
            start_session(db, &digest, &member, "link")?;
            Ok(true)
        })?;
        Ok(started.then_some(secret))
    }

    /// The user that a session belongs to, with their current role and teams.
    pub fn session(&self, secret: &str) -> Result<Option<(String, User)>> {
        let args = args![&digest(secret), now_ms()];
        self.read(|db| {
            let found = db.query(
                "SELECT member FROM gateway_sessions
                 WHERE digest=?1 AND kind='session' AND expires_ms > ?2",
                args,
            )?;
            let Some(name) = found.first().map(|row| row.get::<String>(0)).transpose()? else {
                return Ok(None);
            };
            let user: Option<User> = group(db, &name)?;
            Ok(user.filter(|user| !user.disabled).map(|user| (name, user)))
        })
    }

    pub fn end_session(&self, secret: &str) -> Result<()> {
        let args = args![&digest(secret)];
        self.write(|db| {
            db.execute("DELETE FROM gateway_sessions WHERE digest=?1", args)?;
            Ok(())
        })
    }
}

fn session(db: &mut Db, digest: &[u8; 32], kind: &str, member: &str, lifetime: i64) -> Result<()> {
    db.execute(
        "INSERT INTO gateway_sessions VALUES (?1,?2,?3,?4)",
        args![digest, kind, member, now_ms() + lifetime],
    )?;
    Ok(())
}

fn end_sessions(db: &mut Db, member: &str) -> Result<()> {
    db.execute(
        "DELETE FROM gateway_sessions WHERE member=?1",
        args![member],
    )?;
    Ok(())
}

pub fn groups<G: Group>(db: &mut Db) -> Result<Vec<(String, G, i64)>> {
    db.query(
        "SELECT name, settings, created_ms FROM gateway_groups
         WHERE kind=?1 AND removed_ms IS NULL ORDER BY name",
        args![G::KIND],
    )?
    .iter()
    .map(|row| {
        Ok((
            row.get(0)?,
            serde_json::from_str(&row.get::<String>(1)?)?,
            row.get(2)?,
        ))
    })
    .collect()
}

/// Who is using the dashboard or its API.
#[derive(Clone, Debug)]
pub enum Actor {
    /// Whoever holds the admin key, or runs a command. Carries the name for the record.
    Operator(&'static str),
    User(String, User),
}

impl Actor {
    pub fn name(&self) -> &str {
        match self {
            Self::Operator(name) => name,
            Self::User(name, _) => name,
        }
    }

    /// Refuses a change by someone whose role, teams or access changed after they were identified.
    pub(super) fn check_unchanged(&self, db: &mut Db) -> Result<()> {
        if let Self::User(name, before) = self {
            let now: Option<User> = group(db, name)?;
            ensure!(
                now.is_some_and(|now| !now.disabled
                    && now.role == before.role
                    && now.teams == before.teams),
                "your access has changed; reload the page and try again"
            );
        }
        Ok(())
    }

    pub fn is_admin(&self) -> bool {
        match self {
            Self::Operator(_) => true,
            Self::User(_, user) => user.role == Role::Admin,
        }
    }

    pub fn sees_everything(&self) -> bool {
        match self {
            Self::Operator(_) => true,
            Self::User(_, user) => user.role != Role::Member,
        }
    }

    pub fn leads(&self, team: &str) -> bool {
        self.is_admin()
            || matches!(self, Self::User(_, user) if user.role == Role::Member
                && user.teams.get(team) == Some(&TeamRole::Lead))
    }

    pub fn belongs_to(&self, team: &str) -> bool {
        self.sees_everything()
            || matches!(self, Self::User(_, user) if user.teams.contains_key(team))
    }

    pub fn sees_key(&self, app: &App) -> bool {
        self.sees_everything()
            || app.team.as_ref().is_some_and(|team| self.leads(team))
            || app.user.as_deref().is_some_and(|user| self.is(user))
    }

    /// Members manage their own keys, and leads the keys of their team.
    pub fn manages_key(&self, app: &App) -> bool {
        match self {
            Self::Operator(_) => true,
            Self::User(_, user) => match user.role {
                Role::Admin => true,
                Role::Viewer => false,
                Role::Member => self.sees_key(app),
            },
        }
    }

    pub fn is(&self, user: &str) -> bool {
        matches!(self, Self::User(name, _) if name == user)
    }

    /// A condition on the `member` and `team` columns, for what this actor may see.
    pub fn sight(&self, args: &mut Vec<Value>) -> String {
        let Self::User(name, user) = self else {
            return String::new();
        };
        if self.sees_everything() {
            return String::new();
        }
        args.push(name.into());
        let mut condition = format!("member=?{}", args.len());
        let led: BTreeSet<_> = user.teams.keys().filter(|team| self.leads(team)).collect();
        for team in led {
            args.push(team.into());
            condition += &format!(" OR team=?{}", args.len());
        }
        format!(" AND ({condition})")
    }
}

/// Keeps the keys that an actor may see.
pub fn visible(actor: &Actor, keys: Vec<KeyRecord>) -> Vec<KeyRecord> {
    keys.into_iter()
        .filter(|key| actor.sees_key(&key.settings))
        .collect()
}

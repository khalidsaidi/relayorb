//! Lets a company's directory, such as Okta or Microsoft Entra, add people, turn them off and put
//! them in teams. Speaks SCIM 2.0 (RFC 7643 and 7644).
//!
//! What the directory says is kept apart from the users and teams here. A user keeps the name they
//! started with, because keys and budgets go by it, even if their address changes later.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    config::{self, Config, Limits},
    db::{args, is_failure, Db},
    http::{sent_key, Gateway},
    ledger::Ledger,
    observe::timestamp,
    people::{self, Organization, Role, Team, TeamRole, User},
};
use crate::store::now_ms;

mod shape;
use shape::Filter;

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_scim (
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        name TEXT NOT NULL,
        external_id TEXT,
        email TEXT,
        member TEXT,
        teams TEXT NOT NULL,
        turned_off INTEGER NOT NULL,
        unsettled INTEGER NOT NULL,
        resource TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        changed_ms INTEGER NOT NULL
    );
    CREATE UNIQUE INDEX IF NOT EXISTS gateway_scim_names ON gateway_scim(kind, name);
    CREATE UNIQUE INDEX IF NOT EXISTS gateway_scim_emails ON gateway_scim(email);
    CREATE INDEX IF NOT EXISTS gateway_scim_members_here ON gateway_scim(kind, member);
    CREATE TABLE IF NOT EXISTS gateway_scim_members (
        group_id TEXT NOT NULL,
        user_id TEXT NOT NULL,
        PRIMARY KEY (group_id, user_id)
    );
    CREATE INDEX IF NOT EXISTS gateway_scim_groups_of ON gateway_scim_members(user_id);";

/// Who the audit log says made these changes.
pub const ACTOR: &str = "user sync";
/// How a record of what the directory gave someone tells other things from teams, whose names have
/// no colons.
const LEADS: &str = "lead:";
const MANAGES: &str = "organization:";
const USER: &str = "user";
const GROUP: &str = "group";
/// Someone whom the directory deleted. Their address must not let them in as someone new.
const REMOVED: &str = "removed";
/// So that requests get their turn at the database during a large change.
const AT_ONCE: usize = 25;
const MOST_LISTED: usize = 1_000;

const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const LIST_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const ERROR_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:Error";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scim {
    /// The variable with the token that the directory sends.
    pub key_env: String,
    /// Makes a team for each group that none of the lists below names.
    #[serde(default = "yes", skip_serializing_if = "Clone::clone")]
    pub create_teams: bool,
    /// The team for a group, by the group's name or its ID in the directory. Without any, those of
    /// `sso`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub team_groups: BTreeMap<String, String>,
    /// The role of a group's members: `admin` or `viewer`. Without any, those of `sso`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_groups: BTreeMap<String, Role>,
    /// The team that a group's members lead.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lead_groups: BTreeMap<String, String>,
    /// The organization that a group's members manage.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub organization_groups: BTreeMap<String, String>,
    /// Limits for new people. Without any, those of `sso`.
    #[serde(default, skip_serializing_if = "is_unlimited")]
    pub new_user_limits: Limits,
}

fn yes() -> bool {
    true
}

fn is_unlimited(limits: &Limits) -> bool {
    !limits.any()
}

impl Scim {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.key_env.is_empty(),
            "scim.key_env has to name a variable"
        );
        self.new_user_limits.check("scim's new_user_limits:")
    }

    /// The token's digest. Read each time, so that a new token needs no restart.
    pub fn key(&self) -> Result<[u8; 32]> {
        let key = config::secret(&self.key_env)?;
        ensure!(
            key.len() >= 32,
            "the token in {} needs at least 32 characters",
            self.key_env
        );
        Ok(config::digest(&key))
    }

    /// Fills in what `sso` says already.
    fn with(&self, config: &Config) -> Self {
        let mut all = self.clone();
        if let Some(sso) = &config.sso {
            if all.team_groups.is_empty() {
                all.team_groups.clone_from(&sso.team_groups);
            }
            if all.role_groups.is_empty() {
                all.role_groups.clone_from(&sso.role_groups);
            }
            if !all.new_user_limits.any() {
                all.new_user_limits = sso.new_user_limits.clone();
            }
        }
        all
    }
}

/// What the directory gets told. Every other error is the gateway's own.
#[derive(Debug)]
enum Problem {
    NotFound(String),
    Taken(String),
    /// With the standard's word for it.
    Bad(&'static str, String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(what) => write!(to, "{what} doesn't exist"),
            Self::Taken(why) | Self::Bad(_, why) => to.write_str(why),
        }
    }
}

impl std::error::Error for Problem {}

fn bad(why: impl Into<String>) -> anyhow::Error {
    Problem::Bad("invalidValue", why.into()).into()
}

/// Tells the directory what is wrong with a change, unless the database is what's wrong.
fn blame(err: anyhow::Error) -> anyhow::Error {
    match is_failure(&err) || err.is::<Problem>() {
        true => err,
        false => bad(format!("{err:#}")),
    }
}

/// A user or group as the directory last described it.
#[derive(Clone, Debug)]
struct Record {
    id: String,
    kind: String,
    /// The `userName` in small letters, or a group's `displayName`.
    name: String,
    /// The user here, or the team that was made for a group.
    member: Option<String>,
    /// The teams that someone is in because of their groups. Others are an admin's choice.
    teams: BTreeSet<String>,
    /// Whether the directory turned the user off, rather than an admin here.
    turned_off: bool,
    resource: Value,
    created_ms: i64,
    changed_ms: i64,
}

const COLUMNS: &str = "id, kind, name, member, teams, turned_off, resource, created_ms, changed_ms";

fn records(db: &mut Db, condition: &str, args: Vec<super::db::Value>) -> Result<Vec<Record>> {
    db.query(
        &format!("SELECT {COLUMNS} FROM gateway_scim WHERE {condition} ORDER BY id"),
        args,
    )?
    .iter()
    .map(|row| {
        Ok(Record {
            id: row.get(0)?,
            kind: row.get(1)?,
            name: row.get(2)?,
            member: row.get(3)?,
            teams: serde_json::from_str(&row.get::<String>(4)?)?,
            turned_off: row.get(5)?,
            resource: serde_json::from_str(&row.get::<String>(6)?)?,
            created_ms: row.get(7)?,
            changed_ms: row.get(8)?,
        })
    })
    .collect()
}

fn find(db: &mut Db, kind: &str, id: &str) -> Result<Record> {
    let mut found = records(db, "id=?1 AND kind=?2", args![id, kind])?;
    let missing = || Problem::NotFound(format!("The {kind} {id}")).into();
    found.pop().ok_or_else(missing)
}

impl Record {
    fn new(kind: &str, resource: Value) -> Self {
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            kind: kind.to_owned(),
            name: String::new(),
            member: None,
            teams: BTreeSet::new(),
            turned_off: false,
            resource,
            created_ms: now_ms(),
            changed_ms: 0,
        }
    }

    fn text(&self, field: &str) -> Option<&str> {
        self.resource[field]
            .as_str()
            .filter(|text| !text.is_empty())
    }

    fn is_active(&self) -> bool {
        self.resource["active"] != false
    }

    /// Takes the name from the description, and saves it all. A user's teams follow later.
    fn save(&mut self, db: &mut Db) -> Result<()> {
        let is_user = self.kind == USER;
        let field = if is_user { "userName" } else { "displayName" };
        let name = self.text(field);
        let name = name.ok_or_else(|| bad(format!("{field} is missing")))?;
        self.name = match is_user {
            true => name.to_lowercase(),
            false => name.to_owned(),
        };
        let size = self.resource.to_string().len();
        if size > 64 * 1024 {
            return Err(bad("This is more than 64 KiB"));
        }
        let email = is_user.then(|| email(&self.resource)).flatten();
        for (column, value) in [("name", Some(&self.name)), ("email", email.as_ref())] {
            let Some(value) = value else { continue };
            let condition = format!("kind=?1 AND {column}=?2 AND id<>?3");
            let others = records(db, &condition, args![&self.kind, value, &self.id])?;
            if !others.is_empty() {
                let why = format!("Another {} has {value}", self.kind);
                return Err(Problem::Taken(why).into());
            }
        }
        if let Some(email) = &email {
            // Someone has it again.
            db.execute(
                "DELETE FROM gateway_scim WHERE kind=?1 AND email=?2",
                args![REMOVED, email],
            )?;
        }
        self.changed_ms = now_ms().max(self.created_ms);
        db.execute(
            "INSERT INTO gateway_scim (id, kind, name, external_id, email, member, teams,
                turned_off, unsettled, resource, created_ms, changed_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT (id) DO UPDATE SET name=excluded.name, external_id=excluded.external_id,
                email=excluded.email, member=excluded.member, turned_off=excluded.turned_off,
                unsettled=excluded.unsettled, resource=excluded.resource,
                changed_ms=excluded.changed_ms",
            args![
                &self.id,
                &self.kind,
                &self.name,
                self.text("externalId").map(str::to_owned),
                email,
                self.member.clone(),
                serde_json::to_string(&self.teams)?,
                i64::from(self.turned_off),
                i64::from(is_user),
                self.resource.to_string(),
                self.created_ms,
                self.changed_ms,
            ],
        )?;
        Ok(())
    }

    /// Whether a list in the config means this group.
    fn in_list<'a, T>(&self, list: &'a BTreeMap<String, T>) -> Option<&'a T> {
        let id = self.text("externalId");
        list.get(&self.name).or_else(|| list.get(id?))
    }

    fn shown(&self, base: &str) -> Value {
        let (schema, place) = match self.kind.as_str() {
            USER => (USER_SCHEMA, "Users"),
            _ => (GROUP_SCHEMA, "Groups"),
        };
        let mut shown = json!({"schemas":[schema],"id":self.id});
        for (field, value) in self.resource.as_object().into_iter().flatten() {
            shown[field] = value.clone();
        }
        shown["meta"] = json!({
            "resourceType": place.trim_end_matches('s'),
            "created": time(self.created_ms),
            "lastModified": time(self.changed_ms),
            "location": format!("{base}/{place}/{}", self.id),
        });
        shown
    }
}

fn time(ms: i64) -> String {
    timestamp(u64::try_from(ms).unwrap_or(0) * 1_000_000)
}

/// The address that someone signs in with: the main one, the one for work, or the user name.
fn email(user: &Value) -> Option<String> {
    let all: Vec<&Value> = user["emails"].as_array().into_iter().flatten().collect();
    let chosen = all
        .iter()
        .find(|email| shape::is_true(&email["primary"]))
        .or_else(|| all.iter().find(|email| email["type"] == "work"))
        .or(all.first());
    chosen
        .and_then(|email| email["value"].as_str())
        .filter(|email| !email.is_empty())
        .or_else(|| user["userName"].as_str())
        .map(str::to_lowercase)
}

/// The user here for an address or name that a sign-in provider vouched for, and whether a
/// directory manages them.
pub fn who(db: &mut Db, address: &str) -> Result<(String, bool)> {
    // Someone's address comes before another one's user name, and whoever is still there before
    // those who were deleted.
    for kind in [USER, REMOVED] {
        for column in ["email", "name"] {
            let condition = format!("kind=?1 AND {column}=?2");
            let found = records(db, &condition, args![kind, address])?;
            if let Some(member) = found.into_iter().next_back().and_then(|user| user.member) {
                // An admin may have added them again, and then nobody else manages them.
                return Ok((member, kind == USER));
            }
        }
        // It was someone else's address once, and their keys still go by it.
        let taken = records(db, "kind=?1 AND member=?2", args![USER, address])?;
        ensure!(
            taken.is_empty(),
            "{address} was the address of someone else before. The directory has to add you with it."
        );
    }
    Ok((address.to_owned(), false))
}

/// Notes that an admin turned someone on or off, which the directory must not undo.
pub fn note_admins_choice(db: &mut Db, name: &str) -> Result<()> {
    db.execute(
        "UPDATE gateway_scim SET turned_off=0 WHERE kind=?1 AND member=?2",
        args![USER, name],
    )?;
    Ok(())
}

/// A name here for someone new. Whoever had the address before keeps the name.
fn free_name(db: &mut Db, address: &str) -> Result<String> {
    // Someone who comes back goes on with what they had spent.
    let back = records(db, "kind='removed' AND email=?1", args![address])?;
    if let Some(name) = back.into_iter().next().and_then(|user| user.member) {
        return Ok(name);
    }
    let (user, domain) = match address.split_once('@') {
        Some((user, domain)) => (user, format!("@{domain}")),
        None => (address, String::new()),
    };
    for number in 1..1_000 {
        let name = match number {
            1 => address.to_owned(),
            _ => format!("{user}+{number}{domain}"),
        };
        let is_taken = !records(db, "kind<>'group' AND member=?1", args![&name])?.is_empty();
        // Without a number, a user with this address is who is meant.
        if !is_taken && (number == 1 || !people::was_there::<User>(db, &name)?) {
            return Ok(name);
        }
    }
    Err(bad(format!("Too many people had {address}")))
}

/// Saves a user, and turns them on or off here if the directory did.
fn save_user(
    db: &mut Db,
    config: &Config,
    scim: &Scim,
    user: &mut Record,
    was: Option<bool>,
) -> Result<()> {
    let is_active = user.is_active();
    let mut was_blocked = false;
    if user.member.is_none() {
        let address = email(&user.resource).ok_or_else(|| bad("userName is missing"))?;
        let back = records(db, "kind=?1 AND email=?2", args![REMOVED, &address])?;
        was_blocked = back.iter().any(|user| user.resource["blocked"] == true);
        user.member = Some(free_name(db, &address)?);
    }
    let name = user.member.clone().unwrap_or_default();
    let known: Option<User> = people::group(db, &name)?;
    if was == Some(is_active) || was.is_some() && known.is_none() {
        // An admin here can have turned them off or removed them, which stays as it is.
        return user.save(db);
    }
    let is_blocked = match &known {
        Some(known) => known.disabled && !user.turned_off,
        None => was_blocked,
    };
    user.turned_off = !is_active && !is_blocked;
    user.save(db)?;
    let limits = scim.new_user_limits.clone();
    people::change_user(db, ACTOR, config, &name, |known| {
        let mut user = known.unwrap_or(User {
            limits,
            ..User::default()
        });
        if makes_admin(config, &name) {
            user.role = Role::Admin;
        }
        user.disabled = !is_active || is_blocked;
        Ok(user)
    })
    .map_err(blame)
}

fn makes_admin(config: &Config, name: &str) -> bool {
    let sso = config.sso.as_ref();
    sso.is_some_and(|sso| sso.makes_admin(name))
}

/// The teams and roles that the directory's groups stand for, by the group's ID.
struct Links {
    teams: BTreeMap<String, String>,
    roles: BTreeMap<String, Role>,
    /// Teams that the group's members lead.
    leads: BTreeMap<String, String>,
    organizations: BTreeMap<String, String>,
}

fn links(db: &mut Db, scim: &Scim) -> Result<Links> {
    let mut links = Links {
        teams: BTreeMap::new(),
        roles: BTreeMap::new(),
        leads: BTreeMap::new(),
        organizations: BTreeMap::new(),
    };
    for group in records(db, "kind='group'", args![])? {
        if let Some(role) = group.in_list(&scim.role_groups) {
            links.roles.insert(group.id.clone(), *role);
        }
        if let Some(name) = group.in_list(&scim.organization_groups) {
            if people::group::<Organization>(db, name)?.is_some() {
                let organizations = &mut links.organizations;
                organizations.insert(group.id.clone(), name.clone());
            }
        }
        if let Some(team) = group.in_list(&scim.lead_groups) {
            if people::group::<Team>(db, team)?.is_some() {
                links.leads.insert(group.id.clone(), team.clone());
            }
        }
        if let Some(team) = team_of(scim, &group) {
            // An admin can have removed it, and it isn't made again.
            if people::group::<Team>(db, &team)?.is_some() {
                links.teams.insert(group.id, team);
            }
        }
    }
    Ok(links)
}

/// The team that a group stands for, which may not exist.
fn team_of(scim: &Scim, group: &Record) -> Option<String> {
    if let Some(team) = group.in_list(&scim.team_groups) {
        return Some(team.clone());
    }
    let has_own = scim.create_teams && !stands_for_people(scim, group);
    group.member.clone().filter(|_| has_own)
}

/// Whether a group says what its members may do, and so isn't a team.
fn stands_for_people(scim: &Scim, group: &Record) -> bool {
    group.in_list(&scim.role_groups).is_some()
        || group.in_list(&scim.lead_groups).is_some()
        || group.in_list(&scim.organization_groups).is_some()
}

/// Makes a team for a group that needs one of its own.
fn make_team(db: &mut Db, config: &Config, scim: &Scim, group: &mut Record) -> Result<()> {
    if group.member.is_some()
        || !scim.create_teams
        || group.in_list(&scim.team_groups).is_some()
        || stands_for_people(scim, group)
    {
        return Ok(());
    }
    let plain: String = group
        .name
        .chars()
        .map(|it| {
            if it.is_ascii_alphanumeric() || "._-".contains(it) {
                it
            } else {
                '-'
            }
        })
        .collect();
    let plain = plain.trim_matches('-');
    let plain = if plain.is_empty() { "team" } else { plain };
    let plain: String = plain.chars().take(58).collect();
    for number in 1..1_000 {
        let name = match number {
            1 => plain.clone(),
            _ => format!("{plain}-{number}"),
        };
        if !records(db, "kind='group' AND member=?1", args![&name])?.is_empty()
            || scim.team_groups.values().any(|team| *team == name)
            // Coming back this way, it would have lost its limits.
            || people::removed::<Team>(db, &name)?.is_some()
        {
            continue;
        }
        if people::group::<Team>(db, &name)?.is_none() {
            people::add_team(db, ACTOR, config, &name).map_err(blame)?;
        } else if name != group.name {
            // Only a team with the very same name is surely meant.
            continue;
        }
        group.member = Some(name);
        return group.save(db);
    }
    Err(bad("There are too many teams with this name"))
}

/// Brings the teams and roles of people in line with their groups, for everyone who still needs it.
/// Fails if it doesn't work for one of `concerned`.
fn settle(
    ledger: &Ledger,
    config: &Arc<Config>,
    scim: &Scim,
    concerned: impl Fn(&str) -> bool,
) -> Result<()> {
    let (mut failed, mut after) = (None, String::new());
    loop {
        let (config, scim, last) = (config.clone(), scim.clone(), after.clone());
        let (done, failures) = ledger.write(move |db| {
            let some = records(
                db,
                &format!(
                    "kind='user' AND unsettled=1 AND id>?1 AND id IN (SELECT id FROM \
                    gateway_scim WHERE kind='user' AND unsettled=1 AND id>?1 ORDER BY id \
                    LIMIT {AT_ONCE})"
                ),
                args![&last],
            )?;
            let links = links(db, &scim)?;
            let (mut failures, mut done) = (Vec::new(), None);
            for user in some {
                done = Some(user.id.clone());
                match settle_one(db, &config, &scim, &links, &user) {
                    Ok(()) => {}
                    Err(err) if err.is::<Problem>() => failures.push((user.id, err)),
                    Err(err) => return Err(err),
                }
            }
            Ok((done, failures))
        })?;
        for (id, err) in failures {
            eprintln!("relayorb gateway: user sync: {err:#}");
            if concerned(&id) {
                failed = Some(err);
            }
        }
        match done {
            Some(id) => after = id,
            None => break,
        }
    }
    failed.map_or(Ok(()), |err| {
        Err(bad(format!(
            "Not everyone's teams could be changed: {err:#}"
        )))
    })
}

fn settle_one(
    db: &mut Db,
    config: &Config,
    scim: &Scim,
    links: &Links,
    user: &Record,
) -> Result<()> {
    let name = user.member.clone().unwrap_or_default();
    let groups = groups_of(db, &user.id)?;
    let teams = groups.iter().filter_map(|id| links.teams.get(id).cloned());
    let mut teams: BTreeSet<String> = teams.collect();
    let of = |list: &BTreeMap<String, String>| -> BTreeSet<String> {
        groups
            .iter()
            .filter_map(|id| list.get(id).cloned())
            .collect()
    };
    let (leads, organizations) = (of(&links.leads), of(&links.organizations));
    teams.extend(leads.iter().cloned());
    let roles: Vec<Role> = groups
        .iter()
        .filter_map(|id| links.roles.get(id).copied())
        .collect();
    // An admin here can have removed them.
    let mut given = teams.clone();
    given.extend(leads.iter().map(|team| format!("{LEADS}{team}")));
    given.extend(organizations.iter().map(|name| format!("{MANAGES}{name}")));
    if people::group::<User>(db, &name)?.is_some() {
        people::change_user(db, ACTOR, config, &name, |known| {
            let mut now = known.unwrap_or_default();
            // Single sign-on gave them some before the directory did.
            let from_sso = config.sso.iter().flat_map(|sso| sso.team_groups.values());
            // The directory may send the others later.
            let sent: BTreeSet<&String> = links.teams.values().collect();
            let from_sso: BTreeSet<&String> = from_sso.filter(|team| sent.contains(team)).collect();
            now.teams.retain(|team, _| {
                teams.contains(team) || !(user.teams.contains(team) || from_sso.contains(team))
            });
            for team in &teams {
                now.teams.entry(team.clone()).or_insert(TeamRole::Member);
            }
            for (team, role) in &mut now.teams {
                let led_before = user.teams.contains(&format!("{LEADS}{team}"));
                if leads.contains(team) {
                    *role = TeamRole::Lead;
                } else if led_before || scim.lead_groups.values().any(|led| led == team) {
                    *role = TeamRole::Member;
                }
            }
            let from_groups: BTreeSet<&String> = scim.organization_groups.values().collect();
            now.organizations.retain(|name| {
                let had = user.teams.contains(&format!("{MANAGES}{name}"));
                !had && !from_groups.contains(name)
            });
            now.organizations.extend(organizations.iter().cloned());
            if !scim.role_groups.is_empty() {
                now.role = [Role::Admin, Role::Viewer]
                    .into_iter()
                    .find(|role| roles.contains(role))
                    .unwrap_or_default();
            }
            if makes_admin(config, &name) {
                now.role = Role::Admin;
            }
            Ok(now)
        })
        .map_err(blame)?;
    }
    db.execute(
        "UPDATE gateway_scim SET teams=?2, unsettled=0 WHERE id=?1",
        args![&user.id, serde_json::to_string(&given)?],
    )?;
    Ok(())
}

/// Applies the config to everyone. The groups in it can have changed since the last start, and a
/// change can have been cut short.
pub fn catch_up(ledger: &Ledger, config: &Arc<Config>) -> Result<()> {
    let Some(scim) = config.scim.as_ref().map(|scim| scim.with(config)) else {
        return Ok(());
    };
    let (settings, all) = (scim.clone(), config.clone());
    ledger.write(move |db| {
        for mut group in records(db, "kind='group'", args![])? {
            make_team(db, &all, &settings, &mut group)?;
        }
        db.execute(
            "UPDATE gateway_scim SET unsettled=1 WHERE kind='user'",
            args![],
        )?;
        Ok(())
    })?;
    settle(ledger, config, &scim, |_| true)
}

fn members(db: &mut Db, group: &str) -> Result<Vec<String>> {
    let rows = db.query(
        "SELECT user_id FROM gateway_scim_members WHERE group_id=?1 ORDER BY user_id",
        args![group],
    )?;
    rows.iter().map(|row| row.get(0)).collect()
}

fn groups_of(db: &mut Db, user: &str) -> Result<Vec<String>> {
    let rows = db.query(
        "SELECT group_id FROM gateway_scim_members WHERE user_id=?1 ORDER BY group_id",
        args![user],
    )?;
    rows.iter().map(|row| row.get(0)).collect()
}

/// Refuses members that aren't users.
fn check_members(db: &mut Db, ids: &BTreeSet<String>) -> Result<()> {
    let known: BTreeSet<String> = if ids.len() > 20 {
        let rows = db.query("SELECT id FROM gateway_scim WHERE kind='user'", args![])?;
        rows.iter().map(|row| row.get(0)).collect::<Result<_>>()?
    } else {
        let mut known = BTreeSet::new();
        for id in ids {
            let found = records(db, "id=?1 AND kind='user'", args![id])?;
            known.extend(found.into_iter().map(|user| user.id));
        }
        known
    };
    match ids.difference(&known).next() {
        Some(id) => Err(bad(format!("No user has the ID {id}"))),
        None => Ok(()),
    }
}

/// Changes who is in a group, and notes whose teams follow.
fn move_members(
    db: &mut Db,
    group: &str,
    add: &BTreeSet<String>,
    remove: &BTreeSet<String>,
) -> Result<()> {
    db.execute_many(
        "INSERT INTO gateway_scim_members VALUES (?1,?2) ON CONFLICT DO NOTHING",
        add.iter().map(|id| args![group, id]).collect(),
    )?;
    db.execute_many(
        "DELETE FROM gateway_scim_members WHERE group_id=?1 AND user_id=?2",
        remove.iter().map(|id| args![group, id]).collect(),
    )?;
    db.execute_many(
        "UPDATE gateway_scim SET unsettled=1 WHERE id=?1",
        add.iter().chain(remove).map(|id| args![id]).collect(),
    )?;
    Ok(())
}

fn unsettle_members(db: &mut Db, group: &str) -> Result<()> {
    db.execute(
        "UPDATE gateway_scim SET unsettled=1
         WHERE id IN (SELECT user_id FROM gateway_scim_members WHERE group_id=?1)",
        args![group],
    )?;
    Ok(())
}

/// How much a directory has added, for the dashboard.
pub fn counts(db: &mut Db) -> Result<Value> {
    let rows = db.query(
        "SELECT kind, COUNT(*), MAX(changed_ms) FROM gateway_scim GROUP BY kind",
        args![],
    )?;
    let mut counts = json!({"users":0,"groups":0,"changed_ms":null});
    for row in rows {
        let changed: Option<i64> = row.get(2)?;
        match row.get::<String>(0)?.as_str() {
            USER => counts["users"] = json!(row.get::<i64>(1)?),
            GROUP => counts["groups"] = json!(row.get::<i64>(1)?),
            _ => continue,
        }
        counts["changed_ms"] = json!(changed.max(counts["changed_ms"].as_i64()));
    }
    Ok(counts)
}

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/scim/v2/ServiceProviderConfig", get(about))
        .route("/scim/v2/ResourceTypes", get(resource_types))
        .route("/scim/v2/Schemas", get(schemas))
        .route("/scim/v2/Users", get(list_users).post(add_user))
        .route(
            "/scim/v2/Users/{id}",
            get(show_user)
                .put(put_user)
                .patch(patch_user)
                .delete(remove_user),
        )
        .route("/scim/v2/Groups", get(list_groups).post(add_group))
        .route(
            "/scim/v2/Groups/{id}",
            get(show_group)
                .put(put_group)
                .patch(patch_group)
                .delete(remove_group),
        )
}

fn answer(status: StatusCode, body: &Value) -> Response {
    let kind = [
        (header::CONTENT_TYPE, "application/scim+json"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    (status, kind, body.to_string()).into_response()
}

fn refusal(status: StatusCode, kind: Option<&str>, why: &str) -> Response {
    let mut body = json!({"schemas":[ERROR_SCHEMA],"status":status.as_u16().to_string(),
        "detail":why});
    if let Some(kind) = kind {
        body["scimType"] = json!(kind);
    }
    answer(status, &body)
}

/// The settings that a request works with.
struct Desk {
    ledger: Ledger,
    config: Arc<Config>,
    scim: Scim,
    base: String,
}

/// Lets the directory in, and does its work away from the threads that serve requests.
async fn serve(
    state: Arc<Gateway>,
    headers: HeaderMap,
    work: impl FnOnce(&Desk) -> Result<(StatusCode, Option<Value>)> + Send + 'static,
) -> Response {
    let Some(scim) = &state.file.scim else {
        return refusal(StatusCode::NOT_FOUND, None, "User sync isn't set up here.");
    };
    let is_known = match (scim.key(), sent_key(&headers)) {
        (Ok(expected), Some(actual)) => config::matches_key(&expected, &actual),
        (Err(err), _) => {
            eprintln!("relayorb gateway: user sync: {err:#}");
            false
        }
        _ => false,
    };
    if !is_known {
        return refusal(StatusCode::UNAUTHORIZED, None, "The token isn't valid.");
    }
    let public = state.file.sso.as_ref().map(|sso| sso.public_url.as_str());
    let desk = Desk {
        ledger: state.ledger.clone(),
        config: state.config(),
        scim: scim.with(&state.file),
        base: format!(
            "{}/scim/v2",
            public.unwrap_or_default().trim_end_matches('/')
        ),
    };
    let done = tokio::task::spawn_blocking(move || work(&desk)).await;
    let err = match done {
        Ok(Ok((status, Some(body)))) => return answer(status, &body),
        Ok(Ok((status, None))) => return status.into_response(),
        Ok(Err(err)) => err,
        Err(err) => err.into(),
    };
    match err.downcast_ref::<Problem>() {
        Some(Problem::NotFound(_)) => refusal(StatusCode::NOT_FOUND, None, &err.to_string()),
        Some(Problem::Taken(why)) => refusal(StatusCode::CONFLICT, Some("uniqueness"), why),
        Some(Problem::Bad(kind, why)) => refusal(StatusCode::BAD_REQUEST, Some(kind), why),
        None => {
            eprintln!("relayorb gateway: user sync: {err:#}");
            let why = "RelayOrb could not read or update its database.";
            refusal(StatusCode::INTERNAL_SERVER_ERROR, None, why)
        }
    }
}

fn parsed(body: &[u8]) -> Result<Value> {
    match serde_json::from_slice(body) {
        Ok(body @ Value::Object(_)) => Ok(body),
        _ => Err(Problem::Bad("invalidSyntax", "Expected a JSON object".to_owned()).into()),
    }
}

/// What a list or a single resource should have in it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Wish {
    filter: Option<String>,
    start_index: Option<i64>,
    count: Option<i64>,
    attributes: Option<String>,
    excluded_attributes: Option<String>,
}

impl Wish {
    fn wants(&self, field: &str) -> bool {
        let names = |list: &str| {
            list.split(',').any(|name| {
                let name = name.trim().rsplit(':').next().unwrap_or_default();
                let name = name.split('.').next().unwrap_or_default();
                name.eq_ignore_ascii_case(field)
            })
        };
        if ["schemas", "id"].contains(&field) {
            return true;
        }
        match (&self.attributes, &self.excluded_attributes) {
            (Some(only), _) if !only.is_empty() => names(only),
            (_, Some(not)) => !names(not),
            _ => true,
        }
    }

    fn trim(&self, mut shown: Value) -> Value {
        if let Some(fields) = shown.as_object_mut() {
            fields.retain(|field, _| self.wants(field));
        }
        shown
    }
}

/// Adds who is in a group, or which groups someone is in.
fn complete(db: &mut Db, desk_base: &str, record: &Record, wish: &Wish) -> Result<Value> {
    let mut shown = record.shown(desk_base);
    if record.kind == USER && wish.wants("groups") {
        let mut groups = Vec::new();
        for id in groups_of(db, &record.id)? {
            if let Some(group) = records(db, "id=?1 AND kind='group'", args![&id])?.pop() {
                groups.push(json!({"value":id,"display":group.name,
                    "$ref":format!("{desk_base}/Groups/{id}")}));
            }
        }
        shown["groups"] = json!(groups);
    }
    if record.kind != USER && wish.wants("members") {
        let rows = db.query(
            "SELECT m.user_id, u.name FROM gateway_scim_members m
             JOIN gateway_scim u ON u.id=m.user_id WHERE m.group_id=?1 ORDER BY m.user_id",
            args![&record.id],
        )?;
        let mut members = Vec::new();
        for row in rows {
            let (id, name): (String, String) = (row.get(0)?, row.get(1)?);
            members.push(json!({"value":id,"display":name,"type":"User",
                "$ref":format!("{desk_base}/Users/{id}")}));
        }
        shown["members"] = json!(members);
    }
    Ok(wish.trim(shown))
}

fn list(desk: &Desk, kind: &'static str, wish: Wish) -> Result<(StatusCode, Option<Value>)> {
    let filter = wish.filter.as_deref().map(Filter::parse).transpose();
    let filter = filter.map_err(|why| Problem::Bad("invalidFilter", why))?;
    let base = desk.base.clone();
    let first = usize::try_from(wish.start_index.unwrap_or(1).max(1)).unwrap_or(usize::MAX);
    let count = usize::try_from(wish.count.unwrap_or(100).max(0)).unwrap_or(0);
    let count = count.min(MOST_LISTED);
    desk.ledger.read(move |db| {
        // Directories ask for one name before every change, so that shouldn't read everyone.
        let mut found = match filter.as_ref().and_then(Filter::exact) {
            Some(("userName", name)) if kind == USER => {
                records(db, "kind=?1 AND name=?2", args![kind, name.to_lowercase()])?
            }
            Some(("externalId", id)) => records(db, "kind=?1 AND external_id=?2", args![kind, id])?,
            Some(("id", id)) => records(db, "kind=?1 AND id=?2", args![kind, id])?,
            _ => records(db, "kind=?1", args![kind])?,
        };
        if let Some(filter) = &filter {
            let by_member = filter.names("members") || filter.names("groups");
            let all = Wish::default();
            let mut kept = Vec::new();
            for record in found {
                let shown = match by_member {
                    true => complete(db, &base, &record, &all)?,
                    false => record.shown(&base),
                };
                if filter.matches(&shown) {
                    kept.push(record);
                }
            }
            found = kept;
        }
        let total = found.len();
        let page = found.iter().skip(first - 1).take(count);
        let page = page.map(|record| complete(db, &base, record, &wish));
        let page = page.collect::<Result<Vec<_>>>()?;
        Ok((
            StatusCode::OK,
            Some(
                json!({"schemas":[LIST_SCHEMA],"totalResults":total,"startIndex":first,
                "itemsPerPage":page.len(),"Resources":page}),
            ),
        ))
    })
}

fn show(desk: &Desk, kind: &'static str, id: String, wish: Wish) -> Result<Value> {
    let base = desk.base.clone();
    desk.ledger.read(move |db| {
        let record = find(db, kind, &id)?;
        complete(db, &base, &record, &wish)
    })
}

async fn list_users(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(wish): Query<Wish>,
) -> Response {
    serve(state, headers, move |desk| list(desk, USER, wish)).await
}

async fn list_groups(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(wish): Query<Wish>,
) -> Response {
    serve(state, headers, move |desk| list(desk, GROUP, wish)).await
}

async fn show_user(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(wish): Query<Wish>,
) -> Response {
    serve(state, headers, move |desk| {
        Ok((StatusCode::OK, Some(show(desk, USER, id, wish)?)))
    })
    .await
}

async fn show_group(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(wish): Query<Wish>,
) -> Response {
    serve(state, headers, move |desk| {
        Ok((StatusCode::OK, Some(show(desk, GROUP, id, wish)?)))
    })
    .await
}

async fn add_user(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, move |desk| {
        let resource = shape::user(&parsed(&body)?).map_err(bad)?;
        let (config, scim) = (desk.config.clone(), desk.scim.clone());
        let id = desk.ledger.write(move |db| {
            let mut user = Record::new(USER, resource);
            save_user(db, &config, &scim, &mut user, None)?;
            Ok(user.id)
        })?;
        let user = show(desk, USER, id, Wish::default())?;
        Ok((StatusCode::CREATED, Some(user)))
    })
    .await
}

/// Changes the description of a user, and then the user.
fn change(
    desk: &Desk,
    id: String,
    edit: impl FnOnce(&mut Value) -> Result<()> + Send + 'static,
) -> Result<(StatusCode, Option<Value>)> {
    let (config, scim, user) = (desk.config.clone(), desk.scim.clone(), id.clone());
    desk.ledger.write(move |db| {
        let mut user = find(db, USER, &user)?;
        let was = user.is_active();
        edit(&mut user.resource)?;
        if user.resource.get("active").is_none() {
            // Leaving it out must not let someone in again.
            user.resource["active"] = json!(was);
        }
        save_user(db, &config, &scim, &mut user, Some(was))
    })?;
    settle(&desk.ledger, &desk.config, &desk.scim, |user| user == id)?;
    Ok((StatusCode::OK, Some(show(desk, USER, id, Wish::default())?)))
}

async fn put_user(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    serve(state, headers, move |desk| {
        let new = shape::user(&parsed(&body)?).map_err(bad)?;
        change(desk, id, move |user| {
            *user = new;
            Ok(())
        })
    })
    .await
}

async fn patch_user(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    serve(state, headers, move |desk| {
        let edits = shape::operations(&parsed(&body)?).map_err(bad)?;
        change(desk, id, move |user| {
            for edit in &edits {
                shape::patch(user, edit).map_err(|why| Problem::Bad("invalidPath", why))?;
            }
            *user = shape::user(user).map_err(bad)?;
            Ok(())
        })
    })
    .await
}

async fn remove_user(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    serve(state, headers, move |desk| {
        desk.ledger.write(move |db| {
            let user = find(db, USER, &id)?;
            let name = user.member.unwrap_or_default();
            let known: Option<User> = people::group(db, &name)?;
            let is_blocked = known.as_ref().is_some_and(|user| user.disabled) && !user.turned_off;
            if known.is_some() {
                people::remove::<User>(db, ACTOR, &name)?;
            }
            // An older one with the same user name keeps only its address.
            db.execute(
                "UPDATE gateway_scim SET name=id WHERE kind=?1 AND name=?2",
                args![REMOVED, &user.name],
            )?;
            db.execute(
                "UPDATE gateway_scim SET kind=?2, external_id=NULL, resource=?3 WHERE id=?1",
                args![&id, REMOVED, json!({"blocked":is_blocked}).to_string()],
            )?;
            db.execute(
                "DELETE FROM gateway_scim_members WHERE user_id=?1",
                args![&id],
            )?;
            Ok((StatusCode::NO_CONTENT, None))
        })
    })
    .await
}

/// Saves a group and who is in it, and then changes the teams of everyone concerned. If that stops
/// half way, the next change or the next start does the rest.
fn change_group(
    desk: &Desk,
    id: Option<String>,
    edit: impl FnOnce(&mut Value) -> Result<Vec<shape::Part>> + Send + 'static,
) -> Result<String> {
    let (config, scim) = (desk.config.clone(), desk.scim.clone());
    let (id, is_new, concerned) = desk.ledger.write(move |db| {
        let (mut group, is_new) = match id {
            Some(id) => (find(db, GROUP, &id)?, false),
            None => (Record::new(GROUP, json!({})), true),
        };
        let before = group.resource.clone();
        let moves = edit(&mut group.resource)?;
        group.save(db)?;
        make_team(db, &config, &scim, &mut group)?;
        if before != group.resource {
            // Its name decides which team and role it stands for.
            unsettle_members(db, &group.id)?;
        }
        let there: BTreeSet<String> = members(db, &group.id)?.into_iter().collect();
        let mut then = there.clone();
        for part in moves {
            if part.only {
                then.clear();
            }
            then.extend(part.add);
            for id in part.remove {
                then.remove(&id);
            }
        }
        let add: BTreeSet<String> = then.difference(&there).cloned().collect();
        let remove: BTreeSet<String> = there.difference(&then).cloned().collect();
        check_members(db, &add)?;
        move_members(db, &group.id, &add, &remove)?;
        let detail = json!({"group":group.name,"added":add.len(),"removed":remove.len()});
        let action = if is_new { "group.add" } else { "group.change" };
        let team = team_of(&scim, &group).unwrap_or_default();
        people::record(db, ACTOR, action, &team, &detail)?;
        Ok((group.id, is_new, &add | &remove))
    })?;
    let settled = settle(&desk.ledger, &desk.config, &desk.scim, |user| {
        concerned.contains(user)
    });
    match settled {
        // The group is there now, so the directory must not try to add it again.
        Err(err) if is_new => eprintln!("relayorb gateway: user sync: {err:#}"),
        settled => settled?,
    }
    Ok(id)
}

async fn add_group(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    serve(state, headers, move |desk| {
        let body = parsed(&body)?;
        let add = shape::ids(&body["members"]).map_err(bad)?;
        let id = change_group(desk, None, move |group| {
            *group = shape::group(&body).map_err(bad)?;
            Ok(vec![shape::Part {
                add,
                ..shape::Part::default()
            }])
        })?;
        let group = show(desk, GROUP, id, Wish::default())?;
        Ok((StatusCode::CREATED, Some(group)))
    })
    .await
}

async fn put_group(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    serve(state, headers, move |desk| {
        let body = parsed(&body)?;
        // Some directories change members with PATCH only, and leave them out here.
        let moves = match shape::field(&body, "members") {
            Some(list) => vec![shape::Part {
                only: true,
                add: shape::ids(list).map_err(bad)?,
                ..shape::Part::default()
            }],
            None => Vec::new(),
        };
        let id = change_group(desk, Some(id), move |group| {
            *group = shape::group(&body).map_err(bad)?;
            Ok(moves)
        })?;
        let group = show(desk, GROUP, id, Wish::default())?;
        Ok((StatusCode::OK, Some(group)))
    })
    .await
}

async fn patch_group(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    serve(state, headers, move |desk| {
        let edits = shape::operations(&parsed(&body)?).map_err(bad)?;
        change_group(desk, Some(id), move |group| {
            let mut moves = Vec::new();
            for edit in &edits {
                let wrong = |why| Problem::Bad("invalidPath", why);
                match shape::members(edit).map_err(wrong)? {
                    Some(part) => moves.push(part),
                    None => shape::patch(group, edit).map_err(wrong)?,
                }
            }
            *group = shape::group(group).map_err(bad)?;
            Ok(moves)
        })?;
        Ok((StatusCode::NO_CONTENT, None))
    })
    .await
}

/// Its team stays with its budget and keys that belong to no one. Its members leave it.
async fn remove_group(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    serve(state, headers, move |desk| {
        let scim = desk.scim.clone();
        let concerned = desk.ledger.write(move |db| {
            let group = find(db, GROUP, &id)?;
            let concerned = members(db, &id)?;
            unsettle_members(db, &id)?;
            db.execute("DELETE FROM gateway_scim WHERE id=?1", args![&id])?;
            db.execute(
                "DELETE FROM gateway_scim_members WHERE group_id=?1",
                args![&id],
            )?;
            let detail = json!({"group":group.name,"removed":concerned.len()});
            let team = team_of(&scim, &group).unwrap_or_default();
            people::record(db, ACTOR, "group.remove", &team, &detail)?;
            Ok(concerned.into_iter().collect::<BTreeSet<_>>())
        })?;
        settle(&desk.ledger, &desk.config, &desk.scim, |user| {
            concerned.contains(user)
        })?;
        Ok((StatusCode::NO_CONTENT, None))
    })
    .await
}

async fn about(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let body = json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig"],
        "documentationUri": "https://relayorb.com/docs/teams#scim",
        "patch": {"supported":true},
        "bulk": {"supported":false,"maxOperations":0,"maxPayloadSize":0},
        "filter": {"supported":true,"maxResults":MOST_LISTED},
        "changePassword": {"supported":false},
        "sort": {"supported":false},
        "etag": {"supported":false},
        "authenticationSchemes": [{"type":"oauthbearertoken","name":"Bearer token",
            "description":"The token in the variable that scim.key_env names","primary":true}],
    });
    serve(state, headers, |_| Ok((StatusCode::OK, Some(body)))).await
}

fn whole_list(all: &[Value]) -> Value {
    json!({"schemas":[LIST_SCHEMA],"totalResults":all.len(),"startIndex":1,
        "itemsPerPage":all.len(),"Resources":all})
}

async fn resource_types(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let kind = |name: &str, schema: &str| {
        json!({"schemas":["urn:ietf:params:scim:schemas:core:2.0:ResourceType"],"id":name,
            "name":name,"endpoint":format!("/{name}s"),"schema":schema})
    };
    let all = [kind("User", USER_SCHEMA), kind("Group", GROUP_SCHEMA)];
    serve(state, headers, move |_| {
        Ok((StatusCode::OK, Some(whole_list(&all))))
    })
    .await
}

async fn schemas(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let all = [
        shape::schema(USER_SCHEMA, "User", shape::USER_FIELDS),
        shape::schema(GROUP_SCHEMA, "Group", shape::GROUP_FIELDS),
    ];
    serve(state, headers, move |_| {
        Ok((StatusCode::OK, Some(whole_list(&all))))
    })
    .await
}

/// Says at the start what would only fail later.
pub fn check(config: &Config, others: &[[u8; 32]]) -> Result<()> {
    let Some(scim) = &config.scim else {
        return Ok(());
    };
    let key = scim.key().context("scim")?;
    ensure!(
        !others.iter().any(|other| config::matches_key(other, &key)),
        "the token in {} must differ from every other key",
        scim.key_env
    );
    Ok(())
}

#[cfg(test)]
mod tests;

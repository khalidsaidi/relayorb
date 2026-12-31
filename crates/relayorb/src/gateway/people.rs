//! Teams, users, their sessions, and the record of who changed what.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::{
    config::{digest, valid_label, App, Config, Limits},
    db::{args, Db, Value},
    hidden,
    keys::{generate, KeyRecord},
    ledger::{self, Ledger, Scope, Totals},
    mcp, scim,
};
use crate::store::now_ms;

pub fn know_as(db: &mut Db, kind: &str, id: &str, name: &str) -> Result<()> {
    db.execute(
        "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,?4)
         ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings",
        args![format!("{kind}_id"), id, name, now_ms()],
    )?;
    Ok(())
}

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
/// The command that makes these opens them right away.
const ADMIN_LINK_MS: i64 = 15 * 60_000;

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
    /// MCP servers and tools that its keys may use. Without a list, what each key's own says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_mcp: Option<Vec<String>>,
    /// Agents that its keys may use. Without a list, what each key's own says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_agents: Option<Vec<String>>,
    /// Guardrails that check their requests, besides those that check everyone's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub guardrails: Vec<String>,
    /// Limits on single routes, pools or model groups.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub per_model: BTreeMap<String, Limits>,
    /// What each user can use of this team's money, with their keys in it.
    #[serde(skip_serializing_if = "is_unlimited")]
    pub per_member: Limits,
    /// Users whose share differs from `per_member`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub members: BTreeMap<String, Limits>,
    /// The organization that it's in, whose limits hold for it as well.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
}

/// Several teams that share limits, with people who run them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Organization {
    pub limits: Limits,
    /// Routes and pools that its teams may use. Empty means all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_routes: Vec<String>,
    /// MCP servers and tools that its teams may use. Without a list, what each team's own says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_mcp: Option<Vec<String>>,
    /// Agents that its teams may use. Without a list, what each team's own says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_agents: Option<Vec<String>>,
    /// Guardrails that check their requests, besides those that check everyone's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub guardrails: Vec<String>,
    /// Limits on single routes, pools or model groups.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub per_model: BTreeMap<String, Limits>,
    /// Stops the keys of all its teams without deleting anything.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// For people.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

fn is_unlimited(limits: &Limits) -> bool {
    !limits.any()
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct User {
    pub role: Role,
    pub limits: Limits,
    /// Routes and pools that this user's keys may use. Empty means all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_routes: Vec<String>,
    /// MCP servers and tools that its keys may use. Without a list, what each key's own says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_mcp: Option<Vec<String>>,
    /// Agents that its keys may use. Without a list, what each key's own says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_agents: Option<Vec<String>>,
    /// Guardrails that check their requests, besides those that check everyone's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub guardrails: Vec<String>,
    /// Limits on single routes, pools or model groups.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub per_model: BTreeMap<String, Limits>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub teams: BTreeMap<String, TeamRole>,
    /// Organizations whose teams they manage.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub organizations: BTreeSet<String>,
    /// The teams in those, which are looked up when they sign in or ask for something.
    #[serde(skip)]
    pub runs: BTreeSet<String>,
    /// Lets someone who is in teams also have keys that count toward none of them.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub personal_keys: bool,
    /// Stops the user's keys and sessions without deleting anything.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

/// Limits on everything that goes through the gateway.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Whole {
    pub limits: Limits,
    /// Limits on single routes, pools or model groups.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub per_model: BTreeMap<String, Limits>,
    /// Limits on what goes to each provider.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub per_provider: BTreeMap<String, Limits>,
    /// Limits for every customer who has none of their own.
    #[serde(skip_serializing_if = "is_unlimited")]
    pub per_customer: Limits,
}

/// Someone whom an app serves. The app names them in each request.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Customer {
    /// These replace the usual limits for customers. Without any, the usual ones count.
    pub limits: Limits,
    /// Refuses everything that is for this customer.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// For people.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// What keys and requests can be marked with.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tag {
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
    /// Whether it has a list of MCP servers that bounds its keys, and one of agents.
    fn lists(&self) -> [bool; 2] {
        [false; 2]
    }
    /// The same, with those of what it's in.
    fn all_lists(&self, _: &mut Db) -> Result<[bool; 2]> {
        Ok(self.lists())
    }
    /// Checks what depends on others in the ledger, and whether this actor may change it so.
    fn check_place(&self, _: &mut Db, _: &str, _: Option<&Self>, actor: &Actor) -> Result<()> {
        ensure!(actor.is_admin(), "only an admin can change this");
        Ok(())
    }
}

/// Whether someone has a list, or whoever is above them.
fn either(one: [bool; 2], other: [bool; 2]) -> [bool; 2] {
    [one[0] || other[0], one[1] || other[1]]
}

impl Team {
    /// The organization that it's in.
    pub fn above(&self, db: &mut Db) -> Result<Option<Organization>> {
        match &self.organization {
            Some(name) => group(db, name),
            None => Ok(None),
        }
    }
}

/// The teams in some organizations.
fn teams_in(db: &mut Db, organizations: &BTreeSet<String>) -> Result<BTreeMap<String, Team>> {
    if organizations.is_empty() {
        return Ok(BTreeMap::new());
    }
    let is_in = |team: &Team| {
        let mut of = team.organization.iter();
        of.any(|name| organizations.contains(name))
    };
    let all = groups::<Team>(db)?.into_iter();
    Ok(all
        .filter(|(_, team, _)| is_in(team))
        .map(|(name, team, _)| (name, team))
        .collect())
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

/// Checks limits that calls of tools don't count for.
fn check_part(limits: &Limits, whose: &str) -> Result<()> {
    limits.check(whose)?;
    ensure!(
        limits.tool_calls_per_minute.is_none(),
        "{whose} limits can't be about calls of tools"
    );
    Ok(())
}

impl Group for Team {
    const KIND: &'static str = "team";
    fn scope(name: &str) -> Scope {
        Scope::Team(name.to_owned())
    }
    fn lists(&self) -> [bool; 2] {
        [self.allowed_mcp.is_some(), self.allowed_agents.is_some()]
    }
    fn all_lists(&self, db: &mut Db) -> Result<[bool; 2]> {
        let above = self.above(db)?.unwrap_or_default();
        Ok(either(self.lists(), above.lists()))
    }
    fn check_place(
        &self,
        db: &mut Db,
        name: &str,
        before: Option<&Self>,
        actor: &Actor,
    ) -> Result<()> {
        let above = self.above(db)?;
        if let Some(organization) = &self.organization {
            ensure!(above.is_some(), "no organization is named {organization}");
        }
        let has = above.as_ref().map_or([false; 2], Group::lists);
        if actor.is_admin() {
            // Those who run the old one may have chosen the team's lists within its own.
            let old = before.map_or(Ok(None), |before| before.above(db))?;
            let lost = lost(old.map(|old| old.lists()), has);
            let was = before.cloned().unwrap_or_default();
            for (lost, same, what) in [
                (lost[0], was.allowed_mcp == self.allowed_mcp, "MCP servers"),
                (lost[1], was.allowed_agents == self.allowed_agents, "agents"),
            ] {
                ensure!(
                    !(lost && same && self.lists()[usize::from(what == "agents")]),
                    "the organization of team {name} held its own list of {what} within bounds; \
                     take that list off or choose another one to move the team"
                );
            }
            return Ok(());
        }
        // One that was removed goes on as it was.
        let removed = match before {
            Some(_) => None,
            None => removed::<Self>(db, name)?,
        };
        let before = before.or(removed.as_ref());
        // Whoever runs an organization divides what it has, and can't give more than that.
        let is_theirs =
            |team: &Self| (team.organization.as_ref()).is_some_and(|name| actor.runs(name));
        ensure!(
            before.is_none_or(is_theirs),
            "team {name} isn't in an organization that you run"
        );
        ensure!(
            is_theirs(self),
            "choose an organization that you run for this team"
        );
        let nothing = Self::default();
        let was = before.unwrap_or(&nothing);
        let has_budget = above.is_some_and(|above| above.limits.has_budget());
        ensure!(
            has_budget || !self.limits.may_spend_more(&was.limits),
            "only an admin can give this team a budget, because its organization has none"
        );
        let stays = was.organization == self.organization;
        for (has, list, same, what) in [
            (
                has[0],
                &self.allowed_mcp,
                was.allowed_mcp == self.allowed_mcp,
                "MCP servers",
            ),
            (
                has[1],
                &self.allowed_agents,
                was.allowed_agents == self.allowed_agents,
                "agents",
            ),
        ] {
            ensure!(
                has || list.as_ref().is_none_or(Vec::is_empty) || same && stays,
                "only an admin can give this team {what}, because its organization has no list of \
                 them"
            );
        }
        let mut rails = was.guardrails.iter();
        if let Some(rail) = rails.find(|rail| !self.guardrails.contains(rail)) {
            bail!("only an admin can take the guardrail {rail} off this team");
        }
        Ok(())
    }
    fn check(&self, name: &str, before: Option<&Self>, config: &Config) -> Result<()> {
        ensure!(
            super::keys::valid_name(name),
            "a team name needs 1 to 64 letters, digits, dots, dashes or underscores"
        );
        self.limits.check("the team's")?;
        self.per_member.check("each member's")?;
        for (user, limits) in &self.members {
            ensure!(valid_user(user), "{user} is no name of a user");
            limits.check(&format!("{user}'s"))?;
        }
        config.check_per_model(
            &self.per_model,
            before.map_or(&BTreeMap::new(), |before| &before.per_model),
        )?;
        let known = before.map_or(&[][..], |before| &before.allowed_routes);
        check_routes(&self.allowed_routes, known, config)?;
        config.check_tools(
            self.allowed_mcp.as_deref(),
            before.and_then(|before| before.allowed_mcp.as_deref()),
        )?;
        config.check_agents(
            self.allowed_agents.as_deref(),
            before.and_then(|before| before.allowed_agents.as_deref()),
        )?;
        config.check_guardrails(
            &self.guardrails,
            before.map_or(&[][..], |before| &before.guardrails),
        )
    }
}

impl Group for Organization {
    const KIND: &'static str = "organization";
    fn scope(name: &str) -> Scope {
        Scope::Organization(name.to_owned())
    }
    fn lists(&self) -> [bool; 2] {
        [self.allowed_mcp.is_some(), self.allowed_agents.is_some()]
    }
    fn check_place(
        &self,
        db: &mut Db,
        name: &str,
        before: Option<&Self>,
        actor: &Actor,
    ) -> Result<()> {
        ensure!(actor.is_admin(), "only an admin can change this");
        let lost = lost(before.map(Self::lists), self.lists());
        if lost == [false; 2] {
            return Ok(());
        }
        // Those who run it chose from these lists for their teams, so they relied on them.
        for (team, settings) in teams_in(db, &BTreeSet::from([name.to_owned()]))? {
            for (at, what) in ["MCP servers", "agents"].into_iter().enumerate() {
                ensure!(
                    !(lost[at] && settings.lists()[at]),
                    "team {team} has its own list of {what}, which this one holds within bounds; \
                     take that off first, or keep a list here"
                );
            }
        }
        Ok(())
    }
    fn check(&self, name: &str, before: Option<&Self>, config: &Config) -> Result<()> {
        ensure!(
            super::keys::valid_name(name),
            "an organization's name needs 1 to 64 letters, digits, dots, dashes or underscores"
        );
        ensure!(
            self.note.len() <= 2_000,
            "the note can have at most 2000 bytes"
        );
        self.limits.check("the organization's")?;
        config.check_per_model(
            &self.per_model,
            before.map_or(&BTreeMap::new(), |before| &before.per_model),
        )?;
        let known = before.map_or(&[][..], |before| &before.allowed_routes);
        check_routes(&self.allowed_routes, known, config)?;
        config.check_tools(
            self.allowed_mcp.as_deref(),
            before.and_then(|before| before.allowed_mcp.as_deref()),
        )?;
        config.check_agents(
            self.allowed_agents.as_deref(),
            before.and_then(|before| before.allowed_agents.as_deref()),
        )?;
        config.check_guardrails(
            &self.guardrails,
            before.map_or(&[][..], |before| &before.guardrails),
        )
    }
}

impl User {
    fn lists(&self) -> [bool; 2] {
        [self.allowed_mcp.is_some(), self.allowed_agents.is_some()]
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
            "a user needs an email address or a name of up to 128 letters, digits and . _ - + ' @"
        );
        self.limits.check("the user's")?;
        config.check_per_model(
            &self.per_model,
            before.map_or(&BTreeMap::new(), |before| &before.per_model),
        )?;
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
        check_routes(&self.allowed_routes, known, config)?;
        config.check_tools(
            self.allowed_mcp.as_deref(),
            before.and_then(|before| before.allowed_mcp.as_deref()),
        )?;
        config.check_agents(
            self.allowed_agents.as_deref(),
            before.and_then(|before| before.allowed_agents.as_deref()),
        )?;
        config.check_guardrails(
            &self.guardrails,
            before.map_or(&[][..], |before| &before.guardrails),
        )
    }
}

impl Group for Whole {
    const KIND: &'static str = "all";
    fn scope(_: &str) -> Scope {
        Scope::Everything
    }
    fn check(&self, _: &str, before: Option<&Self>, config: &Config) -> Result<()> {
        self.limits.check("the gateway's")?;
        self.per_customer.check("each customer's")?;
        for (provider, limits) in &self.per_provider {
            ensure!(
                super::config::is_provider(provider),
                "{provider} is no provider; use a name such as openai"
            );
            check_part(limits, &format!("{provider}'s"))?;
        }
        config.check_per_model(
            &self.per_model,
            before.map_or(&BTreeMap::new(), |before| &before.per_model),
        )
    }
}

impl Group for Customer {
    const KIND: &'static str = "customer";
    fn scope(name: &str) -> Scope {
        Scope::Customer(name.to_owned())
    }
    fn check(&self, name: &str, _: Option<&Self>, _: &Config) -> Result<()> {
        ensure!(
            valid_label(name),
            "a customer needs a name of up to 200 characters"
        );
        ensure!(
            self.note.len() <= 2_000,
            "the note can have at most 2000 bytes"
        );
        self.limits.check("the customer's")
    }
}

impl Group for Tag {
    const KIND: &'static str = "tag";
    fn scope(name: &str) -> Scope {
        Scope::Tag(name.to_owned())
    }
    fn check(&self, name: &str, _: Option<&Self>, _: &Config) -> Result<()> {
        ensure!(
            valid_label(name) && !name.contains(','),
            "a tag needs up to 200 characters, without commas"
        );
        self.limits.check("the tag's")
    }
}

/// Whether a user's name can have this in it.
pub fn fits_user(letter: char) -> bool {
    letter.is_ascii_alphanumeric() || "-_.+@'".contains(letter)
}

fn valid_user(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.chars().all(fits_user)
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

/// The last settings of one that was removed.
pub fn removed<G: Group>(db: &mut Db, name: &str) -> Result<Option<G>> {
    db.query(
        "SELECT settings FROM gateway_groups WHERE kind=?1 AND name=?2 AND removed_ms IS NOT NULL",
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
    // Whoever gets the name next must not get the sign-ins with it.
    for name in &gone {
        mcp::oauth::forget_owner(db, &format!("key:{name}"))?;
    }
    Ok(gone)
}

/// Checks who a key belongs to, and that some budget covers it.
pub fn check_owner(db: &mut Db, name: &str, app: &App) -> Result<()> {
    let mut budgets = app.limits().budgets().to_vec();
    if let Some(team) = &app.team {
        let team: Team = group(db, team)?.with_context(|| format!("no team is named {team}"))?;
        budgets.extend(team.limits.budgets());
        budgets.extend(team.above(db)?.unwrap_or_default().limits.budgets());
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
        app.no_budget || budgets.iter().any(Option::is_some),
        "key {name} needs a lifetime, daily, weekly or monthly budget, or a team or user with \
         one. An admin can also let it work without any"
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
    // The budgets of their teams would mean nothing for someone who can leave them out.
    if let Actor::User(_, user) = actor {
        let leaves_out = app.team.is_none() && !user.teams.is_empty() && !user.personal_keys;
        ensure!(
            !leaves_out || before.is_some_and(|before| before.team.is_none()),
            "name one of your teams for this key: {}. Only an admin can let you have keys outside \
             your teams",
            user.teams.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    if let Some(name) = before.and_then(|before| {
        let mut names = before.guardrails.iter();
        names.find(|name| !app.guardrails.contains(name))
    }) {
        bail!("only an admin can take the guardrail {name} off this key");
    }
    ensure!(
        before.is_none_or(|before| before.tags.is_empty() || before.tags == app.tags),
        "only an admin can change the tags of this key"
    );
    // Someone who could take these away would have no limits.
    let nothing = App::default();
    let was = before.unwrap_or(&nothing);
    ensure!(
        app.blocked || !was.blocked,
        "only an admin can allow this key again"
    );
    ensure!(
        app.temporary_budget == was.temporary_budget,
        "only an admin can raise a budget for a while"
    );
    ensure!(
        before.is_none() || app.per_model == was.per_model,
        "only an admin can change this key's limits on single models"
    );
    let mut budgets = Vec::new();
    // Whether a team or user has a list of MCP servers, and one of agents.
    let mut bounded = [false; 2];
    let mut bound = |lists: [bool; 2]| {
        for (all, list) in bounded.iter_mut().zip(lists) {
            *all |= list;
        }
    };
    if let Some(team) = &app.team {
        ensure!(actor.belongs_to(team), "you aren't a member of team {team}");
        let team: Team = group(db, team)?.unwrap_or_default();
        budgets.extend(team.limits.budgets());
        budgets.extend(team.above(db)?.unwrap_or_default().limits.budgets());
        bound(team.all_lists(db)?);
    }
    if let Some(user) = &app.user {
        let user: User = group(db, user)?.unwrap_or_default();
        budgets.extend(user.limits.budgets());
        bound(user.lists());
    }
    // Without a list of the team or the user, nothing would stop a key's own list.
    let stays = |same: bool| {
        // A list that an admin gave stays, but not for a team or user that didn't bound it.
        same && before.is_some_and(|before| before.team == app.team && before.user == app.user)
    };
    for (bounded, list, same, what) in [
        (
            bounded[0],
            &app.allowed_mcp,
            was.allowed_mcp == app.allowed_mcp,
            "MCP servers",
        ),
        (
            bounded[1],
            &app.allowed_agents,
            was.allowed_agents == app.allowed_agents,
            "agents",
        ),
    ] {
        ensure!(
            bounded || list.as_ref().is_none_or(Vec::is_empty) || stays(same),
            "only an admin can give this key {what}, because neither its team nor its user has any"
        );
    }
    ensure!(
        app.needs_pass || !was.needs_pass,
        "only an admin can let this key work without the pass of an agent"
    );
    ensure!(
        !app.no_budget || was.no_budget,
        "only an admin can let this key work without a budget"
    );
    ensure!(
        app.no_budget || budgets.iter().any(Option::is_some),
        "ask an admin for a budget first, or choose a team that has one"
    );
    Ok(())
}

/// Takes the lists of MCP servers and agents off the keys of a team or user that no longer has one.
/// Those that members made themselves relied on it. A list that the key's other owner still bounds
/// stays, because without it the key could use more than before. `lost` says which lists are gone.
fn unbind(db: &mut Db, lost: [bool; 2], matches: impl Fn(&App) -> bool) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    if lost == [false; 2] {
        return Ok(changed);
    }
    for key in super::keys::list(db)? {
        let mut app = key.settings;
        if key.revoked_ms.is_some() || !matches(&app) {
            continue;
        }
        let team: Option<Team> = match &app.team {
            Some(team) => group(db, team)?,
            None => None,
        };
        let user: Option<User> = match &app.user {
            Some(user) => group(db, user)?,
            None => None,
        };
        let of_team = match team {
            Some(team) => team.all_lists(db)?,
            None => [false; 2],
        };
        let of_user = user.map(|user| user.lists()).unwrap_or_default();
        let mut is_changed = false;
        let lists = [&mut app.allowed_mcp, &mut app.allowed_agents];
        for (at, list) in lists.into_iter().enumerate() {
            let has = list.as_ref().is_some_and(|list| !list.is_empty());
            if lost[at] && has && !of_team[at] && !of_user[at] {
                *list = None;
                is_changed = true;
            }
        }
        if !is_changed {
            continue;
        }
        db.execute(
            "UPDATE gateway_keys SET settings=?2 WHERE name=?1",
            args![&key.name, serde_json::to_string(&app)?],
        )?;
        changed.push(key.name);
    }
    Ok(changed)
}

/// Which lists were there before and are gone now.
fn lost(before: Option<[bool; 2]>, after: [bool; 2]) -> [bool; 2] {
    let before = before.unwrap_or_default();
    [before[0] && !after[0], before[1] && !after[1]]
}

/// Adds or changes a user, and stops their keys in teams that they left.
pub fn change_user(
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
    for organization in &after.organizations {
        ensure!(
            group::<Organization>(db, organization)?.is_some(),
            "no organization is named {organization}"
        );
    }
    if before.as_ref() == Some(&after) {
        return Ok(());
    }
    put(db, name, &after)?;
    // This reads every key, so not without need.
    let has_left = before.as_ref().is_none_or(|before| {
        let mut teams = before.teams.keys();
        teams.any(|team| !after.teams.contains_key(team))
    });
    let revoked = if has_left {
        revoke(db, |app| {
            app.user.as_deref() == Some(name)
                && app
                    .team
                    .as_ref()
                    .is_some_and(|team| !after.teams.contains_key(team))
        })?
    } else {
        Vec::new()
    };
    if after.disabled {
        end_sessions(db, name)?;
    }
    let was_disabled = before.as_ref().is_some_and(|before| before.disabled);
    if actor != scim::ACTOR && was_disabled != after.disabled {
        scim::note_admins_choice(db, name)?;
    }
    let lost = lost(before.as_ref().map(User::lists), after.lists());
    let unbound = unbind(db, lost, |app| app.user.as_deref() == Some(name))?;
    record(
        db,
        actor,
        if is_new { "user.add" } else { "user.change" },
        name,
        &serde_json::json!({"before":before,"after":after,"revoked_keys":revoked,
            "keys_without_lists":unbound}),
    )
}

/// Adds a team without limits of its own.
pub fn add_team(db: &mut Db, actor: &str, config: &Config, name: &str) -> Result<()> {
    let team = Team::default();
    team.check(name, None, config)?;
    put(db, name, &team)?;
    let detail = serde_json::json!({"before":null,"after":team});
    record(db, actor, "team.add", name, &detail)
}

/// Removes a team or user and revokes its keys. What it spent stays in the ledger.
pub fn remove<G: Group>(db: &mut Db, actor: &str, name: &str) -> Result<()> {
    if G::KIND == Organization::KIND {
        // Without it, they would have no limits.
        let teams = teams_in(db, &BTreeSet::from([name.to_owned()]))?;
        let teams: Vec<String> = teams.into_keys().collect();
        ensure!(
            teams.is_empty(),
            "move or remove its teams first: {}",
            teams.join(", ")
        );
        for (user, mut settings, _) in groups::<User>(db)? {
            if settings.organizations.remove(name) {
                put(db, &user, &settings)?;
            }
        }
    }
    let changed = db.execute(
        "UPDATE gateway_groups SET removed_ms=?3
         WHERE kind=?1 AND name=?2 AND removed_ms IS NULL",
        args![G::KIND, name, now_ms()],
    )?;
    ensure!(changed == 1, "no {} is named {name}", G::KIND);
    let team = G::KIND == Team::KIND;
    let user = G::KIND == User::KIND;
    let revoked = revoke(db, |app| {
        team && app.team.as_deref() == Some(name) || user && app.user.as_deref() == Some(name)
    })?;
    if team {
        for (member, mut user, _) in groups::<User>(db)? {
            if user.teams.remove(name).is_some() {
                put(db, &member, &user)?;
            }
        }
    } else if user {
        end_sessions(db, name)?;
        mcp::oauth::forget_owner(db, &format!("user:{name}"))?;
    }
    record(
        db,
        actor,
        &format!("{}.remove", G::KIND),
        name,
        &serde_json::json!({"revoked_keys":revoked}),
    )
}

/// Whether a name was ever given to one of these.
pub fn was_there<G: Group>(db: &mut Db, name: &str) -> Result<bool> {
    let found = db.query(
        "SELECT 1 FROM gateway_groups WHERE kind=?1 AND name=?2",
        args![G::KIND, name],
    )?;
    Ok(!found.is_empty())
}

/// Refuses to add someone again whom an admin removed.
pub(super) fn check_not_removed(db: &mut Db, name: &str) -> Result<()> {
    let removed = db.query(
        "SELECT 1 FROM gateway_groups WHERE kind=?1 AND name=?2 AND removed_ms IS NOT NULL",
        args![User::KIND, name],
    )?;
    ensure!(
        removed.is_empty(),
        "An admin removed {name}. Ask an admin to add you again."
    );
    Ok(())
}

/// Starts a dashboard session for a user who may have one.
fn start_session(db: &mut Db, digest: &[u8; 32], member: &str, how: &str) -> Result<()> {
    let user: Option<User> = group(db, member)?;
    ensure!(
        user.is_some_and(|user| !user.disabled),
        "{member}'s access was turned off."
    );
    forget_expired(db)?;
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
            after.check_place(db, &name, before.as_ref(), actor)?;
            if before.as_ref() == Some(&after) {
                return Ok(());
            }
            let had = match &before {
                Some(before) => Some(before.all_lists(db)?),
                None => None,
            };
            put(db, &name, &after)?;
            let lost = lost(had, after.all_lists(db)?);
            let teams: BTreeSet<String> = match G::KIND {
                Organization::KIND if lost != [false; 2] => {
                    let of = BTreeSet::from([name.clone()]);
                    teams_in(db, &of)?.into_keys().collect()
                }
                _ => BTreeSet::from([name.clone()]),
            };
            let of_these = |app: &App| app.team.as_ref().is_some_and(|team| teams.contains(team));
            let unbound = unbind(db, lost, of_these)?;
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
                &serde_json::json!({"before":before,"after":after,
                    "keys_without_lists":unbound}),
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
    /// `change` gets their name here, their current settings if they have any, and whether the
    /// company's directory decides about their teams and role.
    pub fn sign_in_with_sso(
        &self,
        config: &Config,
        name: &str,
        change: impl FnOnce(&str, Option<User>, bool) -> Result<User> + Send + 'static,
    ) -> Result<String> {
        const HOW: &str = "single sign-on";
        let secret = generate();
        let (digest, name, config) = (digest(&secret), name.to_owned(), config.clone());
        self.write(move |db| {
            let (name, is_synced) = scim::who(db, &name)?;
            check_not_removed(db, &name)?;
            change_user(db, HOW, &config, &name, |user| {
                change(&name, user, is_synced && config.scim.is_some())
            })?;
            start_session(db, &digest, &name, HOW)
        })?;
        Ok(secret)
    }

    /// Adds someone without limits of their own, but nobody whom an admin removed.
    pub fn bring_in(&self, actor: &Actor, config: &Config, name: &str) -> Result<()> {
        ensure!(
            config.scim.is_none(),
            "{name} isn't in your directory, which adds the people here. Add them there first"
        );
        let (name, config) = (name.to_owned(), config.clone());
        let limits = config.sso.as_ref().map(|sso| sso.new_user_limits.clone());
        self.write_as(actor, move |db, actor| {
            check_not_removed(db, &name)?;
            change_user(db, actor.name(), &config, &name, |user| {
                Ok(user.unwrap_or(User {
                    limits: limits.unwrap_or_default(),
                    ..User::default()
                }))
            })
        })
    }

    /// Adds someone whom a token of the identity provider names for the first time.
    pub fn add_from_token(&self, config: &Config, name: &str, limits: Limits) -> Result<()> {
        let (name, config) = (name.to_owned(), config.clone());
        self.write(move |db| {
            check_not_removed(db, &name)?;
            change_user(db, "identity provider", &config, &name, |user| {
                Ok(user.unwrap_or(User {
                    limits,
                    ..User::default()
                }))
            })
        })
    }

    pub fn has_group<G: Group>(&self, name: &str) -> Result<bool> {
        let name = name.to_owned();
        self.read(move |db| Ok(group::<G>(db, &name)?.is_some()))
    }

    /// Lets clients go on using the ID that a team or user had elsewhere.
    pub fn know_as(&self, kind: &str, id: &str, name: &str) -> Result<()> {
        let (kind, id, name) = (kind.to_owned(), id.to_owned(), name.to_owned());
        self.write(move |db| know_as(db, &kind, &id, &name))
    }

    /// Those IDs of a kind, with the names.
    pub fn other_ids(&self, kind: &str) -> Result<BTreeMap<String, String>> {
        let kind = format!("{kind}_id");
        self.read(move |db| {
            db.query(
                "SELECT name, settings FROM gateway_groups WHERE kind=?1",
                args![kind],
            )?
            .iter()
            .map(|row| Ok((row.get(0)?, row.get(1)?)))
            .collect()
        })
    }

    /// Removes a team or user and revokes its keys. What it spent stays in the ledger.
    pub fn remove_group<G: Group>(&self, actor: &Actor, name: &str) -> Result<()> {
        let name = name.to_owned();
        self.write_as(actor, move |db, actor| remove::<G>(db, actor.name(), &name))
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
    pub fn audit(
        &self,
        before_ms: Option<i64>,
        search: Option<String>,
        limit: u32,
    ) -> Result<Vec<AuditRow>> {
        let search = search.unwrap_or_default().trim().to_lowercase();
        let search = search.replace('\\', "\\\\");
        let search = search.replace('%', "\\%").replace('_', "\\_");
        let like = format!("%{search}%");
        self.read(move |db| {
            db.query(
                "SELECT id, at_ms, actor, action, target, detail FROM gateway_audit
                 WHERE at_ms < ?1 AND LOWER(actor || ' ' || action || ' ' || target)
                    LIKE ?3 ESCAPE '\\'
                 ORDER BY at_ms DESC, id DESC LIMIT ?2",
                args![before_ms.unwrap_or(i64::MAX), limit, &like],
            )?
            .iter()
            .map(|row| {
                Ok(AuditRow {
                    id: row.get(0)?,
                    at_ms: row.get(1)?,
                    actor: row.get(2)?,
                    action: row.get(3)?,
                    target: row.get(4)?,
                    // Older versions kept what people typed into headers.
                    detail: hidden::in_audit(serde_json::from_str(&row.get::<String>(5)?)?),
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

    /// Makes a secret that signs in once with the rights of the admin key. Whoever can write to
    /// the ledger has those rights anyway.
    pub fn admin_link(&self) -> Result<String> {
        let secret = generate();
        let digest = digest(&secret);
        self.write(move |db| {
            forget_expired(db)?;
            session(db, &digest, "admin_link", "", ADMIN_LINK_MS)
        })?;
        Ok(secret)
    }

    /// Whether nobody has used such a link yet.
    pub fn is_admin_link(&self, link: &str) -> Result<bool> {
        let args = args![&digest(link)];
        self.read(|db| {
            let found = db.query(
                "SELECT member FROM gateway_sessions WHERE digest=?1 AND kind='admin_link'",
                args,
            )?;
            Ok(!found.is_empty())
        })
    }

    /// Uses up such a link, and returns the secret of the session it starts. The session lasts as
    /// long as the gateway has this admin key.
    pub fn sign_in_as_admin(&self, link: &str, admin_key: &[u8; 32]) -> Result<Option<String>> {
        let (link, secret, whose) = (digest(link), generate(), hex(admin_key));
        let digest = digest(&secret);
        let started = self.write(move |db| {
            let used = db.query(
                "DELETE FROM gateway_sessions WHERE digest=?1 AND kind='admin_link'
                 AND expires_ms > ?2 RETURNING member",
                args![&link, now_ms()],
            )?;
            if used.is_empty() {
                return Ok(false);
            }
            session(db, &digest, "admin_session", &whose, SESSION_MS)?;
            let detail = serde_json::json!({"with":"link"});
            record(db, "admin key", "session.start", "admin key", &detail)?;
            Ok(true)
        })?;
        Ok(started.then_some(secret))
    }

    /// Whether this is the session of someone who signed in with an admin link.
    pub fn is_admin_session(&self, session: &[u8; 32], admin_key: &[u8; 32]) -> Result<bool> {
        let args = args![session, &hex(admin_key), now_ms()];
        self.read(|db| {
            let found = db.query(
                "SELECT member FROM gateway_sessions WHERE digest=?1 AND kind='admin_session'
                 AND member=?2 AND expires_ms > ?3",
                args,
            )?;
            Ok(!found.is_empty())
        })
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
            let user = with_runs(db, &name)?;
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

/// A user with the teams of the organizations that they run.
fn with_runs(db: &mut Db, name: &str) -> Result<Option<User>> {
    let mut user: Option<User> = group(db, name)?;
    if let Some(user) = &mut user {
        user.runs = teams_in(db, &user.organizations)?.into_keys().collect();
    }
    Ok(user)
}

fn session(db: &mut Db, digest: &[u8; 32], kind: &str, member: &str, lifetime: i64) -> Result<()> {
    db.execute(
        "INSERT INTO gateway_sessions VALUES (?1,?2,?3,?4)",
        args![digest, kind, member, now_ms() + lifetime],
    )?;
    Ok(())
}

fn forget_expired(db: &mut Db) -> Result<()> {
    db.execute(
        "DELETE FROM gateway_sessions WHERE expires_ms < ?1",
        args![now_ms()],
    )?;
    Ok(())
}

fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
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
// There is one for each request to the dashboard, so the size doesn't matter.
#[allow(clippy::large_enum_variant)]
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
            let now = with_runs(db, name)?;
            ensure!(
                now.is_some_and(|now| !now.disabled
                    && now.role == before.role
                    && now.organizations == before.organizations
                    && now.runs == before.runs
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

    /// The organizations whose teams they manage, if there are any.
    pub fn organizations(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Operator(_) => None,
            Self::User(_, user) => {
                Some(&user.organizations).filter(|organizations| !organizations.is_empty())
            }
        }
    }

    /// Whether they manage the teams of this organization.
    pub fn runs(&self, organization: &str) -> bool {
        self.is_admin()
            || matches!(self, Self::User(_, user) if user.role == Role::Member
                && user.organizations.contains(organization))
    }

    /// Whether they may change a team itself, and not only who is in it.
    pub fn runs_team(&self, team: &str) -> bool {
        self.is_admin()
            || matches!(self, Self::User(_, user) if user.role == Role::Member
                && user.runs.contains(team))
    }

    pub fn leads(&self, team: &str) -> bool {
        self.runs_team(team)
            || matches!(self, Self::User(_, user) if user.role == Role::Member
                && user.teams.get(team) == Some(&TeamRole::Lead))
    }

    pub fn belongs_to(&self, team: &str) -> bool {
        self.sees_everything()
            || self.runs_team(team)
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

    /// The person, unless it's whoever holds the admin key.
    pub fn user(&self) -> Option<&str> {
        match self {
            Self::Operator(_) => None,
            Self::User(name, _) => Some(name),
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
        let teams = user.teams.keys().chain(&user.runs);
        let led: BTreeSet<_> = teams.filter(|team| self.leads(team)).collect();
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

/// Whose limits on single models name this pool or access list.
pub fn who_limits(db: &mut Db, name: &str) -> Result<Option<String>> {
    let keys = super::keys::list(db)?;
    let mut keys = keys.iter().filter(|key| key.revoked_ms.is_none());
    if let Some(key) = keys.find(|key| key.settings.per_model.contains_key(name)) {
        return Ok(Some(format!("the key {}", key.name)));
    }
    for row in db.query(
        "SELECT kind, name, settings FROM gateway_groups
         WHERE kind IN ('team','user','organization',?1) AND removed_ms IS NULL ORDER BY kind, name",
        args![Whole::KIND],
    )? {
        let (kind, owner, settings): (String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        let settings: serde_json::Value = serde_json::from_str(&settings)?;
        if settings["per_model"].get(name).is_some() {
            return Ok(Some(match kind == Whole::KIND {
                true => "the whole gateway".to_owned(),
                false => format!("the {kind} {owner}"),
            }));
        }
    }
    Ok(None)
}

/// A key, team, user or organization whose settings name this guardrail.
pub fn who_names_guardrail(db: &mut Db, name: &str) -> Result<Option<String>> {
    let has = |list: &[String]| list.iter().any(|other| other == name);
    let keys = super::keys::list(db)?;
    let mut keys = keys.iter().filter(|key| key.revoked_ms.is_none());
    if let Some(key) = keys.find(|key| has(&key.settings.guardrails)) {
        return Ok(Some(format!("the key {}", key.name)));
    }
    for row in db.query(
        "SELECT kind, name, settings FROM gateway_groups
         WHERE kind IN ('team','user','organization') AND removed_ms IS NULL ORDER BY kind, name",
        args![],
    )? {
        let (kind, owner, settings): (String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        let settings: serde_json::Value = serde_json::from_str(&settings)?;
        let mut named = settings["guardrails"].as_array().into_iter().flatten();
        if named.any(|other| other == name) {
            return Ok(Some(format!("the {kind} {owner}")));
        }
    }
    Ok(None)
}

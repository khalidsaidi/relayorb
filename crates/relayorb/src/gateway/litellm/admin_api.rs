//! LiteLLM's calls that manage keys, teams and users, for scripts that already make them. They take
//! the admin key. A name is also the ID here, and a field that would be dropped is refused.

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{number, put_budget, simple_name, text, whole};
use crate::{
    gateway::{
        admin::{create_key, update_key},
        config::{self, Api, App, Limits},
        http::{error, internal, sent_key, Gateway},
        keys::KeyRecord,
        ledger::{Scope, Totals},
        people::{self, Actor, Role, Team, TeamRole, User},
    },
    show::format_utc,
    store::now_ms,
};

type Fields = Map<String, Value>;

const ACTOR: Actor = Actor::Operator("admin key");

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/key/generate", post(generate))
        .route("/key/update", post(change_key))
        .route("/key/delete", post(delete_keys))
        .route("/key/block", post(block))
        .route("/key/unblock", post(unblock))
        .route("/key/list", get(list_keys))
        .route("/team/new", post(new_team))
        .route("/team/update", post(change_team))
        .route("/team/delete", post(delete_teams))
        .route("/team/list", get(list_teams))
        .route("/team/member_add", post(add_members))
        .route("/team/member_delete", post(remove_member))
        .route("/user/new", post(new_user))
        .route("/user/update", post(change_user))
        .route("/user/delete", post(delete_users))
        .route("/user/list", get(list_users))
}

pub fn is_admin(state: &Gateway, headers: &HeaderMap) -> bool {
    let known = state.admin_key.zip(sent_key(headers));
    known.is_some_and(|(expected, actual)| config::matches_key(&expected, &actual))
}

/// What anyone else gets for a call that takes the admin key.
pub fn admins_only() -> Response {
    error(
        Api::Chat,
        StatusCode::UNAUTHORIZED,
        "admin_key_needed",
        "This takes the gateway's admin key, from the variable that `admin_key_env` names. The key \
         sent is another one. The old master key only calls models.",
    )
}

/// Does what an admin asked for, away from the threads that serve requests.
async fn work<T: serde::Serialize + Send + 'static>(
    state: Arc<Gateway>,
    headers: &HeaderMap,
    work: impl FnOnce(&Gateway) -> Result<T> + Send + 'static,
) -> Response {
    if !is_admin(&state, headers) {
        return admins_only();
    }
    match tokio::task::spawn_blocking(move || work(&state)).await {
        Ok(Ok(done)) => Json(done).into_response(),
        Ok(Err(err)) => error(
            Api::Chat,
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("{err:#}"),
        ),
        Err(_) => internal(Api::Chat),
    }
}

/// What a request says, with the names of teams and users in place of the IDs that they had before
/// an import.
fn fields(state: &Gateway, body: &Bytes) -> Result<Fields> {
    let mut fields: Fields =
        serde_json::from_slice(body).context("the body has to be a JSON object")?;
    for (kind, places) in [
        ("team", ["team_id", "team_ids", "teams"].as_slice()),
        (
            "user",
            &["user_id", "user_ids", "member", "members_with_roles"],
        ),
    ] {
        let mut sent = places.iter().filter_map(|place| fields.get(*place));
        if sent.all(Value::is_null) {
            continue;
        }
        let known = state.ledger.other_ids(kind)?;
        for place in places {
            if let Some(value) = fields.get_mut(*place) {
                rename(value, &known);
            }
        }
    }
    Ok(fields)
}

/// Puts names in place of IDs, in a list and in the members of a team too.
fn rename(value: &mut Value, known: &BTreeMap<String, String>) {
    match value {
        Value::String(id) => {
            if let Some(name) = known.get(id) {
                id.clone_from(name);
            }
        }
        Value::Array(all) => all.iter_mut().for_each(|one| rename(one, known)),
        Value::Object(member) => {
            if let Some(id) = member.get_mut("user_id") {
                rename(id, known);
            }
        }
        _ => {}
    }
}

/// The name of a team or user that a client names in an address.
pub fn known_name(state: &Gateway, kind: &str, asked: String) -> Result<String> {
    Ok(match state.ledger.other_ids(kind)?.remove(&asked) {
        Some(name) => name,
        None if kind == "team" => simple_name(&asked),
        None => user_name(&asked),
    })
}

/// Refuses what is left of a request, unless it asks for nothing.
fn nothing_left(rest: &Fields) -> Result<()> {
    const HARMLESS: [&str; 5] = [
        "key_type",
        "send_invite_email",
        "soft_budget_cooldown",
        "updated_by",
        "created_by",
    ];
    let asks = |value: &Value| match value {
        Value::Null | Value::Bool(false) => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => true,
    };
    let left: Vec<&str> = rest
        .iter()
        .filter(|(name, value)| !HARMLESS.contains(&name.as_str()) && asks(value))
        .map(|(name, _)| name.as_str())
        .collect();
    ensure!(
        left.is_empty(),
        "{} can't be set here, so nothing was changed. The API under /admin/api can do more, and \
         /openapi.json describes it",
        left.join(", ")
    );
    Ok(())
}

fn list(fields: &mut Fields, name: &str) -> Result<Option<Vec<String>>> {
    match fields.shift_remove(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .with_context(|| format!("{name} has to be a list of names")),
    }
}

/// Whether a request sets spending back, which is the only change of it there is.
fn starts_again(fields: &mut Fields) -> Result<bool> {
    match fields.shift_remove("spend") {
        None | Some(Value::Null) => Ok(false),
        Some(spend) => {
            ensure!(
                spend.as_f64() == Some(0.0),
                "spend can only be set back to 0"
            );
            Ok(true)
        }
    }
}

/// How long something lasts, such as `30d`.
fn lasts(duration: &str) -> Result<i64> {
    let digits = duration.trim_end_matches(|letter: char| letter.is_ascii_alphabetic());
    let unit: i64 = match &duration[digits.len()..] {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        "mo" => 30 * 86_400,
        _ => bail!("write durations as 30s, 30m, 30h, 30d or 1mo"),
    };
    let count: i64 = digits.parse().context("invalid duration")?;
    let time = count.checked_mul(unit * 1_000).filter(|time| *time > 0);
    time.context("invalid duration")
}

/// Changes the limits that a request names, and leaves the others.
fn limit(limits: &mut Limits, fields: &mut Fields) -> Result<()> {
    let narrow = |most: u64| u32::try_from(most).unwrap_or(u32::MAX);
    for name in ["rpm_limit", "tpm_limit", "max_parallel_requests"] {
        let Some(value) = fields.get(name) else {
            continue;
        };
        ensure!(
            value.is_null() || value.as_u64().is_some_and(|most| most > 0),
            "{name} has to be a whole number above 0"
        );
        let most = whole(fields, name);
        match name {
            "rpm_limit" => limits.requests_per_minute = most.map(narrow),
            "tpm_limit" => limits.tokens_per_minute = most,
            _ => limits.parallel_requests = most.map(narrow),
        }
    }
    let sets_budget = fields.contains_key("max_budget");
    let sent = fields.get("max_budget").cloned().unwrap_or_default();
    let amount = number(fields, "max_budget");
    ensure!(
        sent.is_null() || amount.is_some_and(|amount| amount > 0.0),
        "max_budget has to be an amount above 0. To stop a key, use /key/block"
    );
    let period = text(fields, "budget_duration");
    if let Some(period) = &period {
        let days = lasts(period)? / 86_400_000;
        ensure!(
            matches!(days, 1 | 7 | 28..=31),
            "budgets here are for a day, a week or a month, so budget_duration can be 1d, 7d or \
             30d. Leave it out for a budget that never starts again"
        );
    }
    if !sets_budget && period.is_none() {
        return Ok(());
    }
    let several = limits.budgets().into_iter().flatten().count() > 1;
    if several {
        let period = period.as_deref().context(
            "it has several budgets. Say which one to change with budget_duration, or use the API \
             under /admin/api",
        )?;
        ensure!(sets_budget, "max_budget is missing");
        // Only the budget for this period changes.
        let mut new = Limits::default();
        put_budget(&mut new, amount.unwrap_or(1.0).max(0.000_001), Some(period));
        for (now, new) in [
            (&mut limits.budget_micros, new.budget_micros),
            (&mut limits.daily_budget_micros, new.daily_budget_micros),
            (&mut limits.weekly_budget_micros, new.weekly_budget_micros),
            (&mut limits.monthly_budget_micros, new.monthly_budget_micros),
        ] {
            if new.is_some() {
                *now = new.filter(|_| amount.is_some());
            }
        }
        return Ok(());
    }
    let had = limits.budgets().into_iter().flatten().next();
    let amount = match sets_budget {
        true => amount,
        false => had.map(|micros| micros as f64 / 1_000_000.0),
    };
    let (was_daily, was_weekly, was_monthly) = (
        limits.daily_budget_micros.take().is_some(),
        limits.weekly_budget_micros.take().is_some(),
        limits.monthly_budget_micros.take().is_some(),
    );
    limits.budget_micros = None;
    let period = period.or_else(|| {
        let kept = [(was_daily, "1d"), (was_weekly, "7d"), (was_monthly, "1mo")];
        let kept = kept.into_iter().find(|(was, _)| *was);
        kept.map(|(_, period)| period.to_owned())
    });
    if let Some(amount) = amount {
        put_budget(limits, amount.max(0.000_001), period.as_deref());
    }
    Ok(())
}

/// The names of models, where a word of LiteLLM's stands for all of them.
fn models(fields: &mut Fields) -> Result<Option<Vec<String>>> {
    let named = list(fields, "models")?;
    Ok(named.map(|names| {
        let all = ["all-proxy-models", "all-team-models", "*"];
        match names.iter().any(|name| all.contains(&name.as_str())) {
            true => Vec::new(),
            false => names,
        }
    }))
}

fn change_app(app: &mut App, fields: &mut Fields) -> Result<()> {
    if let Some(names) = models(fields)? {
        app.allowed_routes = match names.is_empty() {
            true => vec!["*".to_owned()],
            false => names,
        };
    }
    if fields.contains_key("team_id") {
        app.team = text(fields, "team_id").map(|team| simple_name(&team));
    }
    if fields.contains_key("user_id") {
        app.user = text(fields, "user_id").map(|user| user_name(&user));
    }
    if let Some(guardrails) = list(fields, "guardrails")? {
        app.guardrails = guardrails;
    }
    if let Some(Value::Object(mut metadata)) = fields.shift_remove("metadata") {
        if let Some(tags) = list(&mut metadata, "tags")? {
            app.tags = tags;
        }
        app.metadata = metadata;
    }
    if let Some(tags) = list(fields, "tags")? {
        app.tags = tags;
    }
    match fields.shift_remove("blocked") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(blocked)) => app.blocked = blocked,
        Some(_) => bail!("blocked has to be true or false"),
    }
    let sets_budget = fields.contains_key("max_budget");
    let mut limits = app.limits();
    limit(&mut limits, fields)?;
    app.set_limits(&limits);
    // There a key without a budget may spend what its team, its user and the gateway may.
    if sets_budget {
        app.no_budget = limits.budgets().iter().all(Option::is_none);
    }
    nothing_left(fields)
}

fn time(ms: i64) -> String {
    format_utc(ms).replace(' ', "T") + "Z"
}

/// What a key or a group may spend and has spent.
fn shown(limits: &Limits, totals: &Totals) -> Value {
    let dollars = |micros: i64| micros as f64 / 1_000_000.0;
    let (spent, most, period) = match totals.budgets(limits).next() {
        Some((period, budget, spent)) => (spent, Some(dollars(budget)), Some(period)),
        None => (totals.spent_micros, None, None),
    };
    let period = period.and_then(|period| match period {
        "daily" => Some("1d"),
        "weekly" => Some("7d"),
        "monthly" => Some("1mo"),
        _ => None,
    });
    json!({
        "spend": dollars(spent),
        "max_budget": most,
        "budget_duration": period,
        "tpm_limit": limits.tokens_per_minute,
        "rpm_limit": limits.requests_per_minute,
        "max_parallel_requests": limits.parallel_requests,
    })
}

fn show_key(name: &str, app: &App, expires_ms: Option<i64>, totals: &Totals) -> Value {
    let mut key = shown(&app.limits(), totals);
    let mut metadata = app.metadata.clone();
    if !app.tags.is_empty() {
        metadata.insert("tags".to_owned(), json!(app.tags));
    }
    key["key_name"] = json!(name);
    key["key_alias"] = json!(name);
    key["models"] = json!(app.allowed_routes);
    key["user_id"] = json!(app.user);
    key["team_id"] = json!(app.team);
    key["metadata"] = json!(metadata);
    key["blocked"] = json!(app.blocked);
    key["expires"] = json!(expires_ms.map(time));
    key
}

fn show_team(name: &str, team: &Team, totals: &Totals, users: &[(String, User)]) -> Value {
    let mut shown = shown(&team.limits, totals);
    let members = users.iter().filter_map(|(user, settings)| {
        let role = match settings.teams.get(name)? {
            TeamRole::Lead => "admin",
            TeamRole::Member => "user",
        };
        Some(json!({"user_id":user,"role":role}))
    });
    shown["members_with_roles"] = members.collect();
    shown["team_id"] = json!(name);
    shown["team_alias"] = json!(name);
    shown["organization_id"] = json!(team.organization);
    shown["models"] = json!(team.allowed_routes);
    shown
}

fn show_user(name: &str, user: &User, totals: &Totals) -> Value {
    let mut shown = shown(&user.limits, totals);
    shown["user_id"] = json!(name);
    shown["user_email"] = json!(name.contains('@').then_some(name));
    shown["user_role"] = json!(match user.role {
        Role::Admin => "proxy_admin",
        Role::Viewer => "proxy_admin_viewer",
        Role::Member => "internal_user",
    });
    shown["teams"] = user.teams.keys().cloned().collect();
    shown["models"] = json!(user.allowed_routes);
    shown
}

/// Finds a key by its name, by itself or by its digest, as LiteLLM's clients do.
fn find(state: &Gateway, asked: &str) -> Result<KeyRecord> {
    let digests = state.ledger.key_digests()?;
    let digest = hex::encode(config::digest(asked));
    let named = digests
        .into_iter()
        .find(|(_, known)| *known == digest || known == asked)
        .map_or_else(|| asked.to_owned(), |(name, _)| name);
    let keys = state.ledger.keys()?.into_iter();
    let mut keys = keys.filter(|key| key.revoked_ms.is_none());
    // Not by repeating it, because it may be a secret.
    keys.find(|key| key.name == named)
        .context("no active key is the one you named")
}

/// The name of a key that is named in any of these ways. One that is gone goes by its name.
pub fn name_of(state: &Gateway, asked: &str) -> String {
    find(state, asked).map_or_else(|_| asked.to_owned(), |key| key.name)
}

fn describe(state: &Gateway, key: &KeyRecord) -> Result<Value> {
    let totals = state
        .ledger
        .all_totals(vec![Scope::Key(key.name.clone())])?;
    let totals = totals.first().copied().unwrap_or_default();
    Ok(show_key(&key.name, &key.settings, key.expires_ms, &totals))
}

/// What the admin key learns from `/key/info`.
pub async fn key_info(state: Arc<Gateway>, headers: &HeaderMap, key: String) -> Response {
    let look = move |state: &Gateway| {
        let found = find(state, &key)?;
        Ok(json!({"key":key,"info":describe(state, &found)?}))
    };
    work(state, headers, look).await
}

fn members(state: &Gateway) -> Result<Vec<(String, User)>> {
    let users = state.ledger.groups::<User>()?.into_iter();
    Ok(users.map(|user| (user.name, user.settings)).collect())
}

pub async fn team_info(state: Arc<Gateway>, headers: &HeaderMap, name: String) -> Response {
    let look = move |state: &Gateway| {
        let name = known_name(state, "team", name)?;
        let mut teams = state.ledger.groups::<Team>()?.into_iter();
        let found = teams.find(|team| team.name == name);
        let team = found.with_context(|| format!("no team is named {name}"))?;
        let shown = show_team(&name, &team.settings, &team.totals, &members(state)?);
        Ok(
            json!({"team_id":name,"team_info":shown,"keys":keys_of(state, |app| {
            app.team.as_deref() == Some(&name)
        })?}),
        )
    };
    work(state, headers, look).await
}

pub async fn user_info(state: Arc<Gateway>, headers: &HeaderMap, name: String) -> Response {
    let look = move |state: &Gateway| {
        let name = known_name(state, "user", name)?;
        let mut users = state.ledger.groups::<User>()?.into_iter();
        let found = users.find(|user| user.name == name);
        let user = found.with_context(|| format!("no user is named {name}"))?;
        let shown = show_user(&name, &user.settings, &user.totals);
        Ok(
            json!({"user_id":name,"user_info":shown,"keys":keys_of(state, |app| {
            app.user.as_deref() == Some(&name)
        })?}),
        )
    };
    work(state, headers, look).await
}

fn keys_of(state: &Gateway, belongs: impl Fn(&App) -> bool) -> Result<Vec<Value>> {
    let keys = state.ledger.keys()?;
    let keys: Vec<&KeyRecord> = keys
        .iter()
        .filter(|key| key.revoked_ms.is_none() && belongs(&key.settings))
        .collect();
    let scopes = keys.iter().map(|key| Scope::Key(key.name.clone()));
    let totals = state.ledger.all_totals(scopes.collect())?;
    let keys = keys.iter().zip(&totals);
    Ok(keys
        .map(|(key, totals)| show_key(&key.name, &key.settings, key.expires_ms, totals))
        .collect())
}

fn new_key(state: &Gateway, name: &str, app: &App, expires: Option<i64>) -> Result<Value> {
    make_key(state, name, app, expires, None)
}

fn make_key(
    state: &Gateway,
    name: &str,
    app: &App,
    expires_ms: Option<i64>,
    chosen: Option<String>,
) -> Result<Value> {
    if let Some(chosen) = &chosen {
        ensure!(
            !state.has_fixed_key(&config::digest(chosen)),
            "this key was already used; choose another"
        );
    }
    let config = state.config();
    let key = create_key(
        &config,
        &state.ledger,
        &ACTOR,
        name,
        app,
        expires_ms,
        chosen,
    )?;
    let mut made = show_key(name, app, expires_ms, &Totals::default());
    made["token_id"] = json!(hex::encode(config::digest(&key)));
    made["token"] = made["token_id"].clone();
    made["key"] = json!(key);
    Ok(made)
}

async fn generate(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    work(state, &headers, move |state| {
        let mut fields = match body.is_empty() {
            true => Fields::new(),
            false => fields(state, &body)?,
        };
        let name = match text(&mut fields, "key_alias") {
            Some(alias) => simple_name(&alias),
            None => format!("key-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
        };
        let lasts = text(&mut fields, "duration").map(|time| lasts(&time));
        let expires_ms = lasts.transpose()?.map(|time| now_ms() + time);
        let chosen = text(&mut fields, "key");
        let mut app = App {
            allowed_routes: vec!["*".to_owned()],
            ..App::default()
        };
        starts_again(&mut fields)?;
        fields.entry("max_budget").or_insert(Value::Null);
        change_app(&mut app, &mut fields)?;
        make_key(state, &name, &app, expires_ms, chosen)
    })
    .await
}

/// The key that a request is about.
fn asked_key(state: &Gateway, fields: &mut Fields) -> Result<KeyRecord> {
    let key = text(fields, "key").context("key is missing")?;
    find(state, &key)
}

async fn change_key(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let key = asked_key(state, &mut fields)?;
        let alias = text(&mut fields, "key_alias");
        ensure!(
            alias.is_none_or(|alias| simple_name(&alias) == key.name),
            "a key keeps its name, because its spending counts for it"
        );
        let sets_budget = fields.contains_key("max_budget");
        let starts_again = starts_again(&mut fields)?;
        update_key(
            &state.config(),
            &state.ledger,
            &ACTOR,
            &key.name,
            sets_budget,
            move |mut app| {
                change_app(&mut app, &mut fields)?;
                Ok(app)
            },
        )?;
        if starts_again {
            let scope = Scope::Key(key.name.clone());
            state.ledger.reset_spending(&ACTOR, scope)?;
        }
        describe(state, &find(state, &key.name)?)
    })
    .await
}

async fn delete_keys(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let mut asked = list(&mut fields, "keys")?.unwrap_or_default();
        asked.extend(list(&mut fields, "key_aliases")?.unwrap_or_default());
        ensure!(!asked.is_empty(), "name the keys in keys or key_aliases");
        nothing_left(&fields)?;
        let mut found = Vec::new();
        asked.retain(|name| {
            let key = find(state, name).ok();
            let is_here = key.is_some();
            found.extend(key);
            is_here
        });
        ensure!(!found.is_empty(), "no active key is one of those you named");
        for key in found {
            state.ledger.revoke_key(&ACTOR, &key.name)?;
            state.mcp.forget_owner(&format!("key:{}", key.name));
        }
        Ok(json!({"deleted_keys":asked}))
    })
    .await
}

async fn set_blocked(
    state: Arc<Gateway>,
    headers: HeaderMap,
    body: Bytes,
    blocked: bool,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let key = asked_key(state, &mut fields)?;
        nothing_left(&fields)?;
        let config = state.config();
        update_key(
            &config,
            &state.ledger,
            &ACTOR,
            &key.name,
            false,
            move |app| Ok(App { blocked, ..app }),
        )?;
        describe(state, &find(state, &key.name)?)
    })
    .await
}

async fn block(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    set_blocked(state, headers, body, true).await
}

async fn unblock(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    set_blocked(state, headers, body, false).await
}

#[derive(Deserialize)]
struct KeysAsked {
    page: Option<usize>,
    size: Option<usize>,
    user_id: Option<String>,
    team_id: Option<String>,
    key_alias: Option<String>,
    #[serde(default)]
    return_full_object: bool,
}

async fn list_keys(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(asked): Query<KeysAsked>,
) -> Response {
    work(state, &headers, move |state| {
        let is = |wanted: &Option<String>, own: Option<&String>| {
            wanted.as_ref().is_none_or(|wanted| Some(wanted) == own)
        };
        let real =
            |kind, asked: Option<String>| asked.map(|id| known_name(state, kind, id)).transpose();
        let (user, team) = (real("user", asked.user_id)?, real("team", asked.team_id)?);
        let mut keys = keys_of(state, |app| {
            is(&user, app.user.as_ref()) && is(&team, app.team.as_ref())
        })?;
        keys.retain(|key| {
            let alias = asked.key_alias.as_ref();
            alias.is_none_or(|alias| key["key_alias"] == **alias)
        });
        let digests: BTreeMap<_, _> = state.ledger.key_digests()?.into_iter().collect();
        for key in &mut keys {
            key["token"] = json!(key["key_alias"].as_str().and_then(|name| digests.get(name)));
            if !asked.return_full_object {
                *key = key["token"].take();
            }
        }
        let size = asked.size.unwrap_or(10).clamp(1, 100);
        let page = asked.page.unwrap_or(1).max(1);
        let (total, pages) = (keys.len(), keys.len().div_ceil(size));
        let start = (page - 1).saturating_mul(size);
        let keys: Vec<Value> = keys.into_iter().skip(start).take(size).collect();
        Ok(json!({"keys":keys,"total_count":total,"current_page":page,"total_pages":pages}))
    })
    .await
}

/// The members in a request, with their roles.
fn named_members(value: Option<Value>) -> Result<Vec<(String, TeamRole)>> {
    let all = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(all)) => all,
        Some(one) => vec![one],
    };
    all.iter()
        .map(|member| {
            let name = member["user_id"].as_str().or(member["user_email"].as_str());
            let role = match member["role"].as_str() {
                Some("admin") => TeamRole::Lead,
                _ => TeamRole::Member,
            };
            Ok((user_name(name.context("a member needs a user_id")?), role))
        })
        .collect()
}

fn put_in_team(state: &Gateway, team: &str, members: Vec<(String, TeamRole)>) -> Result<()> {
    for (name, role) in members {
        let team = team.to_owned();
        let join = move |user: Option<User>| {
            let mut user = user.unwrap_or_default();
            user.teams.insert(team, role);
            Ok(user)
        };
        let config = state.config();
        state.ledger.save_user(&ACTOR, &config, &name, join)?;
    }
    Ok(())
}

fn change_settings(team: &mut Team, fields: &mut Fields) -> Result<()> {
    if let Some(names) = models(fields)? {
        team.allowed_routes = names;
    }
    if fields.contains_key("organization_id") {
        team.organization = text(fields, "organization_id");
    }
    if let Some(guardrails) = list(fields, "guardrails")? {
        team.guardrails = guardrails;
    }
    limit(&mut team.limits, fields)?;
    nothing_left(fields)
}

fn one_team(state: &Gateway, name: &str) -> Result<Value> {
    let mut teams = state.ledger.groups::<Team>()?.into_iter();
    let team = teams.find(|team| team.name == name);
    let team = team.with_context(|| format!("no team is named {name}"))?;
    let users = members(state)?;
    Ok(show_team(name, &team.settings, &team.totals, &users))
}

async fn new_team(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let (id, alias) = (
            text(&mut fields, "team_id"),
            text(&mut fields, "team_alias"),
        );
        let name = alias.as_ref().or(id.as_ref());
        let name = simple_name(name.context("team_alias is missing")?);
        if let Some(id) = &id {
            ensure!(
                !state.ledger.has_group::<Team>(&simple_name(id))?,
                "there already is a team with the ID {id}"
            );
        }
        ensure!(
            !state.ledger.has_group::<Team>(&name)?,
            "there already is a team named {name}"
        );
        let joining = named_members(fields.shift_remove("members_with_roles"))?;
        let mut team = Team::default();
        starts_again(&mut fields)?;
        change_settings(&mut team, &mut fields)?;
        let config = state.config();
        state
            .ledger
            .save_group(&ACTOR, &config, &name, |_| Ok(team))?;
        if let Err(err) = put_in_team(state, &name, joining) {
            // Or the next try would find a team without its members.
            state.ledger.remove_group::<Team>(&ACTOR, &name)?;
            return Err(err);
        }
        if let Some(id) = id.filter(|id| *id != name) {
            state.ledger.know_as("team", &id, &name)?;
        }
        one_team(state, &name)
    })
    .await
}

fn asked_team(fields: &mut Fields) -> Result<String> {
    let id = text(fields, "team_id").context("team_id is missing")?;
    Ok(simple_name(&id))
}

async fn change_team(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let name = asked_team(&mut fields)?;
        let alias = text(&mut fields, "team_alias");
        ensure!(
            alias.is_none_or(|alias| simple_name(&alias) == name),
            "a team keeps its name, because its spending counts for it"
        );
        let missing = format!("no team is named {name}");
        let starts_again = starts_again(&mut fields)?;
        let config = state.config();
        let change = move |team: Option<Team>| {
            let mut team = team.context(missing)?;
            change_settings(&mut team, &mut fields)?;
            Ok(team)
        };
        state.ledger.save_group(&ACTOR, &config, &name, change)?;
        if starts_again {
            let scope = Scope::Team(name.clone());
            state.ledger.reset_spending(&ACTOR, scope)?;
        }
        Ok(json!({"team_id":name,"data":one_team(state, &name)?}))
    })
    .await
}

async fn delete_teams(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let names = list(&mut fields, "team_ids")?.context("team_ids is missing")?;
        let names: Vec<String> = names.iter().map(|name| simple_name(name)).collect();
        for name in &names {
            one_team(state, name)?;
        }
        for name in &names {
            state.ledger.remove_group::<Team>(&ACTOR, name)?;
        }
        Ok(json!({"deleted_teams":names}))
    })
    .await
}

#[derive(Deserialize)]
struct TeamsAsked {
    user_id: Option<String>,
}

async fn list_teams(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(asked): Query<TeamsAsked>,
) -> Response {
    work(state, &headers, move |state| {
        let users = members(state)?;
        let user = asked.user_id.map(|user| known_name(state, "user", user));
        let user = user.transpose()?;
        let is_in = |team: &str| {
            user.as_ref().is_none_or(|wanted| {
                let mut users = users.iter();
                users.any(|(name, user)| name == wanted && user.teams.contains_key(team))
            })
        };
        let teams = state.ledger.groups::<Team>()?;
        let teams = teams.iter().filter(|team| is_in(&team.name));
        Ok(teams
            .map(|team| show_team(&team.name, &team.settings, &team.totals, &users))
            .collect::<Vec<_>>())
    })
    .await
}

async fn add_members(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let name = asked_team(&mut fields)?;
        let joining = named_members(fields.shift_remove("member"))?;
        ensure!(!joining.is_empty(), "member is missing");
        nothing_left(&fields)?;
        put_in_team(state, &name, joining)?;
        one_team(state, &name)
    })
    .await
}

async fn remove_member(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let name = asked_team(&mut fields)?;
        let (id, mail) = (
            text(&mut fields, "user_id"),
            text(&mut fields, "user_email"),
        );
        let member = user_name(&id.or(mail).context("user_id is missing")?);
        nothing_left(&fields)?;
        let (missing, team) = (format!("{member} isn't in {name}"), name.clone());
        let leave = move |user: Option<User>| {
            let mut user = user.unwrap_or_default();
            user.teams.remove(&team).context(missing)?;
            Ok(user)
        };
        let config = state.config();
        state.ledger.save_user(&ACTOR, &config, &member, leave)?;
        one_team(state, &name)
    })
    .await
}

/// What a user is called here.
fn user_name(id: &str) -> String {
    id.to_ascii_lowercase()
        .replace(|letter: char| !people::fits_user(letter), "-")
}

fn change_person(user: &mut User, fields: &mut Fields) -> Result<()> {
    if let Some(role) = text(fields, "user_role") {
        user.role = match role.as_str() {
            "proxy_admin" => Role::Admin,
            "proxy_admin_viewer" => Role::Viewer,
            "internal_user" => Role::Member,
            _ => bail!("user_role can be proxy_admin, proxy_admin_viewer or internal_user"),
        };
    }
    if let Some(names) = models(fields)? {
        user.allowed_routes = names;
    }
    if let Some(teams) = list(fields, "teams")? {
        let had = std::mem::take(&mut user.teams);
        let role = |team: &String| had.get(team).copied().unwrap_or_default();
        user.teams = teams
            .into_iter()
            .map(|team| simple_name(&team))
            .map(|team| (team.clone(), role(&team)))
            .collect();
    }
    limit(&mut user.limits, fields)?;
    nothing_left(fields)
}

fn one_user(state: &Gateway, name: &str) -> Result<Value> {
    let mut users = state.ledger.groups::<User>()?.into_iter();
    let user = users.find(|user| user.name == name);
    let user = user.with_context(|| format!("no user is named {name}"))?;
    Ok(show_user(name, &user.settings, &user.totals))
}

/// The user that a request is about. Someone with an address goes by it, as after an import.
fn asked_user(fields: &mut Fields) -> Result<String> {
    let (mail, id) = (text(fields, "user_email"), text(fields, "user_id"));
    fields.shift_remove("user_alias");
    Ok(user_name(&mail.or(id).context("user_id is missing")?))
}

async fn new_user(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let id = fields.get("user_id").and_then(Value::as_str);
        let id = id.map(str::to_owned);
        let name = asked_user(&mut fields)?;
        ensure!(
            !state.ledger.has_group::<User>(&name)?,
            "there already is a user named {name}"
        );
        let with_key = fields.shift_remove("auto_create_key") != Some(Value::Bool(false));
        let alias = text(&mut fields, "key_alias");
        let mut user = User::default();
        starts_again(&mut fields)?;
        change_person(&mut user, &mut fields)?;
        // Without this, a key of someone in a team has to be in that team.
        user.personal_keys = !user.teams.is_empty();
        let config = state.config();
        state
            .ledger
            .save_user(&ACTOR, &config, &name, |_| Ok(user))?;
        if let Some(id) = id.filter(|id| *id != name) {
            state.ledger.know_as("user", &id, &name)?;
        }
        let mut shown = one_user(state, &name)?;
        if with_key {
            let app = App {
                allowed_routes: vec!["*".to_owned()],
                user: Some(name.clone()),
                no_budget: true,
                ..App::default()
            };
            let alias = alias.unwrap_or_else(|| {
                let end = uuid::Uuid::new_v4().simple().to_string();
                format!(
                    "{}-{}",
                    name.chars().take(40).collect::<String>(),
                    &end[..6]
                )
            });
            match new_key(state, &simple_name(&alias), &app, None) {
                Ok(mut made) => shown["key"] = made["key"].take(),
                Err(err) => {
                    // Or the next try would find a user without a key.
                    state.ledger.remove_group::<User>(&ACTOR, &name)?;
                    return Err(err);
                }
            }
        }
        Ok(shown)
    })
    .await
}

async fn change_user(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let name = asked_user(&mut fields)?;
        let missing = format!("no user is named {name}");
        let starts_again = starts_again(&mut fields)?;
        let config = state.config();
        let change = move |user: Option<User>| {
            let mut user = user.context(missing)?;
            change_person(&mut user, &mut fields)?;
            Ok(user)
        };
        state.ledger.save_user(&ACTOR, &config, &name, change)?;
        if starts_again {
            let scope = Scope::User(name.clone());
            state.ledger.reset_spending(&ACTOR, scope)?;
        }
        Ok(json!({"user_id":name,"data":one_user(state, &name)?}))
    })
    .await
}

async fn delete_users(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    work(state, &headers, move |state| {
        let mut fields = fields(state, &body)?;
        let names = list(&mut fields, "user_ids")?.context("user_ids is missing")?;
        let names: Vec<String> = names.iter().map(|name| user_name(name)).collect();
        for name in &names {
            one_user(state, name)?;
        }
        for name in &names {
            state.ledger.remove_group::<User>(&ACTOR, name)?;
            state.mcp.forget_owner(&format!("user:{name}"));
        }
        Ok(json!({"deleted_users":names}))
    })
    .await
}

async fn list_users(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    work(state, &headers, move |state| {
        let users = state.ledger.groups::<User>()?;
        let shown: Vec<_> = users
            .iter()
            .map(|user| show_user(&user.name, &user.settings, &user.totals))
            .collect();
        Ok(json!({"total":shown.len(),"users":shown}))
    })
    .await
}

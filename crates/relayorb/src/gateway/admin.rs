//! The dashboard and its API. A request needs the admin key as a bearer token, or the session
//! cookie of a signed-in user, who sees and does what their role allows.

use std::{collections::BTreeSet, sync::Arc};

use anyhow::{ensure, Context, Result};
use axum::{
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, patch, post, put},
    Extension, Json, Router,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    config::{self, App, Config},
    http::{database, sent_key, Gateway},
    ledger::{Ledger, RequestFilter, Scope, Totals, UsageFilter},
    people::{self, Actor, Group, Team, TeamRole, User, Whole},
    prices, sso,
};
use crate::store::now_ms;

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
    style-src 'self'; img-src data:; connect-src 'self'; base-uri 'none'; \
    form-action 'none'; frame-ancestors 'none'";
/// Browsers send a page's own headers across sites only after asking, which this server refuses.
const SAME_SITE_PROOF: &str = "x-relayorb-request";
const MAX_REQUESTS: u32 = 500;

/// One app or created key with its limits and spending.
#[derive(Serialize)]
pub struct AppSummary {
    pub app: String,
    /// `config` or `key`.
    pub source: &'static str,
    #[serde(flatten)]
    pub settings: App,
    #[serde(flatten)]
    pub totals: Totals,
    pub reserved_micros: i64,
    /// What the tightest of the key's own budgets has left. None if it has none.
    pub remaining_micros: Option<i64>,
    pub created_ms: Option<i64>,
    pub expires_ms: Option<i64>,
    pub revoked_ms: Option<i64>,
}

/// Every app and key that `actor` may see.
pub fn summaries(config: &Config, ledger: &Ledger, actor: &Actor) -> Result<Vec<AppSummary>> {
    let mut all: Vec<AppSummary> = Vec::new();
    let mut add = |app: String, source, mut settings: App| {
        settings.key_env = None;
        all.push(AppSummary {
            app,
            source,
            settings,
            totals: Totals::default(),
            reserved_micros: 0,
            remaining_micros: None,
            created_ms: None,
            expires_ms: None,
            revoked_ms: None,
        });
    };
    if actor.sees_everything() {
        for (name, app) in &config.apps {
            add(name.clone(), "config", app.clone());
        }
    }
    let keys = people::visible(actor, ledger.keys()?);
    let mut times = Vec::new();
    for key in keys {
        times.push((key.created_ms, key.expires_ms, key.revoked_ms));
        add(key.name, "key", key.settings);
    }
    let from_config = all.len() - times.len();
    for (summary, (created, expires, revoked)) in all[from_config..].iter_mut().zip(times) {
        summary.created_ms = Some(created);
        summary.expires_ms = expires;
        summary.revoked_ms = revoked;
    }
    let scopes = all.iter().map(|row| Scope::Key(row.app.clone())).collect();
    for (summary, totals) in all.iter_mut().zip(ledger.all_totals(scopes)?) {
        summary.remaining_micros = totals
            .budgets(&summary.settings.limits())
            .map(|(_, budget, spent)| {
                budget
                    .saturating_sub(spent)
                    .saturating_sub(totals.held_micros)
                    .max(0)
            })
            .min();
        summary.reserved_micros = totals.held_micros;
        summary.totals = totals;
    }
    Ok(all)
}

/// Creates a key after checking its limits against the config.
pub fn create_key(
    config: &Config,
    ledger: &Ledger,
    actor: &Actor,
    name: &str,
    app: &App,
    expires_ms: Option<i64>,
) -> Result<String> {
    ensure!(
        !config.apps.contains_key(name),
        "the config already has an app named {name}"
    );
    check_key(config, name, app)?;
    let (checked, owner) = (app.clone(), actor.clone());
    ledger.create_key(actor.name(), name, app, expires_ms, move |db| {
        people::check_grant(db, &owner, None, &checked)
    })
}

fn check_key(config: &Config, name: &str, app: &App) -> Result<()> {
    ensure!(
        app.key_env.is_none(),
        "key_env applies only to apps in the config"
    );
    config.validate_app(name, app)
}

pub fn update_key(
    config: &Config,
    ledger: &Ledger,
    actor: &Actor,
    name: &str,
    change: impl FnOnce(App) -> Result<App> + Send + 'static,
) -> Result<()> {
    let (config, actor_name, actor, key) = (
        config.clone(),
        actor.name().to_owned(),
        actor.clone(),
        name.to_owned(),
    );
    ledger.update_key(&actor_name, name, move |db, before| {
        ensure!(actor.manages_key(&before), "no active key is named {key}");
        let after = change(before.clone())?;
        check_key(&config, &key, &after)?;
        people::check_grant(db, &actor, Some(&before), &after)?;
        Ok(after)
    })
}

pub fn router(state: Arc<Gateway>) -> Router<Arc<Gateway>> {
    let api = Router::new()
        .route("/admin/api/me", get(me))
        .route("/admin/api/overview", get(overview))
        .route("/admin/api/requests", get(requests))
        .route("/admin/api/requests/{id}/reconcile", post(reconcile))
        .route("/admin/api/usage", get(usage))
        .route("/admin/api/keys", post(create))
        .route("/admin/api/keys/{name}", patch(update).delete(revoke))
        .route("/admin/api/keys/{name}/rotate", post(rotate))
        .route("/admin/api/teams", get(teams))
        .route("/admin/api/teams/{name}", put(put_team).delete(remove_team))
        .route(
            "/admin/api/teams/{name}/members/{user}",
            put(put_member).delete(remove_member),
        )
        .route("/admin/api/users", get(users))
        .route("/admin/api/users/{name}", put(put_user).delete(remove_user))
        .route("/admin/api/users/{name}/link", post(link))
        .route("/admin/api/limits", get(limits).put(put_limits))
        .route("/admin/api/audit", get(audit))
        .route_layer(middleware::from_fn_with_state(state, identify));
    Router::new()
        .route("/admin", get(page))
        .route("/admin/dashboard.css", get(style))
        .route("/admin/dashboard.js", get(script))
        .route("/admin/api/session", post(sign_in).delete(sign_out))
        .route("/admin/api/sign-in", get(ways_to_sign_in))
        .route("/admin/login", get(sso::login))
        .route("/admin/callback", get(sso::callback))
        .merge(api)
}

/// A part of the dashboard, which loads nothing from anywhere else.
fn part(kind: &'static str, content: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        content,
    )
        .into_response()
}

async fn page() -> Response {
    part(
        "text/html; charset=utf-8",
        include_str!("dashboard/index.html"),
    )
}

async fn style() -> Response {
    part(
        "text/css; charset=utf-8",
        include_str!("dashboard/style.css"),
    )
}

async fn script() -> Response {
    part(
        "text/javascript; charset=utf-8",
        include_str!("dashboard/app.js"),
    )
}

async fn identify(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    mut request: Request,
    next: Next,
) -> Response {
    let operator = state
        .admin_key
        .zip(sent_key(&headers))
        .is_some_and(|(expected, actual)| config::matches_key(&expected, &actual));
    let actor = if operator {
        Actor::Operator("admin key")
    } else {
        let user = match sso::cookie(&headers, sso::SESSION) {
            Some(secret) => {
                let ledger = state.ledger.clone();
                database(move || ledger.session(&secret)).await
            }
            None => Ok(None),
        };
        match user {
            Ok(Some((name, user))) => Actor::User(name, user),
            Ok(None) => {
                return failure(
                    StatusCode::UNAUTHORIZED,
                    "Sign in, or supply the admin key.",
                )
            }
            Err(_) => return unreadable(),
        }
    };
    // A cookie comes along with requests that another site makes, so changes need more than that.
    if !operator
        && !matches!(*request.method(), Method::GET | Method::HEAD)
        && !headers.contains_key(SAME_SITE_PROOF)
    {
        return failure(
            StatusCode::FORBIDDEN,
            "Send the x-relayorb-request header with changes.",
        );
    }
    request.extensions_mut().insert(actor);
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub fn failure(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":{"message":message}}))).into_response()
}

fn unreadable() -> Response {
    failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "RelayOrb could not read or update its ledger.",
    )
}

/// Runs a read. Its errors are the gateway's own, so clients get no details.
async fn read<T: Serialize + Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Response {
    match database(work).await {
        Ok(value) => Json(value).into_response(),
        Err(_) => unreadable(),
    }
}

/// Runs a change. Whoever makes it can act on what's wrong, so unlike reads this says.
async fn change<T: Serialize + Send + 'static>(
    status: StatusCode,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => (status, Json(value)).into_response(),
        Ok(Err(err)) => failure(StatusCode::BAD_REQUEST, &err.to_string()),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "The change failed."),
    }
}

fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body)
        .map_err(|err| Box::new(failure(StatusCode::BAD_REQUEST, &err.to_string())))
}

fn forbidden() -> Response {
    failure(StatusCode::FORBIDDEN, "Your role doesn't allow this.")
}

async fn ways_to_sign_in(State(state): State<Arc<Gateway>>) -> Response {
    Json(json!({
        "admin_key": state.admin_key.is_some(),
        "sso": state.config.sso.as_ref().map(|sso| &sso.name),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct Link {
    link: String,
}

/// Signs in with a link that an admin made.
async fn sign_in(State(state): State<Arc<Gateway>>, body: Bytes) -> Response {
    let Link { link } = match parse(&body) {
        Ok(link) => link,
        Err(refused) => return *refused,
    };
    let ledger = state.ledger.clone();
    let session = database(move || {
        ledger
            .use_link(&link)?
            .map(|user| ledger.start_session(&user, "link"))
            .transpose()
    })
    .await;
    match session {
        Ok(Some(secret)) => sso::with_session(
            Json(json!({})).into_response(),
            &secret,
            state.config.sso.as_ref(),
        ),
        Ok(None) => failure(
            StatusCode::UNAUTHORIZED,
            "This link was used or has expired. Ask an admin for a new one.",
        ),
        Err(_) => unreadable(),
    }
}

async fn sign_out(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if !headers.contains_key(SAME_SITE_PROOF) {
        return forbidden();
    }
    if let Some(secret) = sso::cookie(&headers, sso::SESSION) {
        let ledger = state.ledger.clone();
        if database(move || ledger.end_session(&secret)).await.is_err() {
            return unreadable();
        }
    }
    sso::without_session(Json(json!({})).into_response())
}

async fn me(Extension(actor): Extension<Actor>) -> Response {
    let (role, teams) = match &actor {
        Actor::Operator(_) => ("admin".into(), json!({})),
        Actor::User(_, user) => (json!(user.role), json!(user.teams)),
    };
    Json(json!({
        "name":actor.name(),
        "operator":matches!(actor, Actor::Operator(_)),
        "role":role,
        "teams":teams,
        "version":env!("CARGO_PKG_VERSION"),
    }))
    .into_response()
}

async fn overview(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    read(move || {
        let apps = summaries(&state.config, &state.ledger, &actor)?;
        let shown: BTreeSet<&str> = apps.iter().map(|app| app.app.as_str()).collect();
        let daily: Vec<_> = state
            .ledger
            .daily_spend(30)?
            .into_iter()
            .filter(|(_, app, _)| shown.contains(app.as_str()))
            .map(|(day, app, spent)| json!({"day":day,"app":app,"spent_micros":spent}))
            .collect();
        let prices = prices::overview(&state.config, &state.priced(), &state.ledger.price_state()?);
        let routes: Vec<_> = state
            .config
            .routes
            .iter()
            .map(|(name, route)| {
                json!({"name":name,"provider":route.provider,"model":route.model,
                    "cooling":state.cooldowns.active(name)})
            })
            .collect();
        let whole = if actor.sees_everything() {
            let (whole, totals) = state.ledger.whole()?;
            json!({"limits":whole.limits,"totals":totals})
        } else {
            Value::Null
        };
        Ok(json!({
            "version":env!("CARGO_PKG_VERSION"),
            "now_ms":now_ms(),
            "apps":apps,
            "daily":daily,
            "routes":routes,
            "prices":prices,
            "pools":state.config.pools,
            "whole":whole,
        }))
    })
    .await
}

async fn requests(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Query(mut filter): Query<RequestFilter>,
) -> Response {
    filter.limit = Some(filter.limit.unwrap_or(50).min(MAX_REQUESTS));
    read(move || state.ledger.requests(&actor, filter)).await
}

#[derive(Deserialize)]
struct RealCost {
    cost_micros: i64,
}

async fn reconcile(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let RealCost { cost_micros } = match parse(&body) {
        Ok(cost) => cost,
        Err(refused) => return *refused,
    };
    change(StatusCode::OK, move || {
        state.ledger.reconcile(actor.name(), &id, cost_micros)?;
        Ok(json!({"id":id}))
    })
    .await
}

async fn usage(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Query(filter): Query<UsageFilter>,
) -> Response {
    read(move || state.ledger.usage(&actor, filter)).await
}

#[derive(Deserialize)]
struct NewKey {
    name: String,
    expires_ms: Option<i64>,
    settings: App,
}

async fn create(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    body: Bytes,
) -> Response {
    let new: NewKey = match parse(&body) {
        Ok(new) => new,
        Err(refused) => return *refused,
    };
    if !actor.manages_key(&new.settings) {
        return forbidden();
    }
    change(StatusCode::CREATED, move || {
        ensure!(
            new.expires_ms.is_none_or(|expires| expires > now_ms()),
            "expires_ms is in the past"
        );
        let key = create_key(
            &state.config,
            &state.ledger,
            &actor,
            &new.name,
            &new.settings,
            new.expires_ms,
        )?;
        Ok(json!({"name":new.name,"key":key}))
    })
    .await
}

async fn update(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    // Fields that are left out stay as they are. Null clears one.
    let fields: serde_json::Map<String, Value> = match parse(&body) {
        Ok(fields) => fields,
        Err(refused) => return *refused,
    };
    change(StatusCode::OK, move || {
        update_key(&state.config, &state.ledger, &actor, &name, |app| {
            let mut settings = json!(app);
            for (field, value) in fields {
                settings[field] = value;
            }
            Ok(serde_json::from_value(settings)?)
        })?;
        Ok(json!({"name":name}))
    })
    .await
}

/// Refuses a key that the actor doesn't manage as if it didn't exist.
fn managed(ledger: &Ledger, actor: &Actor, name: &str) -> Result<App> {
    ledger
        .key(name)?
        .filter(|key| actor.manages_key(&key.settings))
        .map(|key| key.settings)
        .with_context(|| format!("no active key is named {name}"))
}

async fn rotate(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    change(StatusCode::OK, move || {
        let key = managed(&state.ledger, &actor, &name)?;
        // Whoever rotates a key gets to use it.
        ensure!(
            actor.is_admin() || key.user.as_ref().is_none_or(|user| actor.is(user)),
            "only an admin or its user can rotate this key; you can revoke it"
        );
        let key = state.ledger.rotate_key(actor.name(), &name)?;
        Ok(json!({"name":name,"key":key}))
    })
    .await
}

async fn revoke(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    change(StatusCode::OK, move || {
        managed(&state.ledger, &actor, &name)?;
        state.ledger.revoke_key(actor.name(), &name)?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn teams(State(state): State<Arc<Gateway>>, Extension(actor): Extension<Actor>) -> Response {
    read(move || {
        let users = state.ledger.groups::<User>()?;
        let teams: Vec<_> = state
            .ledger
            .groups::<Team>()?
            .into_iter()
            .filter(|team| actor.belongs_to(&team.name))
            .map(|team| {
                let members: Vec<_> = users
                    .iter()
                    .filter_map(|user| {
                        let role = user.settings.teams.get(&team.name)?;
                        Some(json!({"name":user.name,"role":role}))
                    })
                    .collect();
                json!({"team":team,"members":members})
            })
            .collect();
        Ok(teams)
    })
    .await
}

/// Changes a whole group. Only admins may.
async fn put_group<G: Group>(
    state: Arc<Gateway>,
    actor: Actor,
    name: String,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let settings: G = match parse(&body) {
        Ok(settings) => settings,
        Err(refused) => return *refused,
    };
    change(StatusCode::OK, move || {
        state
            .ledger
            .save_group(actor.name(), &state.config, &name, |_| Ok(settings))?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn put_team(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_group::<Team>(state, actor, name, body).await
}

async fn put_limits(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    body: Bytes,
) -> Response {
    put_group::<Whole>(state, actor, String::new(), body).await
}

async fn remove<G: Group>(state: Arc<Gateway>, actor: Actor, name: String) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    change(StatusCode::OK, move || {
        state.ledger.remove_group::<G>(actor.name(), &name)?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn remove_team(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove::<Team>(state, actor, name).await
}

async fn remove_user(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove::<User>(state, actor, name).await
}

#[derive(Deserialize)]
struct Membership {
    role: TeamRole,
}

/// Adds someone to a team, or changes their role in it. The team's leads may do this.
async fn put_member(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path((team, name)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let Membership { role } = match parse(&body) {
        Ok(membership) => membership,
        Err(refused) => return *refused,
    };
    member(state, actor, team, name, Some(role)).await
}

async fn remove_member(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path((team, name)): Path<(String, String)>,
) -> Response {
    member(state, actor, team, name, None).await
}

async fn member(
    state: Arc<Gateway>,
    actor: Actor,
    team: String,
    name: String,
    role: Option<TeamRole>,
) -> Response {
    if !actor.leads(&team) {
        return forbidden();
    }
    change(StatusCode::OK, move || {
        let changed = name.clone();
        state
            .ledger
            .save_user(actor.name(), &state.config, &name, move |user| {
                let mut user = user.with_context(|| {
                    format!("no user is named {changed}; an admin can add them")
                })?;
                match role {
                    Some(role) => user.teams.insert(team, role),
                    None => user.teams.remove(&team),
                };
                Ok(user)
            })?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn users(State(state): State<Arc<Gateway>>, Extension(actor): Extension<Actor>) -> Response {
    read(move || {
        let mut users = state.ledger.groups::<User>()?;
        users.retain(|user| actor.sees_everything() || actor.is(&user.name));
        Ok(users)
    })
    .await
}

async fn put_user(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let user: User = match parse(&body) {
        Ok(user) => user,
        Err(refused) => return *refused,
    };
    change(StatusCode::OK, move || {
        state
            .ledger
            .save_user(actor.name(), &state.config, &name, |_| Ok(user))?;
        Ok(json!({"name":name}))
    })
    .await
}

/// Makes a link that signs a user in once, for gateways without single sign-on.
async fn link(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    change(StatusCode::CREATED, move || {
        let secret = state.ledger.sign_in_link(actor.name(), &name)?;
        Ok(json!({"name":name,"path":link_path(&secret)}))
    })
    .await
}

/// Browsers keep what follows the # to themselves, so the secret stays out of logs.
pub fn link_path(secret: &str) -> String {
    format!("/admin#link={secret}")
}

async fn limits(State(state): State<Arc<Gateway>>, Extension(actor): Extension<Actor>) -> Response {
    if !actor.sees_everything() {
        return forbidden();
    }
    read(move || {
        let (whole, totals) = state.ledger.whole()?;
        Ok(json!({"limits":whole.limits,"totals":totals}))
    })
    .await
}

#[derive(Deserialize)]
struct AuditFilter {
    before_ms: Option<i64>,
    limit: Option<u32>,
}

async fn audit(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Query(filter): Query<AuditFilter>,
) -> Response {
    if !actor.sees_everything() {
        return forbidden();
    }
    let limit = filter.limit.unwrap_or(50).min(MAX_REQUESTS);
    read(move || state.ledger.audit(filter.before_ms, limit)).await
}

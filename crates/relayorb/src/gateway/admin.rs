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
    admin_limits, admin_setup,
    config::{self, App, Config},
    http::{database, sent_key, sent_token, Gateway},
    keys::KeyRecord,
    ledger::{by_pool, By, Format, Ledger, RequestFilter, Scope, Totals, UsageFilter},
    observe::kept,
    people::{self, Actor, AuditRow, Group, Role, Team, TeamRole, User, Whole},
    prompts, saml, sso,
};
use crate::store::now_ms;

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
    style-src 'self'; img-src data: blob:; media-src blob:; connect-src 'self'; base-uri 'none'; \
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
    chosen: Option<String>,
) -> Result<String> {
    ensure!(
        !config.apps.contains_key(name),
        "the config already has an app named {name}"
    );
    check_key(config, name, None, app)?;
    let (checked, owner) = (app.clone(), actor.clone());
    ledger.create_key(actor, name, app, expires_ms, chosen, move |db| {
        people::check_grant(db, &owner, None, &checked)
    })
}

/// Checks a key. Routes that it had before may have left the config since.
fn check_key(config: &Config, name: &str, before: Option<&App>, app: &App) -> Result<()> {
    ensure!(
        app.key_env.is_none(),
        "key_env applies only to apps in the config"
    );
    let known = before.map_or(&[][..], |before| &before.allowed_routes);
    people::check_routes(&app.allowed_routes, known, config)?;
    config.check_tools(
        app.allowed_mcp.as_deref(),
        before.and_then(|before| before.allowed_mcp.as_deref()),
    )?;
    config.check_agents(
        app.allowed_agents.as_deref(),
        before.and_then(|before| before.allowed_agents.as_deref()),
    )?;
    config.check_guardrails(
        &app.guardrails,
        before.map_or(&[][..], |before| &before.guardrails),
    )?;
    config.check_per_model(
        &app.per_model,
        before.map_or(&Default::default(), |before| &before.per_model),
    )?;
    let mut rest = app.clone();
    rest.guardrails = Vec::new();
    rest.per_model.clear();
    rest.allowed_mcp = None;
    rest.allowed_agents = None;
    if !rest.allowed_routes.is_empty() {
        rest.allowed_routes = vec!["*".to_owned()];
    }
    config.validate_app(name, &rest)
}

pub fn update_key(
    config: &Config,
    ledger: &Ledger,
    actor: &Actor,
    name: &str,
    sets_budget: bool,
    change: impl FnOnce(App) -> Result<App> + Send + 'static,
) -> Result<()> {
    let (config, owner, key) = (config.clone(), actor.clone(), name.to_owned());
    ledger.update_key(actor, name, sets_budget, move |db, before| {
        ensure!(owner.manages_key(&before), "no active key is named {key}");
        let after = change(before.clone())?;
        check_key(&config, &key, Some(&before), &after)?;
        people::check_grant(db, &owner, Some(&before), &after)?;
        Ok(after)
    })
}

pub fn router(state: Arc<Gateway>) -> Router<Arc<Gateway>> {
    let api = Router::new()
        .route("/admin/api/me", get(me))
        .route("/admin/api/overview", get(overview))
        .route("/admin/api/requests", get(requests))
        .route("/admin/api/performance", get(performance))
        .route("/admin/api/requests/{id}/reconcile", post(reconcile))
        .route("/admin/api/requests/{id}/content", get(request_content))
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
        .merge(admin_setup::router())
        .merge(super::a2a::admin::router())
        .merge(prompts::router())
        .merge(admin_limits::router())
        .route_layer(middleware::from_fn_with_state(state, identify));
    Router::new()
        .route("/admin", get(page))
        .route("/admin/dashboard.css", get(style))
        .route("/admin/dashboard.js", get(script))
        .route("/admin/api/session", post(sign_in).delete(sign_out))
        .route("/admin/api/sign-in", get(ways_to_sign_in))
        .route("/admin/login", get(sso::login))
        .route("/admin/callback", get(sso::callback))
        .route(saml::PATH, get(saml::metadata).post(saml::callback))
        .merge(api)
}

/// A part of the dashboard, which loads nothing from anywhere else.
pub fn part(kind: &'static str, content: &'static str) -> Response {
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
    let operator = match state.admin_key.zip(sent_key(&headers)) {
        Some((expected, actual)) if config::matches_key(&expected, &actual) => true,
        Some((expected, actual)) => {
            let ledger = state.ledger.clone();
            match database(move || ledger.is_admin_session(&actual, &expected)).await {
                Ok(known) => known,
                Err(_) => return unreadable(),
            }
        }
        None => false,
    };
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
pub async fn read<T: Serialize + Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Response {
    match database(work).await {
        Ok(value) => Json(value).into_response(),
        Err(_) => unreadable(),
    }
}

/// Runs a change. Whoever makes it can act on what's wrong, so unlike reads this says.
pub async fn change<T: Serialize + Send + 'static>(
    status: StatusCode,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => (status, Json(value)).into_response(),
        Ok(Err(err)) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "The change failed."),
    }
}

pub fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body)
        .map_err(|err| Box::new(failure(StatusCode::BAD_REQUEST, &err.to_string())))
}

pub fn forbidden() -> Response {
    failure(StatusCode::FORBIDDEN, "Your role doesn't allow this.")
}

async fn ways_to_sign_in(State(state): State<Arc<Gateway>>) -> Response {
    Json(json!({
        "admin_key": state.admin_key.is_some(),
        "sso": state.file.sso.as_ref().map(|sso| &sso.name),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct Link {
    link: String,
}

/// Signs in with a link that an admin made.
async fn sign_in(State(state): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    let Link { link } = match parse(&body) {
        Ok(link) => link,
        Err(refused) => return *refused,
    };
    if let Some(admin_key) = state.admin_key {
        let (ledger, link) = (state.ledger.clone(), link.clone());
        match database(move || ledger.sign_in_as_admin(&link, &admin_key)).await {
            // The page keeps this as it would the admin key itself. A cookie would go to every
            // other server on this machine.
            Ok(Some(secret)) => {
                let mut response = Json(json!({"key":secret})).into_response();
                let no_store = HeaderValue::from_static("no-store");
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, no_store);
                return response;
            }
            Ok(None) => {}
            Err(_) => return unreadable(),
        }
    } else {
        let (ledger, link) = (state.ledger.clone(), link.clone());
        if matches!(
            database(move || ledger.is_admin_link(&link)).await,
            Ok(true)
        ) {
            return failure(
                StatusCode::UNAUTHORIZED,
                "This gateway has no admin key. Set admin_key_env in its config, and start it again.",
            );
        }
    }
    let ledger = state.ledger.clone();
    let session = database(move || ledger.sign_in_with_link(&link)).await;
    match session {
        Ok(Some(secret)) => sso::with_session(
            Json(json!({})).into_response(),
            &secret,
            sso::is_secure(&headers, state.file.sso.as_ref()),
        ),
        Ok(None) => failure(
            StatusCode::UNAUTHORIZED,
            "This link was used or has expired. Ask an admin for a new one, or run `relayorb dashboard` where the gateway runs.",
        ),
        Err(_) => unreadable(),
    }
}

async fn sign_out(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if !headers.contains_key(SAME_SITE_PROOF) {
        return forbidden();
    }
    let sent = [
        sso::cookie(&headers, sso::SESSION),
        sent_token(&headers).map(str::to_owned),
    ];
    for secret in sent.into_iter().flatten() {
        let ledger = state.ledger.clone();
        if database(move || ledger.end_session(&secret)).await.is_err() {
            return unreadable();
        }
    }
    sso::without_session(Json(json!({})).into_response())
}

async fn me(Extension(actor): Extension<Actor>) -> Response {
    let mut needs_team = false;
    // Without the teams that they manage from above.
    let mut member_of = Vec::new();
    let (role, teams, organizations) = match &actor {
        Actor::Operator(_) => ("admin".into(), json!({}), json!([])),
        Actor::User(_, user) => {
            needs_team = !actor.is_admin() && !user.teams.is_empty() && !user.personal_keys;
            let mut teams = user.teams.clone();
            member_of.extend(teams.keys().cloned());
            // They can do there what a lead can.
            teams.extend(user.runs.iter().map(|team| (team.clone(), TeamRole::Lead)));
            (json!(user.role), json!(teams), json!(user.organizations))
        }
    };
    Json(json!({
        "name":actor.name(),
        "operator":matches!(actor, Actor::Operator(_)),
        "role":role,
        "teams":teams,
        "member_of":member_of,
        "organizations":organizations,
        "needs_team":needs_team,
        "version":env!("CARGO_PKG_VERSION"),
    }))
    .into_response()
}

async fn overview(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    read(move || {
        let apps = summaries(&state.config(), &state.ledger, &actor)?;
        let shown: BTreeSet<&str> = apps.iter().map(|app| app.app.as_str()).collect();
        let daily: Vec<_> = state
            .ledger
            .daily_spend(30)?
            .into_iter()
            .filter(|(_, app, _)| shown.contains(app.as_str()))
            .map(|(day, app, spent)| json!({"day":day,"app":app,"spent_micros":spent}))
            .collect();
        let mut shown = admin_setup::models(&state, &actor)?;
        let whole = if actor.sees_everything() {
            let (whole, totals) = state.ledger.whole()?;
            let mut shown = json!(whole);
            shown["totals"] = json!(totals);
            shown
        } else {
            Value::Null
        };
        shown["version"] = env!("CARGO_PKG_VERSION").into();
        shown["now_ms"] = now_ms().into();
        shown["apps"] = json!(apps);
        shown["daily"] = json!(daily);
        shown["whole"] = whole;
        Ok(shown)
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
struct Lately {
    hours: Option<u32>,
}

async fn performance(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Query(Lately { hours }): Query<Lately>,
) -> Response {
    read(move || state.ledger.performance(&actor, hours.unwrap_or(24))).await
}

/// The prompt and answer of a request, for those who may see the request.
async fn request_content(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let logging = state.file.logging.as_ref();
    let keeps = logging.is_some_and(|logging| logging.keep_content_days.is_some());
    let found = database(move || {
        let mut found = kept::read(&state.ledger, &actor, id)?;
        if let Some(content) = &mut found {
            content["keeps"] = json!(keeps);
        }
        Ok(found)
    });
    match found.await {
        Ok(Some(content)) => Json(content).into_response(),
        Ok(None) => failure(StatusCode::NOT_FOUND, "There is no such request."),
        Err(_) => unreadable(),
    }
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
        state.ledger.reconcile(&actor, &id, cost_micros)?;
        Ok(json!({"id":id}))
    })
    .await
}

async fn usage(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Query(filter): Query<UsageFilter>,
) -> Response {
    let as_csv = filter.format == Some(Format::Csv);
    let is_pooled = matches!(filter.by, Some(By::Pool));
    let config = state.config();
    let found = database(move || state.ledger.usage(&actor, filter)).await;
    let rows = match found.map(|rows| match is_pooled {
        true => by_pool(rows, &config),
        false => rows,
    }) {
        Ok(rows) => rows,
        Err(_) => return unreadable(),
    };
    if as_csv {
        return admin_limits::csv(&rows);
    }
    Json(rows).into_response()
}

#[derive(Deserialize)]
struct NewKey {
    name: String,
    expires_ms: Option<i64>,
    settings: App,
    /// The key itself, for one that clients already have. Usually RelayOrb makes it.
    key: Option<String>,
}

async fn create(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    body: Bytes,
) -> Response {
    let sent = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    if sent["settings"].is_object() && sent["settings"]["allowed_routes"].is_null() {
        return failure(
            StatusCode::BAD_REQUEST,
            r#"settings.allowed_routes is missing. Name the models of this key, or send ["*"] for all"#,
        );
    }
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
            &state.config(),
            &state.ledger,
            &actor,
            &new.name,
            &new.settings,
            new.expires_ms,
            chosen(&state, new.key)?,
        )?;
        Ok(json!({"name":new.name,"key":key}))
    })
    .await
}

/// Refuses a chosen key that already belongs to an app in the config file, or to the admin.
fn chosen(state: &Gateway, key: Option<String>) -> Result<Option<String>> {
    if let Some(key) = &key {
        let digest = config::digest(key);
        let directory = state.file.scim.as_ref().and_then(|scim| scim.key().ok());
        ensure!(
            !state.has_fixed_key(&digest) && directory != Some(digest),
            "this key was already used; choose another"
        );
    }
    Ok(key)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Rotation {
    key: Option<String>,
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
        let sets_budget = fields.keys().any(|field| field.ends_with("budget_micros"));
        let config = state.config();
        update_key(&config, &state.ledger, &actor, &name, sets_budget, |app| {
            let mut settings = json!(app);
            for (field, value) in fields {
                // It then has the value of a key that never had the field.
                if let Some(all) = settings.as_object_mut().filter(|_| value.is_null()) {
                    all.shift_remove(&field);
                } else {
                    settings[field] = value;
                }
            }
            Ok(serde_json::from_value(settings)?)
        })?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn rotate(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    let asked: Rotation = match body.is_empty() {
        true => Rotation::default(),
        false => match parse(&body) {
            Ok(asked) => asked,
            Err(refused) => return *refused,
        },
    };
    change(StatusCode::OK, move || {
        let chosen = chosen(&state, asked.key)?;
        let key = state.ledger.rotate_key(&actor, &name, chosen)?;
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
        state.ledger.revoke_key(&actor, &name)?;
        state.mcp.forget_owner(&format!("key:{name}"));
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
pub async fn put_group<G: Group>(
    state: Arc<Gateway>,
    actor: Actor,
    name: String,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    save_group::<G>(state, actor, name, body).await
}

/// The same for those who may change some of them, which the ledger checks.
async fn save_group<G: Group>(
    state: Arc<Gateway>,
    actor: Actor,
    name: String,
    body: Bytes,
) -> Response {
    let settings: G = match parse(&body) {
        Ok(settings) => settings,
        Err(refused) => return *refused,
    };
    change(StatusCode::OK, move || {
        state
            .ledger
            .save_group(&actor, &state.config(), &name, |_| Ok(settings))?;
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
    // Someone who runs an organization can make teams in it.
    let runs_one = matches!(&actor, Actor::User(_, user)
        if user.role == Role::Member && !user.organizations.is_empty());
    match runs_one {
        true => save_group::<Team>(state, actor, name, body).await,
        false => put_group::<Team>(state, actor, name, body).await,
    }
}

async fn put_limits(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    body: Bytes,
) -> Response {
    put_group::<Whole>(state, actor, String::new(), body).await
}

pub async fn remove<G: Group>(state: Arc<Gateway>, actor: Actor, name: String) -> Response {
    if !(actor.is_admin() || G::KIND == Team::KIND && actor.runs_team(&name)) {
        return forbidden();
    }
    change(StatusCode::OK, move || {
        state.ledger.remove_group::<G>(&actor, &name)?;
        if G::KIND == User::KIND {
            state.mcp.forget_owner(&format!("user:{name}"));
        }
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
    // Someone who runs the team's organization can also bring people in.
    let brings = role.is_some() && !actor.is_admin() && actor.runs_team(&team);
    change(StatusCode::OK, move || {
        // The directory may know them by an earlier address.
        let name = match role.is_some() && !state.ledger.has_group::<User>(&name)? {
            true => {
                let ledger = &state.ledger;
                ledger.read(move |db| Ok(super::scim::who(db, &name)?.0))?
            }
            false => name,
        };
        let changed = name.clone();
        if brings && !state.ledger.has_group::<User>(&name)? {
            state.ledger.bring_in(&actor, &state.config(), &name)?;
        }
        state
            .ledger
            .save_user(&actor, &state.config(), &name, move |user| {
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
    // `was` holds the settings that the change started from, so that it can't undo another one.
    let mut sent: Value = match parse(&body) {
        Ok(sent) => sent,
        Err(refused) => return *refused,
    };
    let was = sent.as_object_mut().and_then(|sent| sent.remove("was"));
    if sent["teams"].is_array() {
        let message = r#"teams needs a role for each team, such as {"research":"member"}"#;
        return failure(StatusCode::BAD_REQUEST, message);
    }
    let settings = |value: Value| serde_json::from_value::<User>(value);
    let (user, was) = match (settings(sent), was.map(settings).transpose()) {
        (Ok(user), Ok(was)) => (user, was),
        (Err(err), _) | (_, Err(err)) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    change(StatusCode::OK, move || {
        state
            .ledger
            .save_user(&actor, &state.config(), &name, move |now| {
                ensure!(
                    was.is_none() || was == now,
                    "someone else changed this user meanwhile; open it again"
                );
                Ok(user)
            })?;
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
        let secret = state.ledger.sign_in_link(&actor, &name)?;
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
        let mut shown = json!(whole);
        shown["totals"] = json!(totals);
        Ok(shown)
    })
    .await
}

#[derive(Deserialize)]
struct AuditFilter {
    before_ms: Option<i64>,
    /// Words in who did it, what they did or to what.
    search: Option<String>,
    limit: Option<u32>,
}

async fn audit(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Query(filter): Query<AuditFilter>,
) -> Response {
    let limit = filter.limit.unwrap_or(50).min(MAX_REQUESTS);
    if actor.sees_everything() {
        return read(move || state.ledger.audit(filter.before_ms, filter.search, limit)).await;
    }
    let Some(own) = actor.organizations().cloned() else {
        return forbidden();
    };
    // Whoever runs an organization sees what happened to it, its teams and their keys.
    let AuditFilter {
        mut before_ms,
        search,
        ..
    } = filter;
    read(move || {
        let keys = state.ledger.keys()?;
        let of_team = |key: &&KeyRecord| {
            let team = key.settings.team.as_ref();
            team.is_some_and(|team| actor.runs_team(team))
        };
        let keys: BTreeSet<String> = keys
            .iter()
            .filter(of_team)
            .map(|key| key.name.clone())
            .collect();
        let concerns = |row: &AuditRow| match row.action.split('.').next() {
            Some("key") => keys.contains(&row.target),
            Some("team") => actor.runs_team(&row.target),
            Some("organization") => own.contains(&row.target),
            _ => false,
        };
        let mut found = Vec::new();
        loop {
            let rows = state
                .ledger
                .audit(before_ms, search.clone(), MAX_REQUESTS)?;
            let is_last = rows.len() < MAX_REQUESTS as usize;
            before_ms = rows.last().map(|row| row.at_ms);
            found.extend(rows.into_iter().filter(concerns));
            if is_last || found.len() >= limit as usize {
                found.truncate(limit as usize);
                return Ok(found);
            }
        }
    })
    .await
}

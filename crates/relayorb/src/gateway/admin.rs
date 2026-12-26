//! The dashboard and its API. Every API call needs the admin key as a bearer token.

use std::sync::Arc;

use anyhow::Result;
use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    config::{self, App, Config},
    http::{database, sent_key, Gateway},
    ledger::{Ledger, Totals},
    prices,
};
use crate::store::now_ms;

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; \
    style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

/// One app or created key with its limits and spending.
#[derive(Serialize)]
pub struct AppSummary {
    pub app: String,
    /// `config` or `key`.
    pub source: &'static str,
    pub allowed_routes: Vec<String>,
    pub requests_per_minute: u32,
    pub budget_micros: Option<i64>,
    pub daily_budget_micros: Option<i64>,
    pub monthly_budget_micros: Option<i64>,
    pub cache_ttl_seconds: u32,
    pub spent_micros: i64,
    pub spent_today_micros: i64,
    pub spent_this_month_micros: i64,
    pub reserved_micros: i64,
    /// What the tightest budget has left.
    pub remaining_micros: i64,
    pub created_ms: Option<i64>,
    pub expires_ms: Option<i64>,
    pub revoked_ms: Option<i64>,
}

impl AppSummary {
    fn new(ledger: &Ledger, app: String, source: &'static str, settings: App) -> Result<Self> {
        let totals: Totals = ledger.totals(&app)?;
        let remaining = totals
            .budgets(&settings.limits())
            .map(|(_, budget, spent)| {
                budget
                    .saturating_sub(spent)
                    .saturating_sub(totals.held_micros)
            })
            .min()
            .unwrap_or(0)
            .max(0);
        Ok(Self {
            app,
            source,
            allowed_routes: settings.allowed_routes,
            requests_per_minute: settings.requests_per_minute,
            budget_micros: settings.budget_micros,
            daily_budget_micros: settings.daily_budget_micros,
            monthly_budget_micros: settings.monthly_budget_micros,
            cache_ttl_seconds: settings.cache_ttl_seconds,
            spent_micros: totals.spent_micros,
            spent_today_micros: totals.spent_today_micros,
            spent_this_month_micros: totals.spent_this_month_micros,
            reserved_micros: totals.held_micros,
            remaining_micros: remaining,
            created_ms: None,
            expires_ms: None,
            revoked_ms: None,
        })
    }
}

pub fn summaries(config: &Config, ledger: &Ledger) -> Result<Vec<AppSummary>> {
    let mut all = Vec::new();
    for (name, app) in &config.apps {
        all.push(AppSummary::new(
            ledger,
            name.clone(),
            "config",
            app.clone(),
        )?);
    }
    for key in ledger.keys()? {
        let summary = AppSummary::new(ledger, key.name, "key", key.settings)?;
        all.push(AppSummary {
            created_ms: Some(key.created_ms),
            expires_ms: key.expires_ms,
            revoked_ms: key.revoked_ms,
            ..summary
        });
    }
    Ok(all)
}

/// Creates a key after checking its limits against the config.
pub fn create_key(
    config: &Config,
    ledger: &Ledger,
    name: &str,
    app: &App,
    expires_ms: Option<i64>,
) -> Result<String> {
    anyhow::ensure!(
        !config.apps.contains_key(name),
        "the config already has an app named {name}"
    );
    anyhow::ensure!(
        app.key_env.is_none(),
        "key_env applies only to apps in the config"
    );
    config.validate_app(name, app)?;
    ledger.create_key(name, app, expires_ms)
}

pub fn router(state: Arc<Gateway>) -> Router<Arc<Gateway>> {
    let api = Router::new()
        .route("/admin/api/overview", get(overview))
        .route("/admin/api/requests", get(requests))
        .route("/admin/api/keys", post(create))
        .route("/admin/api/keys/{name}", patch(update).delete(revoke))
        .route_layer(middleware::from_fn_with_state(state, require_admin));
    Router::new().route("/admin", get(page)).merge(api)
}

async fn page() -> Response {
    (
        [
            (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(include_str!("dashboard.html")),
    )
        .into_response()
}

async fn require_admin(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    let allowed = state
        .admin_key
        .zip(sent_key(&headers))
        .is_some_and(|(expected, actual)| config::matches_key(&expected, &actual));
    if !allowed {
        return failure(StatusCode::UNAUTHORIZED, "Supply the admin key.");
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn failure(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":{"message":message}}))).into_response()
}

fn respond<T: Serialize>(status: StatusCode, result: Result<T>) -> Response {
    match result {
        Ok(value) => (status, Json(value)).into_response(),
        Err(_) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "RelayOrb could not read or update its ledger.",
        ),
    }
}

async fn overview(State(state): State<Arc<Gateway>>) -> Response {
    let reader = state.clone();
    let result = database(move || {
        let apps = summaries(&reader.config, &reader.ledger)?;
        let daily: Vec<_> = reader
            .ledger
            .daily_spend(30)?
            .into_iter()
            .map(|(day, app, spent)| json!({"day":day,"app":app,"spent_micros":spent}))
            .collect();
        let prices = prices::overview(
            &reader.config,
            &reader.priced(),
            &reader.ledger.price_state()?,
        );
        let routes: Vec<_> = reader
            .config
            .routes
            .iter()
            .map(|(name, route)| {
                json!({"name":name,"provider":route.provider,"model":route.model,
                    "cooling":reader.cooldowns.active(name)})
            })
            .collect();
        Ok(json!({
            "version":env!("CARGO_PKG_VERSION"),
            "now_ms":now_ms(),
            "apps":apps,
            "daily":daily,
            "routes":routes,
            "prices":prices,
            "pools":reader.config.pools,
        }))
    })
    .await;
    respond(StatusCode::OK, result)
}

#[derive(Deserialize)]
struct RequestFilter {
    app: Option<String>,
    limit: Option<u32>,
}

async fn requests(
    State(state): State<Arc<Gateway>>,
    Query(filter): Query<RequestFilter>,
) -> Response {
    let ledger = state.ledger.clone();
    let limit = filter.limit.unwrap_or(50).min(500);
    let app = filter.app.filter(|app| !app.is_empty());
    let result = database(move || ledger.report(app.as_deref(), limit)).await;
    respond(StatusCode::OK, result)
}

#[derive(Deserialize)]
struct NewKey {
    name: String,
    expires_ms: Option<i64>,
    settings: App,
}

async fn create(State(state): State<Arc<Gateway>>, body: axum::body::Bytes) -> Response {
    let new: NewKey = match serde_json::from_slice(&body) {
        Ok(new) => new,
        Err(err) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    if new.expires_ms.is_some_and(|expires| expires <= now_ms()) {
        return failure(StatusCode::BAD_REQUEST, "expires_ms is in the past");
    }
    let result = tokio::task::spawn_blocking(move || {
        create_key(
            &state.config,
            &state.ledger,
            &new.name,
            &new.settings,
            new.expires_ms,
        )
        .map(|key| json!({"name":new.name,"key":key}))
    })
    .await;
    changed(StatusCode::CREATED, result)
}

async fn update(
    State(state): State<Arc<Gateway>>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let settings: App = match serde_json::from_slice(&body) {
        Ok(settings) => settings,
        Err(err) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let result = tokio::task::spawn_blocking(move || {
        update_key(&state.config, &state.ledger, &name, &settings).map(|()| json!({"name":name}))
    })
    .await;
    changed(StatusCode::OK, result)
}

pub fn update_key(config: &Config, ledger: &Ledger, name: &str, app: &App) -> Result<()> {
    anyhow::ensure!(
        app.key_env.is_none(),
        "key_env applies only to apps in the config"
    );
    config.validate_app(name, app)?;
    ledger.update_key(name, app)
}

async fn revoke(State(state): State<Arc<Gateway>>, Path(name): Path<String>) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        state
            .ledger
            .revoke_key(&name)
            .map(|()| json!({"name":name}))
    })
    .await;
    changed(StatusCode::OK, result)
}

/// The admin can act on validation messages, so unlike other errors these are returned.
fn changed(
    status: StatusCode,
    result: Result<Result<serde_json::Value>, tokio::task::JoinError>,
) -> Response {
    match result {
        Ok(Ok(value)) => (status, Json(value)).into_response(),
        Ok(Err(err)) => failure(StatusCode::BAD_REQUEST, &err.to_string()),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "The change failed."),
    }
}

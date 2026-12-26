//! The part of the dashboard's API that changes the gateway's own setup: routes, pools and where
//! logs go.

use std::{collections::BTreeSet, sync::Arc};

use anyhow::Result;
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Extension, Json, Router,
};
use serde_json::{json, Value};

use super::{
    admin::{change, failure, forbidden, read},
    config::{self, Pool, RouteSettings},
    http::Gateway,
    live, observe,
    people::Actor,
    prices,
};

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/admin/api/providers", get(providers))
        .route(
            "/admin/api/routes/{name}",
            put(put_route).delete(remove_route),
        )
        .route("/admin/api/pools/{name}", put(put_pool).delete(remove_pool))
        .route("/admin/api/settings", get(settings))
        .route("/admin/api/logging/test", post(test_logging))
}

/// The routes, pools and prices that apply now.
pub fn models(state: &Gateway, actor: &Actor) -> Result<Value> {
    let live = state.live();
    let (config, managed) = (&live.config, &live.managed);
    let mut prices = prices::overview(config, &live.priced, &state.ledger.price_state()?);
    // One pattern can stand for hundreds of models, which the page shows as one line.
    let from_pattern: BTreeSet<&String> = live.patterns.values().flatten().collect();
    if let Some(routes) = prices["routes"].as_object_mut() {
        routes.retain(|name, _| !from_pattern.contains(name));
    }
    let shown = |name: &String, route: &RouteSettings| {
        let own = !state.file.routes.contains_key(name) && managed.routes.contains_key(name);
        json!({
            "name": name,
            "provider": route.provider,
            "model": route.model,
            "fallbacks": route.fallbacks,
            "cooling": state.cooldowns.active(name),
            "managed": own,
            "stands_for": live.patterns.get(name).map(Vec::len),
            "models": live.patterns.get(name),
            "settings": (own && actor.is_admin()).then_some(route),
        })
    };
    let patterns = live.patterns.keys().filter_map(|name| {
        let file = state.file.routes.get(name);
        Some(shown(name, file.or_else(|| managed.routes.get(name))?))
    });
    let single = config
        .routes
        .iter()
        .filter(|(name, _)| !from_pattern.contains(name));
    let routes: Vec<Value> = patterns
        .chain(single.map(|(name, route)| shown(name, route)))
        .collect();
    let own_pools: Vec<&String> = managed
        .pools
        .keys()
        .filter(|name| !state.file.pools.contains_key(*name))
        .collect();
    let warnings: &[String] = if actor.sees_everything() {
        &live.warnings
    } else {
        &[]
    };
    Ok(json!({
        "routes": routes,
        "prices": prices,
        "pools": config.pools,
        "managed_pools": own_pools,
        "warnings": warnings,
    }))
}

async fn providers(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    read(move || live::providers(&state.ledger, &state.file)).await
}

/// Adds or changes a route or pool, which works from the next request on.
async fn put_addition<T: live::Addition>(
    state: Arc<Gateway>,
    actor: Actor,
    name: String,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    // The reason can't hold a secret, because these settings only name variables.
    let settings: T = match serde_json::from_slice(&body) {
        Ok(settings) => settings,
        Err(err) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    change(StatusCode::OK, move || {
        live::save(&state.ledger, &actor, &state.file, &name, settings)?;
        state.reload()?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn remove_addition(
    state: Arc<Gateway>,
    actor: Actor,
    kind: &'static str,
    name: String,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    change(StatusCode::OK, move || {
        live::remove(&state.ledger, &actor, kind, &name)?;
        state.reload()?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn put_route(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_addition::<RouteSettings>(state, actor, name, body).await
}

async fn remove_route(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, "route", name).await
}

async fn put_pool(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_addition::<Pool>(state, actor, name, body).await
}

async fn remove_pool(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, "pool", name).await
}

/// How the gateway itself is set up.
async fn settings(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if !actor.sees_everything() {
        return forbidden();
    }
    let logging = state.file.logging.as_ref();
    let mut sinks = Vec::new();
    if logging.is_some_and(|logging| logging.prometheus.is_some()) {
        sinks.push(json!({"name":"prometheus","serves":"/metrics"}));
    }
    if let Some(observer) = &state.observer {
        for (name, counts) in observer.deliveries() {
            sinks.push(json!({"name":name,"sent":counts.sent,"lost":counts.dropped,
                "waiting":counts.waiting}));
        }
        for name in observer.alert_channels() {
            sinks.push(json!({"name":name,"alerts":true}));
        }
    }
    let sso = state.file.sso.as_ref();
    Json(json!({
        "database": if state.ledger.is_postgres() { "PostgreSQL" } else { "SQLite" },
        "sso": sso.map(|sso| json!({"name":sso.name,"issuer":sso.issuer})),
        "logging": sinks,
        "prompts_logged": logging.is_some_and(|logging| logging.content),
    }))
    .into_response()
}

/// Sends a sample to every destination, and says what each answered.
async fn test_logging(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    match observe::try_destinations(&state.file, &config::variable).await {
        Ok(trials) => Json(trials).into_response(),
        Err(err) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    }
}

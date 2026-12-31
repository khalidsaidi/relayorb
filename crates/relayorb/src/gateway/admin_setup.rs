//! The part of the dashboard's API that changes the gateway's own setup: routes, pools and where
//! logs go.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::Result;
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    admin::{change, failure, forbidden, read},
    config::{self, Pool, RouteSettings},
    guard::{
        settings::{Guardrail, Kind},
        walk::Place,
        Guards,
    },
    health, hidden,
    http::{database, Gateway},
    live::{self, Addition},
    mcp::{self, settings::Server},
    observe::added::Destination,
    people::Actor,
    prices, saved_keys, scim, start,
};
use crate::store::now_ms;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/admin/api/providers", get(providers))
        .route("/admin/api/providers/{name}/connect", post(connect))
        .route("/admin/api/provider-keys", get(provider_keys))
        .route(
            "/admin/api/provider-keys/{name}",
            put(put_provider_key).delete(remove_provider_key),
        )
        .route(
            "/admin/api/routes/{name}",
            put(put_route).delete(remove_route),
        )
        .route("/admin/api/pools/{name}", put(put_pool).delete(remove_pool))
        .route("/admin/api/guardrails", get(guardrails))
        .route("/admin/api/guardrails/try", post(try_guardrails))
        .route(
            "/admin/api/guardrails/{name}",
            put(put_guardrail).delete(remove_guardrail),
        )
        .route("/admin/api/mcp", get(mcp_servers))
        .route(
            "/admin/api/mcp/{name}",
            get(mcp_server)
                .put(put_mcp_server)
                .delete(remove_mcp_server),
        )
        .route(
            "/admin/api/mcp/{name}/sign-in",
            post(mcp_sign_in).delete(mcp_sign_out),
        )
        .route(
            "/admin/api/mcp/{name}/registration",
            delete(mcp_register_again),
        )
        .route(
            "/admin/api/health",
            get(health::last_checks).post(health::check_now),
        )
        .route("/admin/api/settings", get(settings))
        .route("/admin/api/logging/test", post(test_logging))
        .route(
            "/admin/api/logging/destinations/{name}",
            put(put_destination).delete(remove_destination),
        )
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
        let in_file = state.file.routes.contains_key(name);
        // One that can't be used leaves that of the file.
        let own = (managed.routes.get(name)).is_some_and(|own| json!(own) == json!(route));
        json!({
            "name": name,
            "provider": route.provider,
            "model": route.model,
            "fallbacks": route.fallbacks,
            "cooling": state.cooldowns.active(name),
            "check": state.checks.last(name).map(|mut check| {
                // What a provider says can be about the account.
                check.message = check.message.filter(|_| actor.sees_everything());
                check
            }),
            "managed": own,
            "in_file": in_file,
            "stands_for": live.patterns.get(name).map(Vec::len),
            "models": live.patterns.get(name),
            "settings": actor.is_admin().then(|| shown(route)),
        })
    };
    let patterns = live.patterns.keys().filter_map(|name| {
        let file = state.file.routes.get(name);
        Some(shown(name, managed.routes.get(name).or(file)?))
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
        .filter(|name| !state.file.routes.contains_key(*name))
        .collect();
    let own_groups: Vec<&String> = managed
        .model_groups
        .keys()
        .filter(|name| !state.file.model_groups.contains_key(*name))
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
        "file_pools": state.file.pools.keys().collect::<Vec<_>>(),
        "model_groups": config.model_groups,
        "managed_model_groups": own_groups,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Connect {
    /// Left out for a key that is set where the gateway runs.
    #[serde(default)]
    key: Option<String>,
}

/// Saves a provider's key and adds its models, as `relayorb start` does with the keys it finds.
async fn connect(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    // The reason would repeat what was sent.
    let Ok(Connect { key }) = serde_json::from_slice(&body) else {
        return failure(StatusCode::BAD_REQUEST, r#"send {"key":"the key"}"#);
    };
    let Some((provider, title, variable)) = start::hosted().find(|(known, ..)| *known == name)
    else {
        let message = "This provider needs more than a key. Add its models one by one.";
        return failure(StatusCode::BAD_REQUEST, message);
    };
    let key = key
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty());
    let Some(used) = key.clone().or_else(|| config::variable(variable)) else {
        return failure(
            StatusCode::BAD_REQUEST,
            &format!("Enter a key for {title}."),
        );
    };
    if let Some(host) = key.is_none().then(|| start::goes_with(provider)).flatten() {
        let message = format!(
            "The {variable} where the gateway runs goes with {host}, so it isn't sent to {title}. \
             Use Add model for {host}."
        );
        return failure(StatusCode::BAD_REQUEST, &message);
    }
    if start::works(provider, &used).await == Some(false) {
        let message = match key {
            Some(_) => format!("{title} refused this key. Check it there, and paste it again."),
            None => format!("{title} refused the {variable} that is set where the gateway runs. Replace it there."),
        };
        return failure(StatusCode::BAD_REQUEST, &message);
    }
    change(StatusCode::OK, move || {
        let list = prices::List::current(&state.ledger, Some(&state.file))?;
        let new = start::starting_config(&list, false, &[provider], &[])?.routes;
        let names: Vec<String> = new.keys().cloned().collect();
        let key = key.as_deref().map(|key| (variable, key));
        live::connect(&state.ledger, &actor, &state.file, key, new)?;
        state.reload()?;
        let config = state.config();
        let models = config
            .routes
            .values()
            .filter(|route| route.provider.name() == provider)
            .count();
        anyhow::ensure!(
            models > 0,
            "{title}'s models weren't added, because something else is already named {}. Rename \
             that, or use Add model with other names",
            names.join(", ")
        );
        Ok(json!({"provider":provider,"models":models}))
    })
    .await
}

async fn provider_keys(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    read(move || saved_keys::list(&state.ledger)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderKey {
    value: String,
}

async fn put_provider_key(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    // The reason would repeat what was sent.
    let Ok(key) = serde_json::from_slice::<ProviderKey>(&body) else {
        return failure(StatusCode::BAD_REQUEST, r#"send {"value":"the key"}"#);
    };
    change(StatusCode::OK, move || {
        saved_keys::save(&state.ledger, &actor, &state.file, &name, &key.value)?;
        state.reload()?;
        Ok(json!({"name":name}))
    })
    .await
}

async fn remove_provider_key(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    change(StatusCode::OK, move || {
        saved_keys::remove(&state.ledger, &actor, &state.file, &name)?;
        state.reload()?;
        Ok(json!({"name":name}))
    })
    .await
}

/// Adds or changes a route or pool, which works from the next request on.
/// Settings from the dashboard, for the form that changes them.
pub fn shown(settings: &impl serde::Serialize) -> Value {
    hidden::hide(json!(settings))
}

pub async fn put_addition<T: live::Addition>(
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

pub async fn remove_addition(
    state: Arc<Gateway>,
    actor: Actor,
    kind: &'static str,
    name: String,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    change(StatusCode::OK, move || {
        let in_file = match kind {
            "route" => state.file.routes.contains_key(&name),
            "pool" => state.file.pools.contains_key(&name),
            _ => false,
        };
        live::take_back(&state.ledger, &actor, kind, &name, in_file)?;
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

/// All guardrails. Everyone sees which there are, because their requests go through them.
async fn guardrails(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    read(move || {
        let live = state.live();
        let lost = live.guards.broken.keys().map(|name| (name, None));
        let known = live.config.guardrails.iter();
        let mut all: BTreeMap<&String, Option<&Guardrail>> = lost.collect();
        all.extend(known.map(|(name, guardrail)| (name, Some(guardrail))));
        let recent = match actor.sees_everything() {
            true => state.ledger.guardrail_notes(now_ms() - 7 * 86_400_000)?,
            false => BTreeMap::new(),
        };
        let all: Vec<Value> = all
            .into_iter()
            .map(|(name, guardrail)| {
                let managed = !state.file.guardrails.contains_key(name);
                let broken = live.guards.broken.get(name);
                json!({
                    "name": name,
                    "type": guardrail.map(|it| it.kind),
                    "description": guardrail.and_then(|it| it.description.as_ref()),
                    "optional": guardrail.is_some_and(|it| it.optional),
                    "except": guardrail.map_or(&[][..], |it| &it.except),
                    "action": guardrail.map(Guardrail::main_action),
                    "check": guardrail.map(Guardrail::places),
                    "managed": managed,
                    "problem": broken.map(|(_, reason)| reason)
                        .filter(|_| actor.sees_everything()),
                    "recent": recent.get(name),
                    "settings": guardrail.filter(|_| managed && actor.is_admin()).map(shown),
                })
            })
            .collect();
        Ok(json!({
            "guardrails": all,
            "kinds": {
                "personal_data": Kind::PersonalData.knows(),
                "secrets": Kind::Secrets.knows(),
            },
        }))
    })
    .await
}

async fn put_guardrail(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_addition::<Guardrail>(state, actor, name, body).await
}

async fn remove_guardrail(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, "guardrail", name).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    text: String,
    place: Place,
    #[serde(default)]
    name: Option<String>,
    /// A guardrail that isn't saved yet.
    #[serde(default)]
    settings: Option<Guardrail>,
}

/// Shows what guardrails do to a text, without sending it to a model or keeping it.
async fn try_guardrails(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    body: Bytes,
) -> Response {
    let trial: Trial = match serde_json::from_slice(&body) {
        Ok(trial) => trial,
        Err(err) => return failure(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let live = state.live();
    let (guards, name) = match trial.settings {
        Some(_) if !actor.is_admin() => return forbidden(),
        Some(settings) => {
            if let Err(err) = settings.check_from_dashboard() {
                return failure(StatusCode::BAD_REQUEST, &format!("{err:#}"));
            }
            let name = trial.name.unwrap_or_else(|| "new".to_owned());
            // The form doesn't have the headers that were saved.
            let saved = live.managed.rows.iter().find(|(kind, there, _)| {
                kind == <Guardrail as live::Addition>::KIND && *there == name
            });
            let filled = (|| -> Result<Guardrail> {
                let saved = saved.map(|(.., text)| serde_json::from_str(text));
                let mut settings = serde_json::to_value(&settings)?;
                hidden::settle(saved.transpose()?.as_ref(), &mut settings)?;
                Ok(serde_json::from_value(settings)?)
            })();
            let settings = match filled {
                Ok(settings) => settings,
                Err(err) => return failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
            };
            let one = BTreeMap::from([(name.clone(), settings)]);
            (Arc::new(Guards::new(&one)), Some(name))
        }
        None => (live.guards.clone(), trial.name),
    };
    let tried = guards.try_out(name.as_deref(), &state.client, &trial.text, trial.place);
    match tried.await {
        Ok(result) => Json(result).into_response(),
        Err(err) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    }
}

/// The MCP servers that an actor's keys may use, or all of them for those who see everything.
fn visible(state: &Gateway, actor: &Actor) -> Result<BTreeMap<String, Server>> {
    let config = state.config();
    let access = match actor.user().filter(|_| !actor.sees_everything()) {
        Some(user) => Some(state.ledger.access_of(user)?),
        None => None,
    };
    let sees = |name: &str, server: &Server| {
        access
            .as_ref()
            .is_none_or(|all| all.iter().any(|(tools, _)| tools.sees(name, server)))
    };
    Ok(config
        .mcp_servers
        .iter()
        .filter(|(name, server)| sees(name, server))
        .map(|(name, server)| (name.clone(), server.clone()))
        .collect())
}

/// Whose accounts the dashboard shows and changes: those of whoever is signed in.
pub fn owner(actor: &Actor) -> String {
    match actor.user() {
        Some(user) => format!("user:{user}"),
        None => String::new(),
    }
}

/// The servers, without asking them anything.
async fn mcp_servers(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    read(move || {
        let servers = visible(&state, &actor)?;
        let signed_in = mcp::oauth::signed_in(&state.ledger, &owner(&actor))?;
        let live = state.live();
        let all: Vec<Value> = servers
            .iter()
            .map(|(name, server)| {
                let managed = !state.file.mcp_servers.contains_key(name);
                json!({
                    "name": name,
                    "description": server.description,
                    "transport": server.transport(),
                    // The address can hold a secret, and says where it leads.
                    "url": Some(server.place()).filter(|place| !place.is_empty() && actor.sees_everything()).map(mcp::address),
                    "search": server.search,
                    "command": server.command.as_deref().filter(|_| actor.sees_everything()),
                    "sign_in": server.oauth.as_ref().map(|oauth| oauth.sign_in),
                    "signed_in": signed_in.contains(name),
                    "takes_token": server.user_token.is_some(),
                    "everyone": server.everyone,
                    "managed": managed,
                    "settings": (managed && actor.is_admin()).then(|| shown(server)),
                })
            })
            .collect();
        Ok(json!({
            "servers": all,
            "address": live.config.address(),
            "can_sign_in": actor.user().is_some(),
        }))
    })
    .await
}

/// How a server is doing, and what it offers.
async fn mcp_server(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    let (reading, asking) = (state.clone(), actor.clone());
    let server = database(move || {
        Ok(visible(&reading, &asking)?
            .remove(&name)
            .map(|it| (name, it)))
    });
    let (name, server) = match server.await {
        Ok(Some(found)) => found,
        Ok(None) => return failure(StatusCode::NOT_FOUND, "There is no such MCP server."),
        Err(err) => return failure(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    };
    let hub = &state.mcp;
    Json(
        hub.state(&state.ledger, &name, &server, owner(&actor))
            .await,
    )
    .into_response()
}

async fn put_mcp_server(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_addition::<Server>(state, actor, name, body).await
}

async fn remove_mcp_server(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, "mcp", name).await
}

/// Makes a link with which whoever is signed in to the dashboard signs in to a server.
async fn mcp_sign_in(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if actor.user().is_none() {
        return failure(
            StatusCode::BAD_REQUEST,
            "Sign in to the dashboard as a user first. The admin key belongs to nobody.",
        );
    }
    match mcp::invite(&state, &headers, &name, &owner(&actor)).await {
        Ok(url) => Json(json!({"url":url})).into_response(),
        Err(err) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    }
}

async fn mcp_sign_out(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    change(StatusCode::OK, move || {
        let owner = owner(&actor);
        mcp::oauth::sign_out(&state.ledger, &name, &owner)?;
        state.mcp.forget(&name, &owner);
        Ok(json!({"name":name}))
    })
    .await
}

/// Registers anew with a sign-in server that has forgotten the gateway.
async fn mcp_register_again(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    match mcp::register_again(&state, &headers, &name).await {
        Ok(_) => Json(json!({"name":name})).into_response(),
        Err(err) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    }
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
    let mut added = Vec::new();
    if let Some(observer) = &state.observer {
        for (name, settings, problem) in observer.added() {
            added.push(json!({"name":name,"problem":problem,"type":settings.kind(),
                "only":settings.audience().only,
                "settings":actor.is_admin().then_some(settings)}));
        }
        for (name, counts) in observer.deliveries() {
            sinks.push(json!({"name":name,"sent":counts.sent,"lost":counts.dropped,
                "waiting":counts.waiting}));
        }
        for name in observer.alert_channels() {
            sinks.push(json!({"name":name,"alerts":true}));
        }
    }
    let sso = state.file.sso.as_ref();
    let ledger = state.ledger.clone();
    let synced = match state.file.scim {
        Some(_) => database(move || ledger.read(scim::counts)).await.ok(),
        None => None,
    };
    Json(json!({
        "database": if state.ledger.is_postgres() { "PostgreSQL" } else { "SQLite" },
        "sso": sso.map(|sso| json!({"name":sso.name,"issuer":sso.issuer().unwrap_or("SAML")})),
        "scim": synced,
        "logging": sinks,
        "secrets": state.freshness.shown(state.file.secrets.as_ref()),
        "destinations": added,
        "prompts_logged": state.observer.as_ref().is_some_and(|it| it.sends_content()),
        "prompts_kept_days": logging.and_then(|logging| logging.keep_content_days),
    }))
    .into_response()
}

async fn put_destination(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_addition::<Destination>(state, actor, name, body).await
}

async fn remove_destination(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, Destination::KIND, name).await
}

/// Sends a sample to every destination, and says what each answered.
async fn test_logging(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let added = state.live().managed.logs.clone();
    let Some(observer) = &state.observer else {
        return failure(StatusCode::BAD_REQUEST, "Nothing is logged.");
    };
    match observer.try_all(&state.file, &added).await {
        Ok(trials) => Json(trials).into_response(),
        Err(err) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    }
}

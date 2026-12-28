//! OpenAI's vector stores, which the file search tool looks through. A store belongs to the key
//! that made it, like a file. OpenAI charges for what is stored for as long as it stays, so a
//! route has a limit for all of its account's stores together: at first the size that is free.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    batches::{answer, find_caller, not_found, page, Window},
    config::{Api, Config, Provider, RouteSettings, Target},
    db::{args, Db},
    files,
    http::{database, error, guard_for, internal, Gateway},
    ledger::Caller,
    upstream,
};
use crate::store::now_ms;

const API: Api = Api::Responses;
const GB: i64 = 1_000_000_000;
/// A store keeps the text, with overlaps, and numbers for each piece. That is about three times
/// the size of a text file, and up to this many times for the smallest pieces. Until OpenAI has
/// counted, a file takes up this much of the limit.
const LARGEST_GROWTH: i64 = 8;
/// Larger pieces of text could cost more to read than a search reserves.
const LARGEST_PIECE: u64 = 1_000;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/vector_stores", get(list).post(create))
        .route("/vector_stores/{id}", get(read).post(change).delete(change))
        .route("/vector_stores/{id}/search", post(search))
        .route("/vector_stores/{id}/files", get(inside).post(attach))
        .route("/vector_stores/{id}/file_batches", post(attach))
        .route(
            "/vector_stores/{id}/{*rest}",
            get(inside).post(change_inside).delete(change_inside),
        )
}

struct Store {
    settings: RouteSettings,
}

/// The most bytes that the stores of a route's account may hold.
fn limit(route: &RouteSettings) -> i64 {
    i64::from(route.vector_store_gb.unwrap_or(1)).saturating_mul(GB)
}

/// What two routes share if they see the same files and stores.
pub fn account(route: &RouteSettings) -> String {
    format!(
        "{} {} {}",
        route.provider.name(),
        route.openai_root(),
        route.key_variable().unwrap_or_default()
    )
}

/// The route of this key where vector stores are.
fn route<'a>(config: &'a Config, caller: &'a Caller) -> Option<(&'a String, &'a RouteSettings)> {
    routes(config, caller).find(|(_, route)| route.max_file_searches > 0)
}

/// The route of this key where files go, for searching or for code.
pub fn route_for_files<'a>(
    config: &'a Config,
    caller: &'a Caller,
) -> Option<(&'a String, &'a RouteSettings)> {
    let for_code = |route: &RouteSettings| route.run_code && route.provider != Provider::Anthropic;
    route(config, caller).or_else(|| routes(config, caller).find(|(_, route)| for_code(route)))
}

fn routes<'a>(
    config: &'a Config,
    caller: &'a Caller,
) -> impl Iterator<Item = (&'a String, &'a RouteSettings)> {
    let granted = config.granted(&caller.app.allowed_routes);
    granted.filter_map(|name| config.routes.get_key_value(name))
}

async fn find(state: &Gateway, app: &str, id: &str) -> Result<Option<Store>> {
    let (ledger, args) = (state.ledger.clone(), args![id, app]);
    let read = move |db: &mut Db| {
        db.query(
            "SELECT settings FROM gateway_vector_stores WHERE id=?1 AND app=?2",
            args,
        )?
        .first()
        .map(|row| {
            Ok(Store {
                settings: serde_json::from_str(&row.get::<String>(0)?)?,
            })
        })
        .transpose()
    };
    database(move || ledger.read(read)).await
}

/// The stores that a request's file search names, wherever its tools are.
pub fn named(body: &Value) -> Vec<String> {
    match body {
        Value::Object(fields) => {
            let own = (body["type"] == "file_search")
                .then(|| body["vector_store_ids"].as_array())
                .flatten();
            let own = own.into_iter().flatten().map(|id| {
                let text = id.as_str().map(str::to_owned);
                text.unwrap_or_else(|| id.to_string())
            });
            own.chain(fields.values().flat_map(named)).collect()
        }
        Value::Array(items) => items.iter().flat_map(named).collect(),
        _ => Vec::new(),
    }
}

/// The uploaded files that a request names, wherever they are in it.
pub fn files_named(body: &Value) -> Vec<String> {
    match body {
        Value::Object(fields) => fields
            .iter()
            .flat_map(|(name, value)| match (name.as_str(), value) {
                ("file_id", Value::String(id)) => vec![id.clone()],
                ("file_ids", Value::Array(ids)) => {
                    let ids = ids.iter().filter_map(Value::as_str);
                    ids.map(str::to_owned).collect()
                }
                (_, value) => files_named(value),
            })
            .collect(),
        Value::Array(items) => items.iter().flat_map(files_named).collect(),
        _ => Vec::new(),
    }
}

/// Leaves only the routes that can see the vector stores a request searches. A store of another
/// key doesn't exist for this one.
pub async fn choose(
    target: &mut Target<'_>,
    state: &Gateway,
    config: &Config,
    caller: &Caller,
    body: &Value,
) -> Result<(), String> {
    for id in named(body) {
        let store = find(state, &caller.name, &id).await;
        let store = store
            .ok()
            .flatten()
            .ok_or_else(|| format!("This key has no vector store {id:?}."))?;
        let at = account(&store.settings);
        target.keep(|alias| {
            let route = config.routes.get(alias);
            route.is_some_and(|route| account(route) == at)
        });
        if target.primary.is_empty() && target.fallbacks.is_empty() {
            return Err(format!(
                "The vector store {id:?} is in another account than this model's."
            ));
        }
    }
    // Claude goes on with the machine of an earlier answer, which has that one's files.
    let machine = body["container"].as_str().map(str::to_owned);
    if let Some(id) = &machine {
        if !matches!(files::owner(state, id).await, Ok(Some(_))) {
            return Err(format!("This key has no container {id:?}."));
        }
    }
    for id in files_named(body).into_iter().chain(machine) {
        let owner = files::owner(state, &id).await;
        let owner = owner.map_err(|_| format!("Can't look up the file {id:?} now."))?;
        // One that was uploaded without the gateway is between its owner and the provider.
        let Some((app, settings)) = owner else {
            continue;
        };
        if app != caller.name {
            return Err(format!("This key has no file {id:?}."));
        }
        let at = account(&settings);
        target.keep(|alias| {
            let route = config.routes.get(alias);
            route.is_some_and(|route| account(route) == at)
        });
        if target.primary.is_empty() && target.fallbacks.is_empty() {
            return Err(format!(
                "The file {id:?} is in another account than this model's."
            ));
        }
    }
    Ok(())
}

async fn own(
    state: &Arc<Gateway>,
    headers: &HeaderMap,
    id: &str,
) -> Result<(Caller, Store), Response> {
    let caller = find_caller(state, headers, API).await?;
    match find(state, &caller.name, id).await {
        Ok(Some(store)) => Ok((caller, store)),
        Ok(None) => Err(not_found(API, "vector store")),
        Err(_) => Err(internal(API)),
    }
}

/// Calls the provider, with a body unless there is none.
async fn ask(
    state: &Gateway,
    route: &RouteSettings,
    method: Method,
    path: &str,
    headers: &HeaderMap,
    body: Option<&Value>,
) -> Result<Value, Response> {
    let url = format!("{}/vector_stores{path}", route.openai_root());
    let sent = upstream::call(state, route, method, &url, headers, |request| match body {
        Some(body) => request.json(body),
        None => request,
    });
    answer(sent.await, API).await
}

/// Writes down what the provider says about a store. Its size counts once all files are in.
async fn remember(state: &Gateway, object: &Value) -> Result<()> {
    let id = object["id"].as_str().context("a store needs an ID")?;
    let is_done = object["file_counts"]["in_progress"] == 0;
    let bytes = object["usage_bytes"].as_i64().filter(|_| is_done);
    let (args, ledger) = (args![id, object.to_string(), bytes], state.ledger.clone());
    let write = move |db: &mut Db| {
        db.execute(
            "UPDATE gateway_vector_stores SET object=?2, bytes=COALESCE(?3, bytes) WHERE id=?1",
            args,
        )?;
        Ok(())
    };
    database(move || ledger.write(write)).await
}

async fn create(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    let caller = match find_caller(&state, &headers, API).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let config = state.config();
    let Some((name, route)) = route(&config, &caller) else {
        return off();
    };
    // Files go in one step later, once the store has an owner and their sizes are counted.
    let files = match body.as_object_mut() {
        Some(fields) => fields.shift_remove("file_ids").unwrap_or_default(),
        None => return invalid("Expected a JSON object."),
    };
    let had_files = files.as_array().is_some_and(|files| !files.is_empty());
    let chunking = body["chunking_strategy"].take();
    if let Some(fields) = body.as_object_mut() {
        fields.shift_remove("chunking_strategy");
    }
    let object = match ask(&state, route, Method::POST, "", &headers, Some(&body)).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let Some(id) = object["id"].as_str().map(str::to_owned) else {
        return internal(API);
    };
    let Ok(settings) = serde_json::to_string(route) else {
        return internal(API);
    };
    let args = args![
        &id,
        &caller.name,
        now_ms(),
        name,
        settings,
        account(route),
        0_i64,
        object.to_string(),
    ];
    let ledger = state.ledger.clone();
    let saved = database(move || {
        ledger.write(move |db| {
            db.execute(
                "INSERT INTO gateway_vector_stores VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                args,
            )?;
            Ok(())
        })
    });
    if saved.await.is_err() {
        return internal(API);
    }
    if !had_files {
        return Json(object).into_response();
    }
    let mut batch = json!({"file_ids":files});
    if !chunking.is_null() {
        batch["chunking_strategy"] = chunking;
    }
    let path = format!("/{id}/file_batches");
    if let Err(response) = put_in(&state, &caller, route, &id, &path, &headers, &batch).await {
        // The client doesn't learn the ID of this store, so it can't use it.
        let path = format!("/{id}");
        if ask(&state, route, Method::DELETE, &path, &headers, None)
            .await
            .is_ok()
        {
            let _ = forget(&state, &id).await;
        }
        return response;
    }
    refreshed(&state, route, &id, &headers).await
}

/// The store as it is now.
async fn refreshed(
    state: &Gateway,
    route: &RouteSettings,
    id: &str,
    headers: &HeaderMap,
) -> Response {
    let path = format!("/{id}");
    match ask(state, route, Method::GET, &path, headers, None).await {
        Ok(object) => match remember(state, &object).await {
            Ok(()) => Json(object).into_response(),
            Err(_) => internal(API),
        },
        Err(response) => response,
    }
}

async fn forget(state: &Gateway, id: &str) -> Result<()> {
    let (ledger, args) = (state.ledger.clone(), args![id]);
    let write = move |db: &mut Db| {
        db.execute("DELETE FROM gateway_vector_stores WHERE id=?1", args)?;
        Ok(())
    };
    database(move || ledger.write(write)).await
}

/// Attaches files that belong to the key, if they fit the limit.
async fn put_in(
    state: &Gateway,
    caller: &Caller,
    route: &RouteSettings,
    id: &str,
    path: &str,
    headers: &HeaderMap,
    body: &Value,
) -> Result<Value, Response> {
    let mut ids: Vec<&str> = Vec::new();
    ids.extend(body["file_id"].as_str());
    ids.extend(
        body["file_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    );
    let entries = || body["files"].as_array().into_iter().flatten();
    ids.extend(entries().filter_map(|file| file["file_id"].as_str()));
    let too_large = |part: &Value| {
        let size = &part["chunking_strategy"]["static"]["max_chunk_size_tokens"];
        size.as_u64().is_some_and(|size| size > LARGEST_PIECE)
    };
    if too_large(body) || entries().any(too_large) {
        return Err(invalid("max_chunk_size_tokens can be at most 1000 here."));
    }
    if ids.is_empty() {
        return Err(invalid("Name the files with file_id or file_ids."));
    }
    let mut bytes = 0_i64;
    for file in ids {
        let found = files::find(state, &caller.name, file).await;
        let found = found.map_err(|_| internal(API))?;
        let Some(found) = found.filter(|found| account(&found.settings) == account(route)) else {
            return Err(not_found(API, "file"));
        };
        let size = found.object["bytes"].as_i64().unwrap_or(GB);
        bytes = bytes.saturating_add(size.saturating_mul(LARGEST_GROWTH));
    }
    // The ledger has a single writer, so two of these can't both take the last space.
    let args = args![id, bytes, account(route), limit(route)];
    let ledger = state.ledger.clone();
    let fits = database(move || {
        ledger.write(move |db| {
            let changed = db.execute(
                "UPDATE gateway_vector_stores SET bytes=bytes+?2 WHERE id=?1 AND ?4 >= ?2 +
                 (SELECT CAST(SUM(bytes) AS BIGINT) FROM gateway_vector_stores WHERE account=?3)",
                args,
            )?;
            Ok(changed > 0)
        })
    });
    match fits.await {
        Ok(true) => ask(state, route, Method::POST, path, headers, Some(body)).await,
        Ok(false) => Err(error(
            API,
            StatusCode::PAYMENT_REQUIRED,
            "storage_limit",
            &format!(
                "The vector stores of this account could grow beyond {} GB. Delete some, or let \
                 the ones that were just filled finish and read them once. The owner can raise \
                 vector_store_gb on the route.",
                limit(route) / GB
            ),
        )),
        Err(_) => Err(internal(API)),
    }
}

async fn list(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(window): Query<Window>,
) -> Response {
    match find_caller(&state, &headers, API).await {
        Ok(caller) => {
            let table = "gateway_vector_stores";
            page(&state, table, &caller.name, "TRUE", window, 100).await
        }
        Err(response) => response,
    }
}

async fn read(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match own(&state, &headers, &id).await {
        Ok((_, store)) => refreshed(&state, &store.settings, &id, &headers).await,
        Err(response) => response,
    }
}

/// Changes a store's name, metadata or expiry, or deletes it.
async fn change(
    State(state): State<Arc<Gateway>>,
    method: Method,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let (_, store) = match own(&state, &headers, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let is_deleted = method == Method::DELETE;
    let body = body.map(|Json(body)| body);
    let path = format!("/{id}");
    let answered = ask(
        &state,
        &store.settings,
        method,
        &path,
        &headers,
        body.as_ref(),
    );
    let object = match answered.await {
        Ok(object) => object,
        // It was deleted without the gateway, which can forget it now, too.
        Err(response) if is_deleted && response.status() == StatusCode::NOT_FOUND => {
            json!({"id":&id,"object":"vector_store.deleted","deleted":true})
        }
        Err(response) => return response,
    };
    let kept = if is_deleted {
        forget(&state, &id).await
    } else {
        remember(&state, &object).await
    };
    match kept {
        Ok(()) => Json(object).into_response(),
        Err(_) => internal(API),
    }
}

async fn search(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mut body): Json<Value>,
) -> Response {
    let (caller, store) = match own(&state, &headers, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let live = state.live();
    let model = store.settings.model.clone();
    let checked = match guard_for(&state, &live, &caller, &headers, model, &mut body) {
        Ok(Some(guard)) => guard.request(&mut body).await,
        Ok(None) => Ok(()),
        Err(stop) => Err(stop),
    };
    if let Err(stop) = checked {
        return error(Api::Responses, stop.status(), stop.code, &stop.message);
    }
    // OpenAI charges for searches only when a model does them.
    let path = format!("/{id}/search");
    let route = &store.settings;
    match ask(&state, route, Method::POST, &path, &headers, Some(&body)).await {
        Ok(found) => Json(found).into_response(),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct Place {
    id: String,
    #[serde(default)]
    rest: String,
}

async fn attach(
    State(state): State<Arc<Gateway>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let (caller, store) = match own(&state, &headers, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let kind = uri.path().rsplit('/').next().unwrap_or_default();
    let path = format!("/{id}/{kind}");
    let route = &store.settings;
    match put_in(&state, &caller, route, &id, &path, &headers, &body).await {
        Ok(object) => Json(object).into_response(),
        Err(response) => response,
    }
}

/// The path of a file or a batch in a store, as the provider has it.
fn path_inside(place: &Place) -> Option<String> {
    let parts: Vec<&str> = place.rest.split('/').collect();
    let is_id = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    };
    let known = match parts.as_slice() {
        [""] => return Some(format!("/{}/files", place.id)),
        ["files", id] | ["files", id, "content"] => is_id(id),
        ["file_batches", id] | ["file_batches", id, "files" | "cancel"] => is_id(id),
        _ => false,
    };
    known.then(|| format!("/{}/{}", place.id, place.rest))
}

async fn inside(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(place): Path<Place>,
    uri: axum::http::Uri,
) -> Response {
    let (_, store) = match own(&state, &headers, &place.id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let Some(mut path) = path_inside(&place) else {
        return not_found(API, "file or batch");
    };
    if let Some(query) = uri.query() {
        path = format!("{path}?{query}");
    }
    match ask(&state, &store.settings, Method::GET, &path, &headers, None).await {
        Ok(object) => Json(object).into_response(),
        Err(response) => response,
    }
}

/// Changes a file's attributes, takes it out of the store, or cancels a batch.
async fn change_inside(
    State(state): State<Arc<Gateway>>,
    method: Method,
    headers: HeaderMap,
    Path(place): Path<Place>,
    body: Option<Json<Value>>,
) -> Response {
    let (_, store) = match own(&state, &headers, &place.id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let Some(path) = path_inside(&place) else {
        return not_found(API, "file or batch");
    };
    let body = body.map(|Json(body)| body);
    let is_deleted = method == Method::DELETE;
    let route = &store.settings;
    match ask(&state, route, method, &path, &headers, body.as_ref()).await {
        Ok(object) => {
            if is_deleted {
                // The store is smaller now.
                let _ = refreshed(&state, route, &place.id, &headers).await;
            }
            Json(object).into_response()
        }
        Err(response) => response,
    }
}

fn invalid(message: &str) -> Response {
    let status = StatusCode::BAD_REQUEST;
    error(API, status, "unsupported_request", message)
}

/// Says how to turn this on.
pub fn off() -> Response {
    invalid(
        "None of this key's routes has file search. The owner can turn it on with \
         max_file_searches on a route to OpenAI, or files for code with run_code.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_are_found_wherever_tools_are() {
        let body = json!({"tools":[{"type":"file_search","vector_store_ids":["a"]}],
            "input":[{"type":"additional_tools","tools":[{"type":"namespace","tools":[
                {"type":"file_search","vector_store_ids":["b", 5]}]}]}]});
        assert_eq!(named(&body), ["a", "b", "5"]);
        assert!(named(&json!({"vector_store_ids":["a"]})).is_empty());
    }

    #[test]
    fn only_known_paths_lead_into_a_store() {
        let path = |rest: &str| {
            path_inside(&Place {
                id: "vs_1".to_owned(),
                rest: rest.to_owned(),
            })
        };
        assert_eq!(path("files/f/content").unwrap(), "/vs_1/files/f/content");
        assert_eq!(
            path("file_batches/b/cancel").unwrap(),
            "/vs_1/file_batches/b/cancel"
        );
        for wrong in [
            "files/..",
            "files/a?b",
            "other/a",
            "files/a/b",
            "files/a/content/x",
        ] {
            assert_eq!(path(wrong), None, "{wrong}");
        }
    }
}

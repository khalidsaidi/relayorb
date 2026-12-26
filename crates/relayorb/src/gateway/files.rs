//! OpenAI's files API, for the inputs and results of batches. Every request in a file is checked
//! and priced before the file goes to the provider. The gateway keeps no contents.

use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{FromRequest, Multipart, Path, Query, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    batches::{answer, find_caller, not_found, page, unavailable, Checker, Window},
    config::{Api, RouteSettings},
    db::{args, Db},
    http::{
        admit, database, denial, internal, is_form, refuse, unlimited, with_request_id, Gateway,
    },
    ledger::{Admission, Claim, Finish},
    observe::Watch,
    uploads::{self, Refusal, MIB},
    upstream,
};
use crate::store::now_ms;

const MAX_FILE: usize = 200 * MIB;
const MAX_REQUESTS: u32 = 50_000;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/files", unlimited(get(list).post(upload)))
        .route("/files/{id}", get(retrieve).delete(remove))
        .route("/files/{id}/content", get(content))
}

/// A file at a provider, and the key it belongs to.
pub struct StoredFile {
    pub route: String,
    /// The route as it was when the file was checked, with the prices of a batch.
    pub settings: RouteSettings,
    /// The endpoint of the requests inside. Results have none.
    pub endpoint: Option<String>,
    /// The most that a batch of this file can cost.
    pub reserve: Option<i64>,
    /// The provider's description.
    pub object: Value,
}

pub fn save(db: &mut Db, app: &str, file: &StoredFile) -> Result<()> {
    let id = file.object["id"].as_str().context("a file needs an ID")?;
    db.execute(
        "INSERT INTO gateway_files VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT DO NOTHING",
        args![
            id,
            app,
            now_ms(),
            &file.route,
            serde_json::to_string(&file.settings)?,
            file.endpoint.clone(),
            file.reserve,
            file.object.to_string(),
        ],
    )?;
    Ok(())
}

/// Finds a file of one key. Those of other keys don't exist for it.
pub async fn find(state: &Gateway, app: &str, id: &str) -> Result<Option<StoredFile>> {
    let (ledger, args) = (state.ledger.clone(), args![id, app]);
    let read = move |db: &mut Db| {
        db.query(
            "SELECT route, settings, endpoint, reserved_micros, object FROM gateway_files
             WHERE id=?1 AND app=?2",
            args,
        )?
        .first()
        .map(|row| {
            Ok(StoredFile {
                route: row.get(0)?,
                settings: serde_json::from_str(&row.get::<String>(1)?)?,
                endpoint: row.get(2)?,
                reserve: row.get(3)?,
                object: serde_json::from_str(&row.get::<String>(4)?)?,
            })
        })
        .transpose()
    };
    database(move || ledger.read(read)).await
}

/// Calls `line` with each line of a JSONL file that arrives in pieces. `rest` holds the start of
/// a line whose end hasn't arrived yet.
pub fn each_line(
    rest: &mut Vec<u8>,
    piece: &[u8],
    mut line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut parts = piece.split(|byte| *byte == b'\n').peekable();
    while let Some(part) = parts.next() {
        rest.extend_from_slice(part);
        if parts.peek().is_some() {
            if !rest.trim_ascii().is_empty() {
                line(rest)?;
            }
            rest.clear();
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    custom_id: String,
    #[serde(default)]
    method: Option<String>,
    url: String,
    body: Value,
}

/// The API behind the path that a batch names.
pub fn batch_api(endpoint: &str) -> Option<Api> {
    match endpoint {
        "/v1/chat/completions" => Some(Api::Chat),
        "/v1/responses" => Some(Api::Responses),
        "/v1/embeddings" => Some(Api::Embeddings),
        "/v1/images/generations" => Some(Api::Images),
        "/v1/images/edits" => Some(Api::ImageEdits),
        _ => None,
    }
}

/// Checks every line and writes it as the provider will get it. Returns the new file and the
/// endpoint its requests are for.
fn check(checker: &mut Checker, pieces: Vec<Bytes>) -> Result<(Vec<u8>, String)> {
    let (mut checked, mut rest) = (Vec::new(), Vec::new());
    let mut endpoint: Option<String> = None;
    let mut number = 0;
    let mut read = |line: &[u8]| {
        number += 1;
        let mut check = || {
            ensure!(
                number <= MAX_REQUESTS,
                "a file holds at most 50,000 requests"
            );
            let line: Line = serde_json::from_slice(line)
                .ok()
                .context("expected JSON with custom_id, method, url and body")?;
            ensure!(
                line.method.as_deref().is_none_or(|method| method == "POST"),
                "the method must be POST"
            );
            let api = batch_api(&line.url)
                .with_context(|| format!("batches of {} requests aren't supported", line.url))?;
            ensure!(
                endpoint.get_or_insert_with(|| line.url.clone()) == &line.url,
                "all requests in a file must have the same url"
            );
            let body = checker.check(api, line.body)?;
            let line =
                json!({"custom_id":line.custom_id,"method":"POST","url":line.url,"body":body});
            serde_json::to_writer(&mut checked, &line)?;
            checked.push(b'\n');
            anyhow::Ok(())
        };
        check().map_err(|err| err.context(format!("line {number}")))
    };
    // Each piece is freed once it's read, so the old and the new file aren't both in memory.
    for piece in pieces {
        each_line(&mut rest, &piece, &mut read)?;
    }
    each_line(&mut rest, b"\n", &mut read)?;
    let endpoint = endpoint.context("the file has no requests")?;
    Ok((checked, endpoint))
}

async fn upload(State(state): State<Arc<Gateway>>, request: Request) -> Response {
    let api = Api::Chat;
    let headers = request.headers().clone();
    let caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let mut held = state.uploads.hold(&caller.name);
    let read = async {
        ensure_form(&headers)?;
        let form = Multipart::from_request(request, &())
            .await
            .map_err(|err| Refusal::invalid(err.body_text()))?;
        let mut form = uploads::read_form(form, MAX_FILE, &mut held).await?;
        if form.fields["purpose"] != "batch" {
            return Err(Refusal::invalid(
                "This gateway keeps files for batches only, so purpose must be batch. Send images \
                 and audio with the requests that use them.",
            ));
        }
        let known = ["purpose", "expires_after[anchor]", "expires_after[seconds]"];
        let fields = form.fields.as_object().into_iter().flatten();
        if let Some((name, _)) = fields
            .clone()
            .find(|(name, _)| !known.contains(&name.as_str()))
        {
            return Err(Refusal::invalid(format!("{name} is not supported.")));
        }
        let fields: Vec<(String, String)> = fields
            .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
            .collect();
        match form.files.pop() {
            Some((file, pieces)) if form.files.is_empty() && file.field == "file" => {
                Ok((fields, file.filename, pieces))
            }
            _ => Err(Refusal::invalid("Send one file in the form field `file`.")),
        }
    };
    let (fields, filename, pieces) = match read.await {
        Ok(read) => read,
        Err(refusal) => return refuse(&state, api, &caller, refusal),
    };
    let mut checker = Checker::new(state.clone(), caller.app.clone());
    let checked = tokio::task::spawn_blocking(move || {
        let checked = check(&mut checker, pieces);
        (checked, checker)
    });
    let (body, endpoint, checker) = match checked.await {
        Ok((Ok((body, endpoint)), checker)) => (body, endpoint, checker),
        Ok((Err(err), _)) => {
            return refuse(&state, api, &caller, Refusal::invalid(format!("{err:#}")))
        }
        Err(_) => return internal(api),
    };
    let (route, settings, reserve) = match checker.finish() {
        Ok(checked) => checked,
        Err(err) => return refuse(&state, api, &caller, Refusal::invalid(format!("{err:#}"))),
    };
    // Nothing is uploaded that the budget can't cover now. The batch itself reserves the money.
    let claim = Claim {
        retry_of: None,
        alias: route.clone(),
        route: settings.clone(),
        reserve,
        record_shortfall: true,
    };
    let request_id = match admit(&state.ledger, &caller, claim).await {
        Ok(Admission::Accepted(grant)) => grant.id,
        Ok(denied) => {
            let watch = Watch::open(state.observer.as_ref(), api, &headers);
            watch.caller(&caller);
            let response = denial(&watch, api, &route, denied);
            watch.answered(response.status());
            return response;
        }
        Err(_) => return internal(api),
    };
    let released = state.ledger.finish(Finish {
        id: request_id.clone(),
        outcome: "batch_file",
        usage: None,
        tokens: 0,
        cost: 0,
        counts_for: Vec::new(),
    });
    if released.is_err() {
        return internal(api);
    }
    let url = format!("{}/files", settings.openai_root());
    let sent = upstream::call(&state, &settings, Method::POST, &url, &headers, |request| {
        let length = body.len() as u64;
        let file = Part::stream_with_length(body, length).file_name(filename);
        let form = fields
            .into_iter()
            .fold(Form::new(), |form, (name, value)| form.text(name, value));
        request.multipart(form.part("file", file))
    });
    let object = match answer(sent.await, api).await {
        Ok(object) => object,
        Err(response) => return with_request_id(response, &request_id),
    };
    let file = StoredFile {
        route,
        settings,
        endpoint: Some(endpoint),
        reserve: Some(reserve),
        object: object.clone(),
    };
    let ledger = state.ledger.clone();
    let saved = database(move || ledger.write(move |db| save(db, &caller.name, &file)));
    if saved.await.is_err() {
        return internal(api);
    }
    with_request_id(Json(object).into_response(), &request_id)
}

fn ensure_form(headers: &HeaderMap) -> Result<(), Refusal> {
    if is_form(headers) {
        Ok(())
    } else {
        Err(Refusal::invalid("Send the file as multipart/form-data."))
    }
}

async fn list(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(window): Query<Window>,
) -> Response {
    let caller = match find_caller(&state, &headers, Api::Chat).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    page(
        &state,
        "gateway_files",
        &caller.name,
        "TRUE",
        window,
        10_000,
    )
    .await
}

async fn retrieve(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let api = Api::Chat;
    let caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    match find(&state, &caller.name, &id).await {
        Ok(Some(file)) => Json(file.object).into_response(),
        Ok(None) => not_found(api, "file"),
        Err(_) => internal(api),
    }
}

async fn content(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let api = Api::Chat;
    let caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let file = match find(&state, &caller.name, &id).await {
        Ok(Some(file)) => file,
        Ok(None) => return not_found(api, "file"),
        Err(_) => return internal(api),
    };
    let url = format!("{}/files/{id}/content", file.settings.openai_root());
    let sent = upstream::call(&state, &file.settings, Method::GET, &url, &headers, |get| {
        get
    });
    pass_on(sent.await, api).await
}

/// Streams a file from the provider to the client.
pub async fn pass_on(sent: Result<reqwest::Response, upstream::SendError>, api: Api) -> Response {
    match sent {
        Ok(response) if response.status().is_success() => {
            let kind = response.headers().get(header::CONTENT_TYPE).cloned();
            let mut output = Body::from_stream(response.bytes_stream()).into_response();
            if let Some(kind) = kind {
                output.headers_mut().insert(header::CONTENT_TYPE, kind);
            }
            output
        }
        sent => match answer(sent, api).await {
            Err(response) => response,
            Ok(_) => unavailable(api),
        },
    }
}

async fn remove(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let api = Api::Chat;
    let caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let file = match find(&state, &caller.name, &id).await {
        Ok(Some(file)) => file,
        Ok(None) => return not_found(api, "file"),
        Err(_) => return internal(api),
    };
    let (ledger, input) = (state.ledger.clone(), id.clone());
    let in_use = database(move || {
        ledger.read(move |db| {
            db.query_one(
                "SELECT EXISTS(SELECT 1 FROM gateway_batches
                 WHERE input_file=?1 AND settled_ms IS NULL)",
                args![input],
            )?
            .get::<bool>(0)
        })
    });
    match in_use.await {
        Ok(false) => {}
        Ok(true) => {
            return super::http::error(
                api,
                StatusCode::CONFLICT,
                "file_in_use",
                "A batch that hasn't finished uses this file.",
            )
        }
        Err(_) => return internal(api),
    }
    let url = format!("{}/files/{id}", file.settings.openai_root());
    let sent = upstream::call(
        &state,
        &file.settings,
        Method::DELETE,
        &url,
        &headers,
        |delete| delete,
    );
    let object = match answer(sent.await, api).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let ledger = state.ledger.clone();
    let forgotten = database(move || {
        ledger.write(move |db| {
            db.execute("DELETE FROM gateway_files WHERE id=?1", args![id])?;
            Ok(())
        })
    });
    match forgotten.await {
        Ok(()) => Json(object).into_response(),
        Err(_) => internal(api),
    }
}

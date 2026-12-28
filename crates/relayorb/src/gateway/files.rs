//! OpenAI's files API, for the inputs and results of batches. Every request in a file is checked
//! and priced before the file goes to the provider. The gateway keeps no contents.

use std::{io, sync::Arc};

use anyhow::{ensure, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{FromRequest, Multipart, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use futures_util::StreamExt;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{
    batches::{
        answer, find_caller, not_found, page, unavailable, Checker, Said, Window, AT_A_TIME,
    },
    config::{Api, Provider, RouteSettings},
    db::{args, Db},
    guard::{Guard, Stop},
    http::{
        admit, database, denial, error, guard_for, internal, is_form, refuse, unlimited,
        with_request_id, Gateway,
    },
    ledger::{Admission, Caller, Claim, Finish, Ledger},
    observe::Watch,
    uploads::{self, Refusal, MIB},
    upstream, vector_stores,
};
use crate::store::now_ms;

const MAX_FILE: usize = 200 * MIB;
const MAX_REQUESTS: u32 = 50_000;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/files", unlimited(get(list).post(upload)))
        .route("/files/{id}", get(retrieve).delete(remove))
        .route("/files/{id}/content", get(content))
        .route("/containers/{id}/files", get(made_there))
        .route("/containers/{id}/files/{file}", get(made_there))
        .route("/containers/{id}/files/{file}/content", get(made_there))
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
    /// Whom the requests inside are for.
    pub said: Said,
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
    if file.said != Said::default() {
        db.execute(
            "INSERT INTO gateway_file_labels (id, said) VALUES (?1,?2) ON CONFLICT DO NOTHING",
            args![id, serde_json::to_string(&file.said)?],
        )?;
    }
    Ok(())
}

/// How long Anthropic keeps a machine, which is longer than OpenAI does.
const MACHINE_DAYS: i64 = 30;

/// Writes down the machines where a model ran code for a key, and the files that it made there.
pub async fn keep(ledger: &Ledger, app: String, route: (String, RouteSettings), ids: Vec<String>) {
    let ledger = ledger.clone();
    let write = move |db: &mut Db| {
        db.execute(
            "DELETE FROM gateway_files WHERE created_ms<?1
             AND (id LIKE 'cntr!_%' ESCAPE '!' OR id LIKE 'container!_%' ESCAPE '!')",
            args![now_ms() - MACHINE_DAYS * 86_400_000],
        )?;
        for id in &ids {
            let kind = if is_machine(id) { "container" } else { "file" };
            let mut object = json!({"id":id,"object":kind,"created_at":now_ms() / 1_000});
            if kind == "file" {
                object["purpose"] = json!("code_output");
            }
            let file = StoredFile {
                route: route.0.clone(),
                settings: route.1.clone(),
                endpoint: None,
                reserve: None,
                object,
                said: Said::default(),
            };
            save(db, &app, &file)?;
        }
        Ok(())
    };
    if database(move || ledger.write(write)).await.is_err() {
        eprintln!("RelayOrb couldn't save whose files a model made. They can't be downloaded.");
    }
}

fn is_machine(id: &str) -> bool {
    id.starts_with("cntr_") || id.starts_with("container_")
}

/// The address of a file at the provider.
fn address(route: &RouteSettings, id: &str) -> String {
    if route.provider == Provider::Anthropic {
        let root = route.other_url().unwrap_or("https://api.anthropic.com");
        format!("{}/v1/files/{id}", root.trim_end_matches('/'))
    } else {
        format!("{}/files/{id}", route.openai_root())
    }
}

/// Anthropic wants to hear this from clients of its older API versions.
fn with_files(headers: &HeaderMap) -> HeaderMap {
    let mut headers = headers.clone();
    headers.append(
        "anthropic-beta",
        HeaderValue::from_static("files-api-2025-04-14"),
    );
    headers
}

/// Finds a file of one key. Those of other keys don't exist for it.
pub async fn find(state: &Gateway, app: &str, id: &str) -> Result<Option<StoredFile>> {
    let (ledger, args) = (state.ledger.clone(), args![id, app]);
    let read = move |db: &mut Db| {
        db.query(
            "SELECT route, settings, endpoint, reserved_micros, object,
                (SELECT said FROM gateway_file_labels WHERE id=?1)
             FROM gateway_files WHERE id=?1 AND app=?2",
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
                said: match row.get::<Option<String>>(5)? {
                    Some(said) => serde_json::from_str(&said)?,
                    None => Said::default(),
                },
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
    let (mut number, mut waiting) = (0, Vec::new());
    let mut read = |line: &[u8]| {
        number += 1;
        let mut parse = || {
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
            Ok((number, api, line))
        };
        waiting.push(parse().map_err(|err| err.context(format!("line {number}")))?);
        if waiting.len() >= AT_A_TIME {
            check_lines(checker, &mut waiting, &mut checked)?;
        }
        Ok(())
    };
    // Each piece is freed once it's read, so the old and the new file aren't both in memory.
    for piece in pieces {
        each_line(&mut rest, &piece, &mut read)?;
    }
    each_line(&mut rest, b"\n", &mut read)?;
    check_lines(checker, &mut waiting, &mut checked)?;
    checker.settle()?;
    let endpoint = endpoint.context("the file has no requests")?;
    Ok((checked, endpoint))
}

fn check_lines(
    checker: &mut Checker,
    lines: &mut Vec<(u32, Api, Line)>,
    checked: &mut Vec<u8>,
) -> Result<()> {
    let (mut heads, mut bodies) = (Vec::new(), Vec::new());
    for (number, api, line) in lines.drain(..) {
        heads.push((number, api, line.custom_id, line.url));
        bodies.push(checker.asks(api, line.body));
    }
    for ((number, api, id, url), ask) in heads.into_iter().zip(checker.guard(bodies)) {
        let place = || format!("line {number}");
        let Some(ask) = checker.passed(ask, place)? else {
            continue;
        };
        let body = checker.check(api, ask).with_context(place)?;
        let line = json!({"custom_id":id,"method":"POST","url":url,"body":body});
        serde_json::to_writer(&mut *checked, &line)?;
        checked.push(b'\n');
    }
    Ok(())
}

async fn upload(State(state): State<Arc<Gateway>>, request: Request) -> Response {
    let api = Api::Chat;
    let headers = request.headers().clone();
    let mut caller = match find_caller(&state, &headers, api).await {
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
        let purpose = &form.fields["purpose"];
        let for_search = purpose == "assistants" || purpose == "user_data";
        if purpose != "batch" && !for_search {
            return Err(Refusal::invalid(
                "This gateway keeps files for batches and vector stores, so purpose must be batch \
                 or assistants. Send images and audio with the requests that use them.",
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
                Ok((for_search, fields, file.filename, pieces))
            }
            _ => Err(Refusal::invalid("Send one file in the form field `file`.")),
        }
    };
    let (for_search, fields, filename, pieces) = match read.await {
        Ok(read) => read,
        Err(refusal) => return refuse(&state, api, &caller, refusal),
    };
    if for_search {
        return upload_for_search(&state, &caller, &headers, (fields, filename, pieces)).await;
    }
    let mut checker = Checker::new(state.clone(), caller.clone(), headers.clone());
    let checked = tokio::task::spawn_blocking(move || {
        let checked = check(&mut checker, pieces);
        (checked, checker)
    });
    let (body, endpoint, mut checker) = match checked.await {
        Ok((Ok((body, endpoint)), checker)) => (body, endpoint, checker),
        Ok((Err(err), checker)) => return checker.refuse(api, &caller, err),
        Err(_) => return internal(api),
    };
    let (route, settings, reserve, said) = match checker.finish() {
        Ok(checked) => checked,
        Err(err) => return refuse(&state, api, &caller, Refusal::invalid(format!("{err:#}"))),
    };
    if let Err(response) = said.apply(&state, api, &mut caller).await {
        return response;
    }
    // Nothing is uploaded that the budget can't cover now. The batch itself reserves the money.
    let claim = Claim {
        retry_of: None,
        alias: route.clone(),
        served: (&settings).into(),
        reserve,
        record_shortfall: true,
        least: None,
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
    if let Some(notes) = checker.notes() {
        state.ledger.note_guardrails(&request_id, &notes);
    }
    let sent = send_file(&state, &settings, &headers, (fields, filename, body));
    let object = match sent.await {
        Ok(object) => object,
        Err(response) => return with_request_id(response, &request_id),
    };
    let file = StoredFile {
        route,
        settings,
        endpoint: Some(endpoint),
        reserve: Some(reserve),
        object: object.clone(),
        said,
    };
    let ledger = state.ledger.clone();
    let saved = database(move || ledger.write(move |db| save(db, &caller.name, &file)));
    if saved.await.is_err() {
        return internal(api);
    }
    with_request_id(Json(object).into_response(), &request_id)
}

/// Uploads a file as it is.
async fn send_file(
    state: &Gateway,
    route: &RouteSettings,
    headers: &HeaderMap,
    (fields, filename, body): (Vec<(String, String)>, String, Vec<u8>),
) -> Result<Value, Response> {
    let url = format!("{}/files", route.openai_root());
    let sent = upstream::call(state, route, Method::POST, &url, headers, |request| {
        let length = body.len() as u64;
        let file = Part::stream_with_length(body, length).file_name(filename);
        let form = fields
            .into_iter()
            .fold(Form::new(), |form, (name, value)| form.text(name, value));
        request.multipart(form.part("file", file))
    });
    answer(sent.await, Api::Chat).await
}

/// Runs the guardrails on a file. They can read plain text; other kinds are refused while a
/// guardrail is strict about what it can't read.
async fn guarded(
    state: &Arc<Gateway>,
    caller: &Caller,
    headers: &HeaderMap,
    model: &str,
    bytes: Vec<u8>,
) -> Result<Vec<u8>, Stop> {
    let (live, model) = (state.live(), model.to_owned());
    let guard = guard_for(state, &live, caller, headers, model, &mut Value::Null)?;
    let Some(guard) = guard.filter(|guard| guard.reads_texts()) else {
        return Ok(bytes);
    };
    const MOST: usize = 8 * uploads::MIB;
    let text = match String::from_utf8(bytes) {
        Ok(text) if text.len() <= MOST => text,
        Ok(text) => {
            guard.unread("a text file of over 8 MB")?;
            return Ok(text.into_bytes());
        }
        Err(other) => {
            guard.unread("files that aren't plain text")?;
            return Ok(other.into_bytes());
        }
    };
    let mut body = json!({"input":text});
    guard.request(&mut body).await?;
    let text = body["input"].as_str().unwrap_or_default();
    Ok(text.as_bytes().to_vec())
}

/// Who uploaded a file through this gateway, and to where. None if nobody did.
pub async fn owner(state: &Gateway, id: &str) -> Result<Option<(String, RouteSettings)>> {
    let (ledger, id) = (state.ledger.clone(), id.to_owned());
    database(move || owned(&ledger, &id)).await
}

pub fn owned(ledger: &Ledger, id: &str) -> Result<Option<(String, RouteSettings)>> {
    let args = args![id];
    ledger.read(move |db: &mut Db| {
        let rows = db.query("SELECT app, settings FROM gateway_files WHERE id=?1", args)?;
        let owner = rows.first().map(|row| {
            let settings = serde_json::from_str(&row.get::<String>(1)?)?;
            Ok((row.get(0)?, settings))
        });
        owner.transpose()
    })
}

/// Files for vector stores cost nothing until they are in one.
async fn upload_for_search(
    state: &Arc<Gateway>,
    caller: &Caller,
    headers: &HeaderMap,
    (fields, filename, pieces): (Vec<(String, String)>, String, Vec<Bytes>),
) -> Response {
    let config = state.config();
    let Some((name, route)) = vector_stores::route_for_files(&config, caller) else {
        return vector_stores::off();
    };
    let bytes = match guarded(state, caller, headers, &route.model, pieces.concat()).await {
        Ok(bytes) => bytes,
        Err(stop) => return error(Api::Chat, stop.status(), stop.code, &stop.message),
    };
    let sent = send_file(state, route, headers, (fields, filename, bytes));
    let object = match sent.await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let file = StoredFile {
        route: name.clone(),
        settings: route.clone(),
        endpoint: None,
        reserve: None,
        object: object.clone(),
        said: Said::default(),
    };
    let (ledger, app) = (state.ledger.clone(), caller.name.clone());
    match database(move || ledger.write(move |db| save(db, &app, &file))).await {
        Ok(()) => Json(object).into_response(),
        Err(_) => internal(Api::Chat),
    }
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
        "NOT (id LIKE 'cntr!_%' ESCAPE '!' OR id LIKE 'container!_%' ESCAPE '!')",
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
        Ok(Some(file)) if !is_machine(&id) => Json(file.object).into_response(),
        Ok(_) => not_found(api, "file"),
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
        Ok(Some(file)) if !is_machine(&id) => file,
        Ok(_) => return not_found(api, "file"),
        Err(_) => return internal(api),
    };
    let url = format!("{}/content", address(&file.settings, &id));
    if file.settings.provider == Provider::Anthropic {
        return made(&state, &headers, &caller, &file.settings, &url).await;
    }
    let sent = upstream::call(&state, &file.settings, Method::GET, &url, &headers, |get| {
        get
    });
    pass_on_lines(&state, &headers, &caller, sent.await, api).await
}

/// Files that code made on OpenAI's machines, by the ID of the machine.
async fn made_there(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    uri: Uri,
    Path(path): Path<Vec<String>>,
) -> Response {
    let api = Api::Responses;
    let caller = match find_caller(&state, &headers, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let id = path.first().map_or("", String::as_str);
    let settings = match find(&state, &caller.name, id).await {
        Ok(Some(machine)) if id.starts_with("cntr_") => machine.settings,
        Ok(_) => return not_found(api, "container"),
        Err(_) => return internal(api),
    };
    let mut url = format!("{}/containers/{id}/files", settings.openai_root());
    if let Some(file) = path.get(1) {
        let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
        if !file.bytes().all(is_plain) {
            return not_found(api, "file");
        }
        url = format!("{url}/{file}");
    }
    if uri.path().ends_with("/content") {
        return made(&state, &headers, &caller, &settings, &(url + "/content")).await;
    }
    if let Some(query) = uri.query() {
        url = format!("{url}?{query}");
    }
    let sent = upstream::call(&state, &settings, Method::GET, &url, &headers, |get| get);
    pass_on(sent.await, api).await
}

/// Passes on a file that a model made. Guardrails check it like one that a client sends.
async fn made(
    state: &Arc<Gateway>,
    headers: &HeaderMap,
    caller: &Caller,
    route: &RouteSettings,
    url: &str,
) -> Response {
    let api = Api::Responses;
    let live = state.live();
    let nothing = &mut Value::Null;
    let is_guarded = match guard_for(state, &live, caller, headers, String::new(), nothing) {
        Ok(guard) => guard.is_some_and(|guard| guard.reads_texts()),
        Err(stop) => return error(api, stop.status(), stop.code, &stop.message),
    };
    let asked = with_files(headers);
    let sent = upstream::call(state, route, Method::GET, url, &asked, |get| get).await;
    let response = match sent {
        Ok(response) if response.status().is_success() && is_guarded => response,
        sent => return pass_on(sent, api).await,
    };
    let kind = response.headers().get(header::CONTENT_TYPE).cloned();
    let Ok(bytes) = response.bytes().await else {
        return unavailable(api);
    };
    match guarded(state, caller, headers, &route.model, bytes.to_vec()).await {
        Ok(bytes) => {
            let mut output = bytes.into_response();
            if let Some(kind) = kind {
                output.headers_mut().insert(header::CONTENT_TYPE, kind);
            }
            output
        }
        Err(stop) => error(api, stop.status(), stop.code, &stop.message),
    }
}

/// Passes on the results of a batch. Guardrails check each answer.
pub async fn pass_on_lines(
    state: &Gateway,
    headers: &HeaderMap,
    caller: &Caller,
    sent: Result<reqwest::Response, upstream::SendError>,
    api: Api,
) -> Response {
    let live = state.live();
    let mut nothing = Value::Null;
    let guard = match guard_for(state, &live, caller, headers, String::new(), &mut nothing) {
        Ok(guard) => guard.filter(|guard| guard.follows_answers()),
        Err(stop) => return error(api, stop.status(), stop.code, &stop.message),
    };
    let Some(guard) = guard else {
        return pass_on(sent, api).await;
    };
    let response = match sent {
        Ok(response) if response.status().is_success() => response,
        sent => return pass_on(sent, api).await,
    };
    let kind = response.headers().get(header::CONTENT_TYPE).cloned();
    let (send, receive) = mpsc::channel::<Result<Bytes, io::Error>>(4);
    tokio::spawn(async move {
        let mut pieces = response.bytes_stream();
        let mut rest = Vec::new();
        loop {
            let piece = pieces.next().await;
            let is_last = piece.is_none();
            let piece = match piece {
                Some(Ok(piece)) => piece,
                Some(Err(_)) => {
                    let _ = send
                        .send(Err(io::Error::other("the stream was interrupted")))
                        .await;
                    return;
                }
                None => Bytes::from_static(b"\n"),
            };
            let mut lines: Vec<Vec<u8>> = Vec::new();
            let _ = each_line(&mut rest, &piece, |line| {
                lines.push(line.to_vec());
                Ok(())
            });
            for line in lines {
                let mut line = checked_line(&guard, line).await;
                line.push(b'\n');
                if send.send(Ok(line.into())).await.is_err() {
                    return;
                }
            }
            if is_last {
                return;
            }
        }
    });
    let mut output = Body::from_stream(ReceiverStream::new(receive)).into_response();
    if let Some(kind) = kind {
        output.headers_mut().insert(header::CONTENT_TYPE, kind);
    }
    output
}

/// One result of a batch, as OpenAI or Anthropic writes it.
async fn checked_line(guard: &Guard, line: Vec<u8>) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<Value>(&line) else {
        return line;
    };
    for place in ["/response/body", "/result/message"] {
        let Some(answer) = value.pointer_mut(place) else {
            continue;
        };
        if let Err(stop) = guard.answer(answer).await {
            let error = json!({"type":stop.code,"code":stop.code,"message":stop.message});
            let id = value["custom_id"].take();
            value = match place {
                "/response/body" => json!({"custom_id":id,"response":null,"error":error}),
                _ => json!({"custom_id":id,"result":{"type":"errored",
                    "error":{"type":"error","error":error}}}),
            };
            break;
        }
    }
    value.to_string().into_bytes()
}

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
    if is_machine(&id) {
        return not_found(api, "file");
    }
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
    let url = address(&file.settings, &id);
    let headers = with_files(&headers);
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
            db.execute("DELETE FROM gateway_files WHERE id=?1", args![id.clone()])?;
            db.execute("DELETE FROM gateway_file_labels WHERE id=?1", args![id])?;
            Ok(())
        })
    });
    match forgotten.await {
        Ok(()) => Json(object).into_response(),
        Err(_) => internal(api),
    }
}

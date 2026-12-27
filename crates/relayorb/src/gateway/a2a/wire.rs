//! The A2A protocol. Inside the gateway everything is in the form of version 1.0. Clients and
//! agents of version 0.3 get what they say and hear translated.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::account::Heard;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Version {
    #[serde(rename = "0.3")]
    Old,
    #[default]
    #[serde(rename = "1.0")]
    New,
}

impl Version {
    /// The version that a header or a card names. None if the gateway doesn't know it.
    pub fn read(text: &str) -> Option<Self> {
        let text = text.trim();
        match text.split('.').next() {
            Some("1") => Some(Self::New),
            // Whoever says nothing is from before the header existed.
            Some("") => Some(Self::Old),
            Some("0") if text.starts_with("0.3") || text.starts_with("0.2") => Some(Self::Old),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Old => "0.3",
            Self::New => "1.0",
        }
    }
}

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL: i64 = -32603;
/// The gateway itself said no. The protocol leaves this code to servers.
pub const REFUSED: i64 = -32000;
pub const TASK_NOT_FOUND: i64 = -32001;
pub const NOT_CANCELABLE: i64 = -32002;
pub const UNSUPPORTED: i64 = -32004;
pub const INVALID_ANSWER: i64 = -32006;
pub const NO_EXTENDED_CARD: i64 = -32007;
pub const VERSION_UNKNOWN: i64 = -32009;

/// The protocol's errors: the code, the reason, and the status over plain HTTP.
const ERRORS: [(i64, &str, u16, &str); 9] = [
    (TASK_NOT_FOUND, "TASK_NOT_FOUND", 404, "NOT_FOUND"),
    (
        NOT_CANCELABLE,
        "TASK_NOT_CANCELABLE",
        400,
        "FAILED_PRECONDITION",
    ),
    (
        -32003,
        "PUSH_NOTIFICATION_NOT_SUPPORTED",
        400,
        "FAILED_PRECONDITION",
    ),
    (
        UNSUPPORTED,
        "UNSUPPORTED_OPERATION",
        400,
        "FAILED_PRECONDITION",
    ),
    (
        -32005,
        "CONTENT_TYPE_NOT_SUPPORTED",
        400,
        "INVALID_ARGUMENT",
    ),
    (INVALID_ANSWER, "INVALID_AGENT_RESPONSE", 500, "INTERNAL"),
    (
        NO_EXTENDED_CARD,
        "EXTENDED_AGENT_CARD_NOT_CONFIGURED",
        400,
        "FAILED_PRECONDITION",
    ),
    (
        -32008,
        "EXTENSION_SUPPORT_REQUIRED",
        400,
        "FAILED_PRECONDITION",
    ),
    (
        VERSION_UNKNOWN,
        "VERSION_NOT_SUPPORTED",
        400,
        "FAILED_PRECONDITION",
    ),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub code: i64,
    pub message: String,
    pub data: Option<Box<Value>>,
    /// Why the gateway refused, for programs, and the status that says so over plain HTTP.
    pub refusal: Option<(&'static str, StatusCode)>,
}

pub type Answer = Result<Value, Problem>;

impl Problem {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
            refusal: None,
        }
    }

    pub fn refused(reason: &'static str, status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            refusal: Some((reason, status)),
            ..Self::new(REFUSED, message)
        }
    }

    pub fn no_task(id: &str) -> Self {
        let id: String = id.chars().take(200).collect();
        Self::new(TASK_NOT_FOUND, format!("Task not found: {id}"))
    }

    fn details(&self) -> Value {
        let info = |reason: &str, domain: &str| {
            json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":reason,
                "domain":domain}])
        };
        match (&self.data, self.refusal) {
            (Some(data), _) => (**data).clone(),
            (None, Some((reason, status))) => {
                let mut why = info(&reason.to_ascii_uppercase(), "relayorb.com");
                if status == StatusCode::TOO_MANY_REQUESTS {
                    let retry = json!({"@type":"type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay":"60s"});
                    why.as_array_mut()
                        .into_iter()
                        .for_each(|all| all.push(retry.clone()));
                }
                why
            }
            (None, None) => ERRORS
                .iter()
                .find(|(code, ..)| *code == self.code)
                .map_or(Value::Null, |(_, reason, ..)| {
                    info(reason, "a2a-protocol.org")
                }),
        }
    }

    pub fn status(&self) -> StatusCode {
        if let Some((_, status)) = self.refusal {
            return status;
        }
        let known = ERRORS.iter().find(|(code, ..)| *code == self.code);
        let status = match (known, self.code) {
            (Some((_, _, status, _)), _) => *status,
            (None, PARSE_ERROR | INVALID_REQUEST | INVALID_PARAMS) => 400,
            (None, METHOD_NOT_FOUND) => 404,
            _ => 500,
        };
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    pub fn rpc(&self) -> Value {
        let mut error = json!({"code":self.code,"message":self.message});
        let details = self.details();
        if !details.is_null() {
            error["data"] = details;
        }
        error
    }

    /// As the binding over plain HTTP has it.
    pub fn rest(&self) -> Value {
        let status = self.status();
        let name = ERRORS.iter().find(|(code, ..)| *code == self.code);
        let name = match (name, status.as_u16()) {
            (Some((.., name)), _) => name,
            (None, 400) => "INVALID_ARGUMENT",
            (None, 401) => "UNAUTHENTICATED",
            (None, 402 | 429) => "RESOURCE_EXHAUSTED",
            (None, 403) => "PERMISSION_DENIED",
            (None, 404) => "NOT_FOUND",
            _ => "INTERNAL",
        };
        let mut error = json!({"code":status.as_u16(),"status":name,"message":self.message});
        let details = self.details();
        if details.is_array() {
            error["details"] = details;
        }
        json!({"error":error})
    }

    /// Reads an agent's error, in either form.
    pub fn read(error: &Value) -> Self {
        let message = error["message"].as_str().filter(|text| !text.is_empty());
        let message = message.unwrap_or("The agent failed and gave no reason.");
        let details = [&error["details"], &error["data"]]
            .into_iter()
            .find(|details| details.is_array());
        let reason = details.and_then(|details| {
            let mut all = details.as_array().into_iter().flatten();
            all.find_map(|it| it["reason"].as_str())
        });
        let by_reason = reason.and_then(|reason| ERRORS.iter().find(|(_, own, ..)| *own == reason));
        let code = match (by_reason, error["code"].as_i64()) {
            (Some((code, ..)), _) => *code,
            (None, Some(code)) if code < 0 => code,
            (None, Some(400)) => INVALID_PARAMS,
            (None, Some(404)) => TASK_NOT_FOUND,
            _ => INTERNAL,
        };
        let data = match error.get("data").or(details) {
            None | Some(Value::Null) => None,
            Some(data) => Some(data.clone()),
        };
        Self {
            data: data.map(Box::new),
            ..Self::new(code, message)
        }
    }
}

/// What a client can ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Send,
    Stream,
    Get,
    List,
    Cancel,
    Subscribe,
    AddWebhook,
    GetWebhook,
    ListWebhooks,
    DeleteWebhook,
    Card,
}

const METHODS: [(Method, &str, &str); 11] = [
    (Method::Send, "SendMessage", "message/send"),
    (Method::Stream, "SendStreamingMessage", "message/stream"),
    (Method::Get, "GetTask", "tasks/get"),
    (Method::List, "ListTasks", "tasks/list"),
    (Method::Cancel, "CancelTask", "tasks/cancel"),
    (Method::Subscribe, "SubscribeToTask", "tasks/resubscribe"),
    (
        Method::AddWebhook,
        "CreateTaskPushNotificationConfig",
        "tasks/pushNotificationConfig/set",
    ),
    (
        Method::GetWebhook,
        "GetTaskPushNotificationConfig",
        "tasks/pushNotificationConfig/get",
    ),
    (
        Method::ListWebhooks,
        "ListTaskPushNotificationConfigs",
        "tasks/pushNotificationConfig/list",
    ),
    (
        Method::DeleteWebhook,
        "DeleteTaskPushNotificationConfig",
        "tasks/pushNotificationConfig/delete",
    ),
    (
        Method::Card,
        "GetExtendedAgentCard",
        "agent/getAuthenticatedExtendedCard",
    ),
];

impl Method {
    /// The method with this name, and the version that has it.
    pub fn read(name: &str) -> Option<(Self, Version)> {
        METHODS.iter().find_map(|(method, new, old)| match name {
            _ if name == *new => Some((*method, Version::New)),
            _ if name == *old => Some((*method, Version::Old)),
            _ => None,
        })
    }

    pub fn name(self, version: Version) -> &'static str {
        let known = METHODS.iter().find(|(method, ..)| *method == self);
        known.map_or("", |(_, new, old)| match version {
            Version::New => new,
            Version::Old => old,
        })
    }

    pub fn streams(self) -> bool {
        matches!(self, Self::Stream | Self::Subscribe)
    }
}

/// Moves a field, unless it isn't there.
fn take(from: &mut Map<String, Value>, name: &str) -> Option<Value> {
    from.shift_remove(name).filter(|value| !value.is_null())
}

fn rename(fields: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(value) = take(fields, from) {
        fields.insert(to.to_owned(), value);
    }
}

fn each(fields: &mut Map<String, Value>, name: &str, change: fn(&mut Value)) {
    if let Some(Value::Array(items)) = fields.get_mut(name) {
        items.iter_mut().for_each(change);
    }
}

fn inside(fields: &mut Map<String, Value>, name: &str, change: fn(&mut Value)) {
    if let Some(value) = fields.get_mut(name).filter(|value| value.is_object()) {
        change(value);
    }
}

/// `input-required` as `TASK_STATE_INPUT_REQUIRED`.
fn state_up(state: &str) -> String {
    match state {
        "unknown" => "TASK_STATE_UNSPECIFIED".to_owned(),
        _ if state.starts_with("TASK_STATE_") => state.to_owned(),
        _ => format!(
            "TASK_STATE_{}",
            state.to_ascii_uppercase().replace('-', "_")
        ),
    }
}

fn state_down(state: &str) -> String {
    match state.strip_prefix("TASK_STATE_") {
        Some("UNSPECIFIED") => "unknown".to_owned(),
        Some(state) => state.to_ascii_lowercase().replace('_', "-"),
        None => state.to_owned(),
    }
}

pub fn part_up(part: &mut Value) {
    let Some(fields) = part.as_object_mut() else {
        return;
    };
    fields.shift_remove("kind");
    if let Some(Value::Object(mut file)) = take(fields, "file") {
        if let Some(bytes) = take(&mut file, "bytes") {
            fields.insert("raw".into(), bytes);
        }
        if let Some(uri) = take(&mut file, "uri") {
            fields.insert("url".into(), uri);
        }
        if let Some(kind) = take(&mut file, "mimeType") {
            fields.insert("mediaType".into(), kind);
        }
        if let Some(name) = take(&mut file, "name") {
            fields.insert("filename".into(), name);
        }
    }
}

pub fn part_down(part: &mut Value) {
    let Some(fields) = part.as_object_mut() else {
        return;
    };
    let kind = take(fields, "mediaType");
    let name = take(fields, "filename");
    let file = match (take(fields, "raw"), take(fields, "url")) {
        (Some(bytes), _) => Some(json!({"bytes":bytes})),
        (None, Some(uri)) => Some(json!({"uri":uri})),
        (None, None) => None,
    };
    if let Some(mut file) = file {
        if let Some(kind) = kind {
            file["mimeType"] = kind;
        }
        if let Some(name) = name {
            file["name"] = name;
        }
        fields.insert("kind".into(), "file".into());
        fields.insert("file".into(), file);
    } else if let Some(data) = fields.get_mut("data") {
        // The older version has only objects here.
        if !data.is_object() {
            *data = json!({"value":data.take()});
        }
        fields.insert("kind".into(), "data".into());
    } else {
        fields.entry("text").or_insert_with(|| "".into());
        fields.insert("kind".into(), "text".into());
    }
}

pub fn message_up(message: &mut Value) {
    let Some(fields) = message.as_object_mut() else {
        return;
    };
    fields.shift_remove("kind");
    if let Some(role) = fields.get_mut("role") {
        let new = match role.as_str() {
            Some("user") => "ROLE_USER",
            Some("agent") => "ROLE_AGENT",
            Some(role) => role,
            None => "",
        };
        *role = new.to_owned().into();
    }
    each(fields, "parts", part_up);
}

pub fn message_down(message: &mut Value) {
    let Some(fields) = message.as_object_mut() else {
        return;
    };
    fields.insert("kind".into(), "message".into());
    let role = match fields.get("role").and_then(Value::as_str) {
        Some("ROLE_USER" | "user") => "user",
        _ => "agent",
    };
    fields.insert("role".into(), role.into());
    // Fields that are empty are left out by some.
    for name in ["contextId", "taskId"] {
        if fields.get(name) == Some(&json!("")) {
            fields.shift_remove(name);
        }
    }
    fields.entry("parts").or_insert_with(|| json!([]));
    each(fields, "parts", part_down);
}

fn status_up(status: &mut Value) {
    if let Some(fields) = status.as_object_mut() {
        if let Some(state) = fields.get_mut("state") {
            *state = state_up(state.as_str().unwrap_or("unknown")).into();
        }
        inside(fields, "message", message_up);
    }
}

fn status_down(status: &mut Value) {
    if let Some(fields) = status.as_object_mut() {
        let state = fields.get("state").and_then(Value::as_str);
        let state = state_down(state.unwrap_or("TASK_STATE_UNSPECIFIED"));
        fields.insert("state".into(), state.into());
        inside(fields, "message", message_down);
    }
}

fn artifact_up(artifact: &mut Value) {
    if let Some(fields) = artifact.as_object_mut() {
        each(fields, "parts", part_up);
    }
}

fn artifact_down(artifact: &mut Value) {
    if let Some(fields) = artifact.as_object_mut() {
        fields.entry("parts").or_insert_with(|| json!([]));
        each(fields, "parts", part_down);
    }
}

pub fn task_up(task: &mut Value) {
    if let Some(fields) = task.as_object_mut() {
        fields.shift_remove("kind");
        inside(fields, "status", status_up);
        each(fields, "artifacts", artifact_up);
        each(fields, "history", message_up);
    }
}

pub fn task_down(task: &mut Value) {
    if let Some(fields) = task.as_object_mut() {
        fields.insert("kind".into(), "task".into());
        // Both are always there in the older version.
        for name in ["id", "contextId"] {
            fields.entry(name).or_insert_with(|| "".into());
        }
        inside(fields, "status", status_down);
        each(fields, "artifacts", artifact_down);
        each(fields, "history", message_down);
    }
}

/// An event of a stream, or the answer to a message, which looks the same in version 1.0.
pub fn event_up(mut event: Value) -> Value {
    match event["kind"].as_str() {
        Some("message") => {
            message_up(&mut event);
            json!({"message":event})
        }
        Some("task") => {
            task_up(&mut event);
            json!({"task":event})
        }
        Some("status-update") => {
            if let Some(fields) = event.as_object_mut() {
                fields.shift_remove("kind");
                fields.shift_remove("final");
                inside(fields, "status", status_up);
            }
            json!({"statusUpdate":event})
        }
        Some("artifact-update") => {
            if let Some(fields) = event.as_object_mut() {
                fields.shift_remove("kind");
                inside(fields, "artifact", artifact_up);
            }
            json!({"artifactUpdate":event})
        }
        _ => event,
    }
}

pub fn event_down(mut event: Value) -> Value {
    if let Some(message) = event.get_mut("message").filter(|it| it.is_object()) {
        message_down(message);
        return message.take();
    }
    if let Some(task) = event.get_mut("task").filter(|it| it.is_object()) {
        task_down(task);
        return task.take();
    }
    if let Some(update) = event.get_mut("statusUpdate").filter(|it| it.is_object()) {
        let ends = state_of(&json!({"statusUpdate":update})).is_some_and(|state| pauses(&state));
        if let Some(fields) = update.as_object_mut() {
            fields.insert("kind".into(), "status-update".into());
            fields.insert("final".into(), ends.into());
            inside(fields, "status", status_down);
        }
        return update.take();
    }
    if let Some(update) = event.get_mut("artifactUpdate").filter(|it| it.is_object()) {
        if let Some(fields) = update.as_object_mut() {
            fields.insert("kind".into(), "artifact-update".into());
            inside(fields, "artifact", artifact_down);
        }
        return update.take();
    }
    event
}

/// The state that an event tells of.
pub fn state_of(event: &Value) -> Option<String> {
    let state = ["/task/status/state", "/statusUpdate/status/state"]
        .iter()
        .find_map(|place| event.pointer(place)?.as_str());
    state.map(str::to_owned)
}

/// Whether a task in this state is over for good.
pub fn is_final(state: &str) -> bool {
    matches!(
        state,
        "TASK_STATE_COMPLETED"
            | "TASK_STATE_FAILED"
            | "TASK_STATE_CANCELED"
            | "TASK_STATE_REJECTED"
    )
}

/// Whether the agent does nothing more until someone writes to it.
pub fn pauses(state: &str) -> bool {
    is_final(state)
        || matches!(
            state,
            "TASK_STATE_INPUT_REQUIRED" | "TASK_STATE_AUTH_REQUIRED"
        )
}

fn webhook_up(config: &mut Value) {
    // {taskId, pushNotificationConfig: {…}}
    if let Some(mut own) = config
        .as_object_mut()
        .and_then(|fields| take(fields, "pushNotificationConfig"))
    {
        own["taskId"] = config["taskId"].take();
        *config = own;
    }
    if let Some(fields) = config.as_object_mut() {
        inside(fields, "authentication", |it| {
            if let Some(Value::Array(schemes)) =
                it.as_object_mut().and_then(|it| take(it, "schemes"))
            {
                it["scheme"] = schemes.into_iter().next().unwrap_or_default();
            }
        });
    }
}

fn webhook_down(config: &mut Value) {
    let task = config["taskId"].take();
    if let Some(fields) = config.as_object_mut() {
        fields.shift_remove("taskId");
        fields.shift_remove("tenant");
        inside(fields, "authentication", |it| {
            if let Some(scheme) = it.as_object_mut().and_then(|it| take(it, "scheme")) {
                it["schemes"] = json!([scheme]);
            }
        });
    }
    *config = json!({"taskId":task,"pushNotificationConfig":config.take()});
}

/// What a client of the older version asks, as the newer one has it.
pub fn params_up(method: Method, mut params: Value) -> Value {
    let Some(fields) = params.as_object_mut() else {
        return params;
    };
    match method {
        Method::Send | Method::Stream => {
            inside(fields, "message", message_up);
            inside(fields, "configuration", |it| {
                if let Some(fields) = it.as_object_mut() {
                    if let Some(blocking) = take(fields, "blocking") {
                        fields.insert("returnImmediately".into(), (blocking == false).into());
                    }
                    if let Some(mut own) = take(fields, "pushNotificationConfig") {
                        webhook_up(&mut own);
                        fields.insert("taskPushNotificationConfig".into(), own);
                    }
                }
            });
        }
        Method::List => {
            if let Some(status) = fields.get_mut("status") {
                *status = state_up(status.as_str().unwrap_or("unknown")).into();
            }
        }
        Method::AddWebhook => webhook_up(&mut params),
        Method::GetWebhook | Method::DeleteWebhook => {
            // Here `id` is the task's.
            rename(fields, "id", "taskId");
            rename(fields, "pushNotificationConfigId", "id");
        }
        Method::ListWebhooks => rename(fields, "id", "taskId"),
        Method::Get | Method::Cancel | Method::Subscribe | Method::Card => {}
    }
    params
}

/// What the gateway asks an agent of the older version.
pub fn params_down(method: Method, mut params: Value) -> Value {
    if let (Method::Send | Method::Stream, Some(fields)) = (method, params.as_object_mut()) {
        inside(fields, "message", message_down);
        inside(fields, "configuration", |it| {
            if let Some(fields) = it.as_object_mut() {
                let returns = take(fields, "returnImmediately");
                fields.insert("blocking".into(), (returns != Some(true.into())).into());
            }
        });
    }
    params
}

/// An agent's answer in the older version, as the newer one has it.
pub fn result_up(method: Method, mut result: Value) -> Value {
    match method {
        Method::Send => event_up(result),
        Method::Get | Method::Cancel => {
            task_up(&mut result);
            result
        }
        _ => result,
    }
}

/// An answer for a client of the older version.
pub fn result_down(method: Method, mut result: Value) -> Value {
    match method {
        Method::Send => return event_down(result),
        Method::Get | Method::Cancel => task_down(&mut result),
        Method::List => {
            if let Some(fields) = result.as_object_mut() {
                each(fields, "tasks", task_down);
            }
        }
        Method::AddWebhook | Method::GetWebhook => webhook_down(&mut result),
        Method::ListWebhooks => {
            let mut all = result["configs"].take();
            all.as_array_mut()
                .into_iter()
                .flatten()
                .for_each(webhook_down);
            return if all.is_array() { all } else { json!([]) };
        }
        Method::DeleteWebhook => return Value::Null,
        Method::Card | Method::Stream | Method::Subscribe => {}
    }
    result
}

/// All that people wrote in a message, a status or an artifact, by the size of the text.
pub fn text_bytes(value: &Value) -> usize {
    plain(value).len()
}

/// The texts of a message or an artifact with nothing between them, so that it doesn't matter in
/// how many pieces they came.
pub fn plain(value: &Value) -> String {
    texts(value).collect()
}

fn texts(value: &Value) -> impl Iterator<Item = String> + '_ {
    let parts = value["parts"].as_array().into_iter().flatten();
    parts.filter_map(|part| match (&part["text"], &part["data"]) {
        (Value::String(text), _) => Some(text.clone()),
        (_, Value::Null) => None,
        (_, data) => Some(data.to_string()),
    })
}

/// The text of a message or an artifact.
pub fn text(value: &Value) -> String {
    texts(value).collect::<Vec<_>>().join("\n")
}

/// Puts a task together from the events of a stream.
#[derive(Default)]
pub struct Tally {
    /// The whole answer so far: a message or a task.
    pub whole: Value,
    /// Artifacts that go on from before this stream.
    more: BTreeSet<String>,
}

impl Tally {
    pub fn add(&mut self, event: &Value) {
        if event["message"].is_object() || event["task"].is_object() {
            self.whole = event.clone();
            self.more.clear();
            return;
        }
        if !self.whole["task"].is_object() {
            let update = [&event["statusUpdate"], &event["artifactUpdate"]]
                .into_iter()
                .find(|update| update.is_object());
            let Some(update) = update else {
                return;
            };
            self.whole = json!({"task":{"id":update["taskId"],"contextId":update["contextId"],
                "status":{"state":"TASK_STATE_WORKING"}}});
        }
        let task = &mut self.whole["task"];
        if event["statusUpdate"]["status"].is_object() {
            task["status"] = event["statusUpdate"]["status"].clone();
        }
        let update = &event["artifactUpdate"];
        if update["artifact"].is_object() {
            if !task["artifacts"].is_array() {
                task["artifacts"] = json!([]);
            }
            let Some(all) = task["artifacts"].as_array_mut() else {
                return;
            };
            let new = &update["artifact"];
            let known = all
                .iter_mut()
                .find(|it| it["artifactId"] == new["artifactId"]);
            match known {
                Some(known) if update["append"] == true => {
                    let more = new["parts"].as_array().cloned().unwrap_or_default();
                    if let Some(parts) = known["parts"].as_array_mut() {
                        parts.extend(more);
                    }
                }
                Some(known) => {
                    self.more.remove(&new["artifactId"].to_string());
                    *known = new.clone();
                }
                None => {
                    if update["append"] == true {
                        self.more.insert(new["artifactId"].to_string());
                    }
                    all.push(new.clone());
                }
            }
        }
    }

    pub fn heard(&self) -> Heard {
        Heard::of(&self.whole, &self.more)
    }
}

/// What an agent answered, as one text.
pub fn answer_text(whole: &Value) -> String {
    if whole["message"].is_object() {
        return text(&whole["message"]);
    }
    let task = &whole["task"];
    let artifacts = task["artifacts"].as_array().into_iter().flatten().map(text);
    let all: Vec<String> = artifacts.filter(|text| !text.is_empty()).collect();
    if all.is_empty() {
        text(&task["status"]["message"])
    } else {
        all.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::a2a::account::Account;

    #[test]
    fn both_versions_say_the_same() {
        let old = json!({"kind":"task","id":"t","contextId":"c",
            "status":{"state":"input-required","message":{"kind":"message","messageId":"m",
                "role":"agent","parts":[{"kind":"text","text":"Which?"}]}},
            "artifacts":[{"artifactId":"a","parts":[
                {"kind":"file","file":{"bytes":"aGk=","mimeType":"text/plain","name":"hi.txt"}},
                {"kind":"file","file":{"uri":"https://example.com/x"}},
                {"kind":"data","data":{"n":1}}]}]});
        let new = event_up(old.clone());
        assert_eq!(new["task"]["status"]["state"], "TASK_STATE_INPUT_REQUIRED");
        assert_eq!(new["task"]["status"]["message"]["role"], "ROLE_AGENT");
        assert_eq!(
            new["task"]["artifacts"][0]["parts"],
            json!([{"raw":"aGk=","mediaType":"text/plain","filename":"hi.txt"},
                {"url":"https://example.com/x"},{"data":{"n":1}}])
        );
        assert!(!new.to_string().contains("kind"));
        assert_eq!(event_down(new), old);

        let update = json!({"kind":"status-update","taskId":"t","contextId":"c","final":true,
            "status":{"state":"completed"}});
        let new = event_up(update.clone());
        assert_eq!(state_of(&new).unwrap(), "TASK_STATE_COMPLETED");
        assert_eq!(event_down(new), update);
        let update = json!({"kind":"artifact-update","taskId":"t","contextId":"c","append":true,
            "artifact":{"artifactId":"a","parts":[{"kind":"text","text":"x"}]}});
        assert_eq!(event_down(event_up(update.clone())), update);
    }

    #[test]
    fn requests_keep_their_meaning() {
        let old = json!({"message":{"kind":"message","messageId":"m","role":"user",
                "parts":[{"kind":"text","text":"hi"}]},
            "configuration":{"blocking":false,"pushNotificationConfig":{"id":"p",
                "url":"https://example.com","authentication":{"schemes":["Bearer"],
                    "credentials":"x"}}}});
        let new = params_up(Method::Send, old);
        assert_eq!(new["configuration"]["returnImmediately"], true);
        let webhook = &new["configuration"]["taskPushNotificationConfig"];
        assert_eq!(webhook["authentication"]["scheme"], "Bearer");
        let back = params_down(Method::Send, new);
        assert_eq!(back["configuration"]["blocking"], false);
        assert_eq!(back["message"]["role"], "user");

        let set = json!({"taskId":"t","pushNotificationConfig":{"id":"p","url":"https://x.y"}});
        let new = params_up(Method::AddWebhook, set.clone());
        assert_eq!(new, json!({"id":"p","url":"https://x.y","taskId":"t"}));
        assert_eq!(result_down(Method::AddWebhook, new), set);
        let get = json!({"id":"t","pushNotificationConfigId":"p"});
        assert_eq!(
            params_up(Method::GetWebhook, get),
            json!({"taskId":"t","id":"p"})
        );
    }

    #[test]
    fn versions_and_errors_are_read() {
        for (text, version) in [
            ("1.0", Some(Version::New)),
            ("", Some(Version::Old)),
            ("0.3.0", Some(Version::Old)),
            ("2.0", None),
            ("0.1", None),
        ] {
            assert_eq!(Version::read(text), version, "{text}");
        }
        let gone = Problem::no_task("t");
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
        assert_eq!(Problem::read(&gone.rest()["error"]).code, TASK_NOT_FOUND);
        assert_eq!(Problem::read(&gone.rpc()).code, TASK_NOT_FOUND);
        assert_eq!(gone.rpc()["data"][0]["reason"], "TASK_NOT_FOUND");
    }

    #[test]
    fn a_stream_adds_up_to_a_task() {
        let mut tally = Tally::default();
        for event in [
            json!({"task":{"id":"t","contextId":"c","status":{"state":"TASK_STATE_SUBMITTED"}}}),
            json!({"artifactUpdate":{"taskId":"t","contextId":"c",
                "artifact":{"artifactId":"a","parts":[{"text":"Hel"}]}}}),
            json!({"artifactUpdate":{"taskId":"t","contextId":"c","append":true,
                "artifact":{"artifactId":"a","parts":[{"text":"lo"}]}}}),
            json!({"statusUpdate":{"taskId":"t","contextId":"c",
                "status":{"state":"TASK_STATE_COMPLETED"}}}),
        ] {
            tally.add(&event);
        }
        assert_eq!(Account::default().charge(&tally.heard()), 5);
        assert_eq!(state_of(&tally.whole).unwrap(), "TASK_STATE_COMPLETED");
        assert_eq!(answer_text(&tally.whole), "Hel\nlo");
    }
}

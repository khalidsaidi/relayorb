//! Finds the texts in requests and answers, whatever API they belong to.
//!
//! Everything that isn't known to be structure counts as text, so that a kind of content that is
//! new here is checked too.

use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Where in the exchange a text is.
#[derive(
    Clone,
    Copy,
    Debug,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum Place {
    /// What goes to a model, except what tools returned.
    Prompts,
    /// What tools returned, on its way to a model.
    ToolResults,
    /// What a model wrote.
    Answers,
    /// What a tool is called with.
    ToolCalls,
}

/// Who wrote a text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    User,
    System,
    Assistant,
    Tool,
    /// The program that sent it, such as in the description of a tool.
    Program,
    /// The provider repeats the request.
    Echo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot {
    pub place: Place,
    pub by: By,
    /// What the name of its field says about the text.
    pub label: Option<Label>,
}

/// The name of a field in words, such as `card number`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    bytes: [u8; Label::MOST],
    len: usize,
}

impl Label {
    const MOST: usize = 80;

    fn new(text: &str) -> Option<Self> {
        let mut bytes = [0; Self::MOST];
        bytes
            .get_mut(..text.len())?
            .copy_from_slice(text.as_bytes());
        let len = text.len();
        Some(Self { bytes, len })
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

type Visit<'a> = &'a mut dyn FnMut(Spot, &mut String);

#[derive(Clone, Copy)]
struct At {
    spot: Spot,
    /// Whether this is an answer rather than a request.
    answer: bool,
    /// Inside a tool's own data every text counts, whatever its field is called.
    data: bool,
}

pub fn request(value: &mut Value, visit: Visit) {
    let at = |place, by| At {
        spot: Spot {
            place,
            by,
            label: None,
        },
        answer: false,
        data: false,
    };
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    for (name, value) in fields {
        let by = match name.as_str() {
            "model" | "stream" | "previous_response_id" | "conversation" | "include" => continue,
            "tools"
            | "functions"
            | "response_format"
            | "text"
            | "output_config"
            | "toolConfig"
            | "output_format"
            | "generationConfig"
            | "document_annotation_format"
            | "bbox_annotation_format" => {
                descriptions(value, visit);
                continue;
            }
            "system" | "instructions" | "systemInstruction" | "system_instruction" => By::System,
            "metadata" | "user" | "safety_identifier" | "prompt_cache_key" => By::Program,
            _ => By::User,
        };
        let at = At {
            // What is to be ranked can have fields of any name, and so can a prompt's variables.
            data: name == "documents",
            ..at(Place::Prompts, by)
        };
        let variables = value.get_mut("variables").filter(|_| name == "prompt");
        let Some(mut variables) = variables.map(Value::take) else {
            node(value, name, at, visit);
            continue;
        };
        node(&mut variables, "", At { data: true, ..at }, visit);
        node(value, name, at, visit);
        value["variables"] = variables;
    }
}

pub fn answer(value: &mut Value, visit: Visit) {
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    for (name, value) in fields {
        let by = match name.as_str() {
            "choices"
            | "content"
            | "output"
            | "candidates"
            | "text"
            | "segments"
            | "words"
            | "delta"
            | "item"
            | "part"
            | "content_block"
            | "transcript"
            | "pages"
            | "document_annotation" => By::Assistant,
            "model" | "usage" | "error" => continue,
            _ => By::Echo,
        };
        let spot = Spot {
            place: Place::Answers,
            by,
            label: None,
        };
        let at = At {
            spot,
            answer: true,
            data: false,
        };
        // A complete response inside an event.
        if name == "response" || name == "message" && value["content"].is_array() {
            answer(value, visit);
        } else {
            node(value, name, at, visit);
        }
    }
}

fn is_structure(name: &str) -> bool {
    matches!(
        name,
        "type"
            | "role"
            | "id"
            | "name"
            | "model"
            | "data"
            | "signature"
            | "thoughtSignature"
            | "encrypted_content"
            | "encrypted_stdout"
            | "media_type"
            | "mime_type"
            | "mimeType"
            | "url"
            | "uri"
            | "file_url"
            | "file_uri"
            | "fileUri"
            | "image_url"
            | "document_url"
            | "file_data"
            | "detail"
            | "status"
            | "format"
            | "phase"
            | "object"
            | "b64_json"
            | "result"
            | "finish_reason"
            | "stop_reason"
            | "namespace"
            | "server_label"
    ) || name.ends_with("_id")
}

fn node(value: &mut Value, name: &str, at: At, visit: Visit) {
    match value {
        Value::String(text) => {
            if at.data {
                named(name, text, at.spot, visit);
            } else if name == "arguments" || name == "partial_json" {
                arguments(text, call(at).spot, visit);
            } else if !is_structure(name) && !is_data_url(text) {
                visit(at.spot, text);
            }
        }
        Value::Array(items) => {
            for item in items {
                node(item, name, at, visit);
            }
        }
        Value::Object(fields) => object(fields, at, visit),
        Value::Number(number) if at.data => {
            // Short ones can't be a card or an account.
            let before = number.to_string();
            if before.len() < 9 || !before.bytes().all(|byte| byte.is_ascii_digit()) {
                return;
            }
            let mut text = before.clone();
            named(name, &mut text, at.spot, visit);
            if text != before {
                *value = Value::String(text);
            }
        }
        _ => {}
    }
}

/// Whether a text is a picture or another file, rather than words that begin like one.
fn is_data_url(text: &str) -> bool {
    let Some((kind, data)) = text
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    else {
        return false;
    };
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"+/=-_.;".contains(&byte);
    kind.len() <= 100 && kind.bytes().all(is_plain) && data.bytes().all(is_plain)
}

/// Visits a text together with the name of its field, where that says what the text is: nine
/// digits can be anything, and in a field `ssn` they are not.
fn named(name: &str, text: &mut String, spot: Spot, visit: Visit) {
    const TELLING: [&str; 25] = [
        "pass",
        "pwd",
        "secret",
        "token",
        "key",
        "ssn",
        "social",
        "security",
        "card",
        "account",
        "phone",
        "mobile",
        "iban",
        "birth",
        "dob",
        "address",
        "street",
        "licen",
        "tax",
        "cvv",
        "cvc",
        "routing",
        "bank",
        "national",
        "insurance",
    ];
    let lower = name.to_ascii_lowercase();
    let is_telling = name.len() <= 60 && TELLING.iter().any(|word| lower.contains(word));
    // Texts that begin with this have been checked before.
    if !is_telling || text.starts_with('\0') {
        return visit(spot, text);
    }
    let mut label = String::new();
    let mut last = ' ';
    for letter in name.chars() {
        if letter.is_uppercase() && last.is_lowercase() {
            label.push(' ');
        }
        label.push(if matches!(letter, '_' | '-') {
            ' '
        } else {
            letter
        });
        last = letter;
    }
    let label = Label::new(&label);
    visit(Spot { label, ..spot }, text);
}

fn call(at: At) -> At {
    let place = match at.answer && at.spot.by != By::Echo {
        true => Place::ToolCalls,
        false => at.spot.place,
    };
    At {
        spot: Spot { place, ..at.spot },
        data: true,
        ..at
    }
}

fn result(at: At) -> At {
    if at.answer {
        return at;
    }
    At {
        spot: Spot {
            place: Place::ToolResults,
            by: By::Tool,
            label: None,
        },
        ..at
    }
}

fn object(fields: &mut Map<String, Value>, mut at: At, visit: Visit) {
    if !at.data {
        let word = |name: &str| fields.get(name).and_then(Value::as_str).unwrap_or_default();
        let by = |at: At, by| At {
            spot: Spot { by, ..at.spot },
            ..at
        };
        if at.spot.by != By::Echo && at.spot.by != By::Program {
            at = match word("role") {
                "user" => by(at, By::User),
                "system" | "developer" => by(at, By::System),
                "assistant" | "model" => by(at, By::Assistant),
                "tool" | "function" => result(at),
                _ => at,
            };
        }
        let kind = word("type").to_owned();
        if kind.ends_with("_output") || kind.contains("tool_result") {
            at = result(at);
        } else if kind == "reasoning" || kind.ends_with("_call") || kind.ends_with("tool_use") {
            at = by(
                at,
                if at.spot.by == By::Echo {
                    By::Echo
                } else {
                    By::Assistant
                },
            );
        }
        // People have names, and tools have them, too.
        let names_a_person = matches!(word("role"), "user" | "system" | "developer" | "assistant");
        let is_plain_file = word("type") == "text" && fields.contains_key("data");
        for (name, value) in fields {
            match name.as_str() {
                "cache_control" | "logprobs" | "top_logprobs" => {}
                "name" if names_a_person => {
                    if let Value::String(text) = value {
                        visit(at.spot, text);
                    }
                }
                "document" if at.spot.by == By::Echo => {
                    node(value, name, At { data: true, ..at }, visit);
                }
                "data" if is_plain_file => node(value, "text", at, visit),
                // Claude's tools take an object here, and OpenAI's free-form ones a text.
                "input" if kind.ends_with("tool_use") || kind.ends_with("tool_call") => {
                    node(value, name, call(at), visit);
                }
                "args" => node(value, name, call(at), visit),
                "functionResponse" | "function_response" => {
                    let at = At {
                        data: true,
                        ..result(at)
                    };
                    if let Some(value) = value.get_mut("response") {
                        node(value, name, at, visit);
                    }
                }
                _ => node(value, name, at, visit),
            }
        }
        return;
    }
    for (name, value) in fields {
        node(value, name, at, visit);
    }
}

/// Visits the texts in a tool's arguments, which are JSON in a string.
pub fn arguments(text: &mut String, spot: Spot, visit: Visit) {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let Some(mut value) = parsed.filter(|value| value.is_object() || value.is_array()) else {
        return visit(spot, text);
    };
    let before = value.clone();
    let at = At {
        spot,
        answer: true,
        data: true,
    };
    node(&mut value, "", at, visit);
    // Unchanged arguments keep their exact form, which prompt caches depend on.
    if value != before {
        *text = value.to_string();
    }
}

/// Visits every text in a tool's own data.
pub fn data(value: &mut Value, spot: Spot, visit: Visit) {
    let at = At {
        spot,
        answer: true,
        data: true,
    };
    node(value, "", at, visit);
}

/// Visits the texts in a part of an MCP message, except the protocol's own words, and what only
/// has a meaning for whoever wrote it.
pub fn message(value: &mut Value, spot: Spot, visit: Visit) {
    let fields = match value {
        Value::String(text) => return visit(spot, text),
        Value::Array(items) => {
            for item in items {
                message(item, spot, visit);
            }
            return;
        }
        Value::Object(fields) => fields,
        _ => return,
    };
    let kind = fields.get("type").and_then(Value::as_str);
    let is_media = matches!(kind, Some("image" | "audio"));
    for (name, value) in fields {
        match name.as_str() {
            "_meta" | "progressToken" | "requestState" | "elicitationId" | "blob" => {}
            "data" if is_media => {}
            "type" | "role" | "method" | "mode" | "action" | "level" | "mimeType"
            | "stopReason" | "$schema"
                if value.is_string() => {}
            // What people and tools fill in has fields of any name.
            "arguments" | "input" | "structuredContent" | "data" => data(value, spot, visit),
            "content" if value.is_object() && !is_content(value) => data(value, spot, visit),
            _ => message(value, spot, visit),
        }
    }
}

/// Whether these bytes can be the beginning of a text.
pub fn may_be_text(bytes: &[u8]) -> bool {
    let is_whole = match std::str::from_utf8(bytes) {
        Ok(_) => true,
        // A piece can end within a letter.
        Err(err) => err.error_len().is_none(),
    };
    is_whole && !bytes.contains(&0)
}

/// Whether a part can be more of the same file.
pub fn continues(file: &Value, part: &Value) -> bool {
    let is_same = |name: &str| part[name].is_null() || part[name] == file[name];
    is_same("filename") && is_same("mediaType")
}

/// Whether what continues a part must be the same file, and doesn't claim to be text.
pub fn is_one_file(part: &Value) -> bool {
    // How PDF, ZIP, PNG and JPEG files begin, in base64.
    let begins = ["JVBERi0", "UEsDB", "iVBORw0KGgo", "/9j/"];
    let raw = part["raw"].as_str().unwrap_or_default();
    if begins.iter().any(|begin| raw.starts_with(begin)) {
        return true;
    }
    let kind = part["mediaType"].as_str();
    !kind.is_some_and(|kind| kind.starts_with("text/"))
        && (kind.is_some()
            || part["filename"]
                .as_str()
                .is_some_and(|name| !name.is_empty()))
}

/// What a file that is sent along has in it.
pub fn bytes_of_file(part: &Value) -> Option<Vec<u8>> {
    // Readers of the protocol take both alphabets, with or without padding.
    // Many skip line breaks as well.
    let raw = part["raw"].as_str()?;
    let raw = raw.replace(|letter: char| letter.is_ascii_whitespace(), "");
    let raw = raw.trim_end_matches('=');
    STANDARD_NO_PAD
        .decode(raw.replace('-', "+").replace('_', "/"))
        .ok()
}

/// Whether an event has a file that isn't in base64, or not in all of it.
pub fn has_broken_files(event: &Value) -> bool {
    let is_broken = |part: &Value| part["raw"].is_string() && bytes_of_file(part).is_none();
    lists(event).iter().any(|list| {
        let parts = event.pointer(list).and_then(Value::as_array);
        parts.is_some_and(|parts| parts.iter().any(is_broken))
    })
}

/// The text of a file that is sent along, if it is one.
pub fn text_of_file(part: &Value) -> Option<String> {
    String::from_utf8(bytes_of_file(part)?)
        .ok()
        .filter(|text| !text.contains('\0'))
}

/// Visits the texts in the parts of a message to or from an agent, or of what an agent made.
fn parts(holder: &mut Value, spot: Spot, visit: Visit) {
    if let Some(metadata) = holder.get_mut("metadata") {
        data(metadata, spot, visit);
    }
    let parts = holder.get_mut("parts").and_then(Value::as_array_mut);
    for part in parts.into_iter().flatten() {
        if let Some(Value::String(text)) = part.get_mut("text") {
            visit(spot, text);
        }
        let pieces = part.get_mut(PIECES).and_then(Value::as_array_mut);
        for piece in pieces.into_iter().flatten() {
            about_part(piece, spot, visit);
        }
        about_part(part, spot, visit);
        if let Some(before) = text_of_file(part) {
            let mut text = before.clone();
            visit(spot, &mut text);
            if text != before {
                part["raw"] = STANDARD.encode(text).into();
            }
        }
    }
}

/// Visits what a part has besides a text or a file.
fn about_part(part: &mut Value, spot: Spot, visit: Visit) {
    for (name, value) in part.as_object_mut().into_iter().flatten() {
        let is_done = match name.as_str() {
            PIECES | WHOLE => true,
            "text" => value.is_string(),
            "raw" => value.is_string() || !value[WHOLE].is_null(),
            _ => false,
        };
        // Also what the protocol doesn't know, because clients get that as well.
        if !is_done {
            data(value, spot, visit);
        }
    }
}

/// Visits the texts of a message to an agent, and of what goes with it.
pub fn agent_message(request: &mut Value, visit: Visit) {
    let spot = Spot {
        place: Place::Prompts,
        by: By::User,
        label: None,
    };
    if let Some(message) = request.get_mut("message") {
        parts(message, spot, visit);
    }
    if let Some(metadata) = request.get_mut("metadata") {
        data(metadata, spot, visit);
    }
}

/// Visits the texts of an agent's answer or event.
pub fn agent_answer(event: &mut Value, visit: Visit) {
    let spot = |by| Spot {
        place: Place::Answers,
        by,
        label: None,
    };
    let own = spot(By::Assistant);
    if let Some(message) = event.get_mut("message") {
        parts(message, own, visit);
    }
    if let Some(artifact) = event.pointer_mut("/artifactUpdate/artifact") {
        artifact_texts(artifact, own, visit);
    }
    if let Some(metadata) = event.pointer_mut("/artifactUpdate/metadata") {
        data(metadata, own, visit);
    }
    for place in ["/task", "/statusUpdate"] {
        let Some(holder) = event.pointer_mut(place) else {
            continue;
        };
        if let Some(message) = holder.pointer_mut("/status/message") {
            parts(message, own, visit);
        }
        if let Some(metadata) = holder.get_mut("metadata") {
            data(metadata, own, visit);
        }
        let artifacts = holder.get_mut("artifacts").and_then(Value::as_array_mut);
        for artifact in artifacts.into_iter().flatten() {
            artifact_texts(artifact, own, visit);
        }
        let history = holder.get_mut("history").and_then(Value::as_array_mut);
        for message in history.into_iter().flatten() {
            // It repeats what the caller said.
            let by = match message["role"] == "ROLE_USER" {
                true => By::Echo,
                false => By::Assistant,
            };
            parts(message, spot(by), visit);
        }
    }
}

/// In a part that stands for several: what they were, and their content as one.
const PIECES: &str = "\0pieces";
const WHOLE: &str = "\0whole";

/// Where the lists of parts are in an event of an agent, or in a message to one.
fn lists(event: &Value) -> Vec<String> {
    let mut all = vec![
        "/message/parts".to_owned(),
        "/statusUpdate/status/message/parts".to_owned(),
        "/task/status/message/parts".to_owned(),
    ];
    for name in ["artifacts", "history"] {
        let count = event["task"][name].as_array().map_or(0, Vec::len);
        all.extend((0..count).map(|at| format!("/task/{name}/{at}/parts")));
    }
    all
}

/// Takes the names that `joined` uses out of an event that has just arrived, so that nobody can
/// pass parts through with them.
pub fn without_marks(event: &mut Value) {
    for list in lists(event) {
        let parts = event.pointer_mut(&list).and_then(Value::as_array_mut);
        for fields in parts.into_iter().flatten().filter_map(Value::as_object_mut) {
            fields.shift_remove(PIECES);
            fields.shift_remove(WHOLE);
            if let Some(Value::Object(raw)) = fields.get_mut("raw") {
                raw.shift_remove(WHOLE);
            }
        }
    }
}

/// Whether a part can go on with what this one began.
fn goes_on(first: &Value, part: &Value) -> bool {
    let is_one_thing = |part: &Value| {
        let kinds = ["text", "raw", "data", "url"];
        kinds.iter().filter(|kind| !part[**kind].is_null()).count() == 1
    };
    if !is_one_thing(first) || !is_one_thing(part) {
        return false;
    }
    (first["text"].is_string() && part["text"].is_string())
        || (first["raw"].is_string() && part["raw"].is_string() && continues(first, part))
}

/// The event with parts that follow each other as one, because something to hide can be split
/// over them. None if there are none. `unjoined` takes them apart again.
pub fn joined(event: &Value) -> Option<Value> {
    let lists = lists(event);
    let has_pieces = |list: &String| {
        let parts = event.pointer(list).and_then(Value::as_array);
        parts.is_some_and(|parts| parts.windows(2).any(|two| goes_on(&two[0], &two[1])))
    };
    if !lists.iter().any(has_pieces) {
        return None;
    }
    let mut event = event.clone();
    for list in &lists {
        if let Some(parts) = event.pointer_mut(list).and_then(Value::as_array_mut) {
            let mut all = Vec::new();
            let mut run: Vec<Value> = Vec::new();
            for part in std::mem::take(parts) {
                if run.first().is_some_and(|first| !goes_on(first, &part)) {
                    join(std::mem::take(&mut run), &mut all);
                }
                run.push(part);
            }
            join(run, &mut all);
            *parts = all;
        }
    }
    Some(event)
}

/// Makes one part of a run of them, or as few as there can be.
fn join(run: Vec<Value>, all: &mut Vec<Value>) {
    if run.len() < 2 {
        return all.extend(run);
    }
    if run[0]["text"].is_string() {
        let text: String = run
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect();
        return all.push(one_of(run, "text", text));
    }
    let bytes: Option<Vec<Vec<u8>>> = run.iter().map(bytes_of_file).collect();
    let Some(bytes) = bytes else {
        return all.extend(run);
    };
    let whole = bytes.concat();
    if may_be_text(&whole) {
        return all.push(one_of(run, "raw", STANDARD.encode(whole)));
    }
    if is_one_file(&run[0]) {
        // It isn't text, even if some pieces of it look like it.
        return all.extend(run.into_iter().map(|mut part| {
            part["raw"] = json!({ WHOLE: part["raw"].take() });
            part
        }));
    }
    // Several files, as it seems.
    let mut texts: Vec<Value> = Vec::new();
    let mut text = Vec::new();
    for (part, bytes) in run.into_iter().zip(bytes) {
        let more = [&text[..], &bytes[..]].concat();
        if may_be_text(&more) {
            text = more;
        } else {
            join(std::mem::take(&mut texts), all);
            text = bytes;
        }
        texts.push(part);
    }
    match may_be_text(&text) {
        true => join(texts, all),
        false => all.extend(texts),
    }
}

fn one_of(run: Vec<Value>, name: &str, whole: String) -> Value {
    let mut one = run[0].clone();
    one[name] = whole.clone().into();
    one[WHOLE] = whole.into();
    one[PIECES] = Value::Array(run);
    one
}

/// Takes the parts apart that `joined` made one, unless something in them has changed.
pub fn unjoined(event: &mut Value) {
    for list in lists(event) {
        let Some(parts) = event.pointer_mut(&list).and_then(Value::as_array_mut) else {
            continue;
        };
        let is_joined = |part: &Value| !part[PIECES].is_null() || !part["raw"][WHOLE].is_null();
        if !parts.iter().any(is_joined) {
            continue;
        }
        for mut part in std::mem::take(parts) {
            if !part["raw"][WHOLE].is_null() {
                part["raw"] = part["raw"][WHOLE].take();
            }
            match pieces(&mut part) {
                Some((pieces, true)) => parts.extend(pieces),
                _ => parts.push(part),
            }
        }
    }
}

/// The pieces that a part stands for, and whether it still says what they did. If it's a text that
/// was cut, they are cut too.
pub fn pieces(part: &mut Value) -> Option<(Vec<Value>, bool)> {
    let fields = part.as_object_mut()?;
    let Value::Array(mut pieces) = fields.shift_remove(PIECES)? else {
        return None;
    };
    let whole = fields.shift_remove(WHOLE)?;
    if fields.get("raw") == Some(&whole) || fields.get("text") == Some(&whole) {
        return Some((pieces, true));
    }
    let (Some(text), Some(whole)) = (fields.get("text").and_then(Value::as_str), whole.as_str())
    else {
        return Some((pieces, false));
    };
    if !whole.starts_with(text) {
        return Some((pieces, false));
    }
    let mut left = text;
    pieces.retain_mut(|piece| {
        let own = piece["text"].as_str().unwrap_or_default();
        let (now, later) = left.split_at(own.len().min(left.len()));
        left = later;
        piece["text"] = now.into();
        !now.is_empty()
    });
    Some((pieces, true))
}

/// The last text of each artifact of a task, if nothing comes after it, with the artifact's ID.
pub fn ends(event: &mut Value) -> Vec<(Value, &mut String)> {
    let artifacts = event
        .pointer_mut("/task/artifacts")
        .and_then(Value::as_array_mut);
    let ends = artifacts.into_iter().flatten().filter_map(|artifact| {
        let id = artifact["artifactId"].clone();
        match artifact
            .get_mut("parts")?
            .as_array_mut()?
            .last_mut()?
            .get_mut("text")?
        {
            Value::String(text) => Some((id, text)),
            _ => None,
        }
    });
    ends.collect()
}

/// Takes the files at the ends of an unfinished task's artifacts that may have more to come, with
/// the artifact's ID. Only what `is_settled` stays.
pub fn open_files(event: &mut Value, is_settled: impl Fn(&str) -> bool) -> Vec<(Value, Value)> {
    let artifacts = event
        .pointer_mut("/task/artifacts")
        .and_then(Value::as_array_mut);
    let mut open = Vec::new();
    for artifact in artifacts.into_iter().flatten() {
        let id = artifact["artifactId"].clone();
        let Some(parts) = artifact.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        let bytes = parts.last().and_then(bytes_of_file);
        let is_open = bytes.is_some_and(|bytes| {
            may_be_text(&bytes) && !std::str::from_utf8(&bytes).is_ok_and(&is_settled)
        });
        if is_open {
            open.extend(parts.pop().map(|part| (id, part)));
        }
    }
    open
}

fn artifact_texts(artifact: &mut Value, spot: Spot, visit: Visit) {
    for name in ["name", "description"] {
        if let Some(Value::String(text)) = artifact.get_mut(name) {
            visit(spot, text);
        }
    }
    parts(artifact, spot, visit);
}

/// Whether this is a content block rather than the fields of a form.
fn is_content(value: &Value) -> bool {
    matches!(
        value["type"].as_str(),
        Some(
            "text" | "image" | "audio" | "resource" | "resource_link" | "tool_use" | "tool_result"
        )
    )
}

/// Visits what a schema says about itself, and leaves the names in it alone.
fn descriptions(value: &mut Value, visit: Visit) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| descriptions(item, visit)),
        Value::Object(fields) => {
            for (name, value) in fields {
                match value {
                    Value::String(text) if name == "description" => {
                        let spot = Spot {
                            place: Place::Prompts,
                            by: By::Program,
                            label: None,
                        };
                        visit(spot, text);
                    }
                    value => descriptions(value, visit),
                }
            }
        }
        _ => {}
    }
}

/// Takes away the likelihood of each token, which would spell out what was hidden.
pub fn drop_logprobs(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(drop_logprobs),
        Value::Object(fields) => {
            for (name, value) in fields {
                match name.as_str() {
                    "logprobs" if value.is_array() => *value = Value::Array(Vec::new()),
                    "logprobs" => *value = Value::Null,
                    _ => drop_logprobs(value),
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seen(mut value: Value, walk: fn(&mut Value, Visit)) -> Vec<(Place, By, String)> {
        let mut all = Vec::new();
        walk(&mut value, &mut |spot, text| {
            all.push((spot.place, spot.by, text.clone()));
        });
        all
    }

    #[test]
    fn documents_show_their_pages_and_not_their_address() {
        use {By::*, Place::*};
        let url = "https://files.example.com/a.pdf?X-Amz-Credential=AKIAIOSFODNN7EXAMPLE";
        let asked = json!({"model":"m","document":{"type":"document_url","document_url":url},
            "document_annotation_format":{"type":"json_schema","json_schema":{"name":"x"}}});
        assert_eq!(seen(asked, request), []);
        let read = json!({"model":"m","usage_info":{"pages_processed":1},
            "pages":[{"index":0,"markdown":"m","images":[{"id":"i",
                "image_base64":"data:image/png;base64,AA"}]}],"document_annotation":"a"});
        let texts = ["a", "m"].map(|text| (Answers, Assistant, text.to_owned()));
        let mut found = seen(read, answer);
        found.sort_by(|one, two| one.2.cmp(&two.2));
        assert_eq!(found, texts);
    }

    #[test]
    fn requests_of_every_api_show_their_texts() {
        use {By::*, Place::*};
        let all = seen(
            json!({"model":"m","messages":[
                {"role":"system","content":"s"},
                {"role":"user","content":[{"type":"text","text":"u"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,AA"}}]},
                {"role":"assistant","content":null,"tool_calls":[{"id":"c","type":"function",
                    "function":{"name":"f","arguments":"{\"name\":\"a\",\"n\":1}"}}]},
                {"role":"tool","tool_call_id":"c","content":"r"}],
                "tools":[{"type":"function","function":{"name":"f","description":"d",
                    "parameters":{"type":"object"}}}],"user":"id"}),
            request,
        );
        let expected = [
            (Prompts, System, "s"),
            (Prompts, User, "u"),
            (Prompts, Assistant, "a"),
            (ToolResults, Tool, "r"),
            (Prompts, Program, "d"),
            (Prompts, Program, "id"),
        ];
        assert_eq!(
            all,
            expected.map(|(place, by, text)| (place, by, text.to_owned()))
        );
        let all = seen(
            json!({"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}],
                "messages":[{"role":"assistant","content":[
                    {"type":"thinking","thinking":"t","signature":"x"},
                    {"type":"tool_use","id":"i","name":"f","input":{"type":"a","url":"b"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"i",
                    "content":[{"type":"text","text":"r"}]},{"type":"document",
                    "source":{"type":"text","media_type":"text/plain","data":"f"}}]}]}),
            request,
        );
        let texts: Vec<&str> = all.iter().map(|(.., text)| text.as_str()).collect();
        assert_eq!(texts, ["s", "t", "a", "b", "r", "f"]);
        assert_eq!(all[4].0, ToolResults);
        let all = seen(
            json!({"instructions":"s","input":[{"role":"user","content":"u"},
                {"type":"function_call","call_id":"c","name":"f","arguments":"{\"q\":\"a\"}"},
                {"type":"function_call_output","call_id":"c","output":"r"},
                {"type":"reasoning","id":"x","encrypted_content":"zz","summary":[]}]}),
            request,
        );
        let texts: Vec<_> = all
            .iter()
            .map(|(place, _, text)| (*place, text.as_str()))
            .collect();
        assert_eq!(
            texts,
            [
                (Prompts, "s"),
                (Prompts, "u"),
                (Prompts, "a"),
                (ToolResults, "r")
            ]
        );
        let all = seen(
            json!({"contents":[{"role":"user","parts":[{"text":"u"},{"functionResponse":
                {"name":"f","response":{"name":"r"}}}]}]}),
            request,
        );
        assert_eq!(all[1], (ToolResults, Tool, "r".to_owned()));
        assert_eq!(
            seen(json!({"input":"u"}), request),
            [(Prompts, User, "u".to_owned())]
        );
    }

    #[test]
    fn answers_tell_calls_from_texts() {
        use Place::*;
        let all = seen(
            json!({"id":"1","choices":[{"message":{"role":"assistant","content":"a",
                "tool_calls":[{"id":"c","function":{"name":"f","arguments":"{\"q\":\"b\"}"}}]}}]}),
            answer,
        );
        let texts: Vec<_> = all
            .iter()
            .map(|(place, _, text)| (*place, text.as_str()))
            .collect();
        assert_eq!(texts, [(Answers, "a"), (ToolCalls, "b")]);
        let all = seen(
            json!({"type":"response.completed","response":{"instructions":"s","output":[
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"a"}]},
                {"type":"function_call","call_id":"c","arguments":"{\"q\":\"b\"}"}]}}),
            answer,
        );
        assert_eq!(all.len(), 3);
        assert_eq!(
            (all[0].1, all[1].0, all[2].0),
            (By::Echo, Answers, ToolCalls)
        );
    }

    #[test]
    fn mcp_messages_show_what_people_and_servers_wrote() {
        let spot = Spot {
            place: Place::ToolResults,
            by: By::Tool,
            label: None,
        };
        let texts = |mut value: Value| {
            let mut all = Vec::new();
            message(&mut value, spot, &mut |_, text| all.push(text.clone()));
            all
        };
        let question = json!({"mode":"form","message":"m","requestedSchema":{"type":"object",
            "properties":{"type":{"type":"string","description":"d"}}}});
        assert_eq!(texts(question), ["m", "d"]);
        let answer = json!({"action":"accept","content":{"type":"a","role":"b","data":"c"}});
        assert_eq!(texts(answer), ["a", "b", "c"]);
        let sampling = json!({"messages":[{"role":"user","content":{"type":"text","text":"t"}},
            {"role":"user","content":{"type":"image","mimeType":"image/png","data":"AA"}}],
            "systemPrompt":"s"});
        assert_eq!(texts(sampling), ["t", "s"]);
        let note = json!({"progressToken":"p","message":"m","level":"info","data":{"level":"l"}});
        assert_eq!(texts(note), ["m", "l"]);
    }

    #[test]
    fn arguments_stay_as_they_were_unless_a_text_changes() {
        let spot = Spot {
            place: Place::ToolCalls,
            by: By::Assistant,
            label: None,
        };
        let mut text = r#"{ "a" : "x\ny" }"#.to_owned();
        arguments(&mut text, spot, &mut |_, _| {});
        assert_eq!(text, r#"{ "a" : "x\ny" }"#);
        arguments(&mut text, spot, &mut |_, text| text.push('"'));
        assert_eq!(text, r#"{"a":"x\ny\""}"#);
    }
}

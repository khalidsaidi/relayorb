//! Turns a REST API into tools, from the OpenAPI file that describes it.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};

use super::hub::lock;
use crate::gateway::cloud::percent_encode;

/// How long a file is used before it's read again.
const FRESH: Duration = Duration::from_secs(300);
const READING: Duration = Duration::from_secs(30);
const LONGEST_FILE: usize = 32 * 1024 * 1024;
/// What of an answer is passed on. A model can't read more anyway.
const LONGEST_ANSWER: usize = 1024 * 1024;
const LONGEST_PICTURE: usize = 16 * 1024 * 1024;
/// How many parts one tool's schema can have. What is deeper is left open.
const PARTS: usize = 1_500;
const NAME: usize = 60;
const METHODS: [&str; 6] = ["get", "post", "put", "patch", "delete", "head"];

/// An API as its file describes it.
#[derive(Debug)]
pub struct Document {
    pub title: String,
    pub version: String,
    pub description: Option<String>,
    operations: Vec<Operation>,
}

#[derive(Debug)]
struct Operation {
    tool: Value,
    method: Method,
    path: String,
    parameters: Vec<Parameter>,
    body: Option<Body>,
}

#[derive(Debug)]
struct Parameter {
    /// What the tool calls it.
    field: String,
    name: String,
    place: Place,
    required: bool,
    style: Style,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Path,
    Query,
    Header,
}

/// How a list or an object is written.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Style {
    /// `a=1&a=2`
    Repeated,
    /// `a=1,2`, with this between the values.
    Joined(&'static str),
    /// `a[b]=1`
    Deep,
    Json,
}

#[derive(Debug)]
struct Body {
    field: String,
    media: String,
    required: bool,
    takes_object: bool,
}

/// The files that the gateway has read.
#[derive(Default)]
pub struct Library(Mutex<HashMap<Source, Arc<Shelf>>>);

/// Where a file is and what it's for.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Source {
    pub place: String,
    pub api: reqwest::Url,
    /// The headers that the gateway sends itself, so that nobody is asked for them.
    pub own: BTreeSet<String>,
}

#[derive(Default)]
struct Shelf {
    held: tokio::sync::Mutex<Option<(Instant, Arc<Document>)>>,
    reading: AtomicBool,
}

impl Library {
    /// Reads a file, or takes it from memory. `headers` go along if the file is at the same place
    /// as the API.
    pub async fn read(
        &self,
        http: &reqwest::Client,
        source: &Source,
        headers: &HeaderMap,
    ) -> Result<Arc<Document>> {
        let shelf = lock(&self.0).entry(source.clone()).or_default().clone();
        // Those who come while it's read for the first time wait for it.
        let mut held = shelf.held.lock().await;
        let Some((read, document)) = held.as_ref() else {
            let document = Arc::new(source.read(http, headers).await?);
            *held = Some((Instant::now(), document.clone()));
            return Ok(document);
        };
        let document = document.clone();
        // An old one is better than a wait, so it's read again on the side.
        if read.elapsed() > FRESH && !shelf.reading.swap(true, Ordering::SeqCst) {
            let (shelf, source) = (shelf.clone(), source.clone());
            let (http, headers) = (http.clone(), headers.clone());
            let last = document.clone();
            tokio::spawn(async move {
                let now = source.read(&http, &headers).await;
                let now = now.map(Arc::new).unwrap_or_else(|err| {
                    let place = shown(&source.place);
                    eprintln!("relayorb gateway: could not read {place} again: {err:#}");
                    last
                });
                *shelf.held.lock().await = Some((Instant::now(), now));
                shelf.reading.store(false, Ordering::SeqCst);
            });
        }
        Ok(document)
    }
}

impl Source {
    async fn read(&self, http: &reqwest::Client, headers: &HeaderMap) -> Result<Document> {
        let bytes = fetch(http, &self.place, &self.api, headers).await?;
        let own = self.own.clone();
        // Large ones take a moment.
        tokio::task::spawn_blocking(move || Document::parse(&bytes, &own)).await?
    }
}

pub fn is_address(place: &str) -> bool {
    place.starts_with("https://") || place.starts_with("http://")
}

/// A place without anything that could be a secret.
fn shown(place: &str) -> String {
    match is_address(place) {
        true => super::address(place),
        false => place.to_owned(),
    }
}

async fn fetch(
    http: &reqwest::Client,
    place: &str,
    api: &reqwest::Url,
    headers: &HeaderMap,
) -> Result<Vec<u8>> {
    if !is_address(place) {
        let bytes = tokio::fs::read(place)
            .await
            .with_context(|| format!("could not read the OpenAPI file {place}"))?;
        ensure!(bytes.len() <= LONGEST_FILE, "the OpenAPI file is too long");
        return Ok(bytes);
    }
    let url = reqwest::Url::parse(place).context("the address of the OpenAPI file isn't valid")?;
    let mut call = http.get(url.clone()).timeout(READING);
    if url.origin() == api.origin() {
        call = call.headers(headers.clone());
    }
    let mut answer = call
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("could not get the OpenAPI file from {}", shown(place)))?;
    ensure!(
        answer.status().is_success(),
        "{} answered with HTTP status {} when asked for the OpenAPI file",
        shown(place),
        answer.status().as_u16()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = answer
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("the connection broke while reading the OpenAPI file")?
    {
        bytes.extend_from_slice(&chunk);
        ensure!(bytes.len() <= LONGEST_FILE, "the OpenAPI file is too long");
    }
    Ok(bytes)
}

/// YAML allows more than JSON does, such as numbers as names, which status codes are.
fn from_yaml(value: serde_yaml_ng::Value) -> Value {
    use serde_yaml_ng::Value as Yaml;
    match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(it) => Value::Bool(it),
        Yaml::Number(it) => serde_json::to_value(it).unwrap_or(Value::Null),
        Yaml::String(it) => Value::String(it),
        Yaml::Sequence(items) => items.into_iter().map(from_yaml).collect(),
        Yaml::Mapping(fields) => fields
            .into_iter()
            .map(|(name, value)| {
                let name = match from_yaml(name) {
                    Value::String(name) => name,
                    other => other.to_string(),
                };
                (name, from_yaml(value))
            })
            .collect::<Map<_, _>>()
            .into(),
        Yaml::Tagged(tagged) => from_yaml(tagged.value),
    }
}

/// A name that all providers accept for a tool or a field.
fn simple(name: &str, more: &str) -> String {
    let mut simple = String::new();
    for letter in name.chars() {
        if letter.is_ascii_alphanumeric() || more.contains(letter) {
            simple.push(letter);
        } else if !simple.ends_with('_') {
            simple.push('_');
        }
    }
    let simple: String = simple.trim_matches('_').chars().take(NAME).collect();
    if simple.is_empty() {
        "field".to_owned()
    } else {
        simple
    }
}

fn unused(wanted: String, taken: &mut BTreeSet<String>) -> String {
    let mut name = wanted.clone();
    let mut count = 2;
    while !taken.insert(name.clone()) {
        name = format!("{wanted}_{count}");
        count += 1;
    }
    name
}

/// Follows references inside the file.
fn follow<'a>(file: &'a Value, mut value: &'a Value) -> Option<&'a Value> {
    for _ in 0..20 {
        let Some(place) = value.get("$ref").and_then(Value::as_str) else {
            return Some(value);
        };
        value = file.pointer(place.strip_prefix('#')?)?;
    }
    None
}

/// Writes schemas out in full, because not every provider follows references.
struct Writer<'a> {
    file: &'a Value,
    parts: usize,
    inside: Vec<String>,
}

impl Writer<'_> {
    fn write(&mut self, schema: &Value) -> Value {
        let Some(fields) = schema.as_object() else {
            // `true` allows anything, and so does what isn't a schema at all.
            return json!({});
        };
        if self.parts == 0 {
            return json!({});
        }
        self.parts -= 1;
        if let Some(place) = fields.get("$ref").and_then(Value::as_str) {
            // Something that contains itself is written once, and left open inside.
            let known = self.inside.iter().any(|it| it == place);
            let target = place
                .strip_prefix('#')
                .and_then(|place| self.file.pointer(place));
            let Some(target) = target.filter(|_| !known) else {
                return json!({});
            };
            self.inside.push(place.to_owned());
            let mut written = self.write(target);
            self.inside.pop();
            if let (Some(about), Some(all)) = (fields.get("description"), written.as_object_mut()) {
                all.insert("description".into(), about.clone());
            }
            return written;
        }
        let mut written = Map::new();
        let mut hidden = BTreeSet::new();
        for (name, value) in fields {
            let value = match (name.as_str(), value) {
                ("properties", Value::Object(all)) => {
                    let mut kept = Map::new();
                    for (name, property) in all {
                        // What only the server sets has no place in a request.
                        let target = follow(self.file, property).unwrap_or(property);
                        if property["readOnly"] == true || target["readOnly"] == true {
                            hidden.insert(name.clone());
                            continue;
                        }
                        kept.insert(name.clone(), self.write(property));
                    }
                    kept.into()
                }
                ("items" | "not" | "contains" | "propertyNames", value) => self.write(value),
                ("additionalProperties", Value::Object(_)) => self.write(value),
                ("allOf" | "anyOf" | "oneOf" | "prefixItems", Value::Array(all)) => {
                    all.iter().map(|it| self.write(it)).collect()
                }
                ("exclusiveMinimum" | "exclusiveMaximum", Value::Bool(_)) => continue,
                ("type", Value::String(kind)) if kind == "file" => "string".into(),
                (
                    "nullable" | "example" | "examples" | "xml" | "externalDocs" | "discriminator"
                    | "deprecated" | "readOnly" | "writeOnly" | "$id" | "$schema" | "$anchor"
                    | "$defs" | "definitions" | "collectionFormat",
                    _,
                ) => continue,
                (name, _) if name.starts_with("x-") => continue,
                (_, value) => value.clone(),
            };
            written.insert(name.clone(), value);
        }
        if fields.get("type").is_some_and(|kind| kind == "file") {
            // As newer files say it.
            written.insert("format".into(), "binary".into());
        }
        if let Some(Value::Array(required)) = written.get_mut("required") {
            required.retain(|name| name.as_str().is_none_or(|name| !hidden.contains(name)));
        }
        // Older files say these with a word next to the value.
        for (name, limit) in [
            ("exclusiveMinimum", "minimum"),
            ("exclusiveMaximum", "maximum"),
        ] {
            if fields.get(name) == Some(&Value::Bool(true)) {
                if let Some(value) = written.shift_remove(limit) {
                    written.insert(name.into(), value);
                }
            }
        }
        if fields.get("nullable") == Some(&Value::Bool(true)) {
            if let Some(kind) = written.get("type").filter(|kind| kind.is_string()).cloned() {
                written.insert("type".into(), json!([kind, "null"]));
            }
            if let Some(Value::Array(values)) = written.get_mut("enum") {
                if !values.contains(&Value::Null) {
                    values.push(Value::Null);
                }
            }
        }
        written.into()
    }
}

fn text(value: &Value, name: &str) -> Option<String> {
    let text = value.get(name)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The kind of body to send, if there is a choice.
fn preferred(content: &Map<String, Value>) -> Option<(&String, &Value)> {
    let rank = |media: &str| {
        let media = media.split(';').next().unwrap_or_default().trim();
        match media {
            "application/json" => 0,
            _ if media.ends_with("+json") => 1,
            "*/*" => 2,
            "application/x-www-form-urlencoded" => 3,
            "multipart/form-data" => 4,
            _ if media.starts_with("text/") => 5,
            _ => 6,
        }
    };
    content.iter().min_by_key(|(media, _)| rank(media))
}

fn is_json(media: &str) -> bool {
    media == "application/json" || media.ends_with("+json")
}

impl Document {
    /// `own` are the headers that the gateway sends itself, so that nobody has to fill them in.
    fn parse(bytes: &[u8], own: &BTreeSet<String>) -> Result<Self> {
        let file: Value = match serde_json::from_slice(bytes) {
            Ok(file) => file,
            Err(_) => from_yaml(
                serde_yaml_ng::from_slice(bytes)
                    .context("the OpenAPI file is neither JSON nor YAML")?,
            ),
        };
        ensure!(
            file["openapi"].is_string() || !file["swagger"].is_null(),
            "this isn't an OpenAPI file: it has neither openapi nor swagger at its top"
        );
        let mut operations = Vec::new();
        let mut names = BTreeSet::new();
        let paths = file["paths"].as_object().context("the file has no paths")?;
        for (path, item) in paths {
            let Some(item) = follow(&file, item).filter(|_| path.starts_with('/')) else {
                continue;
            };
            for method in METHODS {
                let Some(operation) = item.get(method).filter(|it| it.is_object()) else {
                    continue;
                };
                match Operation::read(&file, path, item, method, operation, own, &mut names) {
                    Ok(operation) => operations.push(operation),
                    Err(err) => eprintln!(
                        "relayorb gateway: left out {} {path} of an OpenAPI file: {err:#}",
                        method.to_uppercase()
                    ),
                }
            }
        }
        if operations.is_empty() {
            bail!("the OpenAPI file describes nothing that RelayOrb can call");
        }
        let info = &file["info"];
        Ok(Self {
            title: text(info, "title").unwrap_or_else(|| "API".to_owned()),
            version: text(info, "version").unwrap_or_default(),
            description: text(info, "description"),
            operations,
        })
    }

    pub fn tools(&self) -> Vec<Value> {
        self.operations.iter().map(|it| it.tool.clone()).collect()
    }

    /// The request that a call of a tool stands for. The error is for the model to read.
    pub fn request(
        &self,
        base: &reqwest::Url,
        tool: &str,
        arguments: &Value,
    ) -> Result<Request, String> {
        let operation = self
            .operations
            .iter()
            .find(|operation| operation.tool["name"] == tool)
            .ok_or_else(|| format!("There is no tool {tool}."))?;
        operation.request(base, arguments)
    }
}

/// A request that is ready to be sent.
#[derive(Debug)]
pub struct Request {
    pub method: Method,
    pub url: reqwest::Url,
    pub headers: HeaderMap,
    pub body: Payload,
}

#[derive(Debug)]
pub enum Payload {
    None,
    Text(String),
    /// The fields of a form, and whether each is a file.
    Form(Vec<(String, String, bool)>),
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Writes a parameter as `name=value` pairs.
fn pairs(name: &str, value: &Value, style: Style) -> Vec<(String, String)> {
    match (value, style) {
        (value, Style::Json) => vec![(name.to_owned(), value.to_string())],
        (Value::Array(items), Style::Joined(between)) => {
            let all: Vec<String> = items.iter().map(plain).collect();
            vec![(name.to_owned(), all.join(between))]
        }
        (Value::Array(items), _) => items
            .iter()
            .map(|item| (name.to_owned(), plain(item)))
            .collect(),
        (Value::Object(fields), Style::Deep) => fields
            .iter()
            .flat_map(|(field, value)| pairs(&format!("{name}[{field}]"), value, Style::Deep))
            .collect(),
        (Value::Object(fields), Style::Joined(between)) => {
            let all: Vec<String> = fields
                .iter()
                .flat_map(|(field, value)| [field.clone(), plain(value)])
                .collect();
            vec![(name.to_owned(), all.join(between))]
        }
        (Value::Object(fields), _) => fields
            .iter()
            .map(|(field, value)| (field.clone(), plain(value)))
            .collect(),
        (value, _) => vec![(name.to_owned(), plain(value))],
    }
}

impl Operation {
    fn read(
        file: &Value,
        path: &str,
        item: &Value,
        method: &str,
        operation: &Value,
        own: &BTreeSet<String>,
        names: &mut BTreeSet<String>,
    ) -> Result<Self> {
        let mut writer = Writer {
            file,
            parts: PARTS,
            inside: Vec::new(),
        };
        // An operation's parameters come before those of all operations at its path.
        let mut found: Vec<&Value> = Vec::new();
        for list in [&operation["parameters"], &item["parameters"]] {
            for parameter in list.as_array().into_iter().flatten() {
                let parameter = follow(file, parameter).context("a reference leads nowhere")?;
                let same = |other: &&Value| {
                    other["name"] == parameter["name"] && other["in"] == parameter["in"]
                };
                if !found.iter().any(same) {
                    found.push(parameter);
                }
            }
        }
        let mut properties = Map::new();
        let mut required = Vec::new();
        let mut fields = BTreeSet::new();
        let mut parameters = Vec::new();
        let mut body = None;
        let mut form = (Map::new(), Vec::new(), false);
        for parameter in found {
            let name = parameter["name"]
                .as_str()
                .context("a parameter has no name")?;
            let must = parameter["required"] == true;
            // The older generation has the schema's fields in the parameter itself.
            let content = parameter["content"].as_object().and_then(preferred);
            let mut schema = match (parameter.get("schema"), content) {
                (Some(schema), _) => writer.write(schema),
                (None, Some((_, content))) => writer.write(&content["schema"]),
                (None, None) => {
                    let mut inner = parameter.clone();
                    if let Some(inner) = inner.as_object_mut() {
                        for field in ["name", "in", "required", "allowEmptyValue"] {
                            inner.shift_remove(field);
                        }
                    }
                    writer.write(&inner)
                }
            };
            if let (Some(about), Some(schema)) =
                (text(parameter, "description"), schema.as_object_mut())
            {
                schema.insert("description".into(), about.into());
            }
            let place = match parameter["in"].as_str().unwrap_or_default() {
                "path" => Place::Path,
                "query" => Place::Query,
                "header" => {
                    let lower = name.to_ascii_lowercase();
                    let set = ["accept", "content-type", "authorization"].contains(&&*lower);
                    if set || own.contains(&lower) {
                        continue;
                    }
                    Place::Header
                }
                "body" => {
                    body = Some((schema, must, "application/json".to_owned()));
                    continue;
                }
                "formData" => {
                    form.2 |= parameter["type"] == "file";
                    if must {
                        form.1.push(name.to_owned());
                    }
                    form.0.insert(name.to_owned(), schema);
                    continue;
                }
                // Cookies belong to browsers.
                _ => continue,
            };
            let style = match (
                parameter["style"].as_str(),
                parameter["collectionFormat"].as_str(),
            ) {
                _ if content.is_some() => Style::Json,
                (Some("deepObject"), _) => Style::Deep,
                (_, Some("multi")) => Style::Repeated,
                (_, Some("ssv")) => Style::Joined(" "),
                (_, Some("tsv")) => Style::Joined("\t"),
                (_, Some("pipes")) => Style::Joined("|"),
                (Some("spaceDelimited"), _) if parameter["explode"] != true => Style::Joined(" "),
                (Some("pipeDelimited"), _) if parameter["explode"] != true => Style::Joined("|"),
                _ if place != Place::Query => Style::Joined(","),
                _ if parameter["explode"] == false || !file["swagger"].is_null() => {
                    Style::Joined(",")
                }
                _ => Style::Repeated,
            };
            let field = unused(simple(name, "_-."), &mut fields);
            let must = must || place == Place::Path;
            if must {
                required.push(field.clone());
            }
            properties.insert(field.clone(), schema);
            parameters.push(Parameter {
                field,
                name: name.to_owned(),
                place,
                required: must,
                style,
            });
        }
        if !form.0.is_empty() {
            let takes_files = form.2
                || [&operation["consumes"], &file["consumes"]]
                    .iter()
                    .find_map(|list| list.as_array())
                    .is_some_and(|list| list.iter().all(|it| it == "multipart/form-data"));
            let media = match takes_files {
                true => "multipart/form-data",
                false => "application/x-www-form-urlencoded",
            };
            let must = !form.1.is_empty();
            let schema = json!({"type":"object","properties":form.0,"required":form.1});
            body = Some((schema, must, media.to_owned()));
        }
        if let Some(wanted) = operation.get("requestBody") {
            let wanted = follow(file, wanted).context("a reference leads nowhere")?;
            if let Some((media, content)) = wanted["content"].as_object().and_then(preferred) {
                let mut schema = writer.write(&content["schema"]);
                if let (Some(about), Some(schema)) =
                    (text(wanted, "description"), schema.as_object_mut())
                {
                    schema.entry("description").or_insert_with(|| about.into());
                }
                let media = media.split(';').next().unwrap_or_default().trim();
                let media = if media == "*/*" {
                    "application/json"
                } else {
                    media
                };
                body = Some((schema, wanted["required"] == true, media.to_owned()));
            }
        }
        let body = body.map(|(schema, must, media)| {
            let field = unused("body".to_owned(), &mut fields);
            if must {
                required.push(field.clone());
            }
            let takes_object = schema["type"] == "object" || schema["properties"].is_object();
            properties.insert(field.clone(), schema);
            Body {
                field,
                media,
                required: must,
                takes_object,
            }
        });

        let wanted = text(operation, "operationId").unwrap_or_else(|| format!("{method}{path}"));
        let name = unused(simple(&wanted, "_-"), names);
        let summary = text(operation, "summary");
        let about = text(operation, "description").or_else(|| text(item, "description"));
        let mut lines: Vec<String> = Vec::new();
        lines.extend(summary.clone());
        lines.extend(about.filter(|about| Some(about) != summary.as_ref()));
        if operation["deprecated"] == true {
            lines.push("This is deprecated.".to_owned());
        }
        if lines.is_empty() {
            lines.push(format!("{} {path}", method.to_uppercase()));
        }
        let reads = matches!(method, "get" | "head");
        let mut tool = json!({
            "name": name,
            "description": lines.join("\n\n"),
            "inputSchema": {"type":"object","properties":properties,"required":required},
            "annotations": {
                "readOnlyHint": reads,
                "destructiveHint": !reads && method != "post",
                "idempotentHint": reads || matches!(method, "put" | "delete"),
                "openWorldHint": true,
            },
        });
        if let Some(summary) = summary {
            tool["title"] = summary.into();
        }
        Ok(Self {
            tool,
            method: Method::from_bytes(method.to_uppercase().as_bytes())?,
            path: path.to_owned(),
            parameters,
            body,
        })
    }

    fn request(&self, base: &reqwest::Url, arguments: &Value) -> Result<Request, String> {
        let nothing = Map::new();
        let arguments = arguments.as_object().unwrap_or(&nothing);
        let mut path = self.path.clone();
        let mut query: Vec<(String, String)> = Vec::new();
        let mut headers = HeaderMap::new();
        let given = |field: &str| arguments.get(field).filter(|value| !value.is_null());
        for parameter in &self.parameters {
            let Parameter { field, name, .. } = parameter;
            let Some(value) = given(field) else {
                if parameter.required {
                    return Err(format!("The argument {field} is missing."));
                }
                continue;
            };
            let written = pairs(name, value, parameter.style);
            match parameter.place {
                Place::Query => query.extend(written),
                Place::Path => {
                    let value = written.first().map_or("", |(_, value)| value);
                    if value.is_empty() || value.chars().all(|letter| letter == '.') {
                        return Err(format!("The argument {field} can't be {value:?}."));
                    }
                    path = path.replace(&format!("{{{name}}}"), &percent_encode(value));
                }
                Place::Header => {
                    let value = written.first().map_or("", |(_, value)| value);
                    let (Ok(name), Ok(value)) = (
                        HeaderName::from_bytes(name.as_bytes()),
                        HeaderValue::from_str(value),
                    ) else {
                        return Err(format!("The argument {field} can't be sent in a header."));
                    };
                    headers.insert(name, value);
                }
            }
        }
        if path.contains(['{', '}']) {
            return Err(format!(
                "The API's file doesn't describe every part of the path {}.",
                self.path
            ));
        }
        let mut url = base.clone();
        let place = format!("{}{path}", base.path().trim_end_matches('/'));
        url.set_path(&place);
        let depth = |path: &str| path.matches('/').count();
        if depth(url.path()) != depth(&place) {
            return Err("The arguments lead to another address.".to_owned());
        }
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(&query);
        }
        let body = match &self.body {
            Some(body) => self.payload(body, arguments, &mut headers)?,
            None => Payload::None,
        };
        Ok(Request {
            method: self.method.clone(),
            url,
            headers,
            body,
        })
    }

    fn payload(
        &self,
        body: &Body,
        arguments: &Map<String, Value>,
        headers: &mut HeaderMap,
    ) -> Result<Payload, String> {
        let mut value = arguments.get(&body.field).cloned().unwrap_or(Value::Null);
        if value.is_null() && body.takes_object {
            // Some models put the body's fields next to the others.
            let known = |name: &str| self.parameters.iter().any(|it| it.field == name);
            let rest: Map<String, Value> = arguments
                .iter()
                .filter(|(name, _)| !known(name) && **name != body.field)
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            if !rest.is_empty() {
                value = rest.into();
            }
        }
        if let (Value::String(text), true) = (&value, body.takes_object) {
            // Others write it as text.
            if let Ok(inner @ Value::Object(_)) = serde_json::from_str(text) {
                value = inner;
            }
        }
        if value.is_null() {
            return match body.required {
                true => Err(format!("The argument {} is missing.", body.field)),
                false => Ok(Payload::None),
            };
        }
        let kind = |media: &str| {
            HeaderValue::from_str(media)
                .map_err(|_| "The API's file names a wrong media type.".to_owned())
        };
        if is_json(&body.media) {
            headers.insert(header::CONTENT_TYPE, kind(&body.media)?);
            return Ok(Payload::Text(value.to_string()));
        }
        let fields = match (&value, body.media.as_str()) {
            (
                Value::Object(fields),
                "multipart/form-data" | "application/x-www-form-urlencoded",
            ) => fields,
            _ => {
                headers.insert(header::CONTENT_TYPE, kind(&body.media)?);
                return Ok(Payload::Text(plain(&value)));
            }
        };
        let schema = &self.tool["inputSchema"]["properties"][&body.field]["properties"];
        let mut form = Vec::new();
        for (name, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
            let property = &schema[name];
            let is_file = [property, &property["items"]]
                .iter()
                .any(|schema| schema["format"] == "binary");
            let written = match value {
                Value::Object(_) => vec![(name.clone(), value.to_string())],
                value => pairs(name, value, Style::Repeated),
            };
            form.extend(
                written
                    .into_iter()
                    .map(|(name, value)| (name, value, is_file)),
            );
        }
        if body.media == "multipart/form-data" {
            return Ok(Payload::Form(form));
        }
        headers.insert(header::CONTENT_TYPE, kind(&body.media)?);
        let form = form.iter().map(|(name, value, _)| (name, value));
        let encoded =
            reqwest::Url::parse_with_params("http://x", form).map_err(|err| err.to_string())?;
        Ok(Payload::Text(
            encoded.query().unwrap_or_default().to_owned(),
        ))
    }
}

impl Request {
    pub fn send(&self, http: &reqwest::Client, signed: &HeaderMap) -> reqwest::RequestBuilder {
        let mut headers = self.headers.clone();
        headers
            .entry(header::ACCEPT)
            .or_insert(HeaderValue::from_static("application/json, */*;q=0.8"));
        // What the config sets comes before what a model says.
        for (name, value) in signed {
            headers.insert(name, value.clone());
        }
        let call = http
            .request(self.method.clone(), self.url.clone())
            .headers(headers);
        match &self.body {
            Payload::None => call,
            Payload::Text(text) => call.body(text.clone()),
            Payload::Form(fields) => {
                let mut form = reqwest::multipart::Form::new();
                for (name, value, is_file) in fields {
                    let mut part = reqwest::multipart::Part::text(value.clone());
                    if *is_file {
                        part = part.file_name(name.clone());
                    }
                    form = form.part(name.clone(), part);
                }
                call.multipart(form)
            }
        }
    }
}

/// What the model gets to read of an API's answer.
pub async fn result(mut answer: reqwest::Response) -> Result<Value, reqwest::Error> {
    let status = answer.status();
    let kind = answer
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let kind = kind.split(';').next().unwrap_or_default().trim().to_owned();
    let place = answer
        .headers()
        .get(header::LOCATION)
        .and_then(|place| place.to_str().ok())
        .map(str::to_owned);
    let media = ["image", "audio"]
        .into_iter()
        .find(|media| kind.starts_with(&format!("{media}/")) && kind != "image/svg+xml");
    let most = if media.is_some() {
        LONGEST_PICTURE
    } else {
        LONGEST_ANSWER
    };
    let (mut bytes, mut cut) = (Vec::new(), false);
    while let Some(chunk) = answer.chunk().await? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > most {
            bytes.truncate(most);
            cut = true;
            break;
        }
    }
    let failed = status.is_client_error() || status.is_server_error();
    if let (Some(media), false, false) = (media, cut, failed) {
        let data = STANDARD.encode(&bytes);
        return Ok(json!({
            "content":[{"type":media,"data":data,"mimeType":kind}],"isError":false}));
    }
    let readable = match std::str::from_utf8(&bytes) {
        Ok(text) => Some(text),
        // The end may be in the middle of a letter.
        Err(err) if cut && err.valid_up_to() + 4 > bytes.len() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    };
    let mut text = match readable {
        Some(text) => text.to_owned(),
        None => format!("The answer isn't text. Its type is {kind:?}."),
    };
    if cut {
        text += "\n\nThe answer was longer than this. RelayOrb left out the rest.";
    }
    let word = status.canonical_reason().unwrap_or_default();
    let line = format!("HTTP {} {word}", status.as_u16());
    if failed {
        text = format!("{}\n{text}", line.trim_end());
    } else if text.trim().is_empty() || status.is_redirection() {
        text = match place {
            Some(place) => format!("{}\nLocation: {place}", line.trim_end()),
            None => line.trim_end().to_owned(),
        };
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        text += "\n\nWait a little before the next call.";
    }
    Ok(json!({"content":[{"type":"text","text":text}],"isError":failed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(file: &str) -> Document {
        Document::parse(file.as_bytes(), &BTreeSet::from(["x-key".to_owned()])).unwrap()
    }

    fn ask(document: &Document, tool: &str, arguments: Value) -> Result<Request, String> {
        let base = reqwest::Url::parse("https://api.example.com/v2/").unwrap();
        document.request(&base, tool, &arguments)
    }

    fn body(request: &Request) -> &str {
        match &request.body {
            Payload::Text(text) => text,
            other => panic!("{other:?}"),
        }
    }

    const NEW: &str = r##"
openapi: 3.0.3
info: {title: Pets, version: 1.2.0, description: All about pets.}
paths:
  /pets/{petId}:
    parameters:
      - {name: petId, in: path, required: true, schema: {type: integer}}
      - {name: X-Key, in: header, required: true, schema: {type: string}}
    get:
      operationId: getPet
      summary: Look up a pet
      parameters:
        - {name: "filter[kind]", in: query, schema: {type: array, items: {type: string}}}
        - {name: fields, in: query, explode: false, schema: {type: array, items: {type: string}}}
        - {name: where, in: query, style: deepObject, schema: {type: object}}
      responses:
        200: {description: ok}
    delete:
      responses: {204: {description: gone}}
  /pets:
    post:
      operationId: "add a pet"
      requestBody:
        required: true
        content:
          application/json: {schema: {$ref: "#/components/schemas/Pet"}}
components:
  schemas:
    Pet:
      type: object
      required: [id, name]
      properties:
        id: {type: integer, readOnly: true}
        name: {type: string, example: Rex}
        tag: {type: string, nullable: true, enum: [a, b]}
        age: {type: number, minimum: 0, exclusiveMinimum: true}
        parent: {$ref: "#/components/schemas/Pet"}
"##;

    #[test]
    fn operations_become_tools() {
        let document = read(NEW);
        let tools = document.tools();
        let names: Vec<&str> = tools.iter().filter_map(|it| it["name"].as_str()).collect();
        assert_eq!(names, ["getPet", "delete_pets_petId", "add_a_pet"]);
        assert_eq!(tools[0]["title"], "Look up a pet");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[1]["annotations"]["destructiveHint"], true);
        // The gateway sends X-Key itself, so nobody is asked for it.
        assert_eq!(tools[0]["inputSchema"]["required"], json!(["petId"]));
        assert!(tools[0]["inputSchema"]["properties"]["filter_kind"].is_object());
        assert_eq!(
            tools[2]["inputSchema"]["properties"]["body"],
            json!({
                "type":"object",
                "required":["name"],
                "properties":{
                    "name":{"type":"string"},
                    "tag":{"type":["string","null"],"enum":["a","b",null]},
                    "age":{"type":"number","exclusiveMinimum":0},
                    "parent":{},
                },
            })
        );
    }

    #[test]
    fn arguments_go_where_the_file_says() {
        let document = read(NEW);
        let request = ask(
            &document,
            "getPet",
            json!({"petId":7,"filter_kind":["cat","a&b"],"fields":["x","y"],"where":{"a":1}}),
        )
        .unwrap();
        assert_eq!(
            request.url.as_str(),
            "https://api.example.com/v2/pets/7?filter%5Bkind%5D=cat&filter%5Bkind%5D=a%26b\
             &fields=x%2Cy&where%5Ba%5D=1"
        );
        for arguments in [
            json!({"body":{"name":"Rex"}}),
            json!({"name":"Rex"}),
            json!({"body":"{\"name\":\"Rex\"}"}),
        ] {
            let request = ask(&document, "add_a_pet", arguments).unwrap();
            assert_eq!(request.method, Method::POST);
            assert_eq!(body(&request), r#"{"name":"Rex"}"#);
        }
        assert!(ask(&document, "getPet", json!({}))
            .unwrap_err()
            .contains("petId"));
        assert!(ask(&document, "add_a_pet", json!({}))
            .unwrap_err()
            .contains("body"));
    }

    #[test]
    fn arguments_cannot_lead_to_another_place() {
        let document = read(NEW);
        let request = ask(&document, "getPet", json!({"petId":"../../admin?x=1#y"})).unwrap();
        assert_eq!(
            request.url.as_str(),
            "https://api.example.com/v2/pets/..%2F..%2Fadmin%3Fx%3D1%23y"
        );
        for id in ["..", ".", ""] {
            assert!(
                ask(&document, "getPet", json!({"petId":id})).is_err(),
                "{id}"
            );
        }
    }

    #[test]
    fn older_files_work_too() {
        let document = read(
            r##"{"swagger":"2.0","info":{"title":"Old","version":"1"},"paths":{
                "/form":{"post":{"operationId":"send","consumes":["application/x-www-form-urlencoded"],
                    "parameters":[{"name":"a","in":"formData","type":"string","required":true},
                                  {"name":"b","in":"formData","type":"integer"}]}},
                "/file":{"post":{"operationId":"upload","parameters":[
                    {"name":"file","in":"formData","type":"file"},
                    {"name":"about","in":"formData","type":"string"}]}},
                "/list":{"get":{"operationId":"list","parameters":[
                    {"name":"ids","in":"query","type":"array","items":{"type":"integer"}},
                    {"name":"tags","in":"query","type":"array","items":{"type":"string"},"collectionFormat":"multi"}]}},
                "/body":{"put":{"operationId":"put","parameters":[
                    {"name":"it","in":"body","schema":{"$ref":"#/definitions/It"}}]}}},
              "definitions":{"It":{"type":"object","properties":{"n":{"type":"integer"}}}}}"##,
        );
        let request = ask(&document, "send", json!({"body":{"a":"x y&z","b":2}})).unwrap();
        assert_eq!(body(&request), "a=x+y%26z&b=2");
        let request = ask(&document, "list", json!({"ids":[1,2],"tags":["a","b"]})).unwrap();
        assert_eq!(request.url.query(), Some("ids=1%2C2&tags=a&tags=b"));
        let request = ask(&document, "put", json!({"body":{"n":1}})).unwrap();
        assert_eq!(body(&request), r#"{"n":1}"#);
        let upload = json!({"body":{"file":"text","about":"it"}});
        let request = ask(&document, "upload", upload).unwrap();
        assert_eq!(files(&request), [("file", true), ("about", false)]);
    }

    /// The fields of a form, and whether each is a file.
    fn files(request: &Request) -> Vec<(&str, bool)> {
        let Payload::Form(fields) = &request.body else {
            panic!("{:?}", request.body);
        };
        let fields = fields.iter();
        fields
            .map(|(name, _, is_file)| (name.as_str(), *is_file))
            .collect()
    }

    #[test]
    fn several_files_are_sent_as_files() {
        let document = read(
            r##"{"openapi":"3.0.0","paths":{"/files":{"post":{"operationId":"upload","requestBody":
                {"content":{"multipart/form-data":{"schema":{"type":"object","properties":{
                    "files":{"type":"array","items":{"type":"string","format":"binary"}},
                    "tags":{"type":"array","items":{"type":"string"}}}}}}}}}}}"##,
        );
        let request = ask(
            &document,
            "upload",
            json!({"body":{"files":["a","b"],"tags":["c"]}}),
        );
        assert_eq!(
            files(&request.unwrap()),
            [("files", true), ("files", true), ("tags", false)]
        );
    }

    #[test]
    fn schemas_that_contain_themselves_stay_small() {
        // Each name appears twice in the next, which would double the size with every step.
        let mut schemas = Map::new();
        for step in 0..40 {
            let next = json!({"$ref":format!("#/components/schemas/S{}", step + 1)});
            schemas.insert(
                format!("S{step}"),
                json!({"type":"object","properties":{"a":next,"b":next}}),
            );
        }
        let file = json!({"openapi":"3.1.0","components":{"schemas":schemas},"paths":{"/x":{"post":{
            "requestBody":{"content":{"application/json":{"schema":{"$ref":"#/components/schemas/S0"}}}}}}}});
        let document = read(&file.to_string());
        assert!(document.tools()[0].to_string().len() < 200_000);
    }

    #[test]
    fn other_files_are_refused() {
        for file in [
            "{}",
            "a: [",
            r#"{"openapi":"3.0.0"}"#,
            r#"{"openapi":"3.0.0","paths":{}}"#,
        ] {
            assert!(
                Document::parse(file.as_bytes(), &BTreeSet::new()).is_err(),
                "{file}"
            );
        }
    }
}

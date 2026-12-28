//! Platforms that speak OpenAI's format but for a few fields, their addresses, or how they sign
//! in: IBM watsonx.ai and Amazon SageMaker. Replicate and Black Forest Labs, whose answers take a
//! while, have formats of their own.

use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::Bytes,
    http::{header, StatusCode},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use serde_json::{json, Map, Value};

use super::{
    cloud::{aws_domain, percent_encode, EventStream},
    config::{Api, RouteSettings},
    extras, flux, replicate,
    upstream::SendError,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Flux,
    Replicate,
    Sagemaker,
    Watsonx,
}

/// The day whose version of IBM's own endpoints this code was written for.
const WATSONX_VERSION: &str = "2025-12-02";
/// What stands before the ID of a deployment space, where a project's would be.
const SPACE: &str = "space:";
/// Chooses one of several models that share an endpoint.
pub const COMPONENT_HEADER: &str = "x-amzn-sagemaker-inference-component";

impl Platform {
    pub fn offers(self, api: Api) -> bool {
        match self {
            Self::Flux => api == Api::Images,
            Self::Replicate => matches!(api, Api::Chat | Api::Images),
            Self::Sagemaker => matches!(api, Api::Chat | Api::Embeddings),
            Self::Watsonx => matches!(
                api,
                Api::Chat | Api::Embeddings | Api::Rerank | Api::RerankV2
            ),
        }
    }
}

/// The endpoint's name, and that of one of its models if it has several.
pub fn sagemaker_model(model: &str) -> (&str, Option<&str>) {
    match model.split_once('/') {
        Some((endpoint, component)) => (endpoint, Some(component)),
        None => (model, None),
    }
}

pub fn root(platform: Platform, route: &RouteSettings) -> String {
    let base = route
        .base_url
        .as_deref()
        .map(|base| base.trim_end_matches('/'));
    match platform {
        Platform::Flux => base.unwrap_or("https://api.bfl.ai/v1").to_owned(),
        Platform::Replicate => base.unwrap_or("https://api.replicate.com/v1").to_owned(),
        Platform::Sagemaker => {
            let region = route.region.as_deref().unwrap_or_default();
            let own = format!("https://runtime.sagemaker.{region}.{}", aws_domain(region));
            base.map_or(own, str::to_owned)
        }
        Platform::Watsonx => {
            // The address in IBM's console has no path.
            let base = base.map(|base| base.trim_end_matches("/ml/v1").to_owned());
            let own = match route.region.as_deref().unwrap_or("us-south") {
                "ap-south-1" => "https://ap-south-1.aws.wxai.ibm.com".to_owned(),
                region => format!("https://{region}.ml.cloud.ibm.com"),
            };
            format!("{}/ml/v1", base.unwrap_or(own))
        }
    }
}

pub fn endpoint(platform: Platform, route: &RouteSettings, api: Api, stream: bool) -> String {
    let root = root(platform, route);
    match platform {
        Platform::Flux => format!("{root}/{}", route.model),
        Platform::Replicate => format!("{root}/predictions"),
        Platform::Sagemaker => {
            let (name, _) = sagemaker_model(&route.model);
            let action = match stream {
                true => "invocations-response-stream",
                false => "invocations",
            };
            format!("{root}/endpoints/{}/{action}", percent_encode(name))
        }
        Platform::Watsonx => match (api, route.model.strip_prefix("deployment/")) {
            (Api::Embeddings, _) => format!("{root}/text/embeddings?version={WATSONX_VERSION}"),
            (Api::Rerank | Api::RerankV2, _) => {
                format!("{root}/text/rerank?version={WATSONX_VERSION}")
            }
            (_, Some(id)) => format!("{root}/deployments/{}/chat/completions", percent_encode(id)),
            (_, None) => format!("{root}/chat/completions"),
        },
    }
}

/// Checks the settings of a route that only these platforms have.
pub fn validate(platform: Platform, route: &RouteSettings) -> Result<()> {
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    let region = route.region.as_deref();
    ensure!(
        region.is_none_or(plain),
        "region must be a name such as us-east-1"
    );
    match platform {
        Platform::Flux => {
            ensure!(region.is_none(), "black_forest_labs takes no region");
            flux::validate(&route.model)
        }
        Platform::Replicate => {
            ensure!(region.is_none(), "replicate has no regions");
            replicate::validate(&route.model)
        }
        Platform::Sagemaker => {
            ensure!(region.is_some(), "sagemaker needs an AWS region");
            ensure!(
                route.key_env.is_none(),
                "sagemaker uses the gateway's AWS credentials instead of key_env"
            );
            let (name, component) = sagemaker_model(&route.model);
            ensure!(
                plain(name) && component.is_none_or(plain),
                "for sagemaker, model is the name of an endpoint, or ENDPOINT/INFERENCE_COMPONENT"
            );
            Ok(())
        }
        Platform::Watsonx => {
            let project = route.project.as_deref();
            ensure!(
                project.is_some() || route.model.starts_with("deployment/"),
                "watsonx needs the ID of a project, or space: and the ID of a deployment space"
            );
            ensure!(
                project.is_none_or(|id| plain(id.strip_prefix(SPACE).unwrap_or(id))),
                "project must be the ID of a watsonx.ai project, or space: and that of a space"
            );
            Ok(())
        }
    }
}

/// Refuses what the platform can't do, before anything is reserved or sent.
pub fn check(platform: Platform, api: Api, route: &RouteSettings, body: &Value) -> Result<()> {
    match (platform, api) {
        (Platform::Flux, _) => flux::request(route, body).map(drop),
        (Platform::Replicate, _) => replicate::check(api, body),
        (_, Api::Chat) => Ok(()),
        _ => request(platform, api, route, body.clone()).map(drop),
    }
}

fn texts(input: Option<Value>) -> Result<Vec<Value>> {
    let texts = match input {
        Some(Value::String(text)) => vec![json!(text)],
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    ensure!(
        !texts.is_empty() && texts.iter().all(Value::is_string),
        "input must be text, or a list of texts"
    );
    Ok(texts)
}

/// Writes a request in OpenAI's format as the platform wants it.
pub fn request(
    platform: Platform,
    api: Api,
    route: &RouteSettings,
    mut body: Value,
) -> Result<Value> {
    let fields = body.as_object_mut().context("expected a JSON object")?;
    match platform {
        Platform::Flux | Platform::Replicate => {}
        Platform::Sagemaker => {
            // The endpoint decides the model, and servers refuse a name they don't know.
            fields.shift_remove("model");
            if api == Api::Embeddings {
                // Hugging Face's and AWS's own servers call it this.
                let input = fields.get("input").cloned();
                fields.insert("inputs".into(), json!(texts(input)?));
            }
        }
        Platform::Watsonx => {
            if api != Api::Chat {
                body = watsonx_retrieval(api, route, fields)?;
            } else if route.model.starts_with("deployment/") {
                fields.shift_remove("model");
                return Ok(body);
            } else if let Some(choice) = fields.shift_remove("tool_choice") {
                let field = match choice {
                    Value::String(_) => "tool_choice_option",
                    _ => "tool_choice",
                };
                fields.insert(field.into(), choice);
            }
            watsonx_place(route, &mut body);
        }
    }
    if (platform, api) == (Platform::Watsonx, Api::Chat) && body["stop"].is_string() {
        body["stop"] = json!([body["stop"]]);
    }
    Ok(body)
}

fn watsonx_place(route: &RouteSettings, body: &mut Value) {
    if let Some(project) = &route.project {
        match project.strip_prefix(SPACE) {
            Some(space) => body["space_id"] = json!(space),
            None => body["project_id"] = json!(project),
        }
    }
}

/// Embeddings and reranking, which IBM offers only in its own format.
fn watsonx_retrieval(
    api: Api,
    route: &RouteSettings,
    fields: &mut Map<String, Value>,
) -> Result<Value> {
    ensure!(
        !route.model.starts_with("deployment/"),
        "a deployment of watsonx.ai takes only chat"
    );
    fields.shift_remove("model");
    fields.shift_remove("user");
    let mut body = json!({"model_id":route.model});
    let known: &[&str] = if api == Api::Embeddings {
        body["inputs"] = json!(texts(fields.shift_remove("input"))?);
        &["encoding_format"]
    } else {
        body["query"] = fields.shift_remove("query").context("query is required")?;
        let documents = fields
            .shift_remove("documents")
            .context("documents is required")?;
        let mut inputs = Vec::new();
        for document in documents.as_array().context("documents must be a list")? {
            let text = document.as_str().or(document["text"].as_str());
            inputs.push(json!({"text":text.context("each document must be text")?}));
        }
        body["inputs"] = json!(inputs);
        if let Some(count) = fields
            .shift_remove("top_n")
            .filter(|count| !count.is_null())
        {
            body["parameters"] = json!({"return_options":{"top_n":count}});
        }
        &["return_documents"]
    };
    for (name, value) in fields {
        if extras::passes(route, name) {
            body[name.as_str()] = value.clone();
        } else if !value.is_null() && !known.contains(&name.as_str()) {
            bail!("watsonx.ai doesn't take {name}");
        }
    }
    Ok(body)
}

fn built(status: StatusCode, kind: &'static str, body: reqwest::Body) -> reqwest::Response {
    let mut response = axum::http::Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(kind));
    response.into()
}

/// An answer that was written here, as if the provider had sent it.
pub fn json_response(status: StatusCode, body: &Value) -> reqwest::Response {
    built(status, "application/json", body.to_string().into())
}

pub fn event_response(
    events: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> reqwest::Response {
    let body = reqwest::Body::wrap_stream(events);
    built(StatusCode::OK, "text/event-stream", body)
}

pub fn event(data: &str) -> Bytes {
    let lines = data.lines().map(|line| format!("data: {line}\n"));
    format!("{}\n", lines.collect::<String>()).into()
}

/// Rewrites what the platform answered in OpenAI's format. `asked` is the client's request.
pub async fn answer(
    platform: Platform,
    api: Api,
    asked: &Value,
    response: reqwest::Response,
) -> Result<reqwest::Response, SendError> {
    let status = response.status();
    let is_stream = asked["stream"] == true && status.is_success();
    if is_stream {
        return Ok(match platform {
            Platform::Sagemaker => event_response(closed(unwrapped(response))),
            _ => event_response(closed(
                response.bytes_stream().map(|part| part.map_err(lost)),
            )),
        });
    }
    // Nothing else differs, so the answer passes as it is.
    if status.is_success() && api == Api::Chat
        || !status.is_success() && platform != Platform::Sagemaker
    {
        return Ok(response);
    }
    let headers = response.headers().clone();
    let bytes = response.bytes().await?;
    let Ok(reply) = serde_json::from_slice::<Value>(&bytes) else {
        let mut same = axum::http::Response::new(reqwest::Body::from(bytes));
        *same.status_mut() = status;
        *same.headers_mut() = headers;
        return Ok(same.into());
    };
    let (status, reply) = match status.is_success() {
        true if api == Api::Embeddings => (status, embeddings(asked, reply)),
        true => (status, ranked(asked, reply)),
        false => container_error(status, reply),
    };
    let mut answer: axum::http::Response<reqwest::Body> =
        axum::http::Response::new(serde_json::to_vec(&reply).unwrap_or_default().into());
    *answer.status_mut() = status;
    *answer.headers_mut() = headers;
    answer.headers_mut().remove(header::CONTENT_LENGTH);
    Ok(answer.into())
}

/// SageMaker answers 424 to anything that the model's server refuses, with that answer inside.
fn container_error(status: StatusCode, reply: Value) -> (StatusCode, Value) {
    let own = reply["OriginalStatusCode"]
        .as_u64()
        .and_then(|code| StatusCode::from_u16(u16::try_from(code).ok()?).ok())
        .filter(|code| code.is_client_error());
    let Some(own) = own else {
        return (status, reply);
    };
    let said = reply["OriginalMessage"].as_str().unwrap_or_default();
    let inside = serde_json::from_str::<Value>(said)
        .ok()
        .filter(Value::is_object);
    let text = if said.is_empty() {
        "The model's server refused the request."
    } else {
        said
    };
    (
        own,
        inside.unwrap_or_else(|| json!({"error":{"message":text,"type":"invalid_request_error"}})),
    )
}

/// Embeddings in any of the forms that servers on these platforms answer with.
fn embeddings(asked: &Value, mut reply: Value) -> Value {
    if reply["data"].is_array() {
        return reply;
    }
    let tokens = reply["input_token_count"].as_u64();
    let vectors: Vec<Value> = match &mut reply {
        Value::Array(vectors) if vectors.first().is_some_and(Value::is_number) => {
            vec![Value::Array(std::mem::take(vectors))]
        }
        Value::Array(vectors) => std::mem::take(vectors),
        reply => {
            let named = ["embeddings", "embedding"]
                .into_iter()
                .find(|name| reply[*name].is_array());
            if let Some(name) = named {
                return embeddings(asked, reply[name].take());
            }
            let Some(results) = reply.get_mut("results").and_then(Value::as_array_mut) else {
                return reply.take();
            };
            let vectors = results.iter_mut();
            vectors.map(|result| result["embedding"].take()).collect()
        }
    };
    let as_text = asked["encoding_format"] == "base64";
    let written = |vector: Value| match vector.as_array().filter(|_| as_text) {
        Some(numbers) => {
            let bytes = numbers
                .iter()
                .flat_map(|number| (number.as_f64().unwrap_or_default() as f32).to_le_bytes());
            json!(STANDARD.encode(bytes.collect::<Vec<u8>>()))
        }
        None => vector,
    };
    let data = vectors.into_iter().enumerate().map(
        |(index, vector)| json!({"object":"embedding","index":index,"embedding":written(vector)}),
    );
    let mut answer =
        json!({"object":"list","model":asked["model"],"data":data.collect::<Vec<_>>()});
    if let Some(tokens) = tokens {
        answer["usage"] = json!({"prompt_tokens":tokens,"total_tokens":tokens});
    }
    answer
}

/// What IBM's reranking answers, as Cohere and others write it.
fn ranked(asked: &Value, reply: Value) -> Value {
    let Some(results) = reply["results"].as_array() else {
        return reply;
    };
    let results = results.iter().map(|result| {
        let mut ranked = json!({"index":result["index"],"relevance_score":result["score"]});
        if asked["return_documents"] == true {
            let index = result["index"].as_u64().unwrap_or(u64::MAX);
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            let document = &asked["documents"][index];
            let text = document.as_str().or(document["text"].as_str());
            ranked["document"] = json!({"text":text});
        }
        ranked
    });
    let tokens = &reply["input_token_count"];
    json!({"object":"list","model":asked["model"],"results":results.collect::<Vec<_>>(),
        "usage":{"prompt_tokens":tokens,"total_tokens":tokens}})
}

/// Whether an address that a provider sent is one of its own.
pub fn is_own(root: &str, address: &str, domain: &str) -> bool {
    let (Ok(root), Ok(url)) = (reqwest::Url::parse(root), reqwest::Url::parse(address)) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let same = root.host_str() == Some(host)
        && root.port_or_known_default() == url.port_or_known_default()
        && root.scheme() == url.scheme();
    let below = host
        .strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
    same || url.scheme() == "https" && below
}

fn lost(error: reqwest::Error) -> std::io::Error {
    std::io::Error::other(error)
}

/// The text inside AWS's binary framing. An error that AWS reports becomes an event.
fn unwrapped(
    response: reqwest::Response,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    // A failure can come in the middle of a line, which then means nothing.
    let state = (
        response.bytes_stream().boxed(),
        EventStream::default(),
        Vec::new(),
    );
    futures_util::stream::try_unfold(state, |(mut bytes, mut frames, mut line)| async move {
        loop {
            let frame = frames.frame().map_err(std::io::Error::other)?;
            if let Some((failure, payload)) = frame {
                let part = if let Some(kind) = failure {
                    let reply: Value = serde_json::from_slice(&payload).unwrap_or_default();
                    let message = ["Message", "message", "OriginalMessage"]
                        .iter()
                        .find_map(|name| reply[*name].as_str());
                    let message = message.unwrap_or(&kind);
                    line.clear();
                    let error = json!({"error":{"message":message,"type":kind}});
                    Bytes::from(format!("\ndata: {error}\n\n"))
                } else {
                    line.extend(payload);
                    let whole = line.iter().rposition(|byte| *byte == b'\n');
                    line.drain(..whole.map_or(0, |at| at + 1)).collect()
                };
                return Ok(Some((part, (bytes, frames, line))));
            }
            match bytes.next().await {
                Some(part) => frames.push(&part.map_err(lost)?),
                None if line.is_empty() => return Ok(None),
                None => {
                    return Ok(Some((
                        std::mem::take(&mut line).into(),
                        (bytes, frames, line),
                    )))
                }
            }
        }
    })
}

/// Ends a stream as OpenAI does. Servers that don't are finished when the model gave its reason
/// for stopping, and otherwise were cut off.
fn closed(
    bytes: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    const DONE: &str = "[DONE]";
    let state = (bytes.boxed().eventsource().boxed(), false, false);
    futures_util::stream::try_unfold(state, |(mut events, finished, ended)| async move {
        if ended {
            return Ok(None);
        }
        let Some(next) = events.next().await else {
            return Ok(finished.then(|| (event(DONE), (events, finished, true))));
        };
        let data = next.map_err(std::io::Error::other)?.data;
        let ended = data == DONE;
        let is_last = |data: &str| {
            let chunk: Value = serde_json::from_str(data).unwrap_or_default();
            let mut choices = chunk["choices"].as_array().into_iter().flatten();
            choices.any(|choice| choice["finish_reason"].is_string())
        };
        let finished = finished || data.contains("finish_reason") && is_last(&data);
        Ok(Some((event(&data), (events, finished, ended))))
    })
}

#[cfg(test)]
#[path = "platforms_tests.rs"]
mod tests;

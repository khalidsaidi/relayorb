//! Tools for traces of AI that speak OpenTelemetry, each with its own address and headers.
//!
//! They get the same traces as any OpenTelemetry server, but as Protobuf: some take nothing else.

use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};

use super::{
    content,
    deliver::{Pace, Sink, TIMEOUT},
    otlp::{
        dollars, genai_attributes, own_resource, span, Attribute, Attributes, Field, Span, Target,
    },
    secret,
    settings::{address, Service, Tracing},
    Env, Event,
};
use crate::gateway::config::Api;

impl Service {
    pub fn name(self) -> &'static str {
        match self {
            Self::Arize => "arize",
            Self::Braintrust => "braintrust",
            Self::Langsmith => "langsmith",
            Self::Mlflow => "mlflow",
            Self::Opik => "opik",
            Self::Phoenix => "phoenix",
            Self::Posthog => "posthog",
            Self::Weave => "weave",
        }
    }

    /// Its own cloud in the US, or where a server of your own usually listens.
    fn url(self) -> &'static str {
        match self {
            Self::Arize => "https://otlp.arize.com",
            Self::Braintrust => "https://api.braintrust.dev/otel",
            Self::Langsmith => "https://api.smith.langchain.com/otel",
            Self::Mlflow => "http://localhost:5000",
            Self::Opik => "https://www.comet.com/opik/api/v1/private/otel",
            Self::Phoenix => "http://localhost:6006",
            Self::Posthog => "https://us.i.posthog.com",
            Self::Weave => "https://trace.wandb.ai/otel",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Posthog => "/i/v0/ai/otel",
            _ => "/v1/traces",
        }
    }

    /// What `space` is called there, for those that need one.
    fn space(self) -> Option<&'static str> {
        match self {
            Self::Arize => Some("the space ID"),
            Self::Opik => Some("the workspace"),
            Self::Weave => Some("the entity, which is your team or user name"),
            _ => None,
        }
    }

    fn needs_project(self) -> bool {
        matches!(self, Self::Braintrust | Self::Mlflow | Self::Weave)
    }
}

impl Tracing {
    pub fn address(&self) -> Result<reqwest::Url> {
        let service = self.service;
        let base = self.url.as_deref().unwrap_or(service.url());
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix(service.path()).unwrap_or(base);
        address("logging.tracing.url", &format!("{base}{}", service.path()))
    }

    /// Servers of your own may let everyone in. An Opik of your own has no workspaces either.
    pub fn is_open(&self) -> bool {
        match self.service {
            Service::Mlflow | Service::Phoenix => true,
            Service::Opik => self.address().is_ok_and(|url| {
                let host = url.host_str().unwrap_or_default();
                host != "comet.com" && !host.ends_with(".comet.com")
            }),
            _ => false,
        }
    }

    pub fn validate(&self) -> Result<()> {
        let (service, name) = (self.service, self.service.name());
        self.address()?;
        ensure!(
            self.api_key_env.is_some() || self.is_open(),
            "logging.tracing for {name} needs api_key_env"
        );
        ensure!(
            self.project.is_some() || !service.needs_project(),
            "logging.tracing for {name} needs project{}",
            if service == Service::Mlflow {
                ", the ID of the experiment"
            } else {
                ""
            }
        );
        match service.space() {
            Some(what) => ensure!(
                self.space.is_some() || self.is_open(),
                "logging.tracing for {name} needs space, {what}"
            ),
            None => ensure!(
                self.space.is_none(),
                "logging.tracing for {name} has no space"
            ),
        }
        Ok(())
    }

    fn headers(&self, env: Env) -> Result<HeaderMap> {
        let key = match &self.api_key_env {
            Some(name) => Some(secret(env, name)?),
            None => None,
        };
        let bearer = key.as_ref().map(|key| format!("Bearer {key}"));
        let (project, space) = (self.project.clone(), self.space.clone());
        let pairs = match self.service {
            Service::Arize => vec![
                ("authorization", key.clone()),
                ("api_key", key),
                ("arize-space-id", space.clone()),
                ("space_id", space),
            ],
            Service::Braintrust => {
                let parent = project.map(|project| {
                    let kinds = ["project_id:", "project_name:", "experiment_id:"];
                    if kinds.iter().any(|kind| project.starts_with(kind)) {
                        project
                    } else {
                        format!("project_name:{project}")
                    }
                });
                vec![("authorization", bearer), ("x-bt-parent", parent)]
            }
            Service::Langsmith => vec![("x-api-key", key), ("langsmith-project", project)],
            Service::Mlflow => vec![
                ("authorization", bearer),
                ("x-mlflow-experiment-id", project),
            ],
            Service::Opik => vec![
                ("authorization", key),
                ("projectname", project),
                ("comet-workspace", space),
            ],
            Service::Phoenix | Service::Posthog => vec![("authorization", bearer)],
            Service::Weave => vec![("wandb-api-key", key)],
        };
        let mut headers = HeaderMap::from_iter([(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-protobuf"),
        )]);
        for (name, value) in pairs {
            if let Some(value) = value {
                // The value can be a secret, so the message leaves it out.
                let mut value = HeaderValue::from_str(&value).ok().with_context(|| {
                    format!("logging.tracing has something that {name} can't be set to")
                })?;
                value.set_sensitive(name != "x-bt-parent");
                headers.insert(HeaderName::from_static(name), value);
            }
        }
        Ok(headers)
    }

    fn resource(&self) -> Vec<Value> {
        let mut all = own_resource("relayorb");
        let mut add = |name: &str, value: &Option<String>| {
            if let Some(value) = value {
                all.push(json!({"key":name,"value":{"stringValue":value}}));
            }
        };
        match self.service {
            Service::Arize | Service::Phoenix => add("openinference.project.name", &self.project),
            Service::Weave => {
                add("wandb.entity", &self.space);
                add("wandb.project", &self.project);
            }
            _ => {}
        }
        all
    }
}

pub fn tracing(settings: &Tracing, env: Env) -> Result<Sink<Event>> {
    let service = settings.service;
    let target = Target {
        url: settings.address()?,
        headers: settings.headers(env)?,
        timeout: TIMEOUT,
    };
    let before = Resource::new(&settings.resource());
    Ok(Sink {
        name: service.name().to_owned(),
        render: Arc::new(move |events| {
            let spans = events.iter().map(|event| {
                span(event, |event, all| {
                    genai_attributes(event, all);
                    own_attributes(service, event, all);
                })
            });
            Ok(target.call(before.request(spans)))
        }),
        wants: Arc::new(|_| true),
        pace: Pace::default(),
        advice: |status| match status.as_u16() {
            401 | 403 => {
                "Check the key, the project and the space, and that the address is of the region \
                 where they are"
            }
            404 | 405 => "Check the address, and the project",
            415 | 422 => "Check that the server is recent enough to take OpenTelemetry traces",
            _ => "",
        },
    })
}

/// What the conventions have no name for, under the name that the service has for it.
fn own_attributes<'a>(service: Service, event: &'a Event, all: &mut Attributes<'a>) {
    let cost = dollars(event.cost());
    match service {
        Service::Arize | Service::Phoenix => {
            let kind = match event.api {
                Api::Embeddings => "EMBEDDING",
                Api::Search | Api::Rerank | Api::RerankV2 => "RETRIEVER",
                Api::Tool | Api::PassThrough => "TOOL",
                Api::Agent => "AGENT",
                Api::Moderations => "GUARDRAIL",
                _ => "LLM",
            };
            all.add("openinference.span.kind", kind);
            all.add("llm.cost.total", cost);
            all.add("user.id", event.user.as_ref());
            if let Some(content) = &event.content {
                for (name, mime, messages) in [
                    ("input.value", "input.mime_type", &content.input),
                    ("output.value", "output.mime_type", &content.output),
                ] {
                    if !messages.is_empty() {
                        all.add(name, content::plain(messages).to_string());
                        all.add(mime, "application/json");
                    }
                }
            }
        }
        Service::Mlflow => {
            all.add("mlflow.llm.cost", format!(r#"{{"total_cost":{cost}}}"#));
        }
        _ => {}
    }
}

/// Protobuf by hand: the few messages of a trace have needed no change in years, and a library
/// for them would bring its own compiler. Numbers are those of opentelemetry-proto 1.x.
#[derive(Default)]
struct Message(Vec<u8>);

impl Message {
    fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn whole(&mut self, field: u64, value: u64) {
        self.varint(field << 3);
        self.varint(value);
    }

    fn fixed64(&mut self, field: u64, value: u64) {
        self.varint(field << 3 | 1);
        self.0.extend(value.to_le_bytes());
    }

    fn fixed32(&mut self, field: u64, value: u32) {
        self.varint(field << 3 | 5);
        self.0.extend(value.to_le_bytes());
    }

    fn bytes(&mut self, field: u64, value: &[u8]) {
        self.varint(field << 3 | 2);
        self.varint(value.len() as u64);
        self.0.extend_from_slice(value);
    }

    fn text(&mut self, field: u64, value: &str) {
        self.bytes(field, value.as_bytes());
    }

    fn inner(&mut self, field: u64, write: impl FnOnce(&mut Self)) {
        let mut inner = Self::default();
        write(&mut inner);
        self.bytes(field, &inner.0);
    }

    fn attribute(&mut self, field: u64, attribute: &Attribute) {
        self.inner(field, |pair| {
            pair.text(1, attribute.key);
            pair.inner(2, |value| match &attribute.value {
                Field::Missing => {}
                Field::Text(text) => value.text(1, text),
                Field::Flag(flag) => value.whole(2, u64::from(*flag)),
                Field::Whole(number) => value.whole(3, *number),
                Field::Real(number) => value.fixed64(4, number.to_bits()),
            });
        });
    }

    fn span(&mut self, field: u64, span: &Span) {
        let id = |text: &str| hex::decode(text).unwrap_or_default();
        self.inner(field, |it| {
            it.bytes(1, &id(&span.trace_id));
            it.bytes(2, &id(&span.span_id));
            if let Some(parent) = span.parent_span_id {
                it.bytes(4, &id(parent));
            }
            it.text(5, &span.name);
            it.whole(6, span.kind.into());
            it.fixed64(7, span.start_time_unix_nano.parse().unwrap_or(0));
            it.fixed64(8, span.end_time_unix_nano.parse().unwrap_or(0));
            for attribute in &span.attributes {
                it.attribute(9, attribute);
            }
            if let Some(status) = &span.status {
                it.inner(15, |inner| {
                    inner.text(2, &status.message);
                    inner.whole(3, status.code.into());
                });
            }
            if let Some(flags) = span.flags {
                it.fixed32(16, flags);
            }
        });
    }
}

/// Who sends the traces, already written.
struct Resource(Vec<u8>);

impl Resource {
    fn new(attributes: &[Value]) -> Self {
        let mut resource = Message::default();
        for one in attributes {
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            resource.inner(1, |pair| {
                pair.text(1, &text(&one["key"]));
                pair.inner(2, |value| {
                    value.text(1, &text(&one["value"]["stringValue"]))
                });
            });
        }
        Self(resource.0)
    }

    fn request<'a>(&self, spans: impl Iterator<Item = Span<'a>>) -> Vec<u8> {
        let mut request = Message::default();
        request.inner(1, |all| {
            all.bytes(1, &self.0);
            all.inner(2, |scoped| {
                scoped.inner(1, |scope| {
                    scope.text(1, "relayorb");
                    scope.text(2, env!("CARGO_PKG_VERSION"));
                });
                for span in spans {
                    scoped.span(2, &span);
                }
            });
        });
        request.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(settings: Value) -> Result<Sink<Event>> {
        let settings: Tracing = serde_json::from_value(settings)?;
        settings.validate()?;
        tracing(&settings, &|name| {
            (name == "KEY").then(|| "secret-key".to_owned())
        })
    }

    /// The fields of a message: number, and bytes or a number as bytes.
    fn fields(mut bytes: &[u8]) -> Vec<(u64, Vec<u8>)> {
        fn varint(bytes: &mut &[u8]) -> u64 {
            let (mut value, mut shift) = (0, 0);
            loop {
                let byte = bytes[0];
                *bytes = &bytes[1..];
                value |= u64::from(byte & 0x7f) << shift;
                shift += 7;
                if byte < 0x80 {
                    return value;
                }
            }
        }
        let mut all = Vec::new();
        while !bytes.is_empty() {
            let tag = varint(&mut bytes);
            let length = match tag & 7 {
                0 => {
                    let value = varint(&mut bytes);
                    all.push((tag >> 3, value.to_le_bytes().to_vec()));
                    continue;
                }
                1 => 8,
                5 => 4,
                _ => varint(&mut bytes) as usize,
            };
            all.push((tag >> 3, bytes[..length].to_vec()));
            bytes = &bytes[length..];
        }
        all
    }

    fn only(bytes: &[u8], number: u64) -> Vec<u8> {
        let mut found = fields(bytes).into_iter().filter(|it| it.0 == number);
        found.next().unwrap().1
    }

    #[test]
    fn an_opik_of_your_own_needs_no_key() {
        let check = |url: Option<&str>| {
            let settings = json!({"service":"opik","url":url,"project":"shop"});
            let settings: Tracing = serde_json::from_value(settings).unwrap();
            settings.validate().is_ok()
        };
        assert!(check(Some("http://localhost:5173/api/v1/private/otel")));
        assert!(!check(None));
        assert!(!check(Some(
            "https://www.comet.com/opik/api/v1/private/otel"
        )));
    }

    #[test]
    fn every_service_gets_its_own_address_headers_and_project() {
        let sample = Arc::new(Event::sample(true));
        for (service, extra, url, header, value) in [
            (
                "arize",
                json!({"space":"s1"}),
                "https://otlp.arize.com/v1/traces",
                "arize-space-id",
                "s1",
            ),
            (
                "braintrust",
                json!({}),
                "https://api.braintrust.dev/otel/v1/traces",
                "x-bt-parent",
                "project_name:shop",
            ),
            (
                "langsmith",
                json!({}),
                "https://api.smith.langchain.com/otel/v1/traces",
                "langsmith-project",
                "shop",
            ),
            (
                "mlflow",
                json!({"url":"http://localhost:5000/"}),
                "http://localhost:5000/v1/traces",
                "x-mlflow-experiment-id",
                "shop",
            ),
            (
                "opik",
                json!({"space":"s1"}),
                "https://www.comet.com/opik/api/v1/private/otel/v1/traces",
                "comet-workspace",
                "s1",
            ),
            (
                "phoenix",
                json!({}),
                "http://localhost:6006/v1/traces",
                "authorization",
                "Bearer secret-key",
            ),
            (
                "posthog",
                json!({"url":"https://eu.i.posthog.com"}),
                "https://eu.i.posthog.com/i/v0/ai/otel",
                "authorization",
                "Bearer secret-key",
            ),
            (
                "weave",
                json!({"space":"s1"}),
                "https://trace.wandb.ai/otel/v1/traces",
                "wandb-api-key",
                "secret-key",
            ),
        ] {
            let mut settings = json!({"service":service,"project":"shop","api_key_env":"KEY"});
            let extra = extra.as_object().unwrap().clone();
            settings.as_object_mut().unwrap().extend(extra);
            let sink = read(settings).unwrap();
            assert_eq!(sink.name, service);
            let call = (sink.render)(std::slice::from_ref(&sample)).unwrap();
            assert_eq!(call.url.as_str(), url);
            assert_eq!(call.headers[header], value, "{service}");
            assert_eq!(call.headers["content-type"], "application/x-protobuf");

            let group = only(&call.body, 1);
            let resource = String::from_utf8_lossy(&only(&group, 1)).into_owned();
            let in_resource = ["arize", "phoenix", "weave"].contains(&service);
            assert_eq!(resource.contains("shop"), in_resource, "{service}");
            let span = only(&only(&group, 2), 2);
            assert_eq!((only(&span, 1).len(), only(&span, 2).len()), (16, 8));
            let began: [u8; 8] = only(&span, 7).try_into().unwrap();
            assert_eq!(
                u64::from_le_bytes(began).to_string(),
                sample.started.to_string()
            );
            let cost = fields(&span)
                .into_iter()
                .find(|(number, bytes)| *number == 9 && only(bytes, 1) == b"relayorb.cost_usd");
            let cost: [u8; 8] = only(&only(&cost.unwrap().1, 2), 4).try_into().unwrap();
            assert_eq!(f64::from_le_bytes(cost), dollars(sample.cost()));
        }
    }

    #[test]
    fn what_a_service_needs_is_said() {
        for (settings, said) in [
            (json!({"service":"langsmith"}), "api_key_env"),
            (json!({"service":"mlflow"}), "the ID of the experiment"),
            (
                json!({"service":"arize","api_key_env":"KEY"}),
                "the space ID",
            ),
            (json!({"service":"phoenix","space":"x"}), "has no space"),
            (
                json!({"service":"phoenix","url":"http://phoenix.example.com"}),
                "https",
            ),
            (json!({"service":"phoenix","api_key_env":"OTHER"}), "OTHER"),
        ] {
            let error = read(settings).err().unwrap();
            assert!(format!("{error:#}").contains(said), "{error:#}");
        }
    }
}

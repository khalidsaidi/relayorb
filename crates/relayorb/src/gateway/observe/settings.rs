//! The `logging` part of the config.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gateway::config::{includes, is_private};

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Logging {
    /// Whether prompts and answers go to the destinations that can hold them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub content: bool,
    /// The most text to keep of one prompt, and of one answer.
    #[serde(default = "default_content_bytes")]
    pub content_bytes: usize,
    /// Keeps prompts and answers in the gateway's own database for this many days, where the
    /// dashboard shows them to those who may see the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_content_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prometheus: Option<Prometheus>,
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub opentelemetry: Vec<OpenTelemetry>,
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub langfuse: Vec<Langfuse>,
    /// Other tools for traces of AI, by name.
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub tracing: Vec<Tracing>,
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub datadog: Vec<Datadog>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<Webhook>,
    /// Amazon S3, and other storage that speaks its API.
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub s3: Vec<S3>,
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub slack: Vec<Slack>,
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub microsoft_teams: Vec<MicrosoftTeams>,
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub pagerduty: Vec<PagerDuty>,
    #[serde(
        default,
        deserialize_with = "one_or_more",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub email: Vec<Email>,
    #[serde(default)]
    pub alerts: Alerts,
}

/// Turns on GET /metrics.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Prometheus {
    /// Names the variable with a token that can only read metrics. The admin key works too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
}

/// What is left out comes from the standard OTEL_* variables.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTelemetry {
    /// The OTLP/HTTP address without `/v1/traces`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// The variable with this destination's own headers, as in OTEL_EXPORTER_OTLP_HEADERS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers_env: Option<String>,
    /// Overrides `logging.content` for this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Langfuse {
    #[serde(default = "langfuse_cloud")]
    pub url: String,
    /// The project ID, or the public key.
    pub project: String,
    pub secret_key_env: String,
    /// Overrides `logging.content` for this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Service {
    Arize,
    Braintrust,
    Langsmith,
    Mlflow,
    Opik,
    Phoenix,
    Posthog,
    Weave,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tracing {
    pub service: Service,
    /// For another region, or a server of your own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The project's name. MLflow wants the ID of an experiment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Arize's space, Opik's workspace or Weave's entity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Overrides `logging.content` for this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Datadog {
    #[serde(default = "datadog_site")]
    pub site: String,
    pub api_key_env: String,
    /// The application name that LLM Observability shows.
    #[serde(default = "own_name")]
    pub ml_app: String,
    /// Overrides `logging.content` for this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
    /// Stands in for Datadog's address.
    #[cfg(test)]
    #[serde(default)]
    pub base: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Webhook {
    pub url: String,
    pub secret_env: String,
    /// The variable with headers to send, written as `name=value,name2=value2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers_env: Option<String>,
    #[serde(default = "enabled")]
    pub requests: bool,
    #[serde(default = "enabled")]
    pub alerts: bool,
    /// Overrides `logging.content` for this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

/// Keeps every event as a line of JSON in files of a bucket.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct S3 {
    pub bucket: String,
    #[serde(default = "first_region")]
    pub region: String,
    /// The start of each file's name, such as `relayorb/`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
    /// The address of other storage that speaks S3's API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Variables with keys for this bucket. Without them, the usual AWS credentials count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key_id_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_access_key_env: Option<String>,
    /// How long events wait for others to go into the same file.
    #[serde(default = "ten_seconds")]
    pub every_seconds: u32,
    /// Overrides `logging.content` for this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

/// Teams and keys by name. A name may end in `*`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Whose {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub teams: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
}

impl Whose {
    fn has(&self, team: Option<&str>, key: Option<&str>) -> bool {
        team.is_some_and(|team| includes(&self.teams, team))
            || key.is_some_and(|key| includes(&self.keys, key))
    }
}

/// Whose requests a destination gets, and whether with their text.
#[derive(Clone, Default)]
pub struct Audience {
    pub content: Option<bool>,
    pub only: Option<Whose>,
    pub except: Option<Whose>,
}

impl Audience {
    pub fn has(&self, team: Option<&str>, key: Option<&str>) -> bool {
        self.only.as_ref().is_none_or(|only| only.has(team, key))
            && !self.except.as_ref().is_some_and(|it| it.has(team, key))
    }

    pub fn is_everyone(&self) -> bool {
        self.only.is_none() && self.except.is_none()
    }

    /// Tells several destinations of a kind apart.
    pub fn name(&self, kind: &str) -> String {
        match &self.only {
            Some(only) => {
                let names: Vec<&str> = only
                    .teams
                    .iter()
                    .chain(&only.keys)
                    .map(String::as_str)
                    .collect();
                format!("{kind} for {}", names.join(", "))
            }
            None => kind.to_owned(),
        }
    }
}

macro_rules! audience {
    ($($kind:ty),*) => {$(
        impl $kind {
            pub fn audience(&self) -> Audience {
                Audience {
                    content: self.content,
                    only: self.only.clone(),
                    except: self.except.clone(),
                }
            }
        }
    )*};
}
audience!(OpenTelemetry, Langfuse, Tracing, Datadog, Webhook, S3);

/// These get alerts, which have no prompts.
macro_rules! alert_audience {
    ($($kind:ty),*) => {$(
        impl $kind {
            pub fn audience(&self) -> Audience {
                Audience {
                    content: None,
                    only: self.only.clone(),
                    except: self.except.clone(),
                }
            }
        }
    )*};
}
alert_audience!(Slack, MicrosoftTeams, PagerDuty, Email);

/// Reads one destination, or a list of them.
fn one_or_more<'de, D, T>(reader: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let list = match Value::deserialize(reader)? {
        Value::Array(list) => list,
        Value::Null => Vec::new(),
        one => vec![one],
    };
    list.into_iter()
        .map(|one| serde_json::from_value(one).map_err(serde::de::Error::custom))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slack {
    /// Names the variable with the incoming webhook's address, which is a secret.
    pub webhook_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MicrosoftTeams {
    /// Names the variable with the address that a workflow of the channel gave, which is a secret.
    pub webhook_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PagerDuty {
    /// Names the variable with the integration key of a service, from its Events API v2.
    pub routing_key_env: String,
    /// Another address, as accounts in Europe have.
    #[serde(default = "pagerduty", skip_serializing_if = "is_pagerduty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Email {
    /// The mail server, with a port unless that is 587. On 465 all of it is encrypted.
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    pub from: String,
    #[serde(deserialize_with = "one_or_more")]
    pub to: Vec<String>,
    /// Whether whoever has a key or a budget also hears about it, if their name is an address. The
    /// budget of a team goes to its leads and, once it's used up, to all members. That of an
    /// organization goes to its admins.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owners: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Whose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Whose>,
}

fn pagerduty() -> String {
    "https://events.pagerduty.com/v2/enqueue".to_owned()
}

fn is_pagerduty(url: &String) -> bool {
    *url == pagerduty()
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Alerts {
    /// The shares of a budget to announce, in percent.
    #[serde(default = "default_percents")]
    pub budget_percent: Vec<u32>,
    #[serde(default = "enabled")]
    pub providers: bool,
    #[serde(default = "enabled")]
    pub prices: bool,
    #[serde(default = "enabled")]
    pub dropped_events: bool,
}

impl Default for Logging {
    fn default() -> Self {
        Self {
            content: false,
            content_bytes: default_content_bytes(),
            keep_content_days: None,
            prometheus: None,
            opentelemetry: Vec::new(),
            langfuse: Vec::new(),
            tracing: Vec::new(),
            datadog: Vec::new(),
            webhooks: Vec::new(),
            s3: Vec::new(),
            slack: Vec::new(),
            microsoft_teams: Vec::new(),
            pagerduty: Vec::new(),
            email: Vec::new(),
            alerts: Alerts::default(),
        }
    }
}

impl Default for Alerts {
    fn default() -> Self {
        Self {
            budget_percent: default_percents(),
            providers: true,
            prices: true,
            dropped_events: true,
        }
    }
}

fn enabled() -> bool {
    true
}

fn default_content_bytes() -> usize {
    32 * 1024
}

fn default_percents() -> Vec<u32> {
    vec![80, 100]
}

fn langfuse_cloud() -> String {
    "https://cloud.langfuse.com".to_owned()
}

fn datadog_site() -> String {
    "datadoghq.com".to_owned()
}

fn first_region() -> String {
    "us-east-1".to_owned()
}

fn ten_seconds() -> u32 {
    10
}

fn own_name() -> String {
    "relayorb".to_owned()
}

impl Logging {
    fn audiences(&self) -> Vec<Audience> {
        let mut all: Vec<Audience> = Vec::new();
        all.extend(self.opentelemetry.iter().map(OpenTelemetry::audience));
        all.extend(self.langfuse.iter().map(Langfuse::audience));
        all.extend(self.tracing.iter().map(Tracing::audience));
        all.extend(self.datadog.iter().map(Datadog::audience));
        all.extend(self.webhooks.iter().map(Webhook::audience));
        all.extend(self.s3.iter().map(S3::audience));
        all.extend(self.slack.iter().map(Slack::audience));
        all.extend(self.microsoft_teams.iter().map(MicrosoftTeams::audience));
        all.extend(self.pagerduty.iter().map(PagerDuty::audience));
        all.extend(self.email.iter().map(Email::audience));
        all
    }

    /// Whether prompts and answers leave the gateway.
    pub fn sends_content(&self) -> bool {
        let audiences = self.audiences();
        self.content || audiences.iter().any(|it| it.content == Some(true))
    }

    /// Whether anything needs prompts and answers.
    pub fn wants_content(&self) -> bool {
        self.keep_content_days.is_some() || self.sends_content()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.keep_content_days
                .is_none_or(|days| (1..=3_650).contains(&days)),
            "logging.keep_content_days must be between 1 and 3650"
        );
        ensure!(
            (1..=1024 * 1024).contains(&self.content_bytes),
            "logging.content_bytes must be between 1 and 1048576"
        );
        ensure!(
            self.alerts
                .budget_percent
                .iter()
                .all(|percent| (1..=100).contains(percent)),
            "logging.alerts.budget_percent takes numbers from 1 to 100"
        );
        for settings in &self.opentelemetry {
            if let Some(endpoint) = &settings.endpoint {
                address("logging.opentelemetry.endpoint", endpoint)?;
            }
        }
        self.tracing.iter().try_for_each(Tracing::validate)?;
        for settings in &self.langfuse {
            address("logging.langfuse.url", &settings.url)?;
        }
        for settings in &self.datadog {
            ensure!(
                settings
                    .site
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-.".contains(&byte))
                    && settings.site.contains('.')
                    && !settings.site.starts_with("app."),
                "logging.datadog.site is a name such as datadoghq.com, datadoghq.eu or us5.datadoghq.com"
            );
            ensure!(
                !settings.ml_app.is_empty() && settings.ml_app.len() <= 193,
                "logging.datadog.ml_app needs 1 to 193 characters"
            );
        }
        for webhook in &self.webhooks {
            address("logging.webhooks url", &webhook.url)?;
            ensure!(
                webhook.requests || webhook.alerts,
                "a webhook needs requests, alerts or both"
            );
        }
        for settings in &self.s3 {
            if let Some(endpoint) = &settings.endpoint {
                address("logging.s3.endpoint", endpoint)?;
            }
            let plain = |text: &str, more: &[u8]| {
                text.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || more.contains(&byte))
            };
            ensure!(
                (3..=63).contains(&settings.bucket.len()) && plain(&settings.bucket, b"-._"),
                "logging.s3.bucket is the bucket's name alone"
            );
            ensure!(
                !settings.region.is_empty() && plain(&settings.region, b"-"),
                "logging.s3.region is a name such as us-east-1"
            );
            ensure!(
                settings.access_key_id_env.is_some() == settings.secret_access_key_env.is_some(),
                "logging.s3 needs both access_key_id_env and secret_access_key_env, or neither"
            );
            ensure!(
                (1..=3_600).contains(&settings.every_seconds),
                "logging.s3.every_seconds must be between 1 and 3600"
            );
        }
        for settings in &self.pagerduty {
            address("logging.pagerduty.url", &settings.url)?;
        }
        for settings in &self.email {
            settings.validate()?;
        }
        for audience in self.audiences() {
            for whose in [audience.only, audience.except].into_iter().flatten() {
                ensure!(
                    !whose.teams.is_empty() || !whose.keys.is_empty(),
                    "only and except in a logging destination need teams or keys"
                );
            }
        }
        Ok(())
    }
}

/// Reads the address of a destination. Events name people and their spending, so they cross other
/// people's networks only encrypted.
pub fn address(field: &str, text: &str) -> Result<reqwest::Url> {
    let url =
        reqwest::Url::parse(text).with_context(|| format!("{field} is not a valid address"))?;
    let host = url.host_str().unwrap_or_default();
    ensure!(
        !host.is_empty() && url.username().is_empty() && url.password().is_none(),
        "{field} needs a host and no password"
    );
    ensure!(
        url.scheme() == "https" || url.scheme() == "http" && is_private(&url),
        "{field} must use https, except on your own network"
    );
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_stays_on_private_networks() {
        for good in [
            "http://localhost:4318",
            "http://collector:4318",
            "http://10.1.2.3",
            "http://[::1]:4318",
            "http://otel.monitoring.svc.cluster.local:4318",
            "https://example.com/hook",
        ] {
            assert!(address("x", good).is_ok(), "{good}");
        }
        for bad in [
            "http://example.com",
            "http://8.8.8.8",
            "https://user:pw@example.com",
            "ftp://collector",
            "collector:4318",
        ] {
            assert!(address("x", bad).is_err(), "{bad}");
        }
    }
}

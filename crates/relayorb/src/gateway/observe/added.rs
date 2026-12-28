//! Destinations that admins add while the gateway runs.

use std::collections::BTreeMap;

use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};

use super::settings::{
    Audience, Datadog, Email, Langfuse, Logging, MicrosoftTeams, OpenTelemetry, PagerDuty, Slack,
    Tracing, Webhook, S3,
};
use crate::gateway::{
    config::Config,
    live::{Addition, Managed},
    prices::List,
};

/// The start of the names of variables that a destination from the dashboard may use anywhere.
pub const KEY_PREFIX: &str = "RELAYORB_LOG_";

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Destination {
    OpenTelemetry(OpenTelemetry),
    Langfuse(Langfuse),
    Tracing(Tracing),
    Datadog(Datadog),
    Webhook(Webhook),
    S3(S3),
    Slack(Slack),
    #[serde(rename = "microsoft_teams")]
    MicrosoftTeams(MicrosoftTeams),
    PagerDuty(PagerDuty),
    Email(Email),
}

pub type Added = BTreeMap<String, Destination>;

impl Destination {
    /// The same as a config file that has only this one, next to what the file says about text.
    pub fn alone(&self, file: Option<&Logging>) -> Logging {
        let mut logging = Logging {
            content: file.is_some_and(|file| file.content),
            ..Logging::default()
        };
        match self.clone() {
            Self::OpenTelemetry(it) => logging.opentelemetry.push(it),
            Self::Langfuse(it) => logging.langfuse.push(it),
            Self::Tracing(it) => logging.tracing.push(it),
            Self::Datadog(it) => logging.datadog.push(it),
            Self::Webhook(it) => logging.webhooks.push(it),
            Self::S3(it) => logging.s3.push(it),
            Self::Slack(it) => logging.slack.push(it),
            Self::MicrosoftTeams(it) => logging.microsoft_teams.push(it),
            Self::PagerDuty(it) => logging.pagerduty.push(it),
            Self::Email(it) => logging.email.push(it),
        }
        logging
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::OpenTelemetry(_) => "opentelemetry",
            Self::Langfuse(_) => "langfuse",
            Self::Tracing(_) => "tracing",
            Self::Datadog(_) => "datadog",
            Self::Webhook(_) => "webhook",
            Self::S3(_) => "s3",
            Self::Slack(_) => "slack",
            Self::MicrosoftTeams(_) => "microsoft_teams",
            Self::PagerDuty(_) => "pagerduty",
            Self::Email(_) => "email",
        }
    }

    /// Whose requests or budgets it hears about.
    pub fn audience(&self) -> Audience {
        match self {
            Self::OpenTelemetry(it) => it.audience(),
            Self::Langfuse(it) => it.audience(),
            Self::Tracing(it) => it.audience(),
            Self::Datadog(it) => it.audience(),
            Self::Webhook(it) => it.audience(),
            Self::S3(it) => it.audience(),
            Self::Slack(it) => it.audience(),
            Self::MicrosoftTeams(it) => it.audience(),
            Self::PagerDuty(it) => it.audience(),
            Self::Email(it) => it.audience(),
        }
    }

    /// Where it sends to, and the variables whose contents go there.
    fn server_and_variables(&self) -> (String, Vec<&String>) {
        let clean = |url: &str| url.trim_end_matches('/').to_owned();
        match self {
            Self::OpenTelemetry(it) => (
                clean(it.endpoint.as_deref().unwrap_or_default()),
                it.headers_env.iter().collect(),
            ),
            Self::Langfuse(it) => (clean(&it.url), vec![&it.secret_key_env]),
            Self::Tracing(it) => (
                it.address().map(String::from).unwrap_or_default(),
                it.api_key_env.iter().collect(),
            ),
            Self::Datadog(it) => (it.site.clone(), vec![&it.api_key_env]),
            Self::Webhook(it) => (
                clean(&it.url),
                [&it.secret_env]
                    .into_iter()
                    .chain(&it.headers_env)
                    .collect(),
            ),
            Self::S3(it) => (
                format!(
                    "{} {} {}",
                    clean(it.endpoint.as_deref().unwrap_or_default()),
                    it.region,
                    it.bucket
                ),
                it.access_key_id_env
                    .iter()
                    .chain(&it.secret_access_key_env)
                    .collect(),
            ),
            // The variable holds the address itself.
            Self::Slack(it) => (String::new(), vec![&it.webhook_env]),
            Self::MicrosoftTeams(it) => (String::new(), vec![&it.webhook_env]),
            Self::PagerDuty(it) => (clean(&it.url), vec![&it.routing_key_env]),
            Self::Email(it) => (it.server.clone(), it.password_env.iter().collect()),
        }
    }

    fn in_file(file: &Config) -> Vec<Self> {
        let Some(logging) = file.logging.clone() else {
            return Vec::new();
        };
        let mut all = Vec::new();
        all.extend(logging.opentelemetry.into_iter().map(Self::OpenTelemetry));
        all.extend(logging.langfuse.into_iter().map(Self::Langfuse));
        all.extend(logging.tracing.into_iter().map(Self::Tracing));
        all.extend(logging.datadog.into_iter().map(Self::Datadog));
        all.extend(logging.webhooks.into_iter().map(Self::Webhook));
        all.extend(logging.s3.into_iter().map(Self::S3));
        all.extend(logging.slack.into_iter().map(Self::Slack));
        let teams = logging.microsoft_teams.into_iter();
        all.extend(teams.map(Self::MicrosoftTeams));
        all.extend(logging.pagerduty.into_iter().map(Self::PagerDuty));
        all.extend(logging.email.into_iter().map(Self::Email));
        all
    }
}

impl Addition for Destination {
    const KIND: &'static str = "destination";

    /// Destinations in the file have no names.
    fn is_in(_: &Config, _: &str) -> bool {
        false
    }

    fn put(self, managed: &mut Managed, name: &str) {
        managed.logs.insert(name.to_owned(), self);
    }

    /// Whoever may add destinations must not be able to send the machine's other secrets to a
    /// server of their choice.
    fn check(&self, _: &str, file: &Config, _: &List) -> Result<()> {
        self.alone(None).validate()?;
        match self {
            Self::OpenTelemetry(it) => ensure!(
                it.endpoint.is_some(),
                "an OpenTelemetry destination needs its endpoint here. The OTEL_* variables count \
                 only for the one in the config file"
            ),
            Self::S3(it) => ensure!(
                it.access_key_id_env.is_some(),
                "an S3 destination needs access_key_id_env and secret_access_key_env here. The \
                 gateway's own AWS account counts only for one in the config file"
            ),
            _ => {}
        }
        let (server, variables) = self.server_and_variables();
        let known = Self::in_file(file);
        let mut known = known.iter().filter(|other| {
            std::mem::discriminant(*other) == std::mem::discriminant(self)
                && other.server_and_variables() == (server.clone(), variables.clone())
        });
        let other = variables.iter().find(|name| !name.starts_with(KEY_PREFIX));
        if let Some(name) = other.filter(|_| known.next().is_none()) {
            bail!(
                "to use {name} for this destination, add the destination to the config file, or \
                 put the key in a variable whose name starts with {KEY_PREFIX}"
            );
        }
        Ok(())
    }
}

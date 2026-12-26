//! The `logging` part of the config.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Logging {
    /// Whether prompts and answers go to the destinations that can hold them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub content: bool,
    /// The most text to keep of one prompt, and of one answer.
    #[serde(default = "default_content_bytes")]
    pub content_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prometheus: Option<Prometheus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opentelemetry: Option<OpenTelemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub langfuse: Option<Langfuse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datadog: Option<Datadog>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<Webhook>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<Slack>,
    #[serde(default)]
    pub alerts: Alerts,
}

/// Turns on GET /metrics.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Prometheus {
    /// Names the variable with a token that can only read metrics. The admin key works too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
}

/// What is left out comes from the standard OTEL_* variables.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTelemetry {
    /// The OTLP/HTTP address without `/v1/traces`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Langfuse {
    #[serde(default = "langfuse_cloud")]
    pub url: String,
    /// The project ID, or the public key.
    pub project: String,
    pub secret_key_env: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Datadog {
    #[serde(default = "datadog_site")]
    pub site: String,
    pub api_key_env: String,
    /// The application name that LLM Observability shows.
    #[serde(default = "own_name")]
    pub ml_app: String,
    /// Stands in for Datadog's address.
    #[cfg(test)]
    #[serde(default)]
    pub base: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Webhook {
    pub url: String,
    pub secret_env: String,
    #[serde(default = "enabled")]
    pub requests: bool,
    #[serde(default = "enabled")]
    pub alerts: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slack {
    /// Names the variable with the incoming webhook's address, which is a secret.
    pub webhook_env: String,
}

#[derive(Clone, Deserialize, Serialize)]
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

fn own_name() -> String {
    "relayorb".to_owned()
}

impl Logging {
    pub fn validate(&self) -> Result<()> {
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
        if let Some(settings) = &self.opentelemetry {
            if let Some(endpoint) = &settings.endpoint {
                address("logging.opentelemetry.endpoint", endpoint)?;
            }
        }
        if let Some(settings) = &self.langfuse {
            address("logging.langfuse.url", &settings.url)?;
        }
        if let Some(settings) = &self.datadog {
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
        url.scheme() == "https" || url.scheme() == "http" && is_private(host),
        "{field} must use https, except on your own network"
    );
    Ok(url)
}

/// Whether a host name or address can only be on the operator's own network.
fn is_private(host: &str) -> bool {
    match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        Err(_) => {
            !host.contains('.')
                || [".local", ".internal", ".localhost"]
                    .iter()
                    .any(|end| host.ends_with(end))
        }
    }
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

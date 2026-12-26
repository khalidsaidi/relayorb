//! `relayorb gateway logging test`: one sample event and one sample alert for each destination.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use reqwest::Url;

use super::{
    alerts::Alert,
    deliver::{self, Advice, Call, Reply},
    metrics, secret,
    settings::Prometheus,
    Destinations, Env, Event,
};
use crate::gateway::config::Config;

pub async fn run(config: &Config, env: Env<'_>) -> Result<()> {
    let settings = config
        .logging
        .as_ref()
        .context("the config has no logging field, so there is nothing to test")?;
    let client = deliver::client()?;
    let destinations = Destinations::read(settings, env)?;
    let mut failed = 0;
    let mut report = |name: &str, what: &str, result: Result<String, String>| match result {
        Ok(good) => println!("{name}  {what}: OK. {good}"),
        Err(bad) => {
            failed += 1;
            println!("{name}  {what}: FAILED. {bad}");
        }
    };
    if let Some(prometheus) = &settings.prometheus {
        let result = scrape(&client, config, prometheus, env).await;
        report("prometheus", "metrics", result);
    }
    let sample = Arc::new(Event::sample(settings.content));
    for sink in &destinations.events {
        let call = (sink.render)(std::slice::from_ref(&sample))?;
        report(
            &sink.name,
            "sample request",
            ask(&client, call, sink.advice).await,
        );
    }
    let snapshot = metrics::sample(&sample);
    for exporter in &destinations.metrics {
        let (calls, _) = (exporter.render)(&snapshot, &Default::default())?;
        for call in calls {
            let result = ask(&client, call, exporter.advice).await;
            report(exporter.name, "sample metrics", result);
        }
    }
    let alert = Alert::sample();
    for channel in &destinations.alerts {
        let call = (channel.render)(&alert)?;
        report(
            &channel.name,
            "sample alert",
            ask(&client, call, channel.advice).await,
        );
    }
    if failed > 0 {
        bail!("{failed} of the tests failed");
    }
    Ok(())
}

async fn ask(client: &reqwest::Client, call: Call, advice: Advice) -> Result<String, String> {
    let host = call.url.host_str().unwrap_or_default().to_owned();
    match deliver::send(client, call).await {
        Reply::Accepted(0) => Ok(format!("{host} accepted it")),
        Reply::Accepted(_) => Err(format!("{host} answered, but left it out")),
        Reply::Later { why, status, .. } => Err(match status {
            Some(_) => format!("{why}. It may work again later"),
            None => format!("{why}. Check the address, and that this machine can reach it"),
        }),
        Reply::Refused { why, status, said } => {
            let said: String = said
                .chars()
                .map(|letter| if letter.is_control() { ' ' } else { letter })
                .take(300)
                .collect();
            let mut text = why;
            if !said.trim().is_empty() {
                text += &format!(": {}", said.trim());
            }
            let advice = advice(status);
            if !advice.is_empty() {
                text += &format!(". {advice}");
            }
            Err(text)
        }
    }
}

/// Reads /metrics from the running gateway, the way Prometheus would.
async fn scrape(
    client: &reqwest::Client,
    config: &Config,
    settings: &Prometheus,
    env: Env<'_>,
) -> Result<String, String> {
    let variable = settings
        .token_env
        .as_ref()
        .or(config.admin_key_env.as_ref())
        .ok_or("set logging.prometheus.token_env or admin_key_env")?;
    let token = secret(env, variable).map_err(|err| format!("{err:#}"))?;
    let mut listen = config.listen;
    if listen.ip().is_unspecified() {
        listen.set_ip([127, 0, 0, 1].into());
    }
    let url = Url::parse(&format!("http://{listen}/metrics")).map_err(|err| err.to_string())?;
    let request = client.get(url.clone()).bearer_auth(token);
    let response = request.timeout(deliver::TIMEOUT).send().await;
    match response.map(|response| response.status().as_u16()) {
        Ok(200) => Ok(format!(
            "Prometheus can read {url} with the bearer token in {variable}"
        )),
        Ok(401) => Err(format!(
            "{url} refused the token in {variable}. The gateway was started with another one"
        )),
        Ok(404) => Err(format!(
            "{url} doesn't exist. Restart the gateway so that it reads this config"
        )),
        Ok(status) => Err(format!("{url} answered {status}")),
        Err(_) => Err(format!(
            "nothing answers at {url}. Start the gateway, then run this test again"
        )),
    }
}

//! `relayorb gateway logging test`: one sample event and one sample alert for each destination.

use std::sync::Arc;

use anyhow::{bail, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Url;
use serde::Serialize;

use super::{
    added::Added,
    alerts::{Alert, Delivery},
    deliver::{self, Advice, Call, Reply},
    mail::Progress,
    metrics, secret,
    settings::Prometheus,
    Destinations, Env, Event,
};
use crate::gateway::config::Config;

#[derive(Serialize)]
pub struct Trial {
    pub name: String,
    pub what: &'static str,
    pub passed: bool,
    pub said: String,
}

pub async fn run(config: &Config, added: &Added, env: Env<'_>) -> Result<()> {
    let trials = try_all(config, added, env).await?;
    for trial in &trials {
        let result = if trial.passed { "OK" } else { "FAILED" };
        println!("{}  {}: {result}. {}", trial.name, trial.what, trial.said);
    }
    let failed = trials.iter().filter(|trial| !trial.passed).count();
    if failed > 0 {
        bail!("{failed} of the tests failed");
    }
    Ok(())
}

/// Tries the destinations in the config file and those from the dashboard.
pub async fn try_all(config: &Config, added: &Added, env: Env<'_>) -> Result<Vec<Trial>> {
    ensure!(
        config.logging.is_some() || !added.is_empty(),
        "the config has no logging field and the dashboard no destination, so there is nothing \
         to test"
    );
    let settings = &config.logging.clone().unwrap_or_default();
    let client = deliver::client()?;
    let mut destinations = Destinations::read(settings, env)?;
    let mut trials = Vec::new();
    let mut report = |name: &str, what, result: Result<String, String>| {
        trials.push(Trial {
            name: name.to_owned(),
            what,
            passed: result.is_ok(),
            said: result.unwrap_or_else(|bad| bad),
        });
    };
    for (name, one) in added {
        match Destinations::added(name, one, settings, env) {
            Ok(ready) => {
                destinations.events.extend(ready.events);
                destinations.alerts.extend(ready.alerts);
            }
            Err(err) => report(name, "settings", Err(format!("{err:#}"))),
        }
    }
    if let Some(prometheus) = &settings.prometheus {
        let result = scrape(&client, config, prometheus, env).await;
        report("prometheus", "metrics", result);
    }
    let sample = Arc::new(Event::sample(true));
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
        for (call, _) in (exporter.render)(&snapshot, &Default::default())? {
            let result = ask(&client, call, exporter.advice).await;
            report(exporter.name, "sample metrics", result);
        }
    }
    let alert = Alert::sample();
    for channel in &destinations.alerts {
        let result = match (channel.render)(&alert)? {
            Delivery::Web(call) => ask(&client, call, channel.advice).await,
            Delivery::Mail(letter) => {
                let (host, secrets) = (letter.host().to_owned(), letter.secrets());
                let mut progress = Progress::default();
                let reply = letter.send(&mut progress).await;
                match reply {
                    Reply::Accepted(_) if progress.unsure => {
                        Err(format!("{host} took it, but didn't confirm it"))
                    }
                    Reply::Accepted(_) if !progress.refused.is_empty() => {
                        let refused = progress.refused.join(", ");
                        Err(format!("{host} accepted it, but refused {refused}"))
                    }
                    reply => judge(&host, secrets, reply, channel.advice),
                }
            }
        };
        report(&channel.name, "sample alert", result);
    }
    Ok(trials)
}

async fn ask(client: &reqwest::Client, call: Call, advice: Advice) -> Result<String, String> {
    let host = call.url.host_str().unwrap_or_default().to_owned();
    let secrets = secrets(&call);
    judge(&host, secrets, deliver::send(client, call).await, advice)
}

fn judge(host: &str, secrets: Vec<String>, reply: Reply, advice: Advice) -> Result<String, String> {
    match reply {
        Reply::Accepted(0) => Ok(format!("{host} accepted it")),
        Reply::Accepted(_) => Err(format!("{host} answered, but left it out")),
        Reply::Later { why, status, .. } => Err(match status {
            Some(_) => format!("{why}. It may work again later"),
            None if why.contains(" put off ") => format!("{why}. It may work again later"),
            None => format!("{why}. Check the address, and that this machine can reach it"),
        }),
        Reply::Refused { why, status, said } => {
            let said = secrets
                .iter()
                .fold(said, |said, secret| said.replace(secret, "***"));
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

/// What a destination could repeat from a call that isn't for everyone's eyes, longest first. The
/// address of a webhook can be a secret, and so can any longer part of it.
fn secrets(call: &Call) -> Vec<String> {
    let url = &call.url;
    let mut secrets = vec![url.path().to_owned()];
    secrets.extend(url.query().map(str::to_owned));
    let pieces = url.path().split('/').map(str::to_owned);
    let values = url.query_pairs().map(|(_, value)| value.into_owned());
    secrets.extend(pieces.chain(values).filter(|piece| piece.len() >= 8));
    for value in call.headers.values().filter(|value| value.is_sensitive()) {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        if let Some((scheme, token)) = value.split_once(' ') {
            secrets.push(token.to_owned());
            let login = STANDARD.decode(token).ok();
            let login = login.filter(|_| scheme.eq_ignore_ascii_case("basic"));
            if let Some(login) = login.and_then(|login| String::from_utf8(login).ok()) {
                secrets.extend(login.split_once(':').map(|(_, key)| key.to_owned()));
            }
        }
        secrets.push(value);
    }
    // PagerDuty wants its key next to the text.
    if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&call.body) {
        secrets.extend(body["routing_key"].as_str().map(str::to_owned));
    }
    secrets.retain(|secret| secret.len() > 1);
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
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

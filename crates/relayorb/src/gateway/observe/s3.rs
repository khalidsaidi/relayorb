//! Amazon S3 and other storage that speaks its API: files with one event on each line, as JSON.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};

use super::{
    deliver::{self, Call, Pace, Sink},
    secret,
    settings::{address, S3},
    timestamp, Env, Event,
};
use crate::{
    gateway::cloud::{aws_domain, percent_encode, AwsAccount, ToSign},
    store::now_ms,
};

/// Larger files are quicker to search than many small ones.
const ITEMS: usize = 5_000;
const BYTES: usize = 16 * 1024 * 1024;

fn advice(status: StatusCode) -> &'static str {
    match status.as_u16() {
        301 | 307 | 400 => "Check the bucket's region",
        403 => "Check the keys, and that they may do s3:PutObject in this bucket",
        404 => "Check the bucket's name, and the endpoint if there is one",
        _ => "",
    }
}

/// Where the bucket is, without a slash at the end.
fn bucket_address(settings: &S3) -> String {
    let (bucket, region) = (&settings.bucket, &settings.region);
    match &settings.endpoint {
        Some(endpoint) => format!("{}/{bucket}", endpoint.trim_end_matches('/')),
        // The certificate of S3 covers only names without dots.
        None if bucket.contains(['.', '_']) => {
            format!("https://s3.{region}.{}/{bucket}", aws_domain(region))
        }
        None => format!("https://{bucket}.s3.{region}.{}", aws_domain(region)),
    }
}

/// The name of a batch's file. It stays the same if the batch is sent again.
fn file_name(prefix: &str, events: &[Arc<Event>]) -> String {
    let Some(first) = events.first() else {
        return String::new();
    };
    let time = timestamp(first.started);
    let (day, clock) = time.split_once('T').unwrap_or((&time, ""));
    let clock = clock.get(..8).unwrap_or_default().replace(':', "");
    format!("{prefix}{day}/{clock}-{}.jsonl", first.id)
}

pub fn s3(settings: &S3, env: Env) -> Result<Sink<Event>> {
    let client = deliver::client()?;
    let own = settings
        .access_key_id_env
        .as_ref()
        .zip(settings.secret_access_key_env.as_ref());
    let account = Arc::new(match own {
        Some((id, key)) => AwsAccount::fixed(client, secret(env, id)?, secret(env, key)?),
        None => AwsAccount::from_env(client).context("logging.s3")?,
    });
    let base = bucket_address(settings);
    address("logging.s3.endpoint", &base)?;
    let (region, prefix) = (settings.region.clone(), settings.prefix.clone());
    Ok(Sink {
        name: "s3".to_owned(),
        render: Arc::new(move |events: &[Arc<Event>]| {
            let mut body = Vec::new();
            for event in events {
                serde_json::to_writer(&mut body, &event.json())?;
                body.push(b'\n');
            }
            let name: Vec<String> = file_name(&prefix, events)
                .split('/')
                .map(percent_encode)
                .collect();
            let url = reqwest::Url::parse(&format!("{base}/{}", name.join("/")))?;
            let (account, region, target) = (account.clone(), region.clone(), url.clone());
            let kind = HeaderValue::from_static("application/x-ndjson");
            Ok(Call {
                method: Method::PUT,
                url,
                headers: HeaderMap::from_iter([(header::CONTENT_TYPE, kind)]),
                body: body.into(),
                timeout: Duration::from_secs(60),
                // This runs on a thread that may wait.
                sign: Some(Arc::new(move |body, headers| {
                    let keys = tokio::runtime::Handle::current().block_on(account.keys())?;
                    let request = ToSign {
                        method: "PUT",
                        url: &target,
                        region: &region,
                        service: "s3",
                        body,
                        more: &[],
                    };
                    headers.extend(keys.sign(&request, now_ms())?);
                    Ok(())
                })),
            })
        }),
        wants: Arc::new(|_| true),
        pace: Pace {
            linger: Duration::from_secs(settings.every_seconds.into()),
            items: ITEMS,
            bytes: BYTES,
        },
        advice,
    })
}

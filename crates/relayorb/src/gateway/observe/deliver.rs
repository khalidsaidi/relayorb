//! Gets events to their destinations in batches, with a bounded queue for each.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use anyhow::Result;
use axum::http::{header, HeaderMap, StatusCode};
use tokio::{
    sync::{mpsc, watch, Semaphore},
    task::{JoinHandle, JoinSet},
    time::Instant,
};

use super::{lock, metrics::Snapshot};

/// The most events that wait for one destination, and the most memory they take.
const WAITING: usize = 10_000;
const WAITING_BYTES: usize = 64 * 1024 * 1024;
const BATCH: usize = 500;
/// Datadog takes 5 MB at once, and JSON can be larger than what it holds.
const BATCH_BYTES: usize = 2 * 1024 * 1024;
/// Batches that are written as JSON at the same time, for all destinations together. Requests come
/// first, so a gateway that is too busy to write every event drops some.
static WRITERS: Semaphore = Semaphore::const_new(1);
/// How long the first event of a batch waits for others.
const LINGER: Duration = Duration::from_secs(1);
/// Batches that are sent at the same time.
const PARALLEL: usize = 4;
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// Attempts for a server error that may be about this one batch.
const SERVER_ERRORS: u32 = 5;

pub trait Item: Send + Sync + 'static {
    fn bytes(&self) -> usize;
}

pub const TIMEOUT: Duration = Duration::from_secs(10);

/// A request to a destination.
#[derive(Clone)]
pub struct Call {
    pub url: reqwest::Url,
    pub headers: HeaderMap,
    pub body: bytes::Bytes,
    pub timeout: Duration,
}

type Render<T> = dyn Fn(&[Arc<T>]) -> Result<Call> + Send + Sync;

/// Where items of one kind go.
#[derive(Clone)]
pub struct Sink<T> {
    pub name: String,
    pub render: Arc<Render<T>>,
    /// Which items to send at all.
    pub wants: Arc<dyn Fn(&T) -> bool + Send + Sync>,
    /// What to check when it refuses a request with one of these statuses.
    pub advice: Advice,
}

/// Says in plain words how to fix a refusal.
pub type Advice = fn(StatusCode) -> &'static str;

pub enum Reply {
    /// With the number of items that the destination says it left out.
    Accepted(u64),
    /// Trying again can help, after this long if the destination said so.
    Later {
        why: String,
        after: Option<Duration>,
        status: Option<StatusCode>,
    },
    Refused {
        why: String,
        status: StatusCode,
        /// The start of what the destination said.
        said: String,
    },
}

/// Writes items as JSON one after the other, so that memory holds little besides the result.
pub fn batch(
    before: &str,
    items: impl Iterator<Item = impl serde::Serialize>,
    after: &str,
) -> Result<Vec<u8>> {
    let mut body = before.as_bytes().to_vec();
    for (index, item) in items.enumerate() {
        if index > 0 {
            body.push(b',');
        }
        serde_json::to_writer(&mut body, &item)?;
    }
    body.extend_from_slice(after.as_bytes());
    Ok(body)
}

pub fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .user_agent(concat!("relayorb/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .build()?)
}

/// Sends one request and reads what came of it.
pub async fn send(client: &reqwest::Client, call: Call) -> Reply {
    let host = call.url.host_str().unwrap_or_default().to_owned();
    let request = client
        .post(call.url)
        .headers(call.headers)
        .timeout(call.timeout)
        .body(call.body);
    let response = match request.send().await {
        Ok(response) => response,
        Err(err) => {
            let why = if err.is_timeout() {
                format!("{host} didn't answer in time")
            } else if err.is_connect() {
                let mut causes = String::new();
                let mut cause: Option<&dyn std::error::Error> = Some(&err);
                while let Some(err) = cause {
                    causes += &err.to_string();
                    cause = err.source();
                }
                if causes.contains("dns error") {
                    format!("found no address for {host}")
                } else if causes.contains("certificate") {
                    format!("the certificate of {host} isn't valid")
                } else {
                    format!("could not connect to {host}")
                }
            } else {
                format!("the connection to {host} broke")
            };
            return Reply::Later {
                why,
                after: None,
                status: None,
            };
        }
    };
    let status = response.status();
    let after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .map(Duration::from_secs);
    let said = start_of(response).await;
    if status.is_success() {
        return Reply::Accepted(left_out(&said));
    }
    let why = format!("{host} answered {}", status.as_u16());
    if status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
    {
        return Reply::Later {
            why,
            after,
            status: Some(status),
        };
    }
    Reply::Refused { why, status, said }
}

/// The first few kilobytes of a reply.
async fn start_of(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        body.extend_from_slice(&chunk);
        if body.len() > 8_192 {
            break;
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// An OTLP server can accept a request and still leave out some of it.
fn left_out(said: &str) -> u64 {
    let Ok(reply) = serde_json::from_str::<serde_json::Value>(said) else {
        return 0;
    };
    ["rejectedSpans", "rejectedDataPoints"]
        .iter()
        .map(|field| &reply["partialSuccess"][field])
        .find_map(|count| count.as_u64().or_else(|| count.as_str()?.parse().ok()))
        .unwrap_or(0)
}

/// Doubles from half a second, with some chance so that gateways don't all return at once.
pub fn pause(attempt: u32) -> Duration {
    let longest = Duration::from_millis(500 << attempt.min(6)).min(LONGEST_WAIT);
    let chance = u32::from(uuid::Uuid::new_v4().as_bytes()[0]);
    longest * (256 + chance) / 512
}

#[derive(Clone, Copy, Default)]
pub struct Counts {
    pub sent: u64,
    pub dropped: u64,
    pub waiting: u64,
}

struct Shared<T> {
    sink: Sink<T>,
    client: reqwest::Client,
    sent: AtomicU64,
    dropped: AtomicU64,
    /// Items that aren't delivered or dropped yet, and their size.
    waiting: AtomicUsize,
    waiting_bytes: AtomicUsize,
    /// Whether the last attempt failed, so that only changes are printed.
    failing: AtomicBool,
}

impl<T: Item> Shared<T> {
    fn drop_items(&self, count: usize) {
        self.dropped.fetch_add(count as u64, Ordering::Relaxed);
    }

    fn failed(&self, why: &str) {
        if !self.failing.swap(true, Ordering::Relaxed) {
            eprintln!("Logging to {} fails: {why}", self.sink.name);
        }
    }

    /// Sends a batch until the destination takes or refuses it. While a destination is down this
    /// goes on, so that only what doesn't fit the queue is lost.
    async fn deliver(&self, batch: Vec<Arc<T>>, mut closing: watch::Receiver<bool>) {
        let mut parts = vec![batch];
        while let Some(batch) = parts.pop() {
            let render = self.sink.render.clone();
            let items = batch.clone();
            let writer = WRITERS.acquire().await;
            // Writing hundreds of events as JSON would hold up requests on this thread.
            let call = tokio::task::spawn_blocking(move || render(&items)).await;
            drop(writer);
            let Ok(Ok(call)) = call else {
                self.drop_items(batch.len());
                continue;
            };
            let mut attempt = 0;
            loop {
                let after = match send(&self.client, call.clone()).await {
                    Reply::Accepted(left_out) => {
                        let left_out = left_out.min(batch.len() as u64);
                        self.dropped.fetch_add(left_out, Ordering::Relaxed);
                        self.sent
                            .fetch_add(batch.len() as u64 - left_out, Ordering::Relaxed);
                        if self.failing.swap(false, Ordering::Relaxed) {
                            eprintln!("Logging to {} works again", self.sink.name);
                        }
                        break;
                    }
                    Reply::Refused { status, .. }
                        if status == StatusCode::PAYLOAD_TOO_LARGE && batch.len() > 1 =>
                    {
                        let (one, other) = batch.split_at(batch.len() / 2);
                        parts.extend([other.to_vec(), one.to_vec()]);
                        break;
                    }
                    Reply::Refused { why, status, .. } => {
                        let advice = (self.sink.advice)(status);
                        self.failed(format!("{why}. {advice}").trim_end());
                        self.drop_items(batch.len());
                        break;
                    }
                    Reply::Later { why, after, status } => {
                        self.failed(&why);
                        if status == Some(StatusCode::INTERNAL_SERVER_ERROR)
                            && attempt + 1 >= SERVER_ERRORS
                        {
                            self.drop_items(batch.len());
                            break;
                        }
                        after
                    }
                };
                if closing.has_changed().is_err() {
                    // The queue is gone, and with it everyone who could want this.
                    return;
                }
                let wait = after.unwrap_or(pause(attempt)).min(LONGEST_WAIT * 4);
                attempt += 1;
                if *closing.borrow() {
                    tokio::time::sleep(wait.min(Duration::from_millis(500))).await;
                } else {
                    // A gateway that stops tries once more right away.
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = closing.changed() => {}
                    }
                }
            }
        }
    }
}

/// The items that wait for one destination, and the task that sends them.
pub struct Queue<T> {
    shared: Arc<Shared<T>>,
    sender: mpsc::Sender<Arc<T>>,
    closing: watch::Sender<bool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl<T: Item> Queue<T> {
    pub fn start(sink: Sink<T>, client: reqwest::Client) -> Self {
        let shared = Arc::new(Shared {
            sink,
            client,
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
            waiting_bytes: AtomicUsize::new(0),
            failing: AtomicBool::new(false),
        });
        let (sender, items) = mpsc::channel(WAITING);
        let (closing, closed) = watch::channel(false);
        let worker = tokio::spawn(work(shared.clone(), items, closed));
        Self {
            shared,
            sender,
            closing,
            worker: Mutex::new(Some(worker)),
        }
    }

    pub fn name(&self) -> &str {
        &self.shared.sink.name
    }

    /// Hands over an item without ever waiting. What doesn't fit is dropped and counted.
    pub fn push(&self, item: Arc<T>) {
        let shared = &self.shared;
        if !(shared.sink.wants)(&item) {
            return;
        }
        let bytes = item.bytes();
        let waiting = shared.waiting_bytes.fetch_add(bytes, Ordering::Relaxed);
        shared.waiting.fetch_add(1, Ordering::Relaxed);
        if waiting + bytes > WAITING_BYTES || self.sender.try_send(item).is_err() {
            shared.waiting_bytes.fetch_sub(bytes, Ordering::Relaxed);
            shared.waiting.fetch_sub(1, Ordering::Relaxed);
            shared.drop_items(1);
        }
    }

    pub fn counts(&self) -> Counts {
        Counts {
            sent: self.shared.sent.load(Ordering::Relaxed),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
            waiting: self.shared.waiting.load(Ordering::Relaxed) as u64,
        }
    }

    /// Delivers what is left, for at most this long.
    pub async fn finish(&self, limit: Duration) {
        self.closing.send_replace(true);
        let Some(mut worker) = lock(&self.worker).take() else {
            return;
        };
        if tokio::time::timeout(limit, &mut worker).await.is_err() {
            worker.abort();
            let lost = self.counts().waiting;
            if lost > 0 {
                eprintln!("{lost} events for {} were lost", self.name());
            }
        }
    }
}

async fn work<T: Item>(
    shared: Arc<Shared<T>>,
    mut items: mpsc::Receiver<Arc<T>>,
    mut closing: watch::Receiver<bool>,
) {
    let slots = Arc::new(Semaphore::new(PARALLEL));
    let mut sending = JoinSet::new();
    loop {
        let first = tokio::select! {
            biased;
            item = items.recv() => item,
            // Closed queues still hand out what they hold.
            _ = closing.changed() => {
                items.close();
                continue;
            }
        };
        let Some(first) = first else { break };
        let mut bytes = first.bytes();
        let mut batch = vec![first];
        let full = Instant::now() + LINGER;
        while batch.len() < BATCH && bytes < BATCH_BYTES {
            let next = tokio::select! {
                biased;
                item = items.recv() => item,
                _ = closing.changed() => {
                    items.close();
                    continue;
                }
                _ = tokio::time::sleep_until(full) => None,
            };
            let Some(next) = next else { break };
            bytes += next.bytes();
            batch.push(next);
        }
        let Ok(slot) = slots.clone().acquire_owned().await else {
            break;
        };
        while sending.try_join_next().is_some() {}
        let (shared, closing) = (shared.clone(), closing.clone());
        sending.spawn(async move {
            let count = batch.len();
            shared.deliver(batch, closing).await;
            shared.waiting.fetch_sub(count, Ordering::Relaxed);
            shared.waiting_bytes.fetch_sub(bytes, Ordering::Relaxed);
            drop(slot);
        });
    }
    sending.join_all().await;
}

type Previous = HashMap<String, f64>;
type RenderMetrics = dyn Fn(&Snapshot, &Previous) -> Result<(Vec<Call>, Previous)> + Send + Sync;

/// Sends metrics at regular times.
pub struct Exporter {
    pub name: &'static str,
    pub interval: Duration,
    pub render: Box<RenderMetrics>,
    /// Counters as they were when the destination last accepted them.
    pub previous: Mutex<Previous>,
    pub failing: AtomicBool,
    pub advice: Advice,
}

impl Exporter {
    /// Metrics that don't arrive aren't lost: the next ones include them.
    pub async fn export(&self, client: &reqwest::Client, snapshot: Snapshot) {
        let result = self.try_export(client, &snapshot).await;
        let failing = result.is_err();
        if self.failing.swap(failing, Ordering::Relaxed) != failing {
            match result {
                Ok(()) => eprintln!("Metrics to {} work again", self.name),
                Err(why) => eprintln!("Metrics to {} fail: {why}", self.name),
            }
        }
    }

    pub async fn try_export(
        &self,
        client: &reqwest::Client,
        snapshot: &Snapshot,
    ) -> Result<(), String> {
        let rendered = (self.render)(snapshot, &lock(&self.previous));
        let (calls, now) = rendered.map_err(|err| format!("{err:#}"))?;
        for call in calls {
            match send(client, call).await {
                Reply::Accepted(0) => {}
                Reply::Accepted(count) => return Err(format!("{count} values were left out")),
                Reply::Later { why, .. } => return Err(why),
                Reply::Refused { why, status, .. } => {
                    return Err(format!("{why}. {}", (self.advice)(status))
                        .trim_end()
                        .to_owned())
                }
            }
        }
        *lock(&self.previous) = now;
        Ok(())
    }
}

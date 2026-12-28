//! Gets events to their destinations in batches, with a bounded queue for each.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use anyhow::Result;
use axum::http::{header, HeaderMap, Method, StatusCode};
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
/// Failures in a row that may be about what is in a batch rather than about the destination.
const SUSPICIOUS: u32 = 5;
/// The first pause after a failure lasts about this long.
const PAUSE_MS: u64 = if cfg!(test) { 20 } else { 500 };

pub trait Item: Send + Sync + 'static {
    fn bytes(&self) -> usize;
}

pub const TIMEOUT: Duration = Duration::from_secs(10);

/// A request to a destination.
#[derive(Clone)]
pub struct Call {
    pub method: Method,
    pub url: reqwest::Url,
    pub headers: HeaderMap,
    pub body: bytes::Bytes,
    pub timeout: Duration,
    /// Adds what depends on the moment of sending.
    pub sign: Option<Arc<Sign>>,
}

type Sign = dyn Fn(&[u8], &mut HeaderMap) -> Result<()> + Send + Sync;
pub type Wants<T> = dyn Fn(&T) -> bool + Send + Sync;
type Render<T> = dyn Fn(&[Arc<T>]) -> Result<Call> + Send + Sync;

/// How much goes into one call.
#[derive(Clone, Copy)]
pub struct Pace {
    /// How long the first item of a batch waits for others.
    pub linger: Duration,
    pub items: usize,
    pub bytes: usize,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            linger: LINGER,
            items: BATCH,
            bytes: BATCH_BYTES,
        }
    }
}

/// Where items of one kind go.
#[derive(Clone)]
pub struct Sink<T> {
    pub name: String,
    pub render: Arc<Render<T>>,
    /// Which items to send at all.
    pub wants: Arc<Wants<T>>,
    pub pace: Pace,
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
        .user_agent(crate::gateway::USER_AGENT)
        .connect_timeout(Duration::from_secs(5))
        .build()?)
}

/// Sends one request and reads what came of it.
pub async fn send(client: &reqwest::Client, mut call: Call) -> Reply {
    let host = call.url.host_str().unwrap_or_default().to_owned();
    if let Some(sign) = call.sign.take() {
        // Hashing megabytes would hold up requests on this thread.
        let signed = tokio::task::spawn_blocking(move || {
            sign(&call.body, &mut call.headers)?;
            anyhow::Ok(call)
        });
        call = match signed.await {
            Ok(Ok(call)) => call,
            _ => {
                return Reply::Later {
                    why: format!("could not sign a call to {host}"),
                    after: None,
                    status: None,
                }
            }
        };
    }
    let request = client
        .request(call.method, call.url)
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
    let is_protobuf = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().ends_with(b"protobuf"));
    let said = start_of(response).await;
    if status.is_success() && is_protobuf {
        return Reply::Accepted(left_out_of_protobuf(&said).unwrap_or(0));
    }
    let said = String::from_utf8_lossy(&said).into_owned();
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
async fn start_of(mut response: reqwest::Response) -> Vec<u8> {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        body.extend_from_slice(&chunk);
        if body.len() > 8_192 {
            break;
        }
    }
    body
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

/// The same from Protobuf, where `partial_success` and the count in it are both the first field.
fn left_out_of_protobuf(said: &[u8]) -> Option<u64> {
    fn number(bytes: &mut &[u8]) -> Option<u64> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let (byte, rest) = bytes.split_first()?;
            *bytes = rest;
            number |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(number);
            }
        }
        None
    }
    let mut bytes = said.strip_prefix(&[0x0a])?;
    let size = usize::try_from(number(&mut bytes)?).ok()?;
    let mut inside = bytes.get(..size)?.strip_prefix(&[0x08])?;
    number(&mut inside)
}

/// How long to wait after a failure: what the destination asked for, but at least a pause that
/// doubles each time, with some chance so that gateways don't all return at once.
pub fn wait(after: Option<Duration>, attempt: u32) -> Duration {
    let longest = Duration::from_millis(PAUSE_MS << attempt.min(6)).min(LONGEST_WAIT);
    let chance = u32::from(uuid::Uuid::new_v4().as_bytes()[0]);
    (longest * (256 + chance) / 512).max(after.unwrap_or_default())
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
    /// Calls that the destination accepted.
    accepted: AtomicU64,
    /// Items that aren't delivered or dropped yet, and their size.
    waiting: AtomicUsize,
    waiting_bytes: AtomicUsize,
    /// Whether the last attempt failed, so that only changes are printed.
    failing: AtomicBool,
}

impl<T: Item> Shared<T> {
    /// Counts items that don't wait any more, because they were delivered or `dropped`.
    fn done(&self, items: &[Arc<T>], dropped: usize) {
        let (count, dropped) = (items.len(), dropped.min(items.len()));
        self.dropped.fetch_add(dropped as u64, Ordering::Relaxed);
        self.sent
            .fetch_add((count - dropped) as u64, Ordering::Relaxed);
        let bytes = items.iter().map(|item| item.bytes()).sum();
        self.waiting_bytes.fetch_sub(bytes, Ordering::Relaxed);
        self.waiting.fetch_sub(count, Ordering::Relaxed);
    }

    fn failed(&self, why: &str) {
        if !self.failing.swap(true, Ordering::Relaxed) {
            eprintln!("Logging to {} fails: {why}", self.sink.name);
        }
    }

    /// Sends a batch until the destination takes or refuses it. While a destination is down this
    /// goes on, so that only what doesn't fit the queue is lost. A batch that keeps failing may be
    /// at fault itself, so it's split, and what still fails while others get through is dropped.
    async fn deliver(
        &self,
        batch: Vec<Arc<T>>,
        slots: &Semaphore,
        mut closing: watch::Receiver<bool>,
    ) {
        let mut parts = VecDeque::from([Part {
            items: batch,
            seen: self.accepted.load(Ordering::Relaxed),
            strikes: 0,
        }]);
        // Failures in a row, whichever part they were about.
        let mut attempt = 0;
        'parts: while let Some(mut part) = parts.pop_front() {
            let Ok(slot) = slots.acquire().await else {
                return;
            };
            let mut slot = Some(slot);
            let count = part.items.len();
            let render = self.sink.render.clone();
            let items = part.items.clone();
            let writer = WRITERS.acquire().await;
            // Writing hundreds of events as JSON would hold up requests on this thread.
            let call = tokio::task::spawn_blocking(move || render(&items)).await;
            drop(writer);
            let Ok(Ok(call)) = call else {
                self.done(&part.items, count);
                continue;
            };
            loop {
                let (after, busy) = match send(&self.client, call.clone()).await {
                    Reply::Accepted(left_out) => {
                        let left_out = usize::try_from(left_out).unwrap_or(count);
                        self.done(&part.items, left_out);
                        self.accepted.fetch_add(1, Ordering::Relaxed);
                        if self.failing.swap(false, Ordering::Relaxed) {
                            eprintln!("Logging to {} works again", self.sink.name);
                        }
                        attempt = 0;
                        continue 'parts;
                    }
                    Reply::Refused { status, .. }
                        if status == StatusCode::PAYLOAD_TOO_LARGE && count > 1 =>
                    {
                        part.split(&mut parts);
                        continue 'parts;
                    }
                    Reply::Refused { why, status, .. } => {
                        let advice = (self.sink.advice)(status);
                        self.failed(format!("{why}. {advice}").trim_end());
                        self.done(&part.items, count);
                        continue 'parts;
                    }
                    Reply::Later { why, after, status } => {
                        self.failed(&why);
                        // Too many requests is never about what is in them.
                        let busy = status == Some(StatusCode::TOO_MANY_REQUESTS);
                        let accepted = self.accepted.load(Ordering::Relaxed);
                        if !busy && part.seen != accepted {
                            part.seen = accepted;
                            part.strikes += 1;
                            if count == 1 && part.strikes >= SUSPICIOUS {
                                self.done(&part.items, 1);
                                continue 'parts;
                            }
                        }
                        (after, busy)
                    }
                };
                if closing.has_changed().is_err() {
                    // The queue is gone, and with it everyone who could want this.
                    return;
                }
                let mut wait = wait(after, attempt).min(LONGEST_WAIT * 4);
                attempt += 1;
                let suspicious = attempt >= SUSPICIOUS;
                if suspicious {
                    // Others may get through meanwhile.
                    drop(slot.take());
                }
                if *closing.borrow() {
                    wait = wait.min(Duration::from_millis(500));
                    tokio::time::sleep(wait).await;
                } else {
                    // A gateway that stops tries once more right away.
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = closing.changed() => {}
                    }
                }
                if suspicious {
                    if busy {
                        parts.push_front(part);
                    } else if count > 1 {
                        part.split(&mut parts);
                    } else {
                        parts.push_back(part);
                    }
                    continue 'parts;
                }
            }
        }
    }
}

/// Some of a batch, on its own because the whole was too large or kept failing.
struct Part<T> {
    items: Vec<Arc<T>>,
    /// How many calls the destination had accepted when this last failed.
    seen: u64,
    /// How often this failed after others had got through.
    strikes: u32,
}

impl<T> Part<T> {
    /// Puts both halves first in line.
    fn split(mut self, parts: &mut VecDeque<Self>) {
        let other = self.items.split_off(self.items.len() / 2);
        for items in [other, self.items] {
            parts.push_front(Self {
                items,
                seen: self.seen,
                strikes: 0,
            });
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
            accepted: AtomicU64::new(0),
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
        let count = shared.waiting.fetch_add(1, Ordering::Relaxed);
        if count >= WAITING
            || waiting + bytes > WAITING_BYTES
            || self.sender.try_send(item).is_err()
        {
            shared.waiting_bytes.fetch_sub(bytes, Ordering::Relaxed);
            shared.waiting.fetch_sub(1, Ordering::Relaxed);
            shared.dropped.fetch_add(1, Ordering::Relaxed);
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
    let pace = shared.sink.pace;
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
        let full = Instant::now() + pace.linger;
        while batch.len() < pace.items && bytes < pace.bytes {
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
        // Batches form no faster than they can be sent, so that they get large.
        if slots.acquire().await.is_err() {
            break;
        }
        while sending.try_join_next().is_some() {}
        let (shared, slots, closing) = (shared.clone(), slots.clone(), closing.clone());
        sending.spawn(async move {
            shared.deliver(batch, &slots, closing).await;
        });
    }
    sending.join_all().await;
}

type Previous = HashMap<String, f64>;
/// Makes calls, each with the counters that its destination knows once it accepts it.
type RenderMetrics = dyn Fn(&Snapshot, &Previous) -> Result<Vec<(Call, Previous)>> + Send + Sync;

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
        let calls = rendered.map_err(|err| format!("{err:#}"))?;
        for (call, now) in calls {
            match send(client, call).await {
                Reply::Accepted(0) => lock(&self.previous).extend(now),
                Reply::Accepted(count) => return Err(format!("{count} values were left out")),
                Reply::Later { why, .. } => return Err(why),
                Reply::Refused { why, status, .. } => {
                    return Err(format!("{why}. {}", (self.advice)(status))
                        .trim_end()
                        .to_owned())
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_server_left_out_is_counted_in_both_formats() {
        let json = r#"{"partialSuccess":{"rejectedSpans":"3"}}"#;
        assert_eq!((left_out(json), left_out("")), (3, 0));
        // 300 spans, and a message.
        let some = [0x0a, 6, 0x08, 0xac, 0x02, 0x12, 1, b'x'];
        assert_eq!(left_out_of_protobuf(&some), Some(300));
        for none in [&[][..], &[0x0a, 0], &[0x0a, 3, 0x12, 1, b'x'], &some[..5]] {
            assert_eq!(left_out_of_protobuf(none), None);
        }
    }
}

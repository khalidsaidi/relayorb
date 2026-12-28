//! The whole gateway against fake destinations.

use crate::gateway::db::args;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{atomic::AtomicU16, Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use ring::hmac;
use serde_json::{json, Value};

use super::*;
use crate::gateway::{
    config::digest,
    ledger::{test_path, Ledger},
    people::{Actor, Group},
    routing_tests::Harness,
};

const PROMPT: &str = "a very private question";
const ANSWER: &str = "a very private answer";
const PARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

/// Remembers what it got. Answers with `status`, or not at all if that is 0.
#[derive(Clone, Default)]
struct Destination {
    calls: Arc<Mutex<Vec<(String, HeaderMap, Value)>>>,
    status: Arc<AtomicU16>,
}

impl Destination {
    async fn start() -> (Self, String) {
        let it = Self::default();
        it.answer(200);
        let router = Router::new()
            .route("/{*path}", post(receive))
            .with_state(it.clone())
            .layer(axum::extract::DefaultBodyLimit::disable());
        (it, listen(router).await)
    }

    fn answer(&self, status: u16) {
        self.status.store(status, Ordering::Relaxed);
    }

    fn calls(&self, path: &str) -> Vec<(HeaderMap, Value)> {
        lock(&self.calls)
            .iter()
            .filter(|(called, ..)| called == path)
            .map(|(_, headers, body)| (headers.clone(), body.clone()))
            .collect()
    }

    /// Waits for the first call on a path.
    async fn first(&self, path: &str) -> (HeaderMap, Value) {
        until(|| !self.calls(path).is_empty(), path).await;
        self.calls(path).remove(0)
    }
}

async fn receive(
    State(it): State<Destination>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let status = it.status.load(Ordering::Relaxed);
    let raw = json!(String::from_utf8_lossy(&body));
    let body = serde_json::from_slice(&body).unwrap_or(raw);
    lock(&it.calls).push((path, headers, body));
    if status == 0 {
        std::future::pending::<()>().await;
    }
    StatusCode::from_u16(status).unwrap().into_response()
}

async fn until(mut done: impl FnMut() -> bool, what: &str) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(10), "no {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn listen(router: Router) -> String {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, router).await });
    url
}

/// A provider that answers, streams, hangs in the middle of a stream or is overloaded.
async fn provider(Path(path): Path<String>, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    let usage = json!({"prompt_tokens":100,"completion_tokens":20,
        "prompt_tokens_details":{"cached_tokens":40}});
    if path.starts_with("wrong") {
        let error = json!({"error":"Incorrect API key provided"}).to_string();
        return (StatusCode::BAD_REQUEST, error).into_response();
    }
    if path.starts_with("busy") {
        let error = json!({"error":{"message":PROMPT}}).to_string();
        return (StatusCode::SERVICE_UNAVAILABLE, error).into_response();
    }
    if body["stream"] != true {
        let reply = json!({"id":"1","model":"m","usage":usage,
            "choices":[{"message":{"role":"assistant","content":ANSWER}}]});
        return axum::Json(reply).into_response();
    }
    let delta = |delta: Value| json!({"choices":[{"index":0,"delta":delta}]});
    let start = format!(
        "data: {}\n\ndata: {}\n\n",
        delta(json!({"role":"assistant","content":""})),
        delta(json!({"content":ANSWER}))
    );
    let end = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[],"usage":usage})
    );
    let kind = [("content-type", "text/event-stream")];
    let first = futures_util::stream::iter([Ok::<_, std::io::Error>(start)]);
    if path.starts_with("hang") {
        let body = Body::from_stream(first.chain(futures_util::stream::pending()));
        return (kind, body).into_response();
    }
    let rest = futures_util::stream::once(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        Ok(end)
    });
    (kind, Body::from_stream(first.chain(rest))).into_response()
}

struct Setup {
    gateway: Arc<Gateway>,
    url: String,
    ledger: Ledger,
    provider: String,
    client: reqwest::Client,
    dir: Arc<tempfile::TempDir>,
}

impl Setup {
    async fn new(logging: Value, app: Value) -> Self {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let ledger = Ledger::open(&test_path(dir.path())).unwrap();
        let provider = listen(Router::new().route("/{*path}", post(provider))).await;
        Self::on(dir, ledger, provider, logging, app).await
    }

    async fn on(
        dir: Arc<tempfile::TempDir>,
        ledger: Ledger,
        provider: String,
        logging: Value,
        app: Value,
    ) -> Self {
        let mut settings = json!({"requests_per_minute":10_000,
            "weekly_budget_micros":100_000_000,"team":"ml",
            "user":"ana","allowed_routes":["main","busy","backed","hang","wrong"]});
        for (name, value) in app.as_object().unwrap() {
            settings[name] = value.clone();
        }
        let route = |server: &str| {
            json!({"provider":"openai","model":format!("{server}-model"),"key_env":"PROVIDER",
                "base_url":format!("{provider}/{server}"),"context_tokens":100_000,
                "max_output_tokens":100,"retries":0,
                "prices":{"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000}})
        };
        let mut backed = route("busy");
        backed["fallbacks"] = json!(["main"]);
        backed["retries"] = json!(1);
        let mut wrong = route("wrong");
        wrong["provider"] = json!("xai");
        let config = json!({"apps":{},"logging":logging,"routes":{"wrong":wrong,
            "main":route("good"),"busy":route("busy"),"hang":route("hang"),"backed":backed}});
        let config: Config = serde_json::from_value(config).unwrap();
        config.validate().unwrap();
        ledger
            .write(move |db| {
                db.batch(
                    "INSERT INTO gateway_groups (kind, name, settings, created_ms)
                     VALUES ('team','ml','{\"limits\":{\"monthly_budget_micros\":500000000}}',1), ('user','ana','{\"teams\":{\"ml\":\"member\"}}',1),
                         ('user','zoe@example.com','{\"teams\":{\"ml\":\"member\"}}',1)
                     ON CONFLICT (kind, name) DO NOTHING",
                )?;
                db.execute(
                    "INSERT INTO gateway_keys (name, digest, settings, created_ms)
                     VALUES ('app',?1,?2,1)
                     ON CONFLICT (name) DO UPDATE SET settings=excluded.settings",
                    args![&digest("app-key"), settings.to_string()],
                )
            })
            .unwrap();
        let gateway = Gateway::for_test(
            config,
            ledger.clone(),
            BTreeMap::new(),
            BTreeMap::from([(
                "PROVIDER".to_owned(),
                HeaderValue::from_static("provider-key"),
            )]),
        )
        .with_admin_key("admin-key");
        let gateway = Arc::new(gateway);
        tokio::spawn(run(gateway.clone()));
        let url = listen(Gateway::shared_router(gateway.clone())).await;
        Self {
            gateway,
            url,
            ledger,
            provider,
            client: reqwest::Client::new(),
            dir,
        }
    }

    fn chat(&self, model: &str, stream: bool) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/v1/chat/completions", self.url))
            .bearer_auth("app-key")
            .header("traceparent", PARENT)
            .json(&json!({"model":model,"stream":stream,"max_tokens":50,
                "messages":[{"role":"user","content":PROMPT}]}))
    }

    async fn ask(&self, model: &str, stream: bool) -> String {
        let response = self.chat(model, stream).send().await.unwrap();
        response.text().await.unwrap()
    }

    async fn metrics(&self) -> String {
        let page = self.client.get(format!("{}/metrics", self.url));
        let page = page.bearer_auth("admin-key").send().await.unwrap();
        assert_eq!(page.status(), 200);
        page.text().await.unwrap()
    }
}

fn everything(url: &str, content: bool) -> Value {
    json!({
        "content": content,
        "prometheus": {},
        "opentelemetry": {"endpoint":format!("{url}/otel")},
        "langfuse": {"url":format!("{url}/langfuse"),"project":"pk","secret_key_env":"LANGFUSE"},
        "datadog": {"api_key_env":"DATADOG","base":format!("{url}/datadog")},
        "webhooks": [{"url":format!("{url}/hook"),"secret_env":"HOOK_SECRET"}],
        "slack": {"webhook_env":format!("{url}/slack")},
    })
}

const SPANS: [&str; 4] = [
    "otel/v1/traces",
    "langfuse/api/public/otel/v1/traces",
    "datadog/api/intake/llm-obs/v1/trace/spans",
    "hook",
];

/// OTLP attributes as a plain object.
fn attributes(span: &Value) -> Value {
    let mut plain = json!({});
    for attribute in span["attributes"].as_array().unwrap() {
        let value = attribute["value"].as_object().unwrap().values().next();
        plain[attribute["key"].as_str().unwrap()] = value.unwrap().clone();
    }
    plain
}

fn otlp_span(body: &Value) -> &Value {
    &body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]
}

#[tokio::test]
async fn each_destination_gets_the_request_in_its_own_form() {
    let (destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, false), json!({})).await;
    setup.ask("main", true).await;

    let (_, body) = destination.first(SPANS[0]).await;
    let span = otlp_span(&body);
    assert_eq!(span["traceId"], "0af7651916cd43dd8448eb211c80319c");
    assert_eq!(span["parentSpanId"], "b7ad6b7169203331");
    assert_eq!(span["name"], "chat good-model");
    let time = |name: &str| span[name].as_str().unwrap().parse::<u64>().unwrap();
    assert!(time("endTimeUnixNano") - time("startTimeUnixNano") >= 60_000_000);
    let found = attributes(span);
    assert_eq!(found["gen_ai.operation.name"], "chat");
    assert_eq!(found["gen_ai.provider.name"], "openai");
    assert_eq!(found["gen_ai.usage.input_tokens"], "100");
    assert_eq!(found["gen_ai.usage.cache_read.input_tokens"], "40");
    assert_eq!(found["gen_ai.usage.output_tokens"], "20");
    assert_eq!(found["gen_ai.request.stream"], true);
    // 60 input and 40 cached tokens at $1, and 20 output tokens at $2.
    assert_eq!(found["relayorb.cost_usd"], 0.000_14);
    assert_eq!(found["relayorb.team"], "ml");
    let first = found["gen_ai.response.time_to_first_chunk"]
        .as_f64()
        .unwrap();
    let whole = time("endTimeUnixNano") - time("startTimeUnixNano");
    // The provider waits for 60 ms before the end.
    assert!(first > 0.0 && first < whole as f64 / 1e9 - 0.05, "{first}");

    let (headers, body) = destination.first(SPANS[1]).await;
    let login = format!("Basic {}", STANDARD.encode("pk:LANGFUSE"));
    assert_eq!(headers["authorization"], login);
    assert_eq!(headers["x-langfuse-ingestion-version"], "4");
    let found = attributes(otlp_span(&body));
    assert_eq!(found["langfuse.observation.type"], "generation");
    assert_eq!(found["langfuse.user.id"], "ana");
    let details =
        |name: &str| -> Value { serde_json::from_str(found[name].as_str().unwrap()).unwrap() };
    assert_eq!(
        details("langfuse.observation.usage_details"),
        json!({"input":60,"input_cache_read":40,"input_cache_write":0,"output":20})
    );
    assert_eq!(
        details("langfuse.observation.cost_details"),
        json!({"total":0.00014})
    );

    let (headers, body) = destination.first(SPANS[2]).await;
    assert_eq!(headers["dd-api-key"], "DATADOG");
    assert_eq!(body["data"]["type"], "span");
    assert_eq!(body["data"]["attributes"]["ml_app"], "relayorb");
    let span = &body["data"]["attributes"]["spans"][0];
    assert_eq!(span["meta"]["kind"], "llm");
    assert_eq!(span["meta"]["model_name"], "good-model");
    assert_eq!(span["metrics"]["total_tokens"], 120.0);
    assert_eq!(span["metrics"]["total_cost"], 0.000_14);
    assert_eq!(span["status"], "ok");
    assert!(span["start_ns"].is_u64());
    let tags = span["tags"].as_array().unwrap();
    assert!(tags.contains(&json!("team:ml")), "{tags:?}");

    let (_, body) = destination.first(SPANS[3]).await;
    assert_eq!(body["type"], "requests");
    let event = &body["data"][0];
    assert_eq!(event["id"], setup.ledger.report(None, 1).unwrap()[0].id);
    assert_eq!(event["cost_micros"], 140);
    assert_eq!(event["streamed"], true);
    assert_eq!(event["usage"]["cache_read_tokens"], 40);

    // Nothing that anyone wrote, and no key.
    let sent = format!("{:?}", lock(&destination.calls));
    for secret in [PROMPT, ANSWER, "app-key", "provider-key"] {
        assert!(!sent.contains(secret), "{secret}");
    }
}

#[tokio::test]
async fn webhooks_are_signed_the_standard_way() {
    let (destination, url) = Destination::start().await;
    let secret = STANDARD.encode("0123456789abcdef01234567");
    let logging = json!({"webhooks":[{"url":format!("{url}/hook"),"alerts":false,
        "headers_env":"X-Team=a%2C b", "secret_env":format!("whsec_{secret}")}]});
    let setup = Setup::new(logging, json!({})).await;
    setup.ask("main", false).await;
    let (headers, body) = destination.first("hook").await;
    let text = |name: &str| headers[name].to_str().unwrap();
    let time: i64 = text("webhook-timestamp").parse().unwrap();
    assert!((crate::store::now_ms() / 1_000 - time).abs() < 10);
    assert_eq!(text("x-team"), "a, b");
    let signed = format!("{}.{time}.{body}", text("webhook-id"));
    let signature = STANDARD
        .decode(text("webhook-signature").strip_prefix("v1,").unwrap())
        .unwrap();
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"0123456789abcdef01234567");
    hmac::verify(&key, signed.as_bytes(), &signature).unwrap();
}

#[tokio::test]
async fn a_webhook_that_is_sent_again_is_signed_again() {
    let (destination, url) = Destination::start().await;
    destination.answer(503);
    let logging = json!({"webhooks":[{"url":format!("{url}/hook"),"alerts":false,
        "secret_env":"HOOK_SECRET"}]});
    let setup = Setup::new(logging, json!({})).await;
    setup.ask("main", false).await;
    let text = |headers: &HeaderMap, name: &str| headers[name].to_str().unwrap().to_owned();
    let times = || -> HashSet<String> {
        let calls = destination.calls("hook").into_iter();
        calls
            .map(|(headers, _)| text(&headers, "webhook-timestamp"))
            .collect()
    };
    until(|| times().len() > 1, "later timestamp").await;
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"HOOK_SECRET");
    let calls = destination.calls("hook");
    for (headers, body) in &calls {
        let id = text(headers, "webhook-id");
        assert_eq!(id, text(&calls[0].0, "webhook-id"));
        let signed = format!("{id}.{}.{body}", text(headers, "webhook-timestamp"));
        let signature = text(headers, "webhook-signature");
        let signature = STANDARD.decode(&signature[3..]).unwrap();
        hmac::verify(&key, signed.as_bytes(), &signature).unwrap();
    }
}

#[tokio::test]
async fn a_key_that_was_just_revoked_is_refused_and_logged() {
    let (destination, url) = Destination::start().await;
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let path = test_path(dir.path());
    let [one, other] = [(); 2].map(|()| Ledger::open(&path).unwrap());
    let provider = listen(Router::new().route("/{*path}", post(provider))).await;
    let setup = Setup::on(dir, one, provider, everything(&url, false), json!({})).await;
    let request = setup
        .client
        .post(format!("{}/v1/chat/completions", setup.url));
    let request = request.bearer_auth("app-key").json(
        &json!({"model":"main","max_tokens":5,"messages":[{"role":"user","content":PROMPT}]}),
    );
    let again = request.try_clone().unwrap();
    assert_eq!(request.send().await.unwrap().status(), 200);
    // This gateway remembers the key for a second when another one revokes it.
    let revoke = "UPDATE gateway_keys SET revoked_ms=1";
    other.write(move |db| db.batch(revoke)).unwrap();
    assert_eq!(again.send().await.unwrap().status(), 401);
    let refused = || {
        let calls = destination.calls(SPANS[0]).into_iter();
        let mut spans = calls.flat_map(|(_, body)| {
            let spans = &body["resourceSpans"][0]["scopeSpans"][0]["spans"];
            spans.as_array().unwrap().clone()
        });
        spans.find(|span| attributes(span)["relayorb.outcome"] == "invalid_api_key")
    };
    until(|| refused().is_some(), "refusal").await;
    assert_eq!(refused().unwrap()["traceId"].as_str().unwrap().len(), 32);
}

#[tokio::test]
async fn a_wrong_provider_key_is_the_providers_failure_whatever_the_status() {
    let (_destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, false), json!({})).await;
    let response = setup.chat("wrong", false).send().await.unwrap();
    assert_eq!(response.status(), 401);
    let page = setup.metrics().await;
    let line = "relayorb_provider_errors_total{route=\"wrong\",provider=\"xai\",\
        model=\"wrong-model\",error=\"401\"} 1";
    assert!(page.contains(line), "{page}");
}

#[tokio::test]
async fn work_on_a_route_that_was_removed_still_counts() {
    let (destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, false), json!({})).await;
    let route = setup.gateway.config().routes["main"].clone();
    let observer = setup.gateway.observer.as_ref();
    observer
        .unwrap()
        .know(&serde_json::from_value(json!({"routes":{}})).unwrap());
    let watch = Watch::open(observer, Api::Chat, &HeaderMap::new());
    watch.payer("app", None, None);
    let attempt = watch.attempt("batch", "main", &route, 100);
    attempt.status(200);
    attempt.settled("completed", None, 70);
    drop((watch, attempt));
    let (_, body) = destination.first("hook").await;
    let event = &body["data"][0];
    assert_eq!(event["outcome"], "completed");
    assert_eq!(
        (&event["route"], &event["cost_micros"]),
        (&json!("main"), &json!(70))
    );
}

#[test]
fn a_cancelled_batch_is_not_a_provider_failure() {
    let mut attempt = Event::sample(false).attempts.remove(0);
    attempt.outcome = "batch_expired";
    assert!(attempt.provider_failed());
    attempt.outcome = "batch_cancelled";
    assert!(!attempt.provider_failed());
}

#[tokio::test]
async fn content_goes_out_only_when_wanted() {
    let (destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, true), json!({})).await;
    let opted_out = setup.chat("main", true).header(CONTENT_HEADER, "false");
    opted_out.send().await.unwrap().text().await.unwrap();
    for path in SPANS {
        let (_, body) = destination.first(path).await;
        assert!(!body.to_string().contains("private"), "{path}");
    }
    lock(&destination.calls).clear();

    for stream in [true, false] {
        setup.ask("main", stream).await;
        for path in SPANS {
            let (_, body) = destination.first(path).await;
            let text = body.to_string();
            assert!(
                text.contains(PROMPT) && text.contains(ANSWER),
                "{path} {text}"
            );
            assert!(!text.contains("app-key") && !text.contains("provider-key"));
        }
        let (_, body) = destination.first(SPANS[2]).await;
        let span = &body["data"]["attributes"]["spans"][0];
        assert_eq!(
            span["meta"]["output"]["messages"],
            json!([{"role":"assistant","content":ANSWER}])
        );
        lock(&destination.calls).clear();
    }
    assert!(!setup.metrics().await.contains("private"));
}

#[tokio::test]
async fn one_event_covers_retries_and_fallbacks() {
    let (destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, false), json!({})).await;
    setup.ask("backed", false).await;
    let (_, body) = destination.first("hook").await;
    let event = &body["data"][0];
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&event["retries"], &event["fallbacks"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(event["route"], "main");
    assert_eq!(event["outcome"], "completed");
    assert_eq!(event["error"], Value::Null);
    let statuses: Vec<&Value> = event["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|attempt| &attempt["provider_status"])
        .collect();
    assert_eq!(statuses, [503, 503, 200]);
    let page = setup.metrics().await;
    let line = "relayorb_provider_errors_total{route=\"backed\",provider=\"openai\",\
        model=\"busy-model\",error=\"503\"} 2";
    assert!(page.contains(line), "{page}");

    // Providers can repeat the prompt in an error.
    lock(&destination.calls).clear();
    setup.ask("busy", false).await;
    let (_, body) = destination.first("hook").await;
    assert_eq!(body["data"][0]["error"], "503");
    assert!(!format!("{:?}", lock(&destination.calls)).contains(PROMPT));
}

#[tokio::test]
async fn a_client_that_hangs_up_is_not_a_provider_failure() {
    let (destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, true), json!({})).await;
    let mut response = setup.chat("hang", true).send().await.unwrap();
    response.chunk().await.unwrap();
    drop(response);
    let (_, body) = destination.first("hook").await;
    let event = &body["data"][0];
    assert_eq!(event["outcome"], "interrupted_estimate");
    assert_eq!(event["error"], Value::Null);
    assert!(event["cost_micros"].as_i64().unwrap() > 0);
    assert_eq!(event["content"]["output"][0]["content"], ANSWER);
    assert!(!setup.metrics().await.contains("provider_errors_total{"));
}

#[tokio::test]
async fn refusals_are_events_but_strangers_only_count() {
    let (destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, false), json!({"budget_micros":10})).await;
    let endpoint = format!("{}/v1/chat/completions", setup.url);
    for _ in 0..3 {
        let wrong = setup
            .client
            .post(&endpoint)
            .bearer_auth("wrong")
            .json(&json!({}));
        assert_eq!(wrong.send().await.unwrap().status(), 401);
    }
    setup.ask("nowhere", false).await;
    setup.ask("main", false).await;
    until(
        || {
            let calls = destination.calls("hook");
            let events = calls.iter().map(|(_, body)| &body["data"]);
            events
                .filter_map(Value::as_array)
                .map(Vec::len)
                .sum::<usize>()
                == 2
        },
        "two refusals",
    )
    .await;
    let calls = destination.calls("hook");
    let events: Vec<&Value> = calls
        .iter()
        .filter_map(|(_, body)| body["data"].as_array())
        .flatten()
        .collect();
    assert_eq!(events[0]["outcome"], "route_denied");
    assert_eq!(events[0]["status"], 403);
    // A name that a client made up isn't repeated.
    assert_eq!(events[0]["route"], Value::Null);
    assert_eq!(events[1]["outcome"], "over_budget");
    assert_eq!(events[1]["route"], "main");
    let ids: Vec<String> = setup
        .ledger
        .report(None, 5)
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert!(events
        .iter()
        .all(|event| ids.contains(&event["id"].as_str().unwrap().to_owned())));
    let page = setup.metrics().await;
    for line in [
        "relayorb_refusals_total{reason=\"invalid_api_key\",key=\"\"} 3",
        "relayorb_refusals_total{reason=\"over_budget\",key=\"app\"} 1",
        "relayorb_refusals_total{reason=\"route_denied\",key=\"app\"} 1",
        "relayorb_open_requests 0",
    ] {
        assert!(page.contains(line), "{line}\n{page}");
    }
    assert!(!page.contains("nowhere"));
}

#[tokio::test]
async fn metrics_need_their_own_token_or_the_admin_key() {
    let token = "METRICS_TOKEN_WITH_32_CHARACTERS!";
    let logging = json!({"prometheus":{"token_env":token}});
    let setup = Setup::new(logging, json!({"daily_budget_micros":1_000_000})).await;
    setup.ask("main", true).await;
    let page = |key: Option<&str>| {
        let request = setup.client.get(format!("{}/metrics", setup.url));
        match key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
        .send()
    };
    assert_eq!(page(None).await.unwrap().status(), 401);
    assert_eq!(page(Some("app-key")).await.unwrap().status(), 401);
    assert_eq!(page(Some("admin-key")).await.unwrap().status(), 200);
    let page = page(Some(token)).await.unwrap().text().await.unwrap();
    let labels = "route=\"main\",provider=\"openai\",model=\"good-model\"";
    for line in [
        format!("relayorb_requests_total{{{labels},api=\"chat\",outcome=\"completed\"}} 1"),
        format!("relayorb_tokens_total{{{labels},type=\"input\"}} 60"),
        format!("relayorb_tokens_total{{{labels},type=\"cache_read\"}} 40"),
        "relayorb_spend_usd_total{key=\"app\",team=\"ml\",user=\"ana\",route=\"main\"} 0.00014".to_owned(),
        "relayorb_budget_limit_usd{scope=\"key\",name=\"app\",period=\"daily\"} 1".to_owned(),
        "relayorb_budget_remaining_usd{scope=\"key\",name=\"app\",period=\"daily\"} 0.99986"
            .to_owned(),
        format!("relayorb_time_to_first_token_seconds_count{{{labels},api=\"chat\",outcome=\"completed\"}} 1"),
    ] {
        assert!(page.contains(&line), "{line}\n{page}");
    }

    let config: Config =
        serde_json::from_value(json!({"logging":{"prometheus":{}},"routes":{}})).unwrap();
    let refused = Observer::start(&config, false, |_| None).err().unwrap();
    assert!(refused.to_string().contains("admin key"), "{refused}");
}

#[tokio::test]
async fn a_request_never_waits_for_a_destination() {
    let (destination, url) = Destination::start().await;
    destination.answer(0);
    let setup = Setup::new(everything(&url, false), json!({})).await;
    let began = Instant::now();
    for _ in 0..50 {
        assert!(setup.ask("main", false).await.contains(ANSWER));
    }
    // A busy machine needs a while, and waiting for the destination would take minutes.
    assert!(began.elapsed() < Duration::from_secs(30));
    destination.first("hook").await;
}

struct Number(usize);

impl deliver::Item for Number {
    fn bytes(&self) -> usize {
        1_000
    }
}

fn numbers(url: &str) -> Queue<Number> {
    let url = reqwest::Url::parse(&format!("{url}/numbers")).unwrap();
    let sink = deliver::Sink {
        name: "numbers".to_owned(),
        render: Arc::new(move |items: &[Arc<Number>]| {
            let numbers: Vec<usize> = items.iter().map(|item| item.0).collect();
            Ok(deliver::Call {
                method: Method::POST,
                url: url.clone(),
                headers: HeaderMap::new(),
                body: serde_json::to_vec(&numbers)?.into(),
                timeout: Duration::from_secs(1),
                sign: None,
            })
        }),
        wants: Arc::new(|_| true),
        pace: deliver::Pace::default(),
        advice: |_| "",
    };
    Queue::start(sink, deliver::client().unwrap())
}

fn received(destination: &Destination) -> Vec<usize> {
    let calls = destination.calls("numbers");
    let numbers = calls.iter().filter_map(|(_, body)| body.as_array());
    let mut all: Vec<usize> = numbers
        .flatten()
        .map(|number| number.as_u64().unwrap() as usize)
        .collect();
    all.sort_unstable();
    all
}

#[tokio::test]
async fn events_travel_in_batches() {
    let (destination, url) = Destination::start().await;
    let queue = numbers(&url);
    for number in 0..1_200 {
        queue.push(Arc::new(Number(number)));
    }
    until(|| queue.counts().sent == 1_200, "delivery").await;
    assert_eq!(received(&destination), (0..1_200).collect::<Vec<_>>());
    assert_eq!(destination.calls("numbers").len(), 3);
}

#[tokio::test]
async fn a_destination_that_is_down_costs_only_what_does_not_fit() {
    let (destination, url) = Destination::start().await;
    destination.answer(503);
    let queue = numbers(&url);
    let began = Instant::now();
    for number in 0..30_000 {
        queue.push(Arc::new(Number(number)));
    }
    assert!(began.elapsed() < Duration::from_secs(1));
    let counts = queue.counts();
    assert!(
        (10_000..=12_501).contains(&counts.waiting),
        "{}",
        counts.waiting
    );
    assert_eq!(counts.waiting + counts.dropped, 30_000);
    until(|| !destination.calls("numbers").is_empty(), "attempt").await;
    destination.answer(200);
    lock(&destination.calls).clear();
    until(|| queue.counts().waiting == 0, "delivery").await;
    // Nothing that was waiting got lost.
    assert_eq!(queue.counts().sent, counts.waiting);
}

#[test]
fn a_destination_cannot_ask_for_a_tight_loop() {
    let zero = Some(Duration::ZERO);
    assert!(deliver::wait(zero, 3) >= Duration::from_millis(80));
    let long = Duration::from_secs(60);
    assert_eq!(deliver::wait(Some(long), 0), long);
}

/// Fails every call with the number 13 in it, and those without it for as long as `down`.
async fn picky(down: Arc<std::sync::atomic::AtomicBool>) -> (Destination, String) {
    let it = Destination::default();
    let taken = it.clone();
    let answer = move |body: Bytes| async move {
        let body: Vec<usize> = serde_json::from_slice(&body).unwrap();
        if down.load(Ordering::Relaxed) || body.contains(&13) {
            return StatusCode::GATEWAY_TIMEOUT;
        }
        lock(&taken.calls).push(("numbers".to_owned(), HeaderMap::new(), json!(body)));
        StatusCode::OK
    };
    (
        it,
        listen(Router::new().route("/numbers", post(answer))).await,
    )
}

#[tokio::test]
async fn an_event_that_never_gets_through_does_not_hold_up_the_others() {
    let (destination, url) = picky(Arc::default()).await;
    let queue = numbers(&url);
    // Enough of them for every slot, each in a batch of its own.
    for _ in 0..4 {
        queue.push(Arc::new(Number(13)));
        tokio::time::sleep(Duration::from_millis(1_050)).await;
    }
    for number in 100..200 {
        queue.push(Arc::new(Number(number)));
    }
    queue.push(Arc::new(Number(13)));
    until(|| queue.counts().sent == 100, "delivery").await;
    assert_eq!(received(&destination), (100..200).collect::<Vec<_>>());
    let mut more = 200;
    until(
        || {
            queue.push(Arc::new(Number(more)));
            more += 1;
            queue.counts().dropped == 5
        },
        "drop",
    )
    .await;
}

#[tokio::test]
async fn a_long_outage_loses_nothing() {
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (destination, url) = picky(down.clone()).await;
    let queue = numbers(&url);
    for number in 100..2_100 {
        queue.push(Arc::new(Number(number)));
    }
    // Long enough for batches to look suspicious and get split.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(queue.counts().dropped, 0);
    down.store(false, Ordering::Relaxed);
    until(|| queue.counts().sent == 2_000, "delivery").await;
    assert_eq!(received(&destination), (100..2_100).collect::<Vec<_>>());
}

#[tokio::test]
async fn datadog_gets_each_counter_once_when_a_part_fails() {
    let (sent, calls) = (Arc::new(Mutex::new(Vec::new())), AtomicU16::new(0));
    let (taken, calls) = (sent.clone(), Arc::new(calls));
    let answer = move |body: Bytes| async move {
        let body: Value = serde_json::from_slice(&body).unwrap();
        // The second call fails.
        if calls.fetch_add(1, Ordering::Relaxed) == 1 {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        for series in body["series"].as_array().unwrap() {
            lock(&taken).push(series["tags"].to_string());
        }
        StatusCode::ACCEPTED
    };
    let url = listen(Router::new().route("/api/v2/series", post(answer))).await;
    let settings = json!({"api_key_env":"DATADOG","base":url});
    let settings = serde_json::from_value(settings).unwrap();
    let (_, exporter) = datadog::datadog(&settings, &|name| Some(name.to_owned())).unwrap();
    let points = (0..1_000).map(|key| (vec![("key", key.to_string())], 1.0));
    let snapshot = metrics::Snapshot {
        families: vec![metrics::Family {
            name: "relayorb.spend",
            help: "",
            unit: metrics::Unit::Dollars,
            points: metrics::Points::Counter(points.collect()),
        }],
        registry: metrics::Registry::default(),
    };
    let client = deliver::client().unwrap();
    assert!(exporter.try_export(&client, &snapshot).await.is_err());
    exporter.try_export(&client, &snapshot).await.unwrap();
    exporter.try_export(&client, &snapshot).await.unwrap();
    let sent = lock(&sent);
    assert_eq!(sent.len(), 1_000);
    assert_eq!(sent.iter().collect::<HashSet<_>>().len(), 1_000);
}

#[tokio::test]
async fn refused_events_count_as_dropped_and_large_batches_are_split() {
    let (destination, url) = Destination::start().await;
    destination.answer(401);
    let queue = numbers(&url);
    queue.push(Arc::new(Number(1)));
    until(|| queue.counts().dropped == 1, "drop").await;

    destination.answer(413);
    for number in 0..4 {
        queue.push(Arc::new(Number(number)));
    }
    until(|| queue.counts().dropped == 5, "split").await;
    let sizes: Vec<usize> = destination
        .calls("numbers")
        .iter()
        .map(|(_, body)| body.as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, [1, 4, 2, 1, 1, 2, 1, 1]);
}

#[tokio::test]
async fn a_gateway_that_stops_sends_what_is_left() {
    let (destination, url) = Destination::start().await;
    let setup = Setup::new(everything(&url, false), json!({})).await;
    setup.ask("main", false).await;
    let began = Instant::now();
    finish(&setup.gateway).await;
    assert!(began.elapsed() < Duration::from_millis(900));
    for path in SPANS {
        assert_eq!(destination.calls(path).len(), 1, "{path}");
    }
    let (_, body) = &destination.calls("otel/v1/metrics")[0];
    let metrics = &body["resourceMetrics"][0]["scopeMetrics"][0]["metrics"];
    let names: Vec<&str> = metrics
        .as_array()
        .unwrap()
        .iter()
        .map(|metric| metric["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"gen_ai.client.inference.duration"),
        "{names:?}"
    );
    let (headers, body) = &destination.calls("datadog/api/v2/series")[0];
    assert_eq!(headers["dd-api-key"], "DATADOG");
    let spend = body["series"]
        .as_array()
        .unwrap()
        .iter()
        .find(|series| series["metric"] == "relayorb.spend")
        .unwrap();
    assert_eq!(
        (&spend["type"], &spend["interval"]),
        (&json!(1), &json!(60))
    );

    // The next counter holds only what is new.
    finish(&setup.gateway).await;
    let (_, body) = &destination.calls("datadog/api/v2/series")[1];
    assert!(!body.to_string().contains("relayorb.spend"));

    // One that is down can't keep the gateway from stopping.
    destination.answer(0);
    let setup = Setup::new(everything(&url, false), json!({})).await;
    setup.ask("main", false).await;
    let began = Instant::now();
    finish(&setup.gateway).await;
    assert!(began.elapsed() < LAST_CALL + Duration::from_secs(1));
}

#[tokio::test]
async fn gateways_that_share_a_ledger_send_an_alert_once() {
    let (destination, url) = Destination::start().await;
    let app = json!({"daily_budget_micros":25_000});
    let logging = everything(&url, false);
    let one = Setup::new(logging.clone(), app.clone()).await;
    let share = || {
        let (dir, ledger) = (one.dir.clone(), one.ledger.clone());
        Setup::on(
            dir,
            ledger,
            one.provider.clone(),
            logging.clone(),
            app.clone(),
        )
    };
    let other = share().await;
    let alerts = |destination: &Destination| -> Vec<Value> {
        let calls = destination.calls("hook").into_iter();
        let bodies = calls.map(|(_, body)| body);
        bodies.filter(|body| body["type"] == "alert").collect()
    };
    // Each costs 140 microdollars, so the 143rd passes 80%.
    for _ in 0..71 {
        one.ask("main", false).await;
        other.ask("main", false).await;
    }
    one.ask("main", false).await;
    until(|| alerts(&destination).len() == 1, "alert").await;
    let alert = &alerts(&destination)[0]["data"];
    assert_eq!(alert["title"], "Key app has used 80% of its daily budget");
    assert_eq!(alert["details"]["spent_micros"], 20_020);
    until(|| destination.calls("slack").len() == 1, "Slack message").await;
    let text = destination.calls("slack")[0].1["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.starts_with("*Key app has used 80%"), "{text}");
    while !other.ask("main", false).await.contains("over_budget") {}
    until(|| alerts(&destination).len() == 2, "second alert").await;
    let title = &alerts(&destination)[1]["data"]["title"];
    assert_eq!(title, "Key app has used up its daily budget");

    // A gateway that starts later looks at every budget, and has nothing new to say.
    let _third = share().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(alerts(&destination).len(), 2);
    assert_eq!(destination.calls("slack").len(), 2);
}

/// A mail server that takes everything except what comes for `gone@`, and remembers each line.
async fn post_office() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufStream};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let place = listener.local_addr().unwrap().to_string();
    let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = lines.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut wire = BufStream::new(stream);
                let (mut answer, mut is_text) = ("220 hello", false);
                let is_later = seen.lock().unwrap().iter().any(|line| line == ".");
                loop {
                    if !answer.is_empty() {
                        wire.write_all(format!("{answer}\r\n").as_bytes())
                            .await
                            .unwrap();
                        wire.flush().await.unwrap();
                    }
                    let mut line = String::new();
                    if wire.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let line = line.trim_end().to_owned();
                    answer = match line.split([' ', ':']).next().unwrap() {
                        _ if is_text && line != "." => "",
                        "." => "250 queued",
                        "EHLO" => "250-office\r\n250-8BITMIME\r\n250 AUTH LOGIN PLAIN",
                        "AUTH" => "235 welcome",
                        "RCPT" if line.contains("gone@") => "550 nobody here",
                        "RCPT" if line.contains("slow@") && !is_later => "451 try later",
                        "DATA" => "354 go on",
                        // It hangs, and the letter counts as delivered.
                        "QUIT" => "",
                        _ => "250 fine",
                    };
                    is_text = !matches!(line.as_str(), "." | "QUIT") && (is_text || line == "DATA");
                    seen.lock().unwrap().push(line);
                }
            });
        }
    });
    (place, lines)
}

#[tokio::test]
async fn alerts_go_to_mail_teams_and_pagerduty() {
    let (destination, url) = Destination::start().await;
    let (office, letters) = post_office().await;
    let logging = json!({
        "email":{"server":office,"username":"ann","password_env":"HOOK_SECRET",
            "from":"relay@example.com","to":["gone@example.com","ops@example.com","slow@example.com"],"owners":true},
        "microsoft_teams":{"webhook_env":format!("{url}/teams")},
        "pagerduty":{"url":format!("{url}/pager"),"routing_key_env":"HOOK_SECRET"},
        "alerts":{"budget_percent":[100]}});
    let app = json!({"daily_budget_micros":25_000,"user":"zoe@example.com"});
    let setup = Setup::new(logging, app).await;
    while !setup.ask("main", false).await.contains("over_budget") {}
    let (_, card) = destination.first("teams").await;
    let text = &card["attachments"][0]["content"]["body"][0]["text"];
    assert!(text.as_str().unwrap().starts_with("Key app has used"));
    until(
        || {
            let calls = destination.calls("pager");
            calls
                .last()
                .is_some_and(|(_, page)| page["payload"]["severity"] == "critical")
        },
        "page",
    )
    .await;
    let (_, page) = destination.calls("pager").pop().unwrap();
    assert_eq!(page["event_action"], "trigger");
    assert_eq!(page["payload"]["custom_details"]["kind"], "budget");
    until(
        || letters.lock().unwrap().iter().any(|line| line == "."),
        "letter",
    )
    .await;
    let lines = letters.lock().unwrap().clone();
    let has = |line: &str| lines.iter().any(|one| one == line);
    // The team hears of it even though one address is gone, and so does whoever has the key.
    assert!(has("RCPT TO:<ops@example.com>") && has("RCPT TO:<zoe@example.com>"));
    assert!(has("To: zoe@example.com") && has("From: RelayOrb <relay@example.com>"));
    assert!(lines
        .iter()
        .any(|line| line.starts_with("Subject: Key app has used")));
    // Whoever was put off gets it a little later, and the others don't get it again.
    let count = |line: &str| {
        let lines = letters.lock().unwrap();
        lines.iter().filter(|one| *one == line).count()
    };
    until(|| count("RCPT TO:<slow@example.com>") >= 2, "second try").await;
    until(|| count(".") >= 2, "letter for the last one").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(count("RCPT TO:<gone@example.com>"), 1);
    assert_eq!(count("RCPT TO:<ops@example.com>"), 1);
}

#[tokio::test]
async fn a_team_hears_that_its_budget_is_used_up() {
    let (office, letters) = post_office().await;
    let logging = json!({"email":{"server":office,"username":"ann","password_env":"HOOK_SECRET",
            "from":"relay@example.com","to":"ops@example.com","owners":true},
        "alerts":{"budget_percent":[100]}});
    let app = json!({"user":null,"weekly_budget_micros":null});
    let setup = Setup::new(logging, app).await;
    let people = [
        (
            "team",
            "ml",
            json!({"limits":{"daily_budget_micros":25_000}}),
        ),
        ("user", "lea@example.com", json!({"teams":{"ml":"lead"}})),
        ("user", "max@example.com", json!({"teams":{"ml":"member"}})),
        (
            "user",
            "off@example.com",
            json!({"teams":{"ml":"member"},"disabled":true}),
        ),
    ];
    let write = move |db: &mut crate::gateway::db::Db| {
        for (kind, name, settings) in people {
            db.execute(
                "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,1)
                 ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings",
                args![kind, name, settings.to_string()],
            )?;
        }
        Ok(())
    };
    setup.ledger.write(write).unwrap();
    while !setup.ask("main", false).await.contains("over_budget") {}
    let has = |line: &str| letters.lock().unwrap().iter().any(|one| one == line);
    until(|| has("."), "letter").await;
    for name in ["ops", "lea", "max"] {
        assert!(has(&format!("RCPT TO:<{name}@example.com>")), "{name}");
    }
    assert!(!has("RCPT TO:<off@example.com>"));
    assert!(has("To: undisclosed-recipients:;"));
}

#[tokio::test]
async fn an_alert_that_could_not_be_sent_waits_its_turn() {
    let (destination, url) = Destination::start().await;
    destination.answer(404);
    let logging = json!({"slack":{"webhook_env":format!("{url}/slack")},
        "alerts":{"budget_percent":[1]}});
    let setup = Setup::new(logging, json!({"daily_budget_micros":10_000})).await;
    setup.ask("main", false).await;
    until(|| !destination.calls("slack").is_empty(), "attempt").await;
    destination.answer(200);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(destination.calls("slack").len(), 1);
    // Five minutes later.
    let age = "UPDATE gateway_alerts SET claimed_ms=claimed_ms-300001";
    let aged = setup.ledger.write(move |db| db.batch(age));
    aged.unwrap();
    until(|| destination.calls("slack").len() == 2, "second attempt").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(destination.calls("slack").len(), 2);
}

#[tokio::test]
async fn an_alert_that_is_no_longer_true_is_not_sent() {
    let (destination, url) = Destination::start().await;
    destination.answer(404);
    let logging = json!({"slack":{"webhook_env":format!("{url}/slack")},
        "alerts":{"budget_percent":[1]}});
    let setup = Setup::new(logging, json!({"daily_budget_micros":10_000})).await;
    setup.ask("main", false).await;
    until(|| !destination.calls("slack").is_empty(), "attempt").await;
    destination.answer(200);
    let raise = "UPDATE gateway_keys SET
        settings=REPLACE(settings, '\"daily_budget_micros\":10000', '\"daily_budget_micros\":10000000')";
    setup.ledger.write(move |db| db.batch(raise)).unwrap();
    let budget = setup.ledger.keys().unwrap().remove(0).settings;
    assert_eq!(budget.daily_budget_micros, Some(10_000_000));
    // Time for the gateway to look again, and then five minutes more.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let age = "UPDATE gateway_alerts SET claimed_ms=claimed_ms-300001";
    setup.ledger.write(move |db| db.batch(age)).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(destination.calls("slack").len(), 1);

    // A route that recovered isn't news either.
    let observer = setup.gateway.observer.as_ref().unwrap();
    let mut alert = alerts::Alert::sample();
    alert.id = "provider:busy".to_owned();
    alert.kind = "provider_failing";
    let route = observer.route("busy").unwrap();
    let health = metrics::Health {
        failures: 9,
        since_ms: 0,
        last_ms: 100_000,
        error: "503".to_owned(),
    };
    lock(&observer.metrics).health.insert(route.clone(), health);
    let over = || alerts::is_over(&setup.gateway, observer, &alert);
    assert!(!over().await.unwrap());
    lock(&observer.metrics).health.remove(&route);
    assert!(over().await.unwrap());
}

#[tokio::test]
async fn only_the_budget_that_ran_out_is_announced() {
    let (destination, url) = Destination::start().await;
    let logging = json!({"slack":{"webhook_env":format!("{url}/slack")},
        "alerts":{"budget_percent":[100]}});
    // When the daily budget runs out, the weekly one is above 90% but still has room.
    let app = json!({"daily_budget_micros":50_000,"weekly_budget_micros":52_000});
    let setup = Setup::new(logging, app).await;
    while !setup.ask("main", false).await.contains("over_budget") {}
    let (_, body) = destination.first("slack").await;
    let text = body["text"].as_str().unwrap();
    assert!(text.contains("used up its daily budget"), "{text}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(destination.calls("slack").len(), 1);
}

#[tokio::test]
async fn lost_events_raise_an_alert_elsewhere() {
    let (good, good_url) = Destination::start().await;
    let (bad, bad_url) = Destination::start().await;
    bad.answer(401);
    let logging = json!({"slack":{"webhook_env":format!("{good_url}/slack")},
        "langfuse":{"url":bad_url,"project":"pk","secret_key_env":"LANGFUSE"}});
    let setup = Setup::new(logging, json!({})).await;
    setup.ask("main", false).await;
    let (_, body) = good.first("slack").await;
    assert!(
        body["text"].as_str().unwrap().contains("langfuse"),
        "{body}"
    );
}

#[tokio::test]
async fn the_test_command_tries_everything_and_fails_if_one_does() {
    let (destination, url) = Destination::start().await;
    let mut logging = everything(&url, false);
    logging.as_object_mut().unwrap().shift_remove("prometheus");
    let config: Config = serde_json::from_value(json!({"logging":logging,"routes":{}})).unwrap();
    let env = |name: &str| (!name.starts_with("OTEL_")).then(|| name.to_owned());
    test_destinations(&config, &Added::new(), &env)
        .await
        .unwrap();
    for path in SPANS
        .into_iter()
        .chain(["slack", "otel/v1/metrics", "datadog/api/v2/series"])
    {
        assert!(!destination.calls(path).is_empty(), "{path}");
    }
    destination.answer(401);
    assert!(test_destinations(&config, &Added::new(), &env)
        .await
        .is_err());
}

#[tokio::test]
async fn the_test_command_never_repeats_a_secret() {
    let echo = |uri: axum::http::Uri, headers: HeaderMap| async move {
        let login = headers["authorization"].to_str().unwrap();
        let token = login.strip_prefix("Basic ").unwrap();
        let key = String::from_utf8(STANDARD.decode(token).unwrap()).unwrap();
        let last = uri.path().rsplit('/').next().unwrap().to_owned();
        let said = format!("No: {uri} {last} {login} {token} {key}");
        (StatusCode::FORBIDDEN, said)
    };
    let url = listen(Router::new().route("/{*path}", post(echo))).await;
    let logging = json!({"langfuse":{"url":format!("{url}/hidden-path"),"project":"pk",
        "secret_key_env":"LANGFUSE_KEY"}});
    let config: Config = serde_json::from_value(json!({"logging":logging,"routes":{}})).unwrap();
    let added = Added::new();
    let trials = try_destinations(&config, &added, &|name: &str| Some(name.to_owned()));
    let said = trials.await.unwrap().remove(0).said;
    assert!(said.contains("answered 403: No: ***"), "{said}");
    let login = STANDARD.encode("pk:LANGFUSE_KEY");
    for secret in ["hidden-path", "LANGFUSE_KEY", &login] {
        assert!(!said.contains(secret), "{said}");
    }
}

#[test]
fn only_valid_trace_parents_count() {
    let read = |text: &str| {
        let value = HeaderValue::from_str(text).unwrap();
        TraceParent::read(&HeaderMap::from_iter([(
            axum::http::HeaderName::from_static("traceparent"),
            value,
        )]))
    };
    assert!(read(PARENT).unwrap().sampled);
    assert!(!read(&PARENT.replace("-01", "-00")).unwrap().sampled);
    let zeros = format!("00-{}-b7ad6b7169203331-01", "0".repeat(32));
    for bad in [
        "",
        "00-abc-def-01",
        &PARENT.to_uppercase(),
        &zeros,
        &format!("{PARENT}-x"),
    ] {
        assert_eq!(read(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn teams_can_have_destinations_of_their_own() {
    let (destination, url) = Destination::start().await;
    let hook = |name: &str, more: Value| {
        let mut hook = json!({"url":format!("{url}/{name}"),"secret_env":"HOOK_SECRET"});
        for (field, value) in more.as_object().unwrap() {
            hook[field] = value.clone();
        }
        hook
    };
    let logging = json!({
        "webhooks": [
            hook("research", json!({"only":{"teams":["ml"]},"content":true})),
            hook("others", json!({"except":{"teams":["m*"]}})),
            hook("all", json!({})),
        ],
        "langfuse": [{"url":format!("{url}/langfuse"),"project":"pk","secret_key_env":"LANGFUSE",
            "only":{"keys":["someone-else"]}}],
        "alerts": {"budget_percent":[1]},
    });
    let setup = Setup::new(logging, json!({"daily_budget_micros":10_000})).await;
    setup.ask("main", false).await;
    let kinds = |path: &str| {
        let calls = destination.calls(path);
        let kinds = calls.iter().map(|(_, body)| body["type"].as_str().unwrap());
        kinds.map(str::to_owned).collect::<BTreeSet<String>>()
    };
    let both = BTreeSet::from(["alert".to_owned(), "requests".to_owned()]);
    until(|| kinds("research") == both, "research").await;
    until(|| kinds("all") == both, "all").await;
    let request = |path: &str| {
        let calls = destination.calls(path);
        let found = calls.iter().find(|(_, body)| body["type"] == "requests");
        found.unwrap().1["data"][0].clone()
    };
    assert_eq!(request("research")["team"], "ml");
    assert!(request("research")["content"].is_object());
    assert!(request("all")["content"].is_null());
    assert!(destination.calls("others").is_empty());
    assert!(destination.calls("langfuse").is_empty());
}

#[tokio::test]
async fn storage_gets_files_with_an_event_on_each_line() {
    let files: Arc<Mutex<Vec<(String, HeaderMap, String)>>> = Arc::default();
    let seen = files.clone();
    let url = listen(
        Router::new().fallback(move |request: axum::extract::Request| async move {
            let (parts, body) = request.into_parts();
            assert_eq!(parts.method, Method::PUT);
            let body = axum::body::to_bytes(body, 1_000_000).await.unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            let file = (parts.uri.path().to_owned(), parts.headers, body);
            seen.lock().unwrap().push(file);
        }),
    )
    .await;
    let logging = json!({"s3":{"bucket":"calls","prefix":"gate way/","endpoint":url,
        "access_key_id_env":"KEY_ID","secret_access_key_env":"SECRET","every_seconds":1}});
    let setup = Setup::new(logging, json!({"requests_per_minute":100})).await;
    for _ in 0..3 {
        setup.ask("main", false).await;
    }
    // A slow machine needs more than the second that goes into one file.
    let written = || -> String {
        let files = files.lock().unwrap();
        files.iter().map(|(_, _, body)| body.as_str()).collect()
    };
    until(|| written().lines().count() >= 3, "three events").await;
    let (path, headers, _) = files.lock().unwrap()[0].clone();
    assert!(
        path.starts_with("/calls/gate%20way/20") && path.ends_with(".jsonl"),
        "{path}"
    );
    let signed = headers["authorization"].to_str().unwrap();
    assert!(signed.contains("Credential=KEY_ID/") && signed.contains("/us-east-1/s3/"));
    assert!(signed.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date"));
    let lines: Vec<Value> = written()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|line| line["outcome"] == "completed"));
}

#[tokio::test]
async fn several_collectors_keep_their_headers_apart() {
    let (destination, url) = Destination::start().await;
    let shared = format!("{url}/shared");
    let logging: Logging = serde_json::from_value(json!({"opentelemetry":[
        {}, {"endpoint":"http://collector.internal:4318","only":{"teams":["ml"]}}]}))
    .unwrap();
    let env = move |name: &str| match name {
        "OTEL_EXPORTER_OTLP_ENDPOINT" => Some(shared.clone()),
        "OTEL_EXPORTER_OTLP_HEADERS" => Some("authorization=shared".to_owned()),
        _ => None,
    };
    let sinks = Destinations::read(&logging, &env).unwrap().events;
    let sample = Arc::new(Event::sample(false));
    let headers = |index: usize| {
        let call = (sinks[index].render)(std::slice::from_ref(&sample)).unwrap();
        call.headers.get("authorization").cloned()
    };
    assert_eq!(headers(0).unwrap(), "shared");
    assert_eq!(headers(1), None);
    drop(destination);
}

#[tokio::test]
async fn an_alert_about_any_kind_of_budget_stays_true_until_it_is_sent() {
    let setup = Setup::new(json!({"alerts":{"budget_percent":[1]}}), json!({})).await;
    let limits = json!({"daily_budget_micros":100});
    let own = json!({"limits":{"daily_budget_micros":100},"per_model":{"main":limits},
        "members":{"ana":limits}});
    let whole = json!({"per_provider":{"openai":limits}});
    let one = json!({"limits":limits});
    let rows = [
        ("team", "ml", own),
        ("tag", "night", one.clone()),
        ("customer", "acme", one),
        (crate::gateway::people::Whole::KIND, "", whole),
    ];
    setup
        .ledger
        .write(move |db| {
            for (kind, name, settings) in rows {
                db.execute(
                    "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,1)
                     ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings",
                    args![kind, name, settings.to_string()],
                )?;
            }
            Ok(())
        })
        .unwrap();
    let observer = setup.gateway.observer.as_ref().unwrap();
    setup
        .ledger
        .write(|db| {
            db.batch(
                "INSERT INTO gateway_requests (id, started_ms, app, route, provider, model, outcome,
                    reserved_micros, cost_micros, input_tokens, cache_read_tokens, cache_write_tokens,
                    output_tokens, team, member, customer, tags)
                 VALUES ('spent', NOW_MS, 'app', 'main', 'openai', 'm', 'pending', 90, NULL, 1, 0, 0, 1,
                    'ml', 'ana', 'acme', '[\"night\"]')"
                    .replace("NOW_MS", &crate::store::now_ms().to_string())
                    .as_str(),
            )?;
            db.batch("UPDATE gateway_requests SET outcome='completed', cost_micros=90")
        })
        .unwrap();
    let state = setup.gateway.clone();
    let all = database(move || alerts::budgets(&state.config(), &state.ledger, None));
    let all = all.await.unwrap();
    let mut kinds = BTreeSet::new();
    for budget in all.iter().filter(|budget| budget.limit == 100) {
        let alert = budget.alert(&[1], false).unwrap();
        kinds.insert(budget.scope.describe());
        let over = alerts::is_over(&setup.gateway, observer, &alert).await;
        assert!(!over.unwrap(), "{}", alert.id);
    }
    assert!(kinds.len() >= 6, "{kinds:?}");
}

#[tokio::test]
async fn admins_add_and_remove_destinations_while_the_gateway_runs() {
    let (destination, url) = Destination::start().await;
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let provider = listen(Router::new().route("/{*path}", post(provider))).await;
    // Without a logging field in the config.
    let setup = Setup::on(dir, ledger, provider, Value::Null, json!({})).await;
    let call = async |method: &str, path: &str, body: Value| {
        let url = format!("{}/admin/api/{path}", setup.url);
        let request = setup.client.request(method.parse().unwrap(), url);
        let answer = request
            .bearer_auth("admin-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        (status, answer.json::<Value>().await.unwrap())
    };
    let hook = |path: &str, more: Value| {
        let mut hook = json!({"type":"webhook","url":format!("{url}/{path}"),
            "secret_env":"RELAYORB_LOG_HOOK","only":{"teams":["ml"]}});
        for (field, value) in more.as_object().unwrap() {
            hook[field] = value.clone();
        }
        hook
    };
    setup.ask("main", false).await;
    // Only variables that are meant for this can go to a new server.
    let bad = hook("a", json!({"secret_env":"OPENAI_API_KEY"}));
    let (status, answer) = call("PUT", "logging/destinations/ml-hook", bad).await;
    assert_eq!(status, 400, "{answer}");
    assert!(answer.to_string().contains("RELAYORB_LOG_"), "{answer}");
    for (name, settings) in [
        ("otel", json!({"type":"opentelemetry"})),
        ("s3", json!({"type":"s3","bucket":"calls"})),
        (
            "typo",
            json!({"type":"webhook","url":url,"secret_env":"RELAYORB_LOG_A","contents":true}),
        ),
    ] {
        let path = format!("logging/destinations/{name}");
        assert_eq!(call("PUT", &path, settings).await.0, 400, "{name}");
    }

    let good = hook("a", json!({"content":true}));
    let saved = call("PUT", "logging/destinations/ml-hook", good.clone()).await;
    assert_eq!(saved.0, 200, "{}", saved.1);
    setup.ask("main", false).await;
    let (_, body) = destination.first("a").await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"][0]["content"]["input"][0]["content"], PROMPT);
    let shown = call("GET", "settings", json!({})).await.1;
    assert_eq!(shown["destinations"][0]["name"], "ml-hook");
    assert_eq!(shown["destinations"][0]["problem"], Value::Null);
    assert_eq!(shown["logging"][0]["name"], "ml-hook");
    assert!(!shown.to_string().contains("whsec"));
    let tried = call("POST", "logging/test", json!({})).await.1;
    assert_eq!(tried[0]["passed"], true, "{tried}");

    // Another team's requests aren't for this one, and a changed address counts at once.
    let other = hook("b", json!({"only":{"teams":["sales"]}}));
    let saved = call("PUT", "logging/destinations/sales-hook", other).await;
    assert_eq!(saved.0, 200, "{}", saved.1);
    call("PUT", "logging/destinations/ml-hook", hook("c", json!({}))).await;
    setup.ask("main", false).await;
    let (_, body) = destination.first("c").await;
    assert_eq!(body["data"][0]["content"], Value::Null);
    let before = destination.calls("c").len();
    call("DELETE", "logging/destinations/ml-hook", json!({})).await;
    setup.ask("main", false).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(destination.calls("c").len(), before);
    let requests = |path: &str| {
        let calls = destination.calls(path);
        calls
            .iter()
            .filter(|(_, body)| body["type"] == "requests")
            .count()
    };
    assert_eq!(requests("b"), 0);
    let trail = call("GET", "audit", json!({})).await.1.to_string();
    assert!(
        trail.contains("destination.add") && trail.contains("destination.remove"),
        "{trail}"
    );
}

#[tokio::test]
async fn text_is_kept_for_those_who_may_see_the_request() {
    let logging = json!({"keep_content_days":7});
    let setup = Setup::new(logging, json!({"guardrails":[]})).await;
    let ask = async |header: Option<&str>| {
        let mut request = setup.chat("main", false);
        if let Some(value) = header {
            request = request.header("x-relayorb-log-content", value);
        }
        let answer = request.send().await.unwrap();
        answer.headers()["x-relayorb-request-id"]
            .to_str()
            .unwrap()
            .to_owned()
    };
    let (id, private) = (ask(None).await, ask(Some("false")).await);
    let observer = setup.gateway.observer.clone().unwrap();
    let read = |actor: Actor, id: &str| {
        let ledger = setup.ledger.clone();
        let id = id.to_owned();
        async move {
            database(move || kept::read(&ledger, &actor, id))
                .await
                .unwrap()
        }
    };
    let user = |role: &str, teams: Value| {
        let user = serde_json::from_value(json!({"role":role,"teams":teams})).unwrap();
        move |name: &str| Actor::User(name.to_owned(), user)
    };
    let admin = || Actor::Operator("test");
    let began = Instant::now();
    while read(admin(), &id).await.unwrap()["kept"] != true {
        assert!(began.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let shown = read(admin(), &id).await.unwrap();
    assert_eq!(shown["input"][0]["content"], PROMPT);
    assert_eq!(shown["output"][0]["content"], ANSWER);
    observer.kept.save(&setup.ledger).await;
    assert_eq!(read(admin(), &private).await.unwrap()["kept"], false);
    assert_eq!(read(admin(), "nope").await, None);

    let sees = [
        (user("member", json!({"ml":"member"}))("ana"), true),
        (user("member", json!({"ml":"member"}))("bob"), false),
        (user("member", json!({"ml":"lead"}))("lea"), true),
        (user("member", json!({"sales":"lead"}))("sam"), false),
        (user("viewer", json!({}))("vic"), true),
    ];
    for (actor, may) in sees {
        let name = actor.name().to_owned();
        assert_eq!(read(actor, &id).await.is_some(), may, "{name}");
    }

    // Its time ends, and then the row goes too.
    let age = "UPDATE gateway_contents SET expires_ms=1";
    setup.ledger.write(move |db| db.batch(age)).unwrap();
    assert_eq!(read(admin(), &id).await.unwrap()["kept"], false);
    kept::Keeper::new(None).tidy(&setup.ledger).await;
    let left = setup.ledger.read(|db| {
        db.query_one("SELECT COUNT(*) FROM gateway_contents", args![])?
            .get::<i64>(0)
    });
    assert_eq!(left.unwrap(), 0);
}

#[tokio::test]
async fn metrics_count_what_guardrails_did() {
    let settings = json!({"logging":{"prometheus":{}},"guardrails":{
        "privacy":{"type":"personal_data"},
        "words":{"type":"words","words":["forbidden"]}}});
    let route = ("main", "openai", "good", json!({}));
    let app = json!({"requests_per_minute":10});
    let setup = Harness::start_with(settings, app, &[route]).await;
    let send = async |text: &str| {
        let body = json!({"model":"main","max_tokens":50,
            "messages":[{"role":"user","content":text}]});
        let request = setup
            .client
            .post(format!("{}/v1/chat/completions", setup.url));
        let answer = request
            .bearer_auth("app-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        answer.status().as_u16()
    };
    assert_eq!(send("Card 4111 1111 1111 1111").await, 200);
    assert_eq!(send("Card 4111 1111 1111 1111").await, 200);
    assert_eq!(send("This is forbidden").await, 400);
    let page = setup.client.get(format!("{}/metrics", setup.url));
    let page = page.bearer_auth("admin-key").send().await.unwrap();
    let page = page.text().await.unwrap();
    for line in [
        "relayorb_guardrail_hits_total{guardrail=\"privacy\",action=\"masked\"} 2",
        "relayorb_guardrail_hits_total{guardrail=\"words\",action=\"blocked\"} 1",
    ] {
        assert!(page.contains(line), "{line}\n{page}");
    }
    assert!(!page.contains("4111"));
}

#[tokio::test]
async fn a_destination_takes_over_a_new_key_and_keeps_waiting_alerts() {
    static KEY: Mutex<String> = Mutex::new(String::new());
    let env = |name: &str| (!name.starts_with("OTEL_")).then(|| lock(&KEY).clone());
    *lock(&KEY) = "first-secret".to_owned();
    let config: Config = serde_json::from_value(json!({"apps":{},"routes":{}})).unwrap();
    let observer = Observer::start(&config, true, env).unwrap();
    let hook = json!({"type":"webhook","url":"http://127.0.0.1:9/a","secret_env":"RELAYORB_LOG_A"});
    let wanted: Added = [("a".to_owned(), serde_json::from_value(hook).unwrap())].into();
    observer.adopt(&wanted);
    let before = observer.outlets();
    observer.adopt(&wanted);
    assert!(Arc::ptr_eq(&before, &observer.outlets()));
    *lock(&KEY) = "second-secret".to_owned();
    observer.adopt(&wanted);
    let after = observer.outlets();
    assert!(!Arc::ptr_eq(&before, &after));
    assert!(after.added["a"].works.is_ok());
    // One that can't work is tried again, and that alone changes nothing for the others.
    *lock(&KEY) = String::new();
    observer.adopt(&wanted);
    let broken = observer.outlets();
    assert!(broken.added["a"].works.is_err());
    observer.adopt(&wanted);
    assert!(Arc::ptr_eq(&broken, &observer.outlets()));
}

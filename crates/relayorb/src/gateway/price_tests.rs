//! The price list: filling routes in, and refreshing without breaking a budget.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode},
    routing::{any, get},
    Json, Router,
};
use futures_util::future::join_all;
use serde_json::{json, Value};

use super::{
    config::{digest, Api, Config, Prices, Route, RouteSettings, Usage},
    http::Gateway,
    ledger::{test_path, Ledger},
    prices::{self, List},
    provider,
};

/// A small list with fixed prices. The shipped one changes whenever a provider does.
fn fixture() -> List {
    let model = |input: i64| {
        json!({"context_tokens":1_000_000,"max_output_tokens":100_000,
            "prices":{"input_micros_per_million":input,"output_micros_per_million":input * 5}})
    };
    let provider = |models: Value| json!({"source":"https://example.com/pricing","checked":"2026-12-25","models":models});
    let mut small = model(100);
    small["prices"]["long_context"] = json!({"above_input_tokens":200_000,
        "input_micros_per_million":200,"output_micros_per_million":750});
    let mut later = small["prices"].clone();
    later["input_micros_per_million"] = json!(150);
    small["changes"] = json!([{"from":"2099-01-01","prices":later}]);
    let list = json!({"format":1,"published":"2026-12-25T12:00:00Z","revised":"2026-12-25T12:00:00Z","providers":{
        "openai":provider(json!({"small":small})),
        "azure":provider(json!({"small":model(101),"small:data-zone-us":model(110)})),
        "bedrock":provider(json!({"anthropic.claude-x-v1:0":model(200),
            "anthropic.claude-x-v1:0:regional":model(220)})),
        "vertex":provider(json!({"claude-x":model(300),"claude-x:regional":model(330),
            "gemini-x":model(400),"gemini-x:regional":model(440)})),
        "groq":provider(json!({"maker/open":model(500)})),
        "openrouter":provider(json!({"maker/open":model(600),"maker/open:free":model(0)})),
    }});
    List::parse(&list.to_string()).unwrap()
}

fn settings(value: Value) -> RouteSettings {
    let mut route = json!({"provider":"openai","model":"small","key_env":"K"});

    for (key, value) in value.as_object().unwrap() {
        route[key] = value.clone();
    }
    serde_json::from_value(route).unwrap()
}

fn shipped() -> Value {
    serde_json::from_str(include_str!("prices.json")).unwrap()
}

/// The shipped list, published a moment ago and then edited.
fn published(edit: impl FnOnce(&mut Value)) -> String {
    let mut list = shipped();
    list["published"] = json!(format!(
        "{}T23:59:59Z",
        &crate::show::format_utc(crate::store::now_ms())[..10]
    ));
    // The shipped dates get old without a code change.
    for provider in list["providers"].as_object_mut().unwrap().values_mut() {
        provider["checked"] = json!(&crate::show::format_utc(crate::store::now_ms())[..10]);
    }
    edit(&mut list);
    list.to_string()
}

/// The OpenAI model these tests use: the last of the shipped lineup.
fn model() -> String {
    let list = shipped();
    let lineup = list["providers"]["openai"]["quickstart"]
        .as_array()
        .unwrap();
    lineup.last().unwrap().as_str().unwrap().to_owned()
}

/// Another one: the first of the lineup.
fn first() -> String {
    let list = shipped();
    list["providers"]["openai"]["quickstart"][0]
        .as_str()
        .unwrap()
        .to_owned()
}

/// The entry for `model` in a list.
fn entry(list: &mut Value) -> &mut Value {
    &mut list["providers"]["openai"]["models"][model()]
}

/// Its shipped price for input.
fn shipped_input() -> i64 {
    entry(&mut shipped())["prices"]["input_micros_per_million"]
        .as_i64()
        .unwrap()
}

/// Multiplies one of its prices.
fn scale(list: &mut Value, price: &str, by: f64) {
    let price = &mut entry(list)["prices"][price];
    *price = json!((price.as_f64().unwrap() * by) as i64);
}

type Shared<T> = Arc<Mutex<T>>;

/// Serves a price list that a test can change, and remembers what it was sent.
struct ListServer {
    url: String,
    reply: Shared<(StatusCode, String)>,
    requests: Shared<Vec<HeaderMap>>,
}

impl ListServer {
    async fn start(text: String) -> Self {
        let reply = Arc::new(Mutex::new((StatusCode::OK, text)));
        let requests = Shared::default();
        let (answer, seen) = (reply.clone(), Arc::clone(&requests));
        let app = Router::new().route(
            "/v1.json",
            get(move |headers: HeaderMap| async move {
                let seen: &Shared<Vec<HeaderMap>> = &seen;
                seen.lock().unwrap().push(headers);
                answer.lock().unwrap().clone()
            }),
        );
        let url = serve(app).await;
        Self {
            url: format!("{url}/v1.json"),
            reply,
            requests,
        }
    }

    fn publish(&self, text: String) {
        *self.reply.lock().unwrap() = (StatusCode::OK, text);
    }
}

async fn serve(app: Router) -> String {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, app).await });
    url
}

fn config(dir: &Path, url: &str, edit: impl FnOnce(&mut Value)) -> Config {
    let mut value = json!({
        "price_list_url": url,
        "apps": {"app": {"key_env":"APP","allowed_routes":["luna"],"requests_per_minute":1000,
            "budget_micros":1_000_000_000}},
        "routes": {"luna": {"provider":"openai","model":model(),"key_env":"K"}},
    });
    edit(&mut value);
    let path = dir.join("relayorb.json");
    std::fs::write(&path, value.to_string()).unwrap();
    Config::read(&path).unwrap()
}

/// A gateway whose OpenAI routes go to `upstream`.
fn gateway(config: Config, ledger: &Ledger, upstream: String) -> Arc<Gateway> {
    let mut gateway = Gateway::for_test(
        config,
        ledger.clone(),
        BTreeMap::from([("app".to_owned(), digest("app-key"))]),
        BTreeMap::from([("K".to_owned(), HeaderValue::from_static("provider-key"))]),
    )
    .with_admin_key("admin-key");
    gateway.endpoints = Some(BTreeMap::from([("openai", upstream)]));
    Arc::new(gateway)
}

#[test]
fn the_list_fills_in_what_a_route_leaves_out() {
    let list = fixture();
    // The day after the fixture was checked.
    let resolve = |value| list.resolve(&settings(value), 20_813);

    let route = resolve(json!({})).unwrap();
    assert_eq!(route.prices.input_micros_per_million, 100);
    assert_eq!(
        (route.context_tokens, route.max_output_tokens),
        (1_000_000, 100_000)
    );
    let long = route.prices.long_context.as_ref().unwrap();
    assert_eq!(long.above_input_tokens, 200_000);
    let listing = route.listing.as_ref().unwrap();
    assert_eq!((listing.age_days, listing.stale), (1, false));

    // Anything set by hand wins, on its own or with the rest.
    let limit = resolve(json!({"max_output_tokens":500})).unwrap();
    assert_eq!(
        (limit.max_output_tokens, limit.context_tokens),
        (500, 1_000_000)
    );
    let short = resolve(json!({"context_tokens":1000})).unwrap();
    assert_eq!(
        (short.context_tokens, short.max_output_tokens),
        (1000, 1000)
    );
    let own = json!({"input_micros_per_million":7,"output_micros_per_million":9});
    let priced = resolve(json!({"prices":own})).unwrap();
    assert_eq!(priced.prices.input_micros_per_million, 7);
    assert!(priced.prices.long_context.is_none() && priced.listing.is_none());
    let complete = json!({"model":"secret","context_tokens":10,"max_output_tokens":5,"prices":own});
    assert!(resolve(complete).is_ok());

    for (route, expected) in [
        (
            json!({"provider":"azure","base_url":"https://x.openai.azure.us","price_as":"small"}),
            "government",
        ),
        (
            json!({"provider":"bedrock","region":"us-gov-west-1","model":"arn:x",
            "price_as":"anthropic.claude-x-v1:0"}),
            "GovCloud",
        ),
        (json!({"model":"unknown"}), "no known price"),
        (json!({"model":"secret","prices":own}), "no known price"),
        (
            json!({"base_url":"https://llm.example.com/v1"}),
            "doesn't cover llm.example.com",
        ),
        (
            json!({"provider":"azure","base_url":"https://x.openai.azure.com"}),
            "price_as",
        ),
        (
            json!({"provider":"bedrock","region":"us-gov-west-1",
            "model":"us-gov.anthropic.claude-x-v1:0"}),
            "GovCloud",
        ),
        (
            json!({"provider":"bedrock","region":"us-east-1",
            "model":"arn:aws:bedrock:us-east-1:1:application-inference-profile/x"}),
            "price_as",
        ),
    ] {
        let error = resolve(route).err().unwrap().to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn listed_prices_follow_the_platform_and_its_region() {
    let list = fixture();
    let (groq, router) = (
        "https://api.groq.com/openai/v1",
        "https://openrouter.ai/api/v1",
    );
    for (expected, route) in [
        (
            220,
            json!({"provider":"bedrock","region":"us-east-1",
            "model":"arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-x-v1:0"}),
        ),
        (
            200,
            json!({"provider":"bedrock","region":"us-east-1",
            "model":"arn:aws:bedrock:us-east-1:123456789012:inference-profile/global.anthropic.claude-x-v1:0"}),
        ),
        (
            220,
            json!({"provider":"bedrock","model":"arn:x","price_as":"anthropic.claude-x-v1:0"}),
        ),
        (
            220,
            json!({"provider":"bedrock","model":"arn:x","price_as":"anthropic.claude-x-v1:0:regional"}),
        ),
        (
            330,
            json!({"provider":"vertex","model":"tuned","price_as":"claude-x","region":"eu"}),
        ),
        (
            101,
            json!({"provider":"azure","model":"my-deployment","price_as":"small"}),
        ),
        (
            110,
            json!({"provider":"azure","model":"small","price_as":"small:data-zone-us"}),
        ),
        (
            200,
            json!({"provider":"bedrock","model":"global.anthropic.claude-x-v1:0"}),
        ),
        (
            220,
            json!({"provider":"bedrock","model":"us.anthropic.claude-x-v1:0"}),
        ),
        (
            220,
            json!({"provider":"bedrock","model":"anthropic.claude-x-v1:0"}),
        ),
        (
            200,
            json!({"provider":"bedrock","model":"arn:x","price_as":"anthropic.claude-x-v1:0:global"}),
        ),
        (300, json!({"provider":"vertex","model":"claude-x"})),
        (
            330,
            json!({"provider":"vertex","model":"claude-x","region":"us-east5"}),
        ),
        (
            400,
            json!({"provider":"vertex","model":"google/gemini-x","region":"global"}),
        ),
        (
            440,
            json!({"provider":"vertex","model":"google/gemini-x","region":"eu"}),
        ),
        (500, json!({"base_url":groq,"model":"maker/open"})),
        (600, json!({"base_url":router,"model":"maker/open"})),
        (0, json!({"base_url":router,"model":"maker/open:free"})),
    ] {
        let resolved = list.resolve(&settings(route.clone()), 20_813).unwrap();
        assert_eq!(
            resolved.prices.input_micros_per_million, expected,
            "{route}"
        );
    }
}

#[test]
fn announced_prices_start_on_their_day() {
    let list = fixture();
    let new_year = 47_117; // 2099-01-01
    for (day, expected) in [(new_year - 1, 100), (new_year, 150)] {
        let route = list.resolve(&settings(json!({})), day).unwrap();
        assert_eq!(route.prices.input_micros_per_million, expected);
        assert!(route.listing.unwrap().stale);
    }
}

#[tokio::test]
async fn a_refresh_replaces_prices_and_reveals_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let server = ListServer::start(published(|list| {
        scale(list, "input_micros_per_million", 1.5);
        let new = entry(list).clone();
        list["providers"]["openai"]["models"]["gpt-7-nova"] = new;
        let models = list["providers"]["openai"]["models"]
            .as_object_mut()
            .unwrap();
        models.remove(&first());
    }))
    .await;
    let config = config(dir.path(), &server.url, |config| {
        config["routes"]["nova"] = json!({"provider":"openai","model":"gpt-7-nova","key_env":"K"});
        config["routes"]["old"] = json!({"provider":"openai","model":first(),"key_env":"K"});
    });
    assert!(prices::due(&config, &ledger).unwrap());
    let gateway = gateway(config, &ledger, String::new());
    let input = |name: &str| {
        let priced = gateway.priced();
        priced
            .route(name)
            .map(|route| route.prices.input_micros_per_million)
    };
    let (before, old) = (shipped_input(), input("old"));
    assert_eq!((input("luna"), input("nova")), (Some(before), None));

    prices::refresh(&gateway.config(), &ledger, false)
        .await
        .unwrap();
    gateway.reload().unwrap();
    let after = Some(before * 3 / 2);
    assert_eq!((input("luna"), input("nova")), (after, after));
    // A model that left the published list keeps its last price and that price's date.
    assert!(old.is_some());
    assert_eq!(input("old"), old);
    let priced = gateway.priced();
    let left = priced.route("old").unwrap();
    assert!(left.warning.as_ref().unwrap().contains("No longer on"));
    let listing = left.listing.clone().unwrap();
    assert_eq!(listing.checked, shipped()["providers"]["openai"]["checked"]);
    assert!(!prices::due(&gateway.config(), &ledger).unwrap());

    let requests = server.requests.lock().unwrap();
    let mut names: Vec<_> = requests[0].keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    assert_eq!((requests.len(), names), (1, vec!["accept", "host"]));
}

#[tokio::test]
async fn a_bad_refresh_keeps_the_last_good_list() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let good = published(|list| scale(list, "input_micros_per_million", 1.5));
    let server = ListServer::start(good.clone()).await;
    let config = config(dir.path(), &server.url, |_| {});
    prices::refresh(&config, &ledger, false).await.unwrap();
    let saved = ledger.price_state().unwrap();

    let edited = |edit: fn(&mut Value)| published(edit);
    let bad = [
        // Failed
        (
            StatusCode::SERVICE_UNAVAILABLE,
            good.clone(),
            "answered 503",
        ),
        (StatusCode::FOUND, good.clone(), "answered 302"),
        // Corrupt
        (
            StatusCode::OK,
            good[..good.len() / 2].to_owned(),
            "isn't valid",
        ),
        (
            StatusCode::OK,
            "<html>Sign in to Wi-Fi</html>".to_owned(),
            "isn't valid",
        ),
        (StatusCode::OK, String::new(), "isn't valid"),
        (StatusCode::OK, " ".repeat(9 * 1024 * 1024), "too large"),
        (
            StatusCode::OK,
            edited(|list| list["format"] = json!(4)),
            "can't read",
        ),
        (
            StatusCode::OK,
            edited(|list| list["revised"] = json!("2099-01-01T00:00:00Z")),
            "invalid date",
        ),
        (
            StatusCode::OK,
            edited(|list| list["providers"] = json!({})),
            "is empty",
        ),
        (
            StatusCode::OK,
            edited(|list| entry(list)["prices"]["audio"] = json!(1)),
            "isn't valid",
        ),
        (
            StatusCode::OK,
            edited(|list| entry(list)["prices"]["output_micros_per_million"] = json!(-1)),
            "must be positive",
        ),
        (
            StatusCode::OK,
            edited(|list| entry(list)["prices"]["input_micros_per_million"] = json!(0)),
            "must be positive",
        ),
        // Suspicious
        (
            StatusCode::OK,
            edited(|list| {
                let providers = list["providers"].as_object_mut().unwrap();
                providers.remove("openrouter");
                providers.remove("huggingface");
                providers.remove("requesty");
                providers.remove("nanogpt");
            }),
            "drops",
        ),
        (
            StatusCode::OK,
            edited(|list| {
                for provider in ["azure", "requesty"] {
                    let models = &mut list["providers"][provider]["models"];
                    for model in models.as_object_mut().unwrap().values_mut() {
                        model["prices"]["input_micros_per_million"] = json!(1);
                    }
                }
            }),
            "prices more than",
        ),
        (
            StatusCode::OK,
            edited(|list| {
                list["published"] = json!("2020-01-01T00:00:00Z");
                list["revised"] = json!("2020-01-01T00:00:00Z");
            }),
            "older than",
        ),
        (
            StatusCode::OK,
            edited(|list| list["published"] = json!("2099-01-01T00:00:00Z")),
            "in the future",
        ),
    ];
    for (status, text, expected) in bad {
        *server.reply.lock().unwrap() = (status, text);
        let error = prices::refresh(&config, &ledger, false).await.unwrap_err();
        assert!(
            format!("{error:#}").contains(expected),
            "{expected}: {error:#}"
        );
        let state = ledger.price_state().unwrap();
        assert_eq!(state.list, saved.list, "{expected}");
        assert!(state.error.unwrap().contains(expected));
    }

    // One suspicious value waits, and everything else in the list is used.
    let suspicious: [fn(&mut Value); 4] = [
        |list| scale(list, "input_micros_per_million", 0.01),
        |list| scale(list, "output_micros_per_million", 10.0),
        |list| {
            let mut later = entry(list)["prices"].clone();
            later["input_micros_per_million"] = json!(1);
            entry(list)["changes"] = json!([{"from":"2099-01-01","prices":later}]);
        },
        |list| entry(list)["context_tokens"] = entry(list)["max_output_tokens"].clone(),
    ];
    let before = prices::Priced::load(&config, &ledger).unwrap();
    let before = before.route("luna").unwrap();
    for (case, edit) in suspicious.into_iter().enumerate() {
        server.publish(published(edit));
        let refreshed = prices::refresh(&config, &ledger, false).await.unwrap();
        assert_eq!(refreshed.waiting.len(), 1, "{case}");
        let priced = prices::Priced::load(&config, &ledger).unwrap();
        let route = priced.route("luna").unwrap();
        assert!(
            route.warning.as_ref().unwrap().contains("prices update"),
            "{case}"
        );
        assert!(route.context_tokens >= before.context_tokens, "{case}");
        for day in [prices::today(), prices::today() + 36_500] {
            let list = List::current(&ledger, None).unwrap();
            let route = list.resolve(&config.routes["luna"], day).unwrap();
            if case == 3 {
                continue; // Its price change is small.
            }
            let (now, was) = (&route.prices, &before.prices);
            assert!(
                now.input_micros_per_million >= was.input_micros_per_million,
                "{case}"
            );
            assert!(
                now.output_micros_per_million >= was.output_micros_per_million,
                "{case}"
            );
        }
    }
    server.publish(good.clone());
    prices::refresh(&config, &ledger, false).await.unwrap();
    server.publish("broken".into());
    prices::refresh(&config, &ledger, false).await.unwrap_err();

    // Requests still work, and people can see what went wrong.
    let gateway = gateway(config, &ledger, String::new());
    let priced = gateway.priced();
    let route = priced.route("luna").unwrap();
    let good = shipped_input() * 3 / 2;
    assert_eq!(route.prices.input_micros_per_million, good);
    let url = serve(Gateway::shared_router(gateway)).await;
    let overview: Value = reqwest::Client::new()
        .get(format!("{url}/admin/api/overview"))
        .bearer_auth("admin-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(overview["prices"]["list"]["error"]
        .as_str()
        .unwrap()
        .contains("isn't valid"));
    let shown = &overview["prices"]["routes"]["luna"];
    assert_eq!(shown["prices"]["input_micros_per_million"], good);
    assert_eq!(
        (&shown["from"], &shown["listing"]["stale"]),
        (&json!("price list"), &json!(false))
    );
}

#[tokio::test]
async fn a_person_can_accept_a_large_change_but_not_a_broken_list() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let server = ListServer::start(published(|list| {
        scale(list, "output_micros_per_million", 10.0)
    }))
    .await;
    let config = config(dir.path(), &server.url, |_| {});
    let output = || {
        let priced = prices::Priced::load(&config, &ledger).unwrap();
        let route = priced.route("luna").unwrap();
        (
            route.prices.output_micros_per_million,
            route.warning.is_some(),
        )
    };
    let was = output().0;
    prices::refresh(&config, &ledger, false).await.unwrap();
    // Until then the higher price counts, so no budget can be overspent.
    assert_eq!(output(), (was * 10, true));
    let accepted = prices::refresh(&config, &ledger, true).await.unwrap();
    assert_eq!(output(), (was * 10, false));
    // Everything that was accepted is named, with the old and new price.
    assert!(
        accepted.accepted.len() == 1 && accepted.accepted[0].contains("output price from $"),
        "{accepted:?}"
    );
    // A change that nobody was shown isn't accepted along with it, however many there are.
    server.publish(published(|list| {
        for provider in list["providers"].as_object_mut().unwrap().values_mut() {
            for model in provider["models"].as_object_mut().unwrap().values_mut() {
                if let Some(input) = model["prices"].get_mut("input_micros_per_million") {
                    *input = json!((input.as_i64().unwrap() / 100).max(1));
                }
            }
        }
        scale(list, "output_micros_per_million", 10.0);
    }));
    assert!(prices::refresh(&config, &ledger, false).await.is_err());
    let input = || {
        let priced = prices::Priced::load(&config, &ledger).unwrap();
        priced
            .route("luna")
            .unwrap()
            .prices
            .input_micros_per_million
    };
    let shown = prices::refresh(&config, &ledger, true).await.unwrap();
    assert!(shown.accepted.is_empty() && shown.waiting.len() > 100);
    assert_eq!(input(), shipped_input());
    let taken = prices::refresh(&config, &ledger, true).await.unwrap();
    assert!(taken.waiting.is_empty());
    assert_eq!(input(), shipped_input() / 100);
    assert!(ledger.price_state().unwrap().error.is_none());
    server.publish("{}".into());
    assert!(prices::refresh(&config, &ledger, true).await.is_err());
}

#[tokio::test]
async fn prices_change_under_fifty_requests_without_breaking_the_budget() {
    // The provider reports usage that costs exactly half of what each request reserved.
    let running = Arc::new((AtomicI64::new(0), AtomicI64::new(0)));
    let gauge = running.clone();
    let upstream = serve(Router::new().route(
        "/",
        any(move || async move {
            let now = gauge.0.fetch_add(1, Ordering::SeqCst) + 1;
            gauge.1.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
            gauge.0.fetch_sub(1, Ordering::SeqCst);
            Json(
                json!({"id":"r","object":"chat.completion","model":"gpt-6-luna",
                "choices":[{"index":0,"finish_reason":"stop",
                    "message":{"role":"assistant","content":"hi"}}],
                "usage":{"prompt_tokens":0,"completion_tokens":50_000,"total_tokens":50_000}}),
            )
        }),
    ))
    .await;
    let priced_at = |output: i64| {
        published(|list| {
            entry(list)["prices"] = json!({"input_micros_per_million":100_000,
                "output_micros_per_million":output});
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let server = ListServer::start(priced_at(500_000)).await;
    // More than the first round needs, and less than all three.
    const BUDGET: i64 = 3_000_000;
    let config = config(dir.path(), &server.url, |config| {
        config["apps"]["app"]["budget_micros"] = json!(BUDGET);
        config["routes"]["luna"]["max_output_tokens"] = json!(100_000);
    });
    prices::refresh(&config, &ledger, true).await.unwrap();
    let gateway = gateway(config, &ledger, format!("{upstream}/"));
    let url = serve(Gateway::shared_router(gateway.clone())).await;

    let client = reqwest::Client::new();
    let changed = AtomicI64::new(0);
    let sending = async {
        let worker = |_| async {
            let mut statuses = Vec::new();
            for round in 0..3 {
                // A slow machine could spend the budget before the first change.
                while round > 0 && changed.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let response = client
                    .post(format!("{url}/v1/chat/completions"))
                    .bearer_auth("app-key")
                    .json(&json!({"model":"luna","max_completion_tokens":100_000,
                        "messages":[{"role":"user","content":"hi"}]}))
                    .send()
                    .await
                    .unwrap();
                statuses.push(response.status());
            }
            statuses
        };
        join_all((0..50).map(worker)).await.concat()
    };
    let refreshing = async {
        for round in 0..12 {
            let output = if round % 2 == 0 { 1_000_000 } else { 500_000 };
            server.publish(priced_at(output));
            prices::refresh(&gateway.config(), &ledger, false)
                .await
                .unwrap();
            gateway.reload().unwrap();
            changed.store(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    };
    let watching = async {
        let mut peak = 0;
        loop {
            let totals = ledger.totals("app").unwrap();
            peak = peak.max(totals.spent_micros + totals.held_micros);
            assert!(peak <= BUDGET, "{peak}");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let statuses = tokio::select! {
        (statuses, ()) = async { tokio::join!(sending, refreshing) } => statuses,
        () = watching => unreachable!(),
    };

    assert_eq!(statuses.len(), 150);
    assert!(statuses.contains(&StatusCode::OK));
    assert!(statuses.contains(&StatusCode::PAYMENT_REQUIRED));
    assert!(running.1.load(Ordering::SeqCst) >= 8);
    let totals = ledger.totals("app").unwrap();
    assert!(totals.spent_micros <= BUDGET);
    assert_eq!(totals.held_micros, 0);

    // Each request settled at the price it was reserved at, whichever that was.
    let mut seen = [0, 0];
    for row in ledger.report(Some("app"), 500).unwrap() {
        if row.outcome != "completed" {
            assert_eq!(row.outcome, "over_budget");
            continue;
        }
        let (reserved, cost) = (row.reserved_micros.unwrap(), row.cost_micros.unwrap());
        match cost {
            25_000 => assert!((50_000..51_000).contains(&reserved), "{reserved}"),
            50_000 => assert!((100_000..101_000).contains(&reserved), "{reserved}"),
            other => panic!("unexpected cost {other}"),
        }
        seen[usize::from(cost == 50_000)] += 1;
    }
    assert!(seen[0] > 0 && seen[1] > 0, "{seen:?}");
}

#[tokio::test]
async fn an_unknown_model_is_refused_and_its_pool_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let upstream = serve(Router::new().route(
        "/",
        any(|| async {
            Json(
                json!({"id":"r","object":"chat.completion","model":"m","choices":[{"index":0,
                "finish_reason":"stop","message":{"role":"assistant","content":"hi"}}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
            )
        }),
    ))
    .await;
    let config = config(dir.path(), "http://127.0.0.1:1/none", |config| {
        config["routes"]["mystery"] = json!({"provider":"openai","model":"mystery","key_env":"K"});
        config["pools"] = json!({"both":{"routes":{"luna":1,"mystery":1_000}}});
        config["apps"]["app"]["allowed_routes"] = json!(["luna", "mystery", "both"]);
    });
    let url = serve(Gateway::shared_router(gateway(
        config,
        &ledger,
        format!("{upstream}/"),
    )))
    .await;
    let send = |body: Value| {
        reqwest::Client::new()
            .post(format!("{url}/v1/chat/completions"))
            .bearer_auth("app-key")
            .json(&body)
            .send()
    };
    let hello = |model: &str| json!({"model":model,"messages":[{"role":"user","content":"hi"}]});
    let refused = send(hello("mystery")).await.unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let error: Value = refused.json().await.unwrap();
    assert_eq!(error["error"]["code"], "unpriced_request");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no known price"));
    assert_eq!(ledger.totals("app").unwrap().spent_micros, 0);
    let served = send(hello("both")).await.unwrap();
    assert_eq!(served.headers()["x-relayorb-route"], "luna");

    // Audio costs more than text on some models, and the list has only text prices.
    for part in [
        json!({"type":"input_audio","input_audio":{"data":"AAAA","format":"wav"}}),
        json!({"type":"image_url","image_url":{"url":"data:audio/mp3;base64,AAAA"}}),
    ] {
        let body = json!({"model":"luna","messages":[{"role":"user","content":[part]}]});
        let refused = send(body).await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert!(refused.text().await.unwrap().contains("audio"));
    }
}

#[test]
fn configs_and_ledgers_from_before_the_list_keep_working() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.db");
    let config = config(dir.path(), "http://127.0.0.1:1/none", |config| {
        config.as_object_mut().unwrap().remove("price_list_url");
        config["routes"]["luna"] = json!({"provider":"openai","model":"gpt-6-luna","key_env":"K",
            "context_tokens":1_050_000,"max_output_tokens":32_000,
            "prices":{"input_micros_per_million":123,"output_micros_per_million":456}});
    });
    Ledger::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("DROP TABLE gateway_prices", []).unwrap();
    drop(conn);
    let ledger = Ledger::open(&path).unwrap();
    // A config with every price set by hand never asks for the list.
    assert!(!prices::due(&config, &ledger).unwrap());
    let gateway = gateway(config, &ledger, String::new());
    let priced = gateway.priced();
    let route = priced.route("luna").unwrap();
    assert_eq!(route.prices.input_micros_per_million, 123);
    assert!(route.listing.is_none());
}

#[test]
fn refreshes_can_be_turned_off() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let on = config(dir.path(), "https://example.com/v1.json", |_| {});
    assert!(prices::due(&on, &ledger).unwrap());
    let off = config(dir.path(), "https://example.com/v1.json", |config| {
        config["price_updates"] = json!(false);
    });
    assert!(!prices::due(&off, &ledger).unwrap());
    ledger.note_price_failure("offline").unwrap();
    assert!(!prices::due(&on, &ledger).unwrap());
}

#[tokio::test]
async fn models_that_leave_and_accepted_announcements_dont_block_later_refreshes() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let without = |share: usize, skip: usize| {
        published(|list| {
            let models = list["providers"]["openrouter"]["models"]
                .as_object_mut()
                .unwrap();
            let names: Vec<_> = models.keys().cloned().collect();
            for name in names.iter().take(names.len() * share / 10 * skip) {
                models.remove(name);
            }
        })
    };
    let server = ListServer::start(without(2, 1)).await;
    let config = config(dir.path(), &server.url, |_| {});
    // Four rounds retire 80% of OpenRouter's models, far over a quarter of the list in all.
    for round in 1..=4 {
        server.publish(without(2, round));
        prices::refresh(&config, &ledger, false).await.unwrap();
    }
    prices::refresh(&config, &ledger, false).await.unwrap();

    let announced = published(|list| {
        let mut later = entry(list)["prices"].clone();
        later["input_micros_per_million"] = json!(shipped_input() * 10);
        entry(list)["changes"] = json!([{"from":"2099-01-01","prices":later}]);
    });
    server.publish(announced);
    for (accept, waiting) in [(false, 1), (false, 1), (true, 0), (false, 0)] {
        let refreshed = prices::refresh(&config, &ledger, accept).await.unwrap();
        assert_eq!(refreshed.waiting.len(), waiting, "{:?}", refreshed.waiting);
    }
}

#[tokio::test]
async fn a_list_from_a_later_version_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    ledger
        .save_prices(r#"{"format":2}"#, "2098-01-01T00:00:00Z", None)
        .unwrap();
    let server = ListServer::start(published(|list| {
        scale(list, "input_micros_per_million", 1.5);
    }))
    .await;
    let config = config(dir.path(), &server.url, |_| {});
    prices::refresh(&config, &ledger, false).await.unwrap();
    let priced = prices::Priced::load(&config, &ledger).unwrap();
    let input = priced
        .route("luna")
        .unwrap()
        .prices
        .input_micros_per_million;
    assert_eq!(input, shipped_input() * 3 / 2);

    // One that was checked against an older list than the saved one isn't saved.
    let accepted = ledger.price_state().unwrap().list;
    assert!(!ledger
        .save_prices("{}", "2099-01-01T00:00:00Z", None)
        .unwrap());
    assert_eq!(ledger.price_state().unwrap().list, accepted);
}

#[test]
fn an_upgrade_brings_its_newer_prices() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    // Published after this binary's list was made, but with prices from before it.
    let old = published(|list| {
        list["revised"] = json!("2020-01-01T00:00:00Z");
        scale(list, "input_micros_per_million", 0.5);
    });
    ledger
        .save_prices(&old, "2097-01-01T00:00:00Z", None)
        .unwrap();
    let route = settings(json!({"model":model()}));
    let list = List::current(&ledger, None).unwrap();
    let resolved = list.resolve(&route, prices::today()).unwrap();
    assert_eq!(resolved.prices.input_micros_per_million, shipped_input());
}

#[test]
fn an_upgrade_does_not_accept_a_large_change() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    // The saved list still has ten times the price of the list in this binary.
    let old = published(|list| {
        list["revised"] = json!("2020-01-01T00:00:00Z");
        scale(list, "input_micros_per_million", 10.0);
    });
    ledger
        .save_prices(&old, "2097-01-01T00:00:00Z", None)
        .unwrap();
    let list = List::current(&ledger, None).unwrap();
    let route = list
        .resolve(&settings(json!({"model":model()})), prices::today())
        .unwrap();
    assert_eq!(route.prices.input_micros_per_million, shipped_input() * 10);
    assert!(route.warning.is_some());
}

#[test]
fn an_upgrade_cannot_turn_off_a_route() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let context = entry(&mut shipped())["context_tokens"].as_u64().unwrap();
    let old = published(|list| {
        list["revised"] = json!("2020-01-01T00:00:00Z");
        entry(list)["context_tokens"] = json!(context * 2);
    });
    ledger
        .save_prices(&old, "2097-01-01T00:00:00Z", None)
        .unwrap();
    let config = config(
        dir.path(),
        "https://relayorb.com/prices/v1.json",
        |config| {
            config["routes"]["luna"]["max_output_tokens"] = json!(context + 1);
        },
    );
    let priced = prices::Priced::load(&config, &ledger).unwrap();
    assert!(priced.route("luna").unwrap().warning.is_some());
}

#[tokio::test]
async fn accepting_an_upgraded_price_works_while_the_site_has_an_older_list() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let older = published(|list| {
        list["revised"] = json!("2020-01-01T00:00:00Z");
        scale(list, "input_micros_per_million", 10.0);
    });
    let server = ListServer::start(older.clone()).await;
    let config = config(dir.path(), &server.url, |_| {});
    ledger
        .save_prices(&older, "2026-01-01T00:00:00Z", None)
        .unwrap();
    let input = || {
        let priced = prices::Priced::load(&config, &ledger).unwrap();
        let route = priced.route("luna").unwrap();
        (
            route.prices.input_micros_per_million,
            route.warning.is_some(),
        )
    };
    let held = (shipped_input() * 10, true);
    assert_eq!(input(), held);
    prices::refresh(&config, &ledger, false).await.unwrap();
    assert_eq!(input(), held);
    prices::refresh(&config, &ledger, true).await.unwrap();
    assert_eq!(input(), (shipped_input(), false));
    // It stays accepted.
    prices::refresh(&config, &ledger, false).await.unwrap();
    assert_eq!(input(), (shipped_input(), false));
}

#[tokio::test]
async fn an_older_list_online_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let server = ListServer::start(published(|list| {
        list["revised"] = json!("2020-01-01T00:00:00Z");
        for provider in list["providers"].as_object_mut().unwrap().values_mut() {
            for model in provider["models"].as_object_mut().unwrap().values_mut() {
                if let Some(input) = model["prices"].get_mut("input_micros_per_million") {
                    *input = json!(input.as_i64().unwrap() * 10);
                }
            }
        }
    }))
    .await;
    let config = config(dir.path(), &server.url, |_| {});
    for accept in [false, true] {
        let refreshed = prices::refresh(&config, &ledger, accept).await.unwrap();
        assert!(refreshed.waiting.is_empty());
        let priced = prices::Priced::load(&config, &ledger).unwrap();
        let route = priced.route("luna").unwrap();
        assert_eq!(route.prices.input_micros_per_million, shipped_input());
        assert!(route.warning.is_none());
    }
}

#[tokio::test]
async fn a_running_route_that_no_longer_works_still_gets_new_prices() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let models = shipped()["providers"]["anthropic"]["models"].clone();
    let (id, model) = models.as_object().unwrap().iter().next().unwrap();
    let was = model["prices"]["input_micros_per_million"]
        .as_i64()
        .unwrap();
    let context = model["context_tokens"].as_u64().unwrap();
    let id = id.clone();
    let server = ListServer::start(published(|list| {
        let model = &mut list["providers"]["anthropic"]["models"][&id];
        model["context_tokens"] = json!(context * 2);
        let prices = &mut model["prices"];
        prices["input_micros_per_million"] = json!(was * 2);
        let prices = prices.as_object_mut().unwrap();
        prices.remove("cache_write_micros_per_million");
        prices.remove("cache_write_1h_micros_per_million");
    }))
    .await;
    let config = config(dir.path(), &server.url, |config| {
        config["routes"]["luna"] = json!({"provider":"anthropic","model":id,"key_env":"K",
            "cache_prompt":true});
    });
    let gateway = gateway(config, &ledger, String::new());
    // A price that would turn off the route waits, and the higher one counts.
    prices::refresh(&gateway.config(), &ledger, false)
        .await
        .unwrap();
    let priced = prices::Priced::load(&gateway.config(), &ledger).unwrap();
    let route = priced.route("luna").unwrap();
    assert!(route.warning.is_some());
    assert_eq!(route.prices.input_micros_per_million, was * 2);
    prices::refresh(&gateway.config(), &ledger, true)
        .await
        .unwrap();
    gateway.reload().unwrap();
    let priced = gateway.priced();
    let route = priced.route("luna").unwrap();
    assert!(route.warning.is_some());
    assert_eq!(route.prices.input_micros_per_million, was * 2);
    // Longer prompts fit the model now, so they have to be reserved for.
    assert_eq!(u64::from(route.context_tokens), context * 2);
}

#[test]
fn a_mirror_address_cannot_hold_a_password() {
    for (url, valid) in [
        ("https://mirror.example.com/v1.json", true),
        ("https://bob:secret@mirror.example.com/v1.json", false),
        ("https://mirror.example.com/v1.json?token=secret", false),
        ("http://mirror.example.com/v1.json", false),
    ] {
        let config: Config = serde_json::from_value(json!({"price_list_url":url,
            "routes":{"luna":{"provider":"openai","model":model(),"key_env":"K"}}}))
        .unwrap();
        assert_eq!(config.validate().is_ok(), valid, "{url}");
    }
}

#[test]
fn only_a_rise_makes_a_first_cache_price_a_large_move() {
    let prices = |value: Value| serde_json::from_value::<Prices>(value).unwrap();
    let old = prices(json!({"input_micros_per_million":800,"output_micros_per_million":900}));
    let new = prices(
        json!({"input_micros_per_million":800,"output_micros_per_million":900,
        "cache_read_micros_per_million":80}),
    );
    let newer = prices(
        json!({"input_micros_per_million":800,"output_micros_per_million":900,
        "cache_read_micros_per_million":8}),
    );
    assert!(!old.moved_beyond(&new, 3));
    // A search without a price costs a cent.
    let mut search = old.clone();
    search.web_search_micros_per_call = Some(1000);
    assert!(old.moved_beyond(&search, 3) && search.moved_beyond(&old, 3));
    assert!(new.moved_beyond(&newer, 3) && newer.moved_beyond(&new, 3));
    // Without its cache price, cached input costs as much as new input.
    assert!(newer.moved_beyond(&old, 3));
    let typo = prices(
        json!({"input_micros_per_million":800,"output_micros_per_million":900,
        "cache_write_micros_per_million":2_500_000}),
    );
    assert!(old.moved_beyond(&typo, 3));
    let tiered = |above: u32| {
        prices(json!({"input_micros_per_million":800,
        "output_micros_per_million":900,"long_context":{"above_input_tokens":above,
        "input_micros_per_million":1600,"output_micros_per_million":1800}}))
    };
    assert!(!tiered(100_000).moved_beyond(&tiered(200_000), 3));
    assert!(tiered(100_000).moved_beyond(&tiered(100_000_000), 3));
    assert!(tiered(100_000).moved_beyond(&tiered(100), 3));
}

#[test]
fn fields_that_change_the_price_are_refused() {
    let list = List::parse(&shipped().to_string()).unwrap();
    let route = |provider: &str, base: Option<&str>| {
        let mut value = json!({"provider":provider,"model":"m","key_env":"K","context_tokens":100000,
            "max_output_tokens":100,"prices":{"input_micros_per_million":5,"output_micros_per_million":5}});
        if let Some(base) = base {
            value["base_url"] = json!(base);
        }
        list.resolve(&settings(value), prices::today()).unwrap()
    };
    let other = Some("https://openrouter.ai/api/v1");
    let (openai, claude) = (route("openai", other), route("anthropic", other));
    let responses = |extra: (&str, Value), route: &Route| {
        let mut body = json!({"model":"x","input":"hi","top_p":1,"service_tier":"priority"});
        body[extra.0] = extra.1;
        provider::prepare_for(Api::Responses, body, route)
    };
    let messages = |extra: (&str, Value), route: &Route| {
        let mut body =
            json!({"model":"x","max_tokens":9,"messages":[{"role":"user","content":"hi"}]});
        body[extra.0] = extra.1;
        provider::prepare_for(Api::Messages, body, route)
    };
    for (field, value) in [
        ("models", json!(["dear"])),
        ("plugins", json!([{"id":"web"}])),
    ] {
        assert!(responses((field, value.clone()), &openai).is_err());
        assert!(messages((field, value.clone()), &claude).is_err());
        // The provider's own API refuses what it doesn't know.
        assert!(responses((field, value), &route("openai", None)).is_ok());
    }
    let sent = responses(("store", json!(false)), &openai).unwrap();
    assert!(sent.body.get("service_tier").is_none());
    let tool = |kind: &str| json!([{"type":kind,"name":"t"}]);
    assert!(messages(("tools", tool("custom")), &claude).is_ok());
    assert!(messages(("tools", tool("openrouter:web_search")), &claude).is_err());

    // A server of your own takes any field, as in v0.5.0.
    let own = route("openai", Some("http://127.0.0.1:9/v1"));
    assert!(responses(("top_k", json!(5)), &own).is_ok());
    for (field, value) in [("top_k", json!(5)), ("preset", json!("team"))] {
        assert!(responses((field, value), &openai).is_err());
    }
    let europe = route("openai", Some("https://eu.openrouter.ai/api/v1"));
    assert!(responses(("models", json!(["dear"])), &europe).is_err());
    let mut listed = openai.clone();
    listed.listing = list
        .resolve(&settings(json!({"model":model()})), prices::today())
        .unwrap()
        .listing;
    assert!(responses(("top_k", json!(5)), &listed).is_err());
    assert!(responses(("store", json!(false)), &listed).is_ok());
    let pdf = json!([{"type":"input_file","file_data":"data:application/pdf;base64,AA"}]);
    assert!(responses(("input", json!([{"role":"user","content":pdf}])), &listed).is_err());
}

#[test]
fn a_list_of_your_own_survives_providers_that_an_upgrade_adds() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&dir.path().join("gateway.db")).unwrap();
    let few = |date: &str| {
        published(|list| {
            let providers = list["providers"].as_object_mut().unwrap();
            providers.retain(|name, _| ["openai", "anthropic", "azure"].contains(&name.as_str()));
            for field in ["published", "revised"] {
                list[field] = json!(format!("{date}T00:00:00Z"));
            }
        })
    };
    // From before the upgrade, so older than the list that comes with this version.
    ledger
        .save_prices(&few("2026-01-01"), "2026-01-01T00:00:00Z", None)
        .unwrap();
    let config = config(dir.path(), "https://example.com/v1.json", |_| {});
    let mut newer = few("2026-01-01");
    let now = published(|_| {});
    let now: Value = serde_json::from_str(&now).unwrap();
    newer = newer.replace("2026-01-01T00:00:00Z", now["published"].as_str().unwrap());
    prices::adopt_for_test(&newer, &config, &ledger, false).unwrap();
}

#[test]
fn accepting_changes_does_not_accept_a_truncated_list() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let short = published(|list| {
        let providers = list["providers"].as_object_mut().unwrap();
        providers.remove("openrouter");
        providers.remove("huggingface");
        providers.remove("requesty");
        providers.remove("nanogpt");
    });
    let mut config = config(dir.path(), "https://example.com/v1.json", |_| {});
    assert!(prices::adopt_for_test(&short, &config, &ledger, true).is_ok());
    config.price_list_url = None;
    let ledger = Ledger::open(&dir.path().join("other.db")).unwrap();
    let refused = prices::adopt_for_test(&short, &config, &ledger, true).unwrap_err();
    assert!(refused.to_string().contains("drops"));
}

#[test]
fn openrouter_may_not_pick_a_dearer_host() {
    let list = fixture();
    let route = |prices: Value| {
        let route = settings(
            json!({"provider":"openai","model":"maker/open","prices":prices,
            "base_url":"https://openrouter.ai/api/v1","context_tokens":1000,
            "max_output_tokens":100}),
        );
        list.resolve(&route, prices::today()).unwrap()
    };
    let sent = |api, body: Value, prices| {
        let mut request = provider::prepare_for(api, body, &route(prices)).unwrap();
        request.body["provider"].take()
    };
    let chat = json!({"model":"x","messages":[{"role":"user","content":"hi"}]});
    let limit = sent(Api::Chat, chat.clone(), Value::Null);
    assert_eq!(limit["max_price"]["prompt"], 0.000_601);
    let responses = json!({"model":"x","input":"hi"});
    assert_eq!(sent(Api::Responses, responses, Value::Null), limit);
    let own = json!({"input_micros_per_million":5,"output_micros_per_million":5});
    assert_eq!(sent(Api::Chat, chat, own), Value::Null);
}

#[tokio::test]
async fn accepting_takes_only_what_a_person_was_told_about() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let server = ListServer::start(published(|list| {
        for provider in ["groq", "openai"] {
            let models = list["providers"][provider]["models"]
                .as_object_mut()
                .unwrap();
            for (id, model) in models {
                if provider == "groq" || *id == self::model() {
                    model["prices"]["output_micros_per_million"] = json!(9_000_000_000_i64);
                    if provider == "groq" {
                        break;
                    }
                }
            }
        }
    }))
    .await;
    let config = config(dir.path(), &server.url, |_| {});
    // The gateway may have been started with nobody watching.
    prices::refresh_unattended(&config, &ledger).await.unwrap();
    let first = prices::refresh(&config, &ledger, true).await.unwrap();
    assert!(first.accepted.is_empty() && first.waiting.len() == 2);
    // The daily refresh doesn't forget that both were named now.
    prices::refresh_unattended(&config, &ledger).await.unwrap();
    let second = prices::refresh(&config, &ledger, true).await.unwrap();
    assert!(second.accepted.len() == 2 && second.waiting.is_empty());
    let audit = ledger.audit(None, None, 10).unwrap();
    assert_eq!(audit[0].action, "prices.change");
    assert_eq!(audit[0].actor, "command line");
    assert_eq!(audit[0].detail["accepted"].as_array().unwrap().len(), 2);
}

#[test]
fn media_inside_a_document_is_checked_too() {
    let list = List::parse(&shipped().to_string()).unwrap();
    let models = shipped()["providers"]["anthropic"]["models"].clone();
    let id = models.as_object().unwrap().keys().next().unwrap().clone();
    let route = settings(json!({"provider":"anthropic","model":id}));
    let route = list.resolve(&route, prices::today()).unwrap();
    let allowed = |media_type: &str| {
        let image = json!({"type":"image","source":{"type":"base64","media_type":media_type,
            "data":"AAAA"}});
        let document = json!({"type":"document","source":{"type":"content","content":[image]}});
        let body = json!({"model":"x","max_tokens":9,
            "messages":[{"role":"user","content":[document]}]});
        provider::prepare_for(Api::Messages, body, &route).is_ok()
    };
    assert!(allowed("image/png") && !allowed("audio/mp3"));
}

#[tokio::test]
async fn a_refresh_cannot_turn_off_a_route() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let limit = entry(&mut shipped())["context_tokens"].as_u64().unwrap();
    let server = ListServer::start(published(|list| {
        entry(list)["context_tokens"] = json!(limit / 2);
        let output = entry(list)["max_output_tokens"].as_u64().unwrap();
        entry(list)["max_output_tokens"] = json!(output / 2);
        scale(list, "input_micros_per_million", 2.0);
    }))
    .await;
    let config = config(dir.path(), &server.url, |config| {
        for route in config["routes"].as_object_mut().unwrap().values_mut() {
            route["max_output_tokens"] = json!(limit / 2 + 1);
        }
    });
    // Its limits wait, and every price is still updated.
    for _ in 0..2 {
        let refreshed = prices::refresh(&config, &ledger, false).await.unwrap();
        assert_eq!(refreshed.waiting.len(), 1);
        let priced = prices::Priced::load(&config, &ledger).unwrap();
        let route = priced.route("luna").unwrap();
        assert!(route.warning.is_some());
        assert_eq!(u64::from(route.context_tokens), limit);
        assert_eq!(route.prices.input_micros_per_million, shipped_input() * 2);
    }
    prices::refresh(&config, &ledger, true).await.unwrap();
    assert!(prices::Priced::load(&config, &ledger)
        .unwrap()
        .unpriced()
        .next()
        .is_some());
}

#[test]
fn a_long_prompt_lowers_the_default_output_limit() {
    let list = List::parse(&shipped().to_string()).unwrap();
    let route = settings(
        json!({"provider":"openai","model":"m","base_url":"http://127.0.0.1:9/v1",
        "context_tokens":100_000,"max_output_tokens":90_000,
        "prices":{"input_micros_per_million":0,"output_micros_per_million":0}}),
    );
    let route = list.resolve(&route, prices::today()).unwrap();
    let limit = |words: usize, asked: Value| {
        let mut body =
            json!({"model":"x","messages":[{"role":"user","content":"word ".repeat(words)}]});
        if !asked.is_null() {
            body["max_tokens"] = asked;
        }
        let sent = provider::prepare_for(Api::Chat, body, &route).unwrap();
        assert_eq!(sent.body["max_tokens"], sent.demand.output_tokens);
        sent.demand.output_tokens
    };
    assert_eq!(limit(1, Value::Null), 90_000);
    let long = limit(15_000, Value::Null);
    assert!((65_000..80_000).contains(&long), "{long}");
    // Even when its bytes alone pass the window.
    let longer = limit(45_000, Value::Null);
    assert!((15_000..30_000).contains(&longer), "{longer}");
    assert_eq!(limit(15_000, json!(90_000)), 90_000);
}

#[test]
fn a_small_context_window_leaves_room_for_the_prompt() {
    let list = List::parse(&shipped().to_string()).unwrap();
    for (context, output, words) in [(4096, 3686, 600), (8192, 8192, 3000), (512, 512, 80)] {
        let route = settings(
            json!({"provider":"openai","model":"m","base_url":"http://127.0.0.1:9/v1",
            "context_tokens":context,"max_output_tokens":output,
            "prices":{"input_micros_per_million":0,"output_micros_per_million":0}}),
        );
        let route = list.resolve(&route, prices::today()).unwrap();
        let body =
            json!({"model":"x","messages":[{"role":"user","content":"word ".repeat(words)}]});
        let sent = provider::prepare_for(Api::Chat, body, &route).unwrap();
        let limit = sent.demand.output_tokens as usize;
        assert!(limit > 0 && limit + words <= context, "{context}: {limit}");
    }
}

#[tokio::test]
async fn one_large_change_on_a_short_list_does_not_stop_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let mirror = |factor: i64| {
        published(|list| {
            let groq = list["providers"]["groq"].clone();
            list["providers"] = json!({"groq": groq});
            let models = list["providers"]["groq"]["models"].as_object_mut().unwrap();
            // Audio models have no input price.
            models.retain(|_, model| model["prices"].get("input_micros_per_million").is_some());
            for (index, model) in models.values_mut().enumerate() {
                let input = &mut model["prices"]["input_micros_per_million"];
                let times = if index == 0 { factor } else { factor.min(2) };
                *input = json!(input.as_i64().unwrap() * times);
            }
        })
    };
    let server = ListServer::start(mirror(1)).await;
    let config = config(dir.path(), &server.url, |_| {});
    prices::refresh(&config, &ledger, true).await.unwrap();
    server.publish(mirror(4));
    let refreshed = prices::refresh(&config, &ledger, false).await.unwrap();
    assert_eq!(refreshed.waiting.len(), 1, "{:?}", refreshed.waiting);
}

/// Every way a model can move, for every kind of route. Only values that a route takes from the
/// list can wait, a waiting value never stops a refresh or a route, and accepting settles it.
#[tokio::test]
async fn large_changes_wait_without_stopping_anything() {
    let list = shipped();
    let models = list["providers"]["groq"]["models"].as_object().unwrap();
    let largest = models
        .iter()
        .max_by_key(|(_, model)| model["context_tokens"].as_i64());
    let id = largest.unwrap().0.clone();
    let was = models[&id].clone();
    let input = was["prices"]["input_micros_per_million"].as_i64().unwrap();
    let context = was["context_tokens"].as_i64().unwrap();
    let output = was["max_output_tokens"].as_i64().unwrap();
    let own = json!({"input_micros_per_million":5,"output_micros_per_million":5});
    let sets = [
        vec![],
        vec!["prices"],
        vec!["max_output_tokens"],
        vec!["context_tokens", "max_output_tokens"],
        vec!["prices", "context_tokens"],
    ];
    // Fivefold up or down waits, and a smaller move doesn't.
    let moves = [(5, 1, false), (1, 5, false), (2, 1, true)];
    let cases = moves
        .into_iter()
        .flat_map(|price| moves.map(|limits| (price, limits)));
    for ((up, down, price_ok), (grow, shrink, limits_ok)) in cases {
        for set in &sets {
            // Whether the route is there from the start, and whether the model leaves the list.
            for (early, leaves) in [(true, false), (false, true)] {
                let case = format!("{up}/{down} {grow}/{shrink} {set:?} {early} {leaves}");
                let dir = tempfile::tempdir().unwrap();
                let ledger = Ledger::open(&test_path(dir.path())).unwrap();
                let server = ListServer::start(published(|list| {
                    let model = &mut list["providers"]["groq"]["models"][id.as_str()];
                    model["prices"]["input_micros_per_million"] = json!(input * up / down);
                    model["context_tokens"] = json!(context * grow / shrink);
                    model["max_output_tokens"] = json!(output * grow / shrink);
                }))
                .await;
                let without = config(dir.path(), &server.url, |_| {});
                let with = config(dir.path(), &server.url, |config| {
                    let mut route = json!({"provider":"openai","model":id,"key_env":"K",
                        "base_url":"https://api.groq.com/openai/v1"});
                    for field in set {
                        route[*field] = if *field == "prices" {
                            own.clone()
                        } else {
                            json!(1000)
                        };
                    }
                    config["routes"]["added"] = route;
                });
                let accepted = (
                    input * up / down,
                    context * grow / shrink,
                    output * grow / shrink,
                );
                let safer = (
                    if price_ok {
                        accepted.0
                    } else {
                        input.max(accepted.0)
                    },
                    if limits_ok {
                        accepted.1
                    } else {
                        context.max(accepted.1)
                    },
                    if limits_ok {
                        accepted.2
                    } else {
                        output.min(accepted.2)
                    },
                );
                let check = |(input, context, output): (i64, i64, i64), waiting: bool| {
                    let priced = prices::Priced::load(&with, &ledger).unwrap();
                    let route = priced.routes["added"]
                        .as_ref()
                        .unwrap_or_else(|err| panic!("{case}: {err}"));
                    let by_hand = |field: &str| set.contains(&field);
                    let input = if by_hand("prices") { 5 } else { input };
                    let context = if by_hand("context_tokens") {
                        1000
                    } else {
                        context
                    };
                    let output = if by_hand("max_output_tokens") {
                        1000
                    } else {
                        output
                    };
                    assert_eq!(route.prices.input_micros_per_million, input, "{case}");
                    assert_eq!(i64::from(route.context_tokens), context, "{case}");
                    let output = output.min(context);
                    assert_eq!(i64::from(route.max_output_tokens), output, "{case}");
                    let taken = !price_ok && !by_hand("prices")
                        || !(limits_ok
                            || by_hand("context_tokens") && by_hand("max_output_tokens"));
                    let warning = route.warning.as_deref().unwrap_or_default();
                    assert_eq!(
                        warning.contains("Until you accept"),
                        waiting && taken,
                        "{case}"
                    );
                };
                let first = if early { &with } else { &without };
                prices::refresh(first, &ledger, false).await.expect(&case);
                check(safer, true);
                if leaves {
                    server.publish(published(|list| {
                        let models = &mut list["providers"]["groq"]["models"];
                        models.as_object_mut().unwrap().remove(&id);
                    }));
                }
                for _ in 0..2 {
                    prices::refresh(&with, &ledger, false).await.expect(&case);
                    check(safer, true);
                }
                prices::refresh(&with, &ledger, true).await.expect(&case);
                check(accepted, false);
                let after = prices::refresh(&with, &ledger, false).await.expect(&case);
                assert!(after.waiting.is_empty(), "{case}");
                check(accepted, false);
            }
        }
    }
}

#[tokio::test]
async fn an_update_with_another_config_cannot_turn_off_a_running_route() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&test_path(dir.path())).unwrap();
    let limit = entry(&mut shipped())["context_tokens"].as_u64().unwrap();
    let server = ListServer::start(published(|list| {
        entry(list)["context_tokens"] = json!(limit / 2);
        let output = entry(list)["max_output_tokens"].as_u64().unwrap();
        entry(list)["max_output_tokens"] = json!(output / 2);
        scale(list, "input_micros_per_million", 2.0);
    }))
    .await;
    let mine = config(dir.path(), &server.url, |config| {
        for route in config["routes"].as_object_mut().unwrap().values_mut() {
            route["max_output_tokens"] = json!(limit / 2 + 1);
        }
    });
    let gateway = gateway(mine, &ledger, String::new());
    let other = config(dir.path(), &server.url, |_| {});
    prices::refresh(&other, &ledger, false).await.unwrap();
    gateway.reload().unwrap();
    let priced = gateway.priced();
    assert!(priced.unpriced().next().is_none());
    let route = priced.route("luna").unwrap();
    assert!(route.warning.is_some());
    // Its limits stay, but it still gets the new price.
    assert_eq!(u64::from(route.max_output_tokens), limit / 2 + 1);
    assert_eq!(route.prices.input_micros_per_million, shipped_input() * 2);
}

#[test]
fn the_higher_of_two_prices_covers_both() {
    let prices = |value: Value| serde_json::from_value::<Prices>(value).unwrap();
    let tables = [
        json!({"input_micros_per_million":0,"output_micros_per_million":0}),
        json!({"input_micros_per_million":800,"output_micros_per_million":900}),
        json!({"input_micros_per_million":400,"output_micros_per_million":4000,
            "cache_read_micros_per_million":40,"cache_write_micros_per_million":3000,
            "web_search_micros_per_call":14_000}),
        json!({"input_micros_per_million":500,"output_micros_per_million":600,
            "cache_read_micros_per_million":600,"cache_write_1h_micros_per_million":100,
            "long_context":{"above_input_tokens":200_000,"input_micros_per_million":5000,
            "output_micros_per_million":100}}),
        json!({"input_micros_per_million":700,"output_micros_per_million":100,
            "long_context":{"above_input_tokens":100_000,"input_micros_per_million":900,
            "output_micros_per_million":9000,"cache_read_micros_per_million":2}}),
    ]
    .map(prices);
    for (a, b) in tables
        .iter()
        .flat_map(|a| tables.iter().map(move |b| (a, b)))
    {
        let both = a.higher(b);
        assert!(both == b.higher(a));
        for large in [90_000, 150_000, 1_000_000] {
            for kind in 0..6 {
                let mut usage = Usage {
                    input: large,
                    ..Usage::default()
                };
                let field = [
                    &mut usage.input,
                    &mut usage.cache_read,
                    &mut usage.cache_write,
                    &mut usage.cache_write_1h,
                    &mut usage.output,
                    &mut usage.web_searches,
                ]
                .into_iter()
                .nth(kind)
                .unwrap();
                *field += large;
                let cost = |prices: &Prices| prices.cost(usage).unwrap();
                assert!(cost(&both) >= cost(a).max(cost(b)), "{kind} {large}");
            }
        }
    }
}

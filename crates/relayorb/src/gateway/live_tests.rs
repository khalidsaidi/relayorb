//! Routes that come and go while the gateway runs.

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::routing_tests::Harness;

async fn start(extra: Value) -> Harness {
    let app = json!({"allowed_routes":["*"],"requests_per_minute":1000});
    let routes = [
        ("main", "openai", "good", json!({})),
        ("down", "openai", "offline", json!({"retries":0})),
    ];
    Harness::start_with(extra, app, &routes).await
}

fn route(gateway: &Harness, extra: Value) -> Value {
    let server = gateway.provider("good");
    let mut route = json!({"provider":"openai","model":"added-model","key_env":"PROVIDER",
        "base_url":server,"context_tokens":100_000,"max_output_tokens":100,
        "prices":{"input_micros_per_million":1_000_000,"output_micros_per_million":2_000_000}});
    for (name, value) in extra.as_object().unwrap() {
        route[name] = value.clone();
    }
    route
}

fn reason(answer: &(StatusCode, Value)) -> &str {
    assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{}", answer.1);
    answer.1["error"]["message"].as_str().unwrap()
}

#[tokio::test]
async fn routes_and_pools_work_as_soon_as_they_are_added() {
    let gateway = start(json!({})).await;
    let denied = gateway.chat("added").await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let denied: Value = denied.json().await.unwrap();
    let message = denied["error"]["message"].as_str().unwrap();
    assert_eq!(
        message,
        "This key cannot use the model or route added. It can use: down, main."
    );

    let settings = route(&gateway, json!({}));
    let saved = gateway.admin("PUT", "routes/added", settings.clone()).await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    assert_eq!(gateway.chat("added").await.status(), StatusCode::OK);
    let pool = json!({"routes":{"down":1},"fallbacks":["added"]});
    let saved = gateway.admin("PUT", "pools/team%2Fmodel", pool).await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    assert_eq!(gateway.chat("team/model").await.status(), StatusCode::OK);

    let shown = gateway.admin("GET", "overview", json!({})).await.1;
    let added = shown["routes"].as_array().unwrap();
    let added = added.iter().find(|route| route["name"] == "added").unwrap();
    assert_eq!(added["managed"], true);
    assert_eq!(added["settings"]["base_url"], settings["base_url"]);
    assert_eq!(shown["managed_pools"], json!(["team/model"]));

    // Another gateway on the same ledger gets them too, and so does this one after a restart.
    let other = gateway.another();
    assert!(other.config().routes.contains_key("added"));
    assert!(other.config().pools.contains_key("team/model"));

    let removed = gateway.admin("DELETE", "routes/added", json!({})).await;
    assert_eq!(reason(&removed), "team/model uses added; change that first");
    for path in ["pools/team%2Fmodel", "routes/added"] {
        let removed = gateway.admin("DELETE", path, json!({})).await;
        assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    }
    assert_eq!(gateway.chat("added").await.status(), StatusCode::FORBIDDEN);
    other.reload().unwrap();
    assert!(!other.config().routes.contains_key("added"));
    let audit = gateway.admin("GET", "audit", json!({})).await.1;
    let actions = audit.as_array().unwrap().iter().map(|row| &row["action"]);
    let actions: Vec<&str> = actions.map(|action| action.as_str().unwrap()).collect();
    let expected = ["route.remove", "pool.remove", "pool.add", "route.add"];
    assert_eq!(actions, expected);
}

#[tokio::test]
async fn answers_of_a_removed_route_are_not_kept() {
    let app = json!({"allowed_routes":["*"],"requests_per_minute":1000,"cache_ttl_seconds":60});
    let routes = [("main", "openai", "good", json!({}))];
    let gateway = Harness::start_with(json!({}), app, &routes).await;
    let added = route(&gateway, json!({}));
    gateway.admin("PUT", "routes/added", added).await;
    let pool = |name: &str| json!({"routes":{name:1}});
    gateway.admin("PUT", "pools/team", pool("added")).await;
    gateway.chat("team").await;
    let cached = |answer: &reqwest::Response| answer.headers().contains_key("x-relayorb-cache");
    assert!(cached(&gateway.chat("team").await));

    gateway.admin("PUT", "pools/team", pool("main")).await;
    let removed = gateway.admin("DELETE", "routes/added", json!({})).await;
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    let answer = gateway.chat("team").await;
    assert!(answer.status() == StatusCode::OK && !cached(&answer));
}

#[tokio::test]
async fn the_dashboard_cannot_send_other_secrets_away_or_change_the_file() {
    let gateway = start(json!({})).await;
    let elsewhere = |variable: &str| {
        let own = json!({"key_env":variable,"base_url":"https://example.com/v1"});
        route(&gateway, own)
    };
    for variable in ["AWS_SECRET_ACCESS_KEY", "OPENAI_API_KEY", "PROVIDER"] {
        let refused = gateway
            .admin("PUT", "routes/bad", elsewhere(variable))
            .await;
        let text = reason(&refused);
        assert!(text.contains("RELAYORB_ROUTE_"), "{text}");
    }
    let vertex = json!({"provider":"vertex","model":"google/gemini-4-pro","project":"p",
        "base_url":"https://example.com"});
    let refused = gateway.admin("PUT", "routes/bad", vertex).await;
    assert!(reason(&refused).contains("config file"));

    // Its key isn't set, so the route waits for it and says so.
    let own = elsewhere("RELAYORB_ROUTE_TEST_UNSET");
    let saved = gateway.admin("PUT", "routes/later", own).await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    let shown = gateway.admin("GET", "overview", json!({})).await.1;
    let error = &shown["prices"]["routes"]["later"]["error"];
    assert!(
        error
            .as_str()
            .unwrap()
            .contains("RELAYORB_ROUTE_TEST_UNSET"),
        "{error}"
    );
    let refused = gateway.chat("later").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

    let own = route(&gateway, json!({}));
    let refused = gateway.admin("PUT", "routes/main", own).await;
    assert!(reason(&refused).contains("is in the config file"));
    let unpriced = json!({"provider":"openai","model":"gpt-none"});
    let refused = gateway.admin("PUT", "routes/none", unpriced).await;
    assert!(reason(&refused).contains("gpt-none"));
    let unknown = json!({"routes":{"nowhere":1}});
    let refused = gateway.admin("PUT", "pools/none", unknown).await;
    assert!(reason(&refused).contains("known routes"));
}

#[tokio::test]
async fn a_pattern_stands_for_every_model_with_a_price() {
    let patterns = json!({"routes":{
        "main":{"provider":"groq","model":"llama-main","key_env":"PROVIDER","context_tokens":10,
            "max_output_tokens":5,
            "prices":{"input_micros_per_million":1,"output_micros_per_million":1}},
        "openai/*":{"provider":"openai","model":"*","key_env":"PROVIDER"},
        "google/*":{"provider":"openrouter","model":"google/*","key_env":"PROVIDER"}}});
    let gateway = start(patterns).await.another();
    let live = gateway.live();
    let has = |name: &str| matches!(live.priced.routes.get(name), Some(Ok(_)));
    assert!(has("openai/gpt-4o-mini"));
    assert_eq!(
        live.config.routes["openai/gpt-4o-mini"].model,
        "gpt-4o-mini"
    );
    let google = live.patterns["google/*"].first().unwrap();
    assert!(has(google) && live.config.routes[google].model == *google);
    assert!(!live.config.routes.contains_key("openai/*"));
    // An app can be given a pattern, a model that one covers, or neither.
    let app = |allowed: Value| serde_json::from_value(json!({"allowed_routes":allowed})).unwrap();
    let all = app(json!(["openai/*"]));
    assert!(live.config.target(&all, "openai/gpt-4o-mini").is_some());
    assert!(live.config.target(&all, "gpt-4o-mini").is_some());
    assert!(live.config.target(&all, google).is_none());
    let one = app(json!(["openai/gpt-4o-mini"]));
    assert!(live.config.target(&one, "openai/gpt-4o").is_none());
}

#[tokio::test]
async fn a_model_outlives_the_one_that_gets_its_copies() {
    let gateway = start(json!({})).await;
    let copies = json!({"mirror":{"route":"copy","percent":100}});
    let saved = gateway
        .admin("PUT", "routes/copy", route(&gateway, json!({})))
        .await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    let saved = gateway
        .admin("PUT", "routes/first", route(&gateway, copies))
        .await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    let removed = gateway.admin("DELETE", "routes/copy", json!({})).await;
    assert_eq!(reason(&removed), "first uses copy; change that first");

    // It can still go, such as when it was in the config file.
    gateway
        .ledger
        .write(|db| {
            let gone = "DELETE FROM gateway_groups WHERE kind='route' AND name='copy'";
            db.execute(gone, Vec::new())
        })
        .unwrap();
    let other = gateway.another();
    let config = other.config();
    assert!(!config.routes.contains_key("copy"));
    assert!(config.routes["first"].mirror.is_none());
}

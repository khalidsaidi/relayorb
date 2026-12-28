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
async fn the_dashboard_cannot_send_other_secrets_away() {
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
async fn models_of_the_config_file_can_be_changed_and_put_back() {
    let gateway = start(json!({"pools":{"team":{"routes":{"down":1}}}})).await;
    let find = async |name: &str| {
        let shown = gateway.admin("GET", "overview", json!({})).await.1;
        let routes = shown["routes"].as_array().unwrap().clone();
        routes
            .into_iter()
            .find(|route| route["name"] == name)
            .unwrap()
    };
    let before = find("down").await;
    assert_eq!(
        (&before["managed"], &before["in_file"]),
        (&json!(false), &json!(true))
    );
    assert!(!gateway.chat("down").await.status().is_success());

    // Its key may go on to another server only if the file says so.
    let elsewhere = json!({"base_url":"https://example.com/v1","key_env":"PROVIDER"});
    let refused = gateway
        .admin("PUT", "routes/down", route(&gateway, elsewhere))
        .await;
    assert!(reason(&refused).contains("PROVIDER"));
    let changed = gateway
        .admin("PUT", "routes/down", route(&gateway, json!({})))
        .await;
    assert_eq!(changed.0, StatusCode::OK, "{}", changed.1);
    assert_eq!(gateway.chat("down").await.status(), StatusCode::OK);
    let after = find("down").await;
    assert_eq!(
        (&after["managed"], &after["in_file"]),
        (&json!(true), &json!(true))
    );
    let audit = gateway.admin("GET", "audit", json!({})).await.1;
    assert!(audit.to_string().contains("down-model"), "{audit}");

    // The same for groups, but one can't take the name of the other.
    let pool = json!({"routes":{"main":1}});
    let saved = gateway.admin("PUT", "pools/team", pool.clone()).await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    let answer = gateway.chat("team").await;
    assert_eq!(answer.headers()["x-relayorb-route"], "main");
    let refused = gateway.admin("PUT", "pools/main", pool).await;
    assert!(reason(&refused).contains("config file"));
    let refused = gateway
        .admin("PUT", "routes/team", route(&gateway, json!({})))
        .await;
    assert!(reason(&refused).contains("config file"));

    // Groups that use it are no reason against it, because it stays.
    for path in ["routes/down", "pools/team"] {
        let removed = gateway.admin("DELETE", path, json!({})).await;
        assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    }
    assert_eq!(find("down").await["settings"], before["settings"]);
    let config = gateway.another().config();
    assert!(config.pools["team"].routes.contains_key("down"));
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

#[tokio::test]
async fn keys_from_the_dashboard_work_at_once_and_stay_secret() {
    const NAME: &str = "RELAYORB_ROUTE_SAVED_FOR_TEST";
    let gateway = start(json!({})).await;
    super::hidden::remember("admin-key".to_owned());
    let used = |gateway: &Harness| {
        let calls = gateway.calls.lock().unwrap();
        calls.last().unwrap().1["authorization"].clone()
    };
    let settings = route(&gateway, json!({"key_env":NAME}));
    let saved = gateway.admin("PUT", "routes/added", settings).await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    assert!(!gateway.chat("added").await.status().is_success());

    let path = format!("provider-keys/{NAME}");
    for secret in ["sk-first", "sk-second"] {
        let saved = gateway.admin("PUT", &path, json!({"value":secret})).await;
        assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
        assert_eq!(gateway.chat("added").await.status(), StatusCode::OK);
        assert_eq!(used(&gateway), format!("Bearer {secret}").as_str());
    }
    let shown = gateway.admin("GET", "provider-keys", json!({})).await.1;
    assert_eq!(shown, json!([{"name":NAME,"readable":true,"used":true}]));
    let rows = gateway
        .ledger
        .read(super::live::Managed::read)
        .unwrap()
        .rows;
    let audit = gateway.admin("GET", "audit", json!({})).await.1;
    assert!(!format!("{rows:?}{audit}").contains("sk-"));

    let refused = gateway.admin("PUT", "provider-keys/PATH", json!({"value":"a"}));
    assert!(reason(&refused.await).contains("isn't a key that can be saved here"));
    let removed = gateway.admin("DELETE", &path, json!({})).await;
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert!(!gateway.chat("added").await.status().is_success());
}

#[tokio::test]
async fn a_missing_provider_key_is_named_as_the_reason() {
    let gateway = start(json!({})).await;
    let keyless = json!({"key_env":"RELAYORB_ROUTE_NEVER_SET"});
    let keyless = route(&gateway, keyless);
    gateway.admin("PUT", "routes/keyless", keyless).await;
    let answer = gateway.chat("keyless").await;
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    let answer: Value = answer.json().await.unwrap();
    assert_eq!(answer["error"]["code"], "missing_provider_key", "{answer}");

    // The audit log can be searched, by any part of who, what and which.
    let found = async |words: &str| {
        let path = format!("audit?search={words}");
        gateway.admin("GET", &path, json!({})).await.1
    };
    assert_eq!(found("KEYLESS").await.as_array().unwrap().len(), 1);
    assert_eq!(found("key%25less").await, json!([]));

    let vague = json!({"name":"x","settings":{}});
    let refused = gateway.admin("POST", "keys", vague).await;
    assert!(reason(&refused).contains("allowed_routes is missing"));
}

#[tokio::test]
async fn patterns_can_take_models_without_a_known_price() {
    let gateway = start(json!({})).await;
    const KEY: &str = "RELAYORB_ROUTE_UNLISTED_FOR_TEST";
    super::hidden::remember("admin-key".to_owned());
    let path = format!("provider-keys/{KEY}");
    gateway.admin("PUT", &path, json!({"value":"sk-a"})).await;
    let mut pattern = route(
        &gateway,
        json!({"provider":"deepseek","model":"*","key_env":KEY}),
    );
    for name in ["prices", "context_tokens", "max_output_tokens"] {
        pattern.as_object_mut().unwrap().remove(name);
    }
    let saved = gateway.admin("PUT", "routes/ds%2F*", pattern.clone()).await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    let refused = gateway.chat("ds/brand-new").await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    pattern["unlisted"] = json!({"prices":{"input_micros_per_million":3_000_000,"output_micros_per_million":9_000_000}});
    let saved = gateway.admin("PUT", "routes/ds%2F*", pattern.clone()).await;
    assert_eq!(saved.0, StatusCode::OK, "{}", saved.1);
    // Looking it up says what it costs, before anyone has used it.
    let look = gateway
        .client
        .get(format!("{}/v1/models/ds/brand-new", gateway.url));
    let look = look.bearer_auth("app-key").send().await.unwrap();
    assert_eq!(look.status(), StatusCode::OK);

    let answer = gateway.chat("ds/brand-new").await;
    assert_eq!(
        answer.status(),
        StatusCode::OK,
        "{}",
        answer.text().await.unwrap()
    );
    let get = async |id: &str| {
        let request = gateway
            .client
            .get(format!("{}/v1/models/{id}", gateway.url));
        let answer = request.bearer_auth("app-key").send().await.unwrap();
        (answer.status(), answer.json::<Value>().await.unwrap())
    };
    let (status, model) = get("ds/brand-new").await;
    assert_eq!(status, StatusCode::OK, "{model}");
    assert_eq!(model["prices"]["input_micros_per_million"], 3_000_000);
    assert_eq!(model["context_tokens"], 200_000);
    assert_eq!(get("nothing").await.0, StatusCode::NOT_FOUND);

    // One that the provider doesn't know is forgotten.
    let mut missing = pattern.clone();
    missing["base_url"] = format!("{}/nowhere", gateway.url).into();
    gateway.admin("PUT", "routes/no%2F*", missing).await;
    let answer = gateway.chat("no/such").await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    let listed = async |id: &str| {
        let all = gateway.client.get(format!("{}/v1/models", gateway.url));
        let all = all.bearer_auth("app-key").send().await.unwrap();
        all.text().await.unwrap().contains(id)
    };
    assert!(!listed("no/such").await && listed("ds/brand-new").await);
    // A name can't change the address that gets the provider's key.
    for name in ["ds/../v2/x", "ds/x?y=1", "ds/x%2Fy"] {
        assert_eq!(gateway.chat(name).await.status(), StatusCode::FORBIDDEN);
    }

    // Without its key, the reason is clear.
    let mut keyless = pattern.clone();
    keyless["key_env"] = "RELAYORB_ROUTE_NEVER_SET".into();
    gateway.admin("PUT", "routes/kl%2F*", keyless).await;
    let answer: Value = gateway.chat("kl/new").await.json().await.unwrap();
    assert_eq!(answer["error"]["code"], "missing_provider_key", "{answer}");

    // It stays when something else changes, and goes with its pattern.
    let other = route(&gateway, json!({}));
    gateway.admin("PUT", "routes/other", other).await;
    assert_eq!(get("ds/brand-new").await.0, StatusCode::OK);
    gateway.admin("DELETE", "routes/ds%2F*", json!({})).await;
    assert_eq!(get("ds/brand-new").await.0, StatusCode::NOT_FOUND);
}

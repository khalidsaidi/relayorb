//! Limits by model, member, customer, tag and provider, keys that others vouch for, and the cache.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{extract::State, http::StatusCode, routing::get, routing::post, Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde_json::{json, Value};

use super::{
    config::RouteSettings,
    ledger::{Admission, Caller, Claim, Scope},
    routing_tests::Harness,
};
use crate::store::now_ms;

/// Two routes whose requests reserve about 2,300 micros and cost 14, and one for embeddings.
async fn start(extra: Value, app: Value) -> Harness {
    Harness::start_with(
        extra,
        app,
        &[
            ("main", "openai", "good", json!({})),
            ("other", "mistral", "good", json!({})),
            ("vectors", "openai", "vectors", json!({})),
        ],
    )
    .await
}

fn many() -> Value {
    json!({"requests_per_minute":100_000})
}

impl Harness {
    /// Sends a chat request with other fields and headers.
    async fn send(&self, key: &str, more: Value, headers: &[(&str, &str)]) -> reqwest::Response {
        let mut body = json!({"model":"main","messages":[{"role":"user","content":"hi"}]});
        for (name, value) in more.as_object().unwrap() {
            body[name] = value.clone();
        }
        let mut request = self
            .client
            .post(format!("{}/v1/chat/completions", self.url))
            .bearer_auth(key)
            .json(&body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap()
    }

    async fn status(&self, key: &str, more: Value) -> u16 {
        self.send(key, more, &[]).await.status().as_u16()
    }

    fn spent(&self, scope: Scope) -> i64 {
        let totals = self.ledger.all_totals(vec![scope]).unwrap();
        assert_eq!(totals[0].held_micros, 0);
        totals[0].spent_micros
    }

    async fn get(&self, key: &str, path: &str) -> (StatusCode, Value) {
        let request = self.client.get(format!("{}/{path}", self.url));
        let response = request.bearer_auth(key).send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }
}

/// Every new kind of budget, with 60 requests at once that would each overdraw it alone if the
/// check and the reservation were apart.
#[tokio::test(flavor = "multi_thread")]
async fn every_kind_of_budget_holds_when_requests_come_at_once() {
    const BUDGET: i64 = 7_000;
    let budget = json!({"daily_budget_micros":BUDGET});
    let model = |of: Scope| Scope::Model(Box::new(of), "main".to_owned());
    let user = "ada@example.com".to_owned();
    for (scope, setup) in [
        (
            model(Scope::Key("k".to_owned())),
            json!({"key":{"per_model":{"main":budget}}}),
        ),
        (
            model(Scope::User(user.clone())),
            json!({"user":{"per_model":{"main":budget}}}),
        ),
        (
            model(Scope::Team("web".to_owned())),
            json!({"team":{"per_model":{"main":budget}}}),
        ),
        (
            model(Scope::Everything),
            json!({"limits":{"per_model":{"main":budget}}}),
        ),
        (
            Scope::Member("web".to_owned(), user.clone()),
            json!({"team":{"per_member":budget}}),
        ),
        (
            Scope::Member("web".to_owned(), user.clone()),
            json!({"team":{"per_member":{"daily_budget_micros":1},"members":{"ada@example.com":budget}}}),
        ),
        (
            Scope::Provider("openai".to_owned()),
            json!({"limits":{"per_provider":{"openai":budget}}}),
        ),
        (
            Scope::Customer("carl".to_owned()),
            json!({"limits":{"per_customer":budget}}),
        ),
        (
            Scope::Customer("carl".to_owned()),
            json!({"customer":{"limits":budget},"limits":{"per_customer":{"daily_budget_micros":1}}}),
        ),
        (
            Scope::Tag("shop".to_owned()),
            json!({"tag":{"limits":budget}}),
        ),
        (
            Scope::Tag("fixed".to_owned()),
            json!({"key":{"tags":["fixed"]},"fixed":{"limits":budget}}),
        ),
    ] {
        let gateway = Arc::new(start(json!({}), many()).await);
        let part = |name: &str| match &setup[name] {
            Value::Null => json!({}),
            some => some.clone(),
        };
        gateway.ok("PUT", "teams/web", part("team")).await;
        let mut person = part("user");
        person["teams"] = json!({"web":"member"});
        gateway.ok("PUT", &format!("users/{user}"), person).await;
        gateway.ok("PUT", "limits", part("limits")).await;
        for (path, name) in [
            ("customers/carl", "customer"),
            ("tags/shop", "tag"),
            ("tags/fixed", "fixed"),
        ] {
            if !setup[name].is_null() {
                gateway.ok("PUT", path, part(name)).await;
            }
        }
        let mut key = part("key");
        for (field, value) in [
            ("requests_per_minute", json!(100_000)),
            ("budget_micros", json!(1_000_000)),
            ("team", json!("web")),
            ("user", json!(user)),
        ] {
            key[field] = value;
        }
        let key = gateway.key("k", key).await;

        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..60 {
            let (gateway, key) = (gateway.clone(), key.clone());
            tasks.spawn(async move {
                let more = json!({"user":"carl","metadata":{"tags":["shop"]}});
                gateway.status(&key, more).await
            });
        }
        let (mut most, mut done, mut good) = (0, 0, 0);
        while done < 60 {
            tokio::select! {
                Some(status) = tasks.join_next() => {
                    done += 1;
                    match status.unwrap() {
                        200 => good += 1,
                        402 => {}
                        other => panic!("{scope:?}: {other}"),
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(1)) => {}
            }
            let all = match &scope {
                // Only these requests exist, so all of them count for the scope.
                Scope::Model(..) => Scope::Everything,
                other => other.clone(),
            };
            let totals = gateway.ledger.all_totals(vec![all]).unwrap()[0];
            most = most.max(totals.spent_micros + totals.held_micros);
        }
        assert!(good > 0 && good <= 60, "{scope:?}: {good}");
        assert!(most <= BUDGET, "{scope:?}: {most}");
        // One request after the other uses up what is left, and not more.
        while gateway
            .status(&key, json!({"user":"carl","tags":["shop"]}))
            .await
            == 200
        {
            good += 1;
        }
        assert!(good * 14 <= BUDGET, "{scope:?}: {good}");
        assert!(good * 14 > BUDGET - 2_500, "{scope:?}: {good}");
        // Requests for others, or on other models, go on.
        let narrow = matches!(
            scope,
            Scope::Model(..) | Scope::Provider(_) | Scope::Customer(_)
        ) || scope == Scope::Tag("shop".to_owned());
        if narrow {
            let elsewhere = gateway.status(&key, json!({"model":"other"})).await;
            assert_eq!(elsewhere, 200, "{scope:?}");
        }
    }
}

#[tokio::test]
async fn a_limit_on_a_model_counts_however_the_client_gets_there() {
    let gateway = start(
        json!({"pools":{"any":{"routes":{"main":1}}},"model_groups":{"cheap":["any","other"]}}),
        many(),
    )
    .await;
    let limits = json!({"budget_micros":1_000_000,"allowed_routes":["cheap","main"],
        "per_model":{"cheap":{"requests_per_minute":3}}});
    let key = gateway.key("k", limits).await;
    for model in ["main", "any", "other"] {
        assert_eq!(gateway.status(&key, json!({"model":model})).await, 200);
    }
    let refused = gateway.send(&key, json!({}), &[]).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let text = refused.text().await.unwrap();
    assert!(
        text.contains("This key's use of cheap has reached"),
        "{text}"
    );
    // A group gives access to what is in it, and to nothing else.
    let narrow = json!({"budget_micros":1_000_000,"allowed_routes":["cheap"]});
    let narrow = gateway.key("narrow", narrow).await;
    assert_eq!(gateway.status(&narrow, json!({"model":"other"})).await, 200);
    assert_eq!(gateway.status(&narrow, json!({"model":"main"})).await, 403);
    let wrong = json!({"name":"x","settings":{"allowed_routes":["*"],"budget_micros":9,
        "per_model":{"typo":{"requests_per_minute":1}}}});
    let (status, body) = gateway.admin("POST", "keys", wrong).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("typo"), "{body}");
}

#[tokio::test]
async fn a_pool_goes_on_with_the_model_that_has_limits_left() {
    let gateway = start(
        json!({"pools":{"any":{"routes":{"main":1,"other":1}}}}),
        many(),
    )
    .await;
    let one = json!({"requests_per_minute":1});
    let limits = json!({"budget_micros":1_000_000,"allowed_routes":["any"],
        "per_model":{"main":one,"other":one}});
    let key = gateway.key("k", limits).await;
    let ask = async || gateway.status(&key, json!({"model":"any"})).await;
    assert_eq!([ask().await, ask().await, ask().await], [200, 200, 429]);
    // Asking a route that has no room isn't a denial while another has some.
    assert_eq!(
        gateway.outcomes(),
        ["completed", "completed", "rate_limited"]
    );
}

#[tokio::test]
async fn groups_of_models_can_be_made_in_the_dashboard() {
    let gateway = start(json!({}), many()).await;
    let group = json!({"routes":["main"]});
    gateway.ok("PUT", "model-groups/fast", group).await;
    let settings = json!({"allowed_routes":["fast"],"budget_micros":1_000_000});
    let key = gateway.key("k", settings).await;
    assert_eq!(gateway.status(&key, json!({})).await, 200);
    assert_eq!(gateway.status(&key, json!({"model":"other"})).await, 403);
    let group = json!({"routes":["other"]});
    gateway.ok("PUT", "model-groups/fast", group).await;
    assert_eq!(gateway.status(&key, json!({})).await, 403);
    assert_eq!(gateway.status(&key, json!({"model":"other"})).await, 200);
    gateway.ok("DELETE", "model-groups/fast", json!({})).await;
    assert_eq!(gateway.status(&key, json!({"model":"other"})).await, 403);
    for (name, routes) in [("main", json!(["other"])), ("bad", json!(["typo"]))] {
        let path = format!("model-groups/{name}");
        let (status, _) = gateway.admin("PUT", &path, json!({"routes":routes})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn customers_and_tags_have_their_own_books() {
    let gateway = start(json!({}), many()).await;
    let usual = json!({"per_customer":{"requests_per_minute":1}});
    gateway.ok("PUT", "limits", usual).await;
    let more = json!({"limits":{"requests_per_minute":2}});
    gateway.ok("PUT", "customers/vip", more).await;
    let ask = async |customer: &str| {
        let headers = [
            ("x-relayorb-customer", customer),
            ("x-relayorb-tags", "a, b"),
        ];
        let answer = gateway.send("app-key", json!({}), &headers).await;
        answer.status().as_u16()
    };
    assert_eq!(
        [ask("x").await, ask("x").await, ask("y").await],
        [200, 429, 200]
    );
    assert_eq!(
        [ask("vip").await, ask("vip").await, ask("vip").await],
        [200, 200, 429]
    );

    let blocked = json!({"blocked":true});
    gateway.ok("PUT", "customers/z", blocked).await;
    assert_eq!(ask("z").await, 403);
    // Without limits of their own, the usual ones count.
    gateway.ok("PUT", "customers/z", json!({})).await;
    assert_eq!([ask("z").await, ask("z").await], [200, 429]);

    let usage = gateway.ok("GET", "usage?by=customer", json!({})).await;
    let spent = |name: &str| {
        let rows = usage.as_array().unwrap().iter();
        let mut found = rows.filter(|row| row["name"] == name);
        found
            .next()
            .map(|row| row["spent_micros"].as_i64().unwrap())
    };
    assert_eq!((spent("vip"), spent("x")), (Some(28), Some(14)));
    let usage = gateway.ok("GET", "usage?by=tag&name=b", json!({})).await;
    assert_eq!(usage.as_array().unwrap().len(), 1);
    assert_eq!(usage[0]["spent_micros"], 14 * 5);

    let csv = gateway
        .client
        .get(format!(
            "{}/admin/api/usage?by=customer&format=csv",
            gateway.url
        ))
        .bearer_auth("admin-key")
        .send()
        .await
        .unwrap();
    assert_eq!(csv.headers()["content-type"], "text/csv; charset=utf-8");
    let text = csv.text().await.unwrap();
    assert!(text.starts_with("day,name,requests,"), "{text}");
    assert!(
        text.contains(",vip,") && text.contains(",0.000028\r\n"),
        "{text}"
    );
    // What only gateways understand doesn't reach the provider.
    let more = json!({"metadata":{"tags":["c"]},"cache":{"ttl":1}});
    assert_eq!(gateway.status("app-key", more).await, 200);
    let calls = gateway.calls.lock().unwrap();
    let last = &calls.last().unwrap().2;
    assert!(
        last["metadata"].is_null() && last["cache"].is_null(),
        "{last}"
    );
}

#[tokio::test]
async fn an_admin_can_choose_block_raise_and_reset() {
    let gateway = start(json!({}), many()).await;
    let chosen = "sk-chosen-by-an-admin-0123456789-abc";
    let new = json!({"name":"k","key":chosen,"settings":{"allowed_routes":["*"],
        "requests_per_minute":1000,"budget_micros":3_000,"note":"For the shop","metadata":{"id":7}}});
    let made = gateway.ok("POST", "keys", new.clone()).await;
    assert_eq!(made["key"], chosen);
    assert_eq!(gateway.status(chosen, json!({})).await, 200);
    for (name, key) in [("two", chosen), ("three", "too-short"), ("four", "app-key")] {
        let mut again = new.clone();
        (again["name"], again["key"]) = (json!(name), json!(key));
        let (status, body) = gateway.admin("POST", "keys", again).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(!body.to_string().contains(key), "{body}");
    }

    let patch = async |change: Value| gateway.ok("PATCH", "keys/k", change).await;
    patch(json!({"blocked":true})).await;
    assert_eq!(gateway.status(chosen, json!({})).await, 401);
    patch(json!({"blocked":false})).await;
    // Null puts any field back.
    for change in [
        json!({"cache_ttl_seconds":60}),
        json!({"cache_ttl_seconds":null}),
    ] {
        patch(change).await;
    }

    // The budget runs out, a raise helps while it lasts, and then it's gone by itself.
    while gateway.status(chosen, json!({})).await == 200 {}
    let lately = gateway.ok("GET", "performance", Value::Null).await;
    assert_eq!(lately[0]["route"], "main", "{lately}");
    assert_eq!(lately[0]["failed"], 0);
    assert!(lately[0]["requests"].as_u64() >= Some(1) && lately[0]["slow_ms"].is_i64());
    let raise =
        |until_ms: i64| json!({"temporary_budget":{"add_micros":4_000,"until_ms":until_ms}});
    patch(raise(now_ms() + 60_000)).await;
    assert_eq!(gateway.status(chosen, json!({})).await, 200);
    patch(raise(now_ms() - 1)).await;
    assert_eq!(gateway.status(chosen, json!({})).await, 402);

    let spent = gateway.spent(Scope::Key("k".to_owned()));
    let reset = json!({"kind":"key","name":"k"});
    gateway.ok("POST", "reset", reset).await;
    assert_eq!(gateway.spent(Scope::Key("k".to_owned())), 0);
    assert_eq!(gateway.status(chosen, json!({})).await, 200);
    assert_eq!(gateway.spent(Scope::Key("k".to_owned())), 14);
    // The gateway as a whole and the reports keep what was spent.
    assert_eq!(gateway.spent(Scope::Everything), spent + 14);
    let usage = gateway.ok("GET", "usage?by=key", json!({})).await;
    assert_eq!(usage[0]["spent_micros"], spent + 14);
    let audit = gateway.ok("GET", "audit", json!({})).await;
    assert!(audit.to_string().contains("key.reset"), "{audit}");
    let (status, _) = gateway
        .admin("POST", "reset", json!({"kind":"key","name":"nobody"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_reset_reaches_the_limits_on_single_models() {
    let gateway = start(json!({}), many()).await;
    let limits = json!({"budget_micros":1_000_000,"per_model":{"main":{"budget_micros":3_000}}});
    let key = gateway.key("k", limits).await;
    while gateway.status(&key, json!({})).await == 200 {}
    let reset = json!({"kind":"key","name":"k"});
    gateway.ok("POST", "reset", reset).await;
    assert_eq!(gateway.status(&key, json!({})).await, 200);
}

#[tokio::test]
async fn a_key_can_look_itself_up() {
    let gateway = start(json!({}), many()).await;
    let team =
        json!({"limits":{"monthly_budget_micros":5_000},"per_member":{"requests_per_minute":9}});
    gateway.ok("PUT", "teams/web", team).await;
    let whole = json!({"limits":{"budget_micros":123_456}});
    gateway.ok("PUT", "limits", whole).await;
    gateway
        .ok("PUT", "users/ada", json!({"teams":{"web":"member"}}))
        .await;
    let settings = json!({"daily_budget_micros":2_000_000,"team":"web","user":"ada",
        "metadata":{"app":"x"},"tags":["shop"],"tokens_per_minute":900});
    let key = gateway.key("k", settings).await;
    let answer = gateway.send(&key, json!({}), &[]).await;
    assert_eq!(answer.headers()["x-ratelimit-limit-requests"], "9");
    assert_eq!(answer.headers()["x-ratelimit-remaining-requests"], "8");
    assert_eq!(answer.headers()["x-ratelimit-remaining-tokens"], "900");

    let (status, own) = gateway.get(&key, "v1/key").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (&own["name"], &own["spent_micros"]),
        (&json!("k"), &json!(14))
    );
    assert_eq!(own["remaining_micros"], 5_000 - 14);
    assert_eq!(own["budgets"].as_array().unwrap().len(), 2);
    // What the whole gateway may spend is nobody's business.
    assert!(!own.to_string().contains("123456"), "{own}");

    let (status, info) = gateway.get(&key, &format!("key/info?key={key}")).await;
    assert_eq!(status, StatusCode::OK);
    let info = &info["info"];
    assert_eq!(
        (&info["max_budget"], &info["budget_duration"]),
        (&json!(2.0), &json!("1d"))
    );
    assert_eq!(
        (&info["spend"], &info["team_id"]),
        (&json!(0.000014), &json!("web"))
    );
    assert_eq!(info["metadata"], json!({"app":"x","tags":["shop"]}));
    let (status, logs) = gateway.get(&key, "spend/logs?start_date=2026-01-01").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(logs[0]["key_alias"], "k");
    assert_eq!(logs[0]["spend"], json!(0.000014));
    let past = "spend/logs?start_date=2026-01-01&end_date=2026-01-02";
    assert_eq!(gateway.get(&key, past).await.1, json!([]));
    let bad = gateway.get(&key, "spend/logs?start_date=soon").await;
    assert_eq!(bad.0, StatusCode::BAD_REQUEST);
    let whole = gateway.get(&key, "global/spend").await;
    assert_eq!(whole.0, StatusCode::UNAUTHORIZED);
    let (_, whole) = gateway.get("admin-key", "global/spend").await;
    assert_eq!(whole["spend"], json!(0.000014));
    let (status, team) = gateway.get(&key, "team/info?team_id=web").await;
    assert_eq!((status, &team["team_id"]), (StatusCode::OK, &json!("web")));
    assert_eq!(team["team_info"]["spend"], json!(0.000014));
    for other in ["team/info?team_id=other", "user/info?user_id=someone"] {
        assert_eq!(gateway.get(&key, other).await.0, StatusCode::FORBIDDEN);
    }
    assert_eq!(
        gateway.get(&key, "key/info?key=app-key").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        gateway.get("nothing", "v1/key").await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn members_cannot_lift_the_limits_that_an_admin_set() {
    let gateway = start(json!({}), many()).await;
    let user = json!({"limits":{"budget_micros":1_000_000}});
    gateway.ok("PUT", "users/ada", user).await;
    let cookie = gateway.sign_in("ada").await;
    let settings = json!({"user":"ada","budget_micros":1_000,"tags":["x"],"blocked":true,
        "per_model":{"main":{"requests_per_minute":1}}});
    gateway.key("k", settings).await;
    for change in [
        json!({"blocked":false}),
        json!({"tags":[]}),
        json!({"per_model":{}}),
        json!({"temporary_budget":{"add_micros":5,"until_ms":4_000_000_000_000_i64}}),
    ] {
        let (status, body) = gateway
            .as_user(&cookie, "PATCH", "keys/k", change.clone())
            .await;
        assert!(status.is_client_error(), "{change}: {body}");
    }
    let chosen = json!({"name":"own","key":"sk-chosen-by-a-member-0123456789-abc",
        "settings":{"user":"ada","allowed_routes":["*"]}});
    let (status, _) = gateway.as_user(&cookie, "POST", "keys", chosen).await;
    assert!(status.is_client_error());
    for path in ["customers", "tags", "budgets"] {
        let (status, _) = gateway.as_user(&cookie, "GET", path, json!({})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn discounts_and_margins_change_what_requests_cost() {
    let adjustments = json!({"openai":{"discount_percent":50.0},"*":{"margin_percent":100.0}});
    let gateway = start(json!({"price_adjustments":adjustments}), many()).await;
    assert_eq!(gateway.status("app-key", json!({})).await, 200);
    assert_eq!(gateway.spent(Scope::Key("app".to_owned())), 7);
    assert_eq!(
        gateway.status("app-key", json!({"model":"other"})).await,
        200
    );
    assert_eq!(gateway.spent(Scope::Key("app".to_owned())), 7 + 28);
}

#[tokio::test]
async fn a_request_decides_about_the_cache() {
    let gateway = start(json!({}), many()).await;
    let hit = async |cache: Value| {
        let answer = gateway.send("app-key", json!({"cache":cache}), &[]).await;
        assert_eq!(answer.status(), StatusCode::OK);
        answer.headers().contains_key("x-relayorb-cache")
    };
    // This key has no cache, but a request may ask for one.
    assert!(!hit(json!({})).await);
    assert!(!hit(json!({"ttl":60})).await);
    assert!(hit(json!({"ttl":60})).await);
    assert!(hit(json!({"use-cache":true})).await);
    assert!(!hit(json!({})).await);
    assert!(!hit(json!({"ttl":60,"namespace":"n"})).await);
    assert!(hit(json!({"ttl":60,"namespace":"n"})).await);
    assert!(!hit(json!({"ttl":60,"no-cache":true})).await);
    assert!(!hit(json!({"ttl":60,"no-store":true,"namespace":"m"})).await);
    assert!(!hit(json!({"ttl":60,"namespace":"m"})).await);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(!hit(json!({"ttl":60,"s-maxage":1})).await);
    assert!(hit(json!({"ttl":60,"s-maxage":30})).await);
}

#[tokio::test]
async fn questions_that_mean_the_same_share_an_answer() {
    let extra = json!({"cache":{"semantic_route":"vectors"}});
    let app = json!({"requests_per_minute":9,"cache_ttl_seconds":60,"cache_similarity":0.9});
    let gateway = start(extra, app).await;
    let ask = async |key: &str, text: &str, stream: bool| {
        let more = json!({"messages":[{"role":"user","content":text}],"stream":stream});
        let answer = gateway.send(key, more, &[]).await;
        assert_eq!(answer.status(), StatusCode::OK, "{text}");
        let found = answer.headers().get("x-relayorb-cache");
        found.map(|found| found.to_str().unwrap().to_owned())
    };
    let similar = Some("similar".to_owned());
    assert_eq!(ask("app-key", "How tall is it?", false).await, None);
    assert_eq!(ask("app-key", "What is its height?", false).await, similar);
    let exact = ask("app-key", "How tall is it?", false).await;
    assert_eq!(exact.as_deref(), Some("hit"));
    assert_eq!(ask("app-key", "Who built it?", false).await, None);
    // Neither does another part of the same key's cache, or a client of another API.
    let apart = json!({"messages":[{"role":"user","content":"Is it that tall?"}],
        "cache":{"namespace":"n"}});
    let answer = gateway.send("app-key", apart, &[]).await;
    assert!(answer.headers().get("x-relayorb-cache").is_none());
    let body = json!({"model":"main","max_tokens":50,
        "messages":[{"role":"user","content":"What is its height?"}]});
    let url = format!("{}/v1/messages", gateway.url);
    let request = gateway.client.post(url).bearer_auth("app-key").json(&body);
    let answer = request.send().await.unwrap();
    assert!(answer.headers().get("x-relayorb-cache").is_none());
    // Another key never gets this one's answers.
    let settings = json!({"budget_micros":1_000_000,"cache_ttl_seconds":60,"cache_similarity":0.9});
    let other = gateway.key("k", settings).await;
    assert_eq!(ask(&other, "How tall is that?", false).await, None);
    // The question, the embedding and the answer count as one request, and all of it is paid.
    let spent = gateway.ledger.totals("app").unwrap().spent_micros;
    assert_eq!(spent, 4 * 14 + 5 * 8);
    for _ in 0..3 {
        assert_eq!(ask("app-key", "How tall is it?", false).await, exact);
    }
    let answer = gateway.send("app-key", json!({}), &[]).await;
    assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
}

/// Gateways that share a ledger answer from each other's cache.
#[tokio::test]
async fn gateways_share_answers_through_the_ledger() {
    let extra = json!({"cache":{"store":"ledger","semantic_route":"vectors"}});
    let gateway = start(extra, many()).await;
    let settings = json!({"budget_micros":1_000_000,"cache_ttl_seconds":60,"cache_similarity":0.9});
    let key = gateway.key("k", settings).await;
    second_gateway_answers(&gateway, &key).await;
}

async fn second_gateway_answers(gateway: &Harness, key: &str) {
    let ask = async |url: &str, text: &str| {
        let body = json!({"model":"main","messages":[{"role":"user","content":text}]});
        let request = gateway.client.post(format!("{url}/v1/chat/completions"));
        let answer = request.bearer_auth(key).json(&body).send().await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        let found = answer.headers().get("x-relayorb-cache");
        let found = found.map(|found| found.to_str().unwrap().to_owned());
        (found, answer.text().await.unwrap())
    };
    let (_, first) = ask(&gateway.url, "How tall is it?").await;
    let another = gateway.another();
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, another.router()).await });
    // The answer is shared after the client has it. Asking too early would fill the other
    // gateway's own memory.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let found = ask(&url, "How tall is it?").await;
    assert_eq!(found, (Some("hit".to_owned()), first.clone()));
    let similar = ask(&url, "What is its height?").await;
    assert_eq!(similar, (Some("similar".to_owned()), first));
    let answered = gateway.servers().into_iter().filter(|name| name == "good");
    assert_eq!(answered.count(), 1);
}

/// Needs a real Redis, whose address `RELAYORB_TEST_REDIS` holds.
#[tokio::test]
async fn gateways_share_answers_through_redis() {
    if std::env::var("RELAYORB_TEST_REDIS").is_err() {
        return;
    }
    let cache = json!({"store":"redis","redis_url_env":"RELAYORB_TEST_REDIS",
        "semantic_route":"vectors"});
    let gateway = start(json!({"cache":cache}), many()).await;
    // Another run of this test left its answers there.
    let name = format!("k{}", now_ms());
    let settings = json!({"budget_micros":1_000_000,"cache_ttl_seconds":60,"cache_similarity":0.9});
    let key = gateway.key(&name, settings).await;
    second_gateway_answers(&gateway, &key).await;
}

/// A service that knows two keys, and counts how often it's asked.
async fn vouching(asked: Arc<AtomicUsize>) -> String {
    let answer = async |State(asked): State<Arc<AtomicUsize>>, Json(body): Json<Value>| {
        asked.fetch_add(1, Ordering::SeqCst);
        match body["key"].as_str().unwrap() {
            "good" => Ok(Json(
                json!({"name":"shop","settings":{"budget_micros":7_000,
                "requests_per_minute":100_000,"allowed_routes":["main"]}}),
            )),
            "endless" => Ok(Json(json!({"name":"endless"}))),
            "past" => Ok(Json(
                json!({"name":"past","settings":{"budget_micros":7_000},"expires_ms":1}),
            )),
            "broken" => Err(StatusCode::INTERNAL_SERVER_ERROR),
            _ => Err(StatusCode::UNAUTHORIZED),
        }
    };
    let app = Router::new().route("/", post(answer)).with_state(asked);
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, app).await });
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn another_service_can_vouch_for_keys_and_their_budgets_hold() {
    let asked = Arc::new(AtomicUsize::new(0));
    let url = vouching(asked.clone()).await;
    let gateway = Arc::new(start(json!({"key_webhook":{"url":url}}), many()).await);
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..60 {
        let gateway = gateway.clone();
        tasks.spawn(async move { gateway.status("good", json!({})).await });
    }
    let mut most = 0;
    while let Some(status) = tasks.join_next().await {
        assert!([200, 402].contains(&status.unwrap()));
        let totals = gateway.ledger.totals("webhook:shop").unwrap();
        most = most.max(totals.spent_micros + totals.held_micros);
    }
    assert!(most > 0 && most <= 7_000, "{most}");
    assert_eq!(gateway.status("good", json!({"model":"other"})).await, 403);
    // Someone without any budget doesn't get to spend.
    assert_eq!(gateway.status("endless", json!({})).await, 402);
    assert_eq!(gateway.status("unknown", json!({})).await, 401);
    assert_eq!(gateway.status("past", json!({})).await, 401);
    let before = asked.load(Ordering::SeqCst);
    assert_eq!(gateway.status("unknown", json!({})).await, 401);
    assert_eq!(gateway.status("app-key", json!({})).await, 200);
    assert_eq!(asked.load(Ordering::SeqCst), before);
    // If the service is broken, nobody gets in.
    let broken = gateway.status("broken", json!({})).await;
    assert!((500..600).contains(&broken), "{broken}");
}

#[tokio::test]
async fn a_providers_token_is_a_key_with_the_limits_of_its_user_and_team() {
    let random = SystemRandom::new();
    let pair = |random: &SystemRandom| {
        let kind = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let made = EcdsaKeyPair::generate_pkcs8(kind, random).unwrap();
        EcdsaKeyPair::from_pkcs8(kind, made.as_ref(), random).unwrap()
    };
    let (ours, theirs) = (pair(&random), pair(&random));
    let point = ours.public_key().as_ref();
    let keys = json!({"keys":[{"kty":"EC","crv":"P-256","kid":"1","use":"sig",
        "x":URL_SAFE_NO_PAD.encode(&point[1..33]),"y":URL_SAFE_NO_PAD.encode(&point[33..])}]});
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", socket.local_addr().unwrap());
    let about = json!({"issuer":issuer,"jwks_uri":format!("{issuer}/keys")});
    let app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(async move || Json(about)),
        )
        .route("/keys", get(async move || Json(keys)));
    tokio::spawn(async move { axum::serve(socket, app).await });

    let jwt = json!({"issuer":issuer,"audience":"gateway","team_claim":"groups",
        "team_groups":{"Engineering":"web"},"create_users":true,
        "new_user_limits":{"budget_micros":20_000}});
    let gateway = start(json!({"jwt":jwt}), many()).await;
    let team = json!({"allowed_routes":["main"],"limits":{"budget_micros":6_000}});
    gateway.ok("PUT", "teams/web", team).await;
    let token = |change: Value, signer: &EcdsaKeyPair| {
        let mut claims = json!({"iss":issuer,"aud":"gateway","exp":4_000_000_000_u64,
            "email":"Ada@Example.com","email_verified":true,"groups":["Staff","Engineering"]});
        for (name, value) in change.as_object().unwrap() {
            claims[name] = value.clone();
        }
        let head = json!({"alg":"ES256","kid":"1"}).to_string();
        let part = |text: String| URL_SAFE_NO_PAD.encode(text);
        let signed = format!("{}.{}", part(head), part(claims.to_string()));
        let signature = signer.sign(&random, signed.as_bytes()).unwrap();
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
    };
    let good = token(json!({}), &ours);
    assert_eq!(gateway.status(&good, json!({})).await, 200);
    assert_eq!(gateway.status(&good, json!({"model":"other"})).await, 403);
    assert_eq!(gateway.spent(Scope::User("ada@example.com".to_owned())), 14);
    let users = gateway.ok("GET", "users", json!({})).await;
    assert_eq!(users[0]["name"], "ada@example.com");
    for wrong in [
        token(json!({}), &theirs),
        token(json!({"aud":"others"}), &ours),
        token(json!({"exp":1_000_000}), &ours),
        token(json!({"email_verified":false}), &ours),
    ] {
        assert_eq!(gateway.status(&wrong, json!({})).await, 401);
    }
    // The team's budget holds for tokens as well.
    while gateway.status(&good, json!({})).await == 200 {}
    let spent = gateway.spent(Scope::Team("web".to_owned()));
    assert!((14..=6_000).contains(&spent), "{spent}");
    // Whoever an admin removed doesn't come back.
    gateway
        .ok("DELETE", "users/ada@example.com", json!({}))
        .await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let later = token(json!({"exp":4_000_000_001_u64}), &ours);
    assert_eq!(gateway.status(&later, json!({})).await, 401);
}

fn vouched(name: &str, mut settings: Value) -> Caller {
    settings["allowed_routes"] = json!(["*"]);
    Caller {
        name: name.to_owned(),
        app: serde_json::from_value(settings).unwrap(),
        ..Caller::default()
    }
}

fn claim(alias: &str, reserve: i64, retry_of: Option<String>) -> Claim {
    let route: RouteSettings =
        serde_json::from_value(json!({"provider":"openai","model":"m"})).unwrap();
    Claim {
        retry_of,
        alias: alias.to_owned(),
        served: (&route).into(),
        reserve,
        record_shortfall: false,
        least: None,
    }
}

#[tokio::test]
async fn a_tag_that_is_there_twice_counts_once() {
    let gateway = start(json!({}), many()).await;
    let settings = json!({"budget_micros":1_000_000,"tags":["web","web"]});
    let key = gateway.key("k", settings).await;
    let headers = [("x-relayorb-tags", "web, web")];
    let answer = gateway.send(&key, json!({}), &headers).await;
    assert_eq!(answer.status(), 200);
    assert_eq!(gateway.spent(Scope::Tag("web".to_owned())), 14);
    // Rows of earlier versions can have it twice.
    gateway
        .ledger
        .write(|db| {
            db.execute(
                "INSERT INTO gateway_requests (id, started_ms, app, outcome, reserved_micros,
                    cost_micros, tags)
                 VALUES ('twice', ?1, 'k', 'pending', 0, NULL, '[\"web\",\"web\"]')",
                vec![now_ms().into()],
            )?;
            db.execute(
                "UPDATE gateway_requests SET outcome='settled', cost_micros=6 WHERE id='twice'",
                Vec::new(),
            )
        })
        .unwrap();
    assert_eq!(gateway.spent(Scope::Tag("web".to_owned())), 20);
}

/// Another service can give two of its keys one name, and change what it says at any time.
#[tokio::test(flavor = "multi_thread")]
async fn keys_with_one_name_each_keep_their_own_limits() {
    let gateway = start(json!({}), many()).await;
    let (small, large) = (
        vouched("webhook:shop", json!({"budget_micros":100})),
        vouched("webhook:shop", json!({"budget_micros":10_000})),
    );
    let asks = (0..200).map(|number| {
        let caller = [&small, &large][number % 2];
        gateway.ledger.admit(caller, claim("main", 60, None))
    });
    let answers = futures_util::future::join_all(asks).await;
    let accepted = |of: usize| {
        let mine = answers.iter().skip(of).step_by(2);
        mine.filter(|answer| matches!(answer, Ok(Admission::Accepted(_))))
            .count()
    };
    // They share what was spent, so the small one fits at most once, and only as the first.
    assert!(accepted(0) <= 1, "{}", accepted(0));
    assert_eq!(accepted(1), 100);
}

#[tokio::test]
async fn a_retry_on_a_fallback_isnt_another_request_there() {
    let gateway = start(json!({}), many()).await;
    let one = json!({"requests_per_minute":1});
    let caller = vouched(
        "webhook:shop",
        json!({"budget_micros":10_000,"per_model":{"other":one}}),
    );
    let admit = async |alias: &str, retry_of: Option<String>| {
        let answer = gateway.ledger.admit(&caller, claim(alias, 10, retry_of));
        match answer.await.unwrap() {
            Admission::Accepted(grant) => Some(grant.id),
            _ => None,
        }
    };
    let first = admit("main", None).await.unwrap();
    assert!(admit("other", Some(first.clone())).await.is_some());
    assert!(admit("other", Some(first)).await.is_some());
    // The next request is one too many.
    assert!(admit("other", None).await.is_none());
}

#[tokio::test]
async fn a_reset_forgets_the_alerts_about_what_was_spent() {
    let gateway = start(json!({}), many()).await;
    let ids = [
        "budget:tag:a%b:daily:1:5:80>ops",
        "budget:tag:axb:daily:1:5:80>ops",
        "budget:key:a%b:daily:1:5:80>ops",
        "budget:tag:a%b2:daily:1:5:80>ops",
    ];
    gateway
        .ledger
        .write(move |db| {
            for id in ids {
                db.execute(
                    "INSERT INTO gateway_alerts (id, claimed_ms, expires_ms) VALUES (?1, 1, 2)",
                    vec![id.into()],
                )?;
            }
            Ok(())
        })
        .unwrap();
    let limits = json!({"limits":{"budget_micros":1_000}});
    gateway.ok("PUT", "tags/a%25b", limits).await;
    let reset = json!({"kind":"tag","name":"a%b"});
    gateway.ok("POST", "reset", reset).await;
    let left = gateway
        .ledger
        .read(|db| {
            let rows = db.query("SELECT id FROM gateway_alerts", Vec::new())?;
            rows.iter().map(|row| row.get::<String>(0)).collect()
        })
        .unwrap();
    let left: std::collections::BTreeSet<String> = left;
    assert_eq!(left, ids[1..].iter().map(|id| (*id).to_owned()).collect());
}

#[tokio::test]
async fn a_list_that_a_limit_names_stays() {
    let gateway = start(json!({}), many()).await;
    let list = json!({"routes":["main"]});
    gateway.ok("PUT", "model-groups/fast", list).await;
    let limit = json!({"per_model":{"fast":{"requests_per_minute":5}}});
    gateway.ok("PUT", "teams/crew", limit).await;
    let (status, body) = gateway
        .admin("DELETE", "model-groups/fast", json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("team crew"), "{body}");
    let route = json!({"provider":"openai","model":"m","key_env":"PROVIDER",
        "base_url":gateway.provider("good"),"context_tokens":1_000,"max_output_tokens":100,
        "prices":{"input_micros_per_million":1,"output_micros_per_million":1}});
    let (status, body) = gateway.admin("PUT", "routes/fast", route).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("access list"), "{body}");
    gateway.ok("PUT", "teams/crew", json!({})).await;
    gateway.ok("DELETE", "model-groups/fast", json!({})).await;
}

#[tokio::test]
async fn scripts_for_other_proxies_manage_keys_teams_and_users() {
    let gateway = start(json!({}), many()).await;
    let post = async |path: &str, body: Value| {
        let request = gateway.client.post(format!("{}/{path}", gateway.url));
        let response = request.bearer_auth("admin-key").json(&body).send();
        let response = response.await.unwrap();
        let status = response.status();
        (status, response.json::<Value>().await.unwrap())
    };
    let ok = async |path: &str, body: Value| {
        let (status, answer) = post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        answer
    };
    let refused = async |path: &str, body: Value, says: &str| {
        let (status, answer) = post(path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {answer}");
        assert!(answer.to_string().contains(says), "{answer}");
    };
    // Only for the admin key, and the answer says so.
    let (status, answer) = gateway.get("app-key", "team/list").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(answer["error"]["code"], "admin_key_needed");

    let team = json!({"team_alias":"Web shop","models":["main"],"max_budget":5,
        "budget_duration":"30d","members_with_roles":[{"user_id":"Ada@Example.com","role":"admin"}]});
    let team = ok("team/new", team).await;
    assert_eq!(
        (&team["team_id"], &team["budget_duration"]),
        (&json!("Web-shop"), &json!("1mo"))
    );
    assert_eq!(team["members_with_roles"][0]["user_id"], "ada@example.com");
    refused("team/new", json!({"team_alias":"Web shop"}), "already").await;
    // A script can go on using an ID of its own.
    let other = json!({"team_alias":"Research","team_id":"t-42"});
    ok("team/new", other.clone()).await;
    refused("team/new", other, "already").await;
    let renamed = ok("team/update", json!({"team_id":"t-42","tpm_limit":900})).await;
    assert_eq!(renamed["team_id"], "Research");
    let theirs = ok("key/generate", json!({"team_id":"t-42","key_alias":"r"})).await;
    assert_eq!(theirs["team_id"], "Research");
    for path in [
        "team/info?team_id=t-42",
        "key/list?team_id=t-42&return_full_object=true",
    ] {
        let (status, found) = gateway.get("admin-key", path).await;
        assert_eq!(status, StatusCode::OK, "{found}");
        assert!(found.to_string().contains("Research"), "{found}");
    }
    let own = theirs["key"].as_str().unwrap();
    let (status, _) = gateway.get(own, "team/info?team_id=t-42").await;
    assert_eq!(status, StatusCode::OK);
    ok("team/delete", json!({"team_ids":["t-42"]})).await;
    // Another period than those here isn't changed quietly.
    for period in ["12h", "5m", "90d"] {
        let short = json!({"max_budget":1,"budget_duration":period});
        refused("key/generate", short, "a day, a week or a month").await;
    }
    ok("team/update", json!({"team_id":"Web shop","rpm_limit":50})).await;

    let made = json!({"key_alias":"bot","team_id":"Web-shop","max_budget":0.5,"budget_duration":"1d",
        "rpm_limit":100,"duration":"30d","metadata":{"tags":["nightly"]}});
    let made = ok("key/generate", made).await;
    let key = made["key"].as_str().unwrap().to_owned();
    let chat = json!({"model":"main","messages":[{"role":"user","content":"hi"}]});
    let request = gateway
        .client
        .post(format!("{}/v1/chat/completions", gateway.url));
    let answer = request.bearer_auth(&key).json(&chat).send().await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    // By the key, its digest or its name.
    for name in [&key, made["token"].as_str().unwrap(), "bot"] {
        let (_, found) = gateway
            .get("admin-key", &format!("key/info?key={name}"))
            .await;
        assert_eq!(found["info"]["max_budget"], 0.5, "{found}");
        assert!(found["info"]["spend"].as_f64().unwrap() > 0.0);
    }

    // What isn't named stays, and what can't be done here isn't dropped quietly.
    let changed = ok("key/update", json!({"key":key,"max_budget":2.0})).await;
    assert_eq!(changed["max_budget"], 2.0);
    assert_eq!(
        (&changed["budget_duration"], &changed["rpm_limit"]),
        (&json!("1d"), &json!(100))
    );
    refused(
        "key/update",
        json!({"key":key,"max_budget":9,"aliases":{"a":"b"}}),
        "aliases",
    )
    .await;
    refused("key/update", json!({"key":key,"max_budget":0}), "above 0").await;
    let (_, found) = gateway.get("admin-key", "key/info?key=bot").await;
    assert_eq!(found["info"]["max_budget"], 2.0);

    // Spending starts again, and only there.
    ok("key/update", json!({"key":key,"spend":0})).await;
    let (_, found) = gateway.get("admin-key", "key/info?key=bot").await;
    assert_eq!(found["info"]["spend"], 0.0);
    refused("key/update", json!({"key":key,"spend":3}), "back to 0").await;

    // One of several budgets changes, and the others stay.
    let two = json!({"daily_budget_micros":2_000_000,"monthly_budget_micros":9_000_000});
    gateway.ok("PATCH", "keys/bot", two).await;
    let larger = json!({"key":key,"max_budget":20,"budget_duration":"30d"});
    ok("key/update", larger).await;
    let keys = gateway.ledger.keys().unwrap();
    let bot = &keys.iter().find(|key| key.name == "bot").unwrap().settings;
    let budgets = (bot.daily_budget_micros, bot.monthly_budget_micros);
    assert_eq!(budgets, (Some(2_000_000), Some(20_000_000)));
    refused(
        "key/update",
        json!({"key":key,"max_budget":3}),
        "several budgets",
    )
    .await;

    // Requests of one key only, and no filter is dropped quietly.
    let (_, logs) = gateway
        .get("admin-key", &format!("spend/logs?api_key={key}"))
        .await;
    assert_eq!(logs.as_array().unwrap().len(), 1, "{logs}");
    let (_, logs) = gateway.get("admin-key", "spend/logs?api_key=other").await;
    assert_eq!(logs, json!([]));
    let (status, _) = gateway.get("admin-key", "spend/logs?colour=red").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    ok("key/block", json!({"key":key})).await;
    // What a client doesn't fill in changes nothing.
    ok("key/update", json!({"key":key,"blocked":null})).await;
    assert_eq!(
        gateway.get(&key, "v1/models").await.0,
        StatusCode::UNAUTHORIZED
    );
    ok("key/unblock", json!({"key":key})).await;
    assert_eq!(gateway.get(&key, "v1/models").await.0, StatusCode::OK);

    // Nobody is left behind by a request that fails.
    let taken = json!({"user_id":"bob","key_alias":"bot"});
    refused("user/new", taken, "bot").await;
    let user = ok("user/new", json!({"user_id":"bob","max_budget":1})).await;
    assert!(user["key"].is_string());
    ok(
        "team/member_add",
        json!({"team_id":"Web-shop","member":{"user_id":"bob","role":"user"}}),
    )
    .await;
    let (_, teams) = gateway.get("admin-key", "team/list?user_id=bob").await;
    assert_eq!(teams[0]["members_with_roles"].as_array().unwrap().len(), 2);
    ok(
        "team/member_delete",
        json!({"team_id":"Web-shop","user_id":"bob"}),
    )
    .await;
    let (_, bob) = gateway.get("admin-key", "user/info?user_id=bob").await;
    assert_eq!(bob["user_info"]["teams"], json!([]));
    assert_eq!(bob["keys"].as_array().unwrap().len(), 1);
    let (_, keys) = gateway
        .get("admin-key", "key/list?size=1&return_full_object=true")
        .await;
    assert_eq!(
        (&keys["total_count"], &keys["total_pages"]),
        (&json!(2), &json!(2))
    );
    let (_, usage) = gateway
        .get("admin-key", "admin/api/usage?by=route&name=main")
        .await;
    assert_eq!(usage[0]["requests"], 1);

    ok("key/delete", json!({"keys":[key]})).await;
    assert_eq!(
        gateway.get(&key, "v1/models").await.0,
        StatusCode::UNAUTHORIZED
    );
    ok("team/delete", json!({"team_ids":["Web-shop"]})).await;
    ok("user/delete", json!({"user_ids":["bob"]})).await;
    let (_, users) = gateway.get("admin-key", "user/list").await;
    assert_eq!(users["total"], 1);
}

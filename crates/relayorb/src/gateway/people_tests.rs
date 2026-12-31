use std::sync::{Arc, Mutex};

use axum::{
    extract::{Form, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use serde_json::{json, Value};

use super::{
    config::{self, Config},
    ledger::{Admission, Caller, Claim, Ledger, Scope},
    live,
    people::{Actor, User},
    routing_tests::Harness,
};

/// Two routes whose requests reserve about 2,300 micros and cost 14.
pub(super) async fn start(extra: Value) -> Harness {
    Harness::start_with(
        extra,
        json!({"requests_per_minute":1000}),
        &[
            ("main", "openai", "good", json!({})),
            ("other", "openai", "good", json!({})),
        ],
    )
    .await
}

impl Harness {
    pub(super) async fn chat_as(&self, key: &str, model: &str) -> (StatusCode, Value) {
        let response = self
            .client
            .post(format!("{}/v1/chat/completions", self.url))
            .bearer_auth(key)
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        (response.status(), response.json().await.unwrap())
    }

    pub(super) async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, body) = self.admin(method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        body
    }

    pub(super) async fn key(&self, name: &str, extra: Value) -> String {
        let mut settings = json!({"allowed_routes":["main","other"],"requests_per_minute":1000});
        for (field, value) in extra.as_object().unwrap() {
            settings[field] = value.clone();
        }
        let made = self
            .ok("POST", "keys", json!({"name":name,"settings":settings}))
            .await;
        made["key"].as_str().unwrap().to_owned()
    }

    /// Signs a user in with a link, and returns the cookie.
    pub(super) async fn sign_in(&self, user: &str) -> String {
        let path = self
            .ok("POST", &format!("users/{user}/link"), json!({}))
            .await;
        let link = path["path"].as_str().unwrap().split('=').nth(1).unwrap();
        let response = self.use_link(link).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(self.use_link(link).await.status(), StatusCode::UNAUTHORIZED);
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"));
        cookie.split(';').next().unwrap().to_owned()
    }

    async fn use_link(&self, link: &str) -> reqwest::Response {
        self.client
            .post(format!("{}/admin/api/session", self.url))
            .json(&json!({"link":link}))
            .send()
            .await
            .unwrap()
    }

    pub(super) async fn as_user(
        &self,
        cookie: &str,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = self
            .client
            .request(
                method.parse().unwrap(),
                format!("{}/admin/api/{path}", self.url),
            )
            .header("cookie", cookie)
            .header("x-relayorb-request", "1")
            .json(&body)
            .send()
            .await
            .unwrap();
        (response.status(), response.json().await.unwrap())
    }
}

#[tokio::test]
async fn an_admin_link_works_once_and_only_with_its_admin_key() {
    let gateway = start(json!({})).await;
    let ledger = &gateway.ledger;
    let link = ledger.admin_link().unwrap();
    assert!(ledger.is_admin_link(&link).unwrap());
    let response = gateway.use_link(&link).await;
    assert_eq!(response.status(), StatusCode::OK);
    // No cookie, which other servers on this machine would get too.
    assert!(!response.headers().contains_key("set-cookie"));
    let key: Value = response.json().await.unwrap();
    let key = key["key"].as_str().unwrap().to_owned();
    assert_eq!(
        gateway.use_link(&link).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let ask = |method: &str, path: &str, key: &str| {
        gateway
            .client
            .request(method.parse().unwrap(), format!("{}{path}", gateway.url))
            .bearer_auth(key)
            .header("x-relayorb-request", "1")
            .send()
    };
    let me = ask("GET", "/admin/api/me", &key).await.unwrap();
    let me: Value = me.json().await.unwrap();
    assert_eq!(
        (me["role"].as_str(), &me["operator"]),
        (Some("admin"), &json!(true))
    );
    // A link that wasn't used is no key, and a session is only for the dashboard.
    let unused = ledger.admin_link().unwrap();
    for (path, key) in [("/admin/api/me", &unused), ("/v1/models", &key)] {
        let refused = ask("GET", path, key).await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    // Another admin key ends it.
    let other = config::digest("another");
    assert!(!ledger
        .is_admin_session(&config::digest(&key), &other)
        .unwrap());
    ask("DELETE", "/admin/api/session", &key).await.unwrap();
    let after = ask("GET", "/admin/api/me", &key).await.unwrap();
    assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn connecting_a_provider_leaves_what_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&dir.path().join("test.db")).unwrap();
    let route = |more: Value| {
        let mut route = json!({"provider":"anthropic","model":"claude-*"});
        route
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        serde_json::from_value::<config::RouteSettings>(route).unwrap()
    };
    let file: Config =
        serde_json::from_value(json!({"admin_key_env":"RELAYORB_ADMIN_KEY","routes":{}})).unwrap();
    let actor = Actor::Operator("test");
    let own = route(json!({"max_output_tokens":1_000}));
    live::save(&ledger, &actor, &file, "claude-*", own).unwrap();
    let new = |names: &[&str]| {
        let names = names
            .iter()
            .map(|name| ((*name).to_owned(), route(json!({}))));
        names.collect()
    };
    live::connect(&ledger, &actor, &file, None, new(&["claude-*", "more-*"])).unwrap();
    let saved = ledger.read(live::Managed::read).unwrap().routes;
    assert_eq!(saved["claude-*"].max_output_tokens, Some(1_000));
    assert_eq!(saved.len(), 2);
}

#[tokio::test]
async fn a_request_must_fit_the_key_the_user_the_team_and_the_gateway() {
    let gateway = start(json!({})).await;
    let teams = json!({"limits":{"monthly_budget_micros":2_500}});
    gateway.ok("PUT", "teams/growth", teams).await;
    let user = json!({"limits":{"daily_budget_micros":10_000},"teams":{"growth":"member"}});
    gateway.ok("PUT", "users/ada@example.com", user).await;
    let owner = json!({"team":"growth","user":"ada@example.com"});
    let first = gateway.key("first", owner.clone()).await;
    let second = gateway.key("second", owner).await;

    // The keys have no budget of their own and share what the team has.
    let mut spent = 0;
    loop {
        let key = if spent % 28 == 0 { &first } else { &second };
        let (status, body) = gateway.chat_as(key, "main").await;
        if status == StatusCode::OK {
            spent += 14;
            continue;
        }
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("Team growth's remaining monthly budget"));
        break;
    }
    assert!((28..=2_500).contains(&spent), "{spent}");
    let teams = gateway.ok("GET", "teams", json!({})).await;
    assert_eq!(teams[0]["team"]["spent_micros"], spent);
    assert_eq!(teams[0]["members"][0]["name"], "ada@example.com");
    let users = gateway.ok("GET", "users", json!({})).await;
    assert_eq!(users[0]["spent_today_micros"], spent);

    // More for the team helps at once, until the whole gateway's limit stops it.
    let more = json!({"limits":{"monthly_budget_micros":1_000_000}});
    gateway.ok("PUT", "teams/growth", more).await;
    assert_eq!(gateway.chat_as(&first, "main").await.0, StatusCode::OK);
    let whole = json!({"limits":{"budget_micros":100}});
    gateway.ok("PUT", "limits", whole).await;
    let (status, body) = gateway.chat_as(&first, "main").await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("This gateway's remaining lifetime budget"));
}

#[tokio::test]
async fn teams_and_users_narrow_routes_and_take_their_keys_with_them() {
    let gateway = start(json!({})).await;
    let budget = json!({"budget_micros":1_000_000});
    for (path, body) in [
        (
            "teams/a",
            json!({"limits":budget,"allowed_routes":["main"]}),
        ),
        ("teams/b", json!({"limits":budget})),
        ("users/ada", json!({"teams":{"a":"member","b":"member"}})),
        ("users/bob", json!({"limits":budget})),
    ] {
        gateway.ok("PUT", path, body).await;
    }
    let narrow = gateway
        .key("narrow", json!({"team":"a","user":"ada"}))
        .await;
    assert_eq!(gateway.chat_as(&narrow, "main").await.0, StatusCode::OK);
    assert_eq!(
        gateway.chat_as(&narrow, "other").await.0,
        StatusCode::FORBIDDEN
    );
    let bob = gateway.key("bob", json!({"user":"bob"})).await;
    let wide = gateway.key("wide", json!({"team":"b","user":"ada"})).await;
    assert_eq!(gateway.chat_as(&wide, "other").await.0, StatusCode::OK);

    // Leaving a team ends the keys in it, and only those.
    gateway.ok("DELETE", "teams/a/members/ada", json!({})).await;
    assert_eq!(
        gateway.chat_as(&narrow, "main").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(gateway.chat_as(&wide, "main").await.0, StatusCode::OK);
    gateway
        .ok("PUT", "users/bob", json!({"limits":budget,"disabled":true}))
        .await;
    assert_eq!(
        gateway.chat_as(&bob, "main").await.0,
        StatusCode::UNAUTHORIZED
    );
    gateway.ok("DELETE", "teams/b", json!({})).await;
    assert_eq!(
        gateway.chat_as(&wide, "main").await.0,
        StatusCode::UNAUTHORIZED
    );

    let audit = gateway.ok("GET", "audit", json!({})).await;
    assert_eq!(audit[0]["action"], "team.remove");
    assert_eq!(audit[0]["detail"]["revoked_keys"], json!(["wide"]));
    assert_eq!(audit[0]["actor"], "admin key");
    assert!(!audit.to_string().contains(&wide));
}

#[tokio::test]
async fn members_manage_their_own_keys_within_what_they_were_given() {
    let gateway = start(json!({})).await;
    let budget = json!({"budget_micros":5_000});
    for (path, body) in [
        ("teams/a", json!({"limits":budget})),
        ("users/lead", json!({"teams":{"a":"lead"}})),
        ("users/ada", json!({"teams":{"a":"member"}})),
        ("users/eve", json!({})),
        ("users/viewer", json!({"role":"viewer"})),
        ("users/boss", json!({"role":"admin"})),
    ] {
        gateway.ok("PUT", path, body).await;
    }
    let key = |owner: Value| {
        let mut settings = json!({"allowed_routes":["main"],"requests_per_minute":5});
        for (field, value) in owner.as_object().unwrap() {
            settings[field] = value.clone();
        }
        settings
    };
    let new = |name: &str, owner: Value| json!({"name":name,"settings":key(owner)});
    let ada = gateway.sign_in("ada").await;
    let eve = gateway.sign_in("eve").await;
    let lead = gateway.sign_in("lead").await;
    let viewer = gateway.sign_in("viewer").await;
    let boss = gateway.sign_in("boss").await;

    let mine = new("ada-1", json!({"user":"ada","team":"a"}));
    assert_eq!(
        gateway.as_user(&ada, "POST", "keys", mine).await.0,
        StatusCode::CREATED
    );
    for (who, refused) in [
        // Money that nobody granted.
        (
            &eve,
            new("x", json!({"user":"eve","budget_micros":1_000_000})),
        ),
        (
            &ada,
            new("x", json!({"user":"ada","budget_micros":1_000_000})),
        ),
        // Somebody else's name, team, or nobody's.
        (&eve, new("x", json!({"user":"ada","team":"a"}))),
        (&eve, new("x", json!({"user":"eve","team":"a"}))),
        (&ada, new("x", json!({"team":"a"}))),
        (&eve, new("x", json!({"budget_micros":5}))),
        (
            &viewer,
            new("x", json!({"user":"viewer","budget_micros":5})),
        ),
    ] {
        let (status, body) = gateway.as_user(who, "POST", "keys", refused.clone()).await;
        assert!(status.is_client_error(), "{refused}: {body}");
    }
    // Another person's key looks like one that doesn't exist.
    for (method, path) in [
        ("DELETE", "keys/ada-1"),
        ("POST", "keys/ada-1/rotate"),
        ("PATCH", "keys/ada-1"),
    ] {
        let body = key(json!({"user":"eve","budget_micros":5}));
        let (status, body) = gateway.as_user(&eve, method, path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["message"], "no active key is named ada-1");
    }
    // Nor may someone hand their key to another budget.
    let moved = key(json!({"user":"ada","team":null,"budget_micros":1_000_000}));
    let (status, _) = gateway.as_user(&ada, "PATCH", "keys/ada-1", moved).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let seen = |body: &Value| body["apps"].as_array().unwrap().len();
    let (_, body) = gateway.as_user(&eve, "GET", "overview", json!({})).await;
    assert_eq!((seen(&body), &body["whole"]), (0, &Value::Null));
    let (_, body) = gateway.as_user(&lead, "GET", "overview", json!({})).await;
    assert_eq!(seen(&body), 1);
    let (_, body) = gateway.as_user(&viewer, "GET", "overview", json!({})).await;
    assert_eq!(seen(&body), 2);

    // A lead can't spend a member's own budget.
    let theirs = new("x", json!({"user":"ada","team":"a"}));
    let (status, _) = gateway.as_user(&lead, "POST", "keys", theirs).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let rotate = "keys/ada-1/rotate";
    let (status, _) = gateway.as_user(&lead, "POST", rotate, json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Changing one field leaves the others alone.
    let slower = json!({"requests_per_minute":4});
    let (status, _) = gateway.as_user(&lead, "PATCH", "keys/ada-1", slower).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = gateway.as_user(&lead, "GET", "overview", json!({})).await;
    assert_eq!(body["apps"][0]["team"], "a");
    assert_eq!(body["apps"][0]["requests_per_minute"], 4);

    // Requests and usage follow the same rule.
    let rotated = gateway
        .as_user(&ada, "POST", "keys/ada-1/rotate", json!({}))
        .await
        .1;
    let secret = rotated["key"].as_str().unwrap();
    assert_eq!(gateway.chat_as(secret, "main").await.0, StatusCode::OK);
    for (who, rows) in [(&ada, 1), (&lead, 1), (&viewer, 1), (&eve, 0)] {
        for path in ["requests", "usage?by=user"] {
            let (_, body) = gateway.as_user(who, "GET", path, json!({})).await;
            assert_eq!(body.as_array().unwrap().len(), rows, "{path}");
        }
    }

    // Leads manage members. Only admins manage the rest.
    let role = json!({"role":"member"});
    let add = "teams/a/members/eve";
    assert_eq!(
        gateway.as_user(&ada, "PUT", add, role.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        gateway.as_user(&lead, "PUT", add, role).await.0,
        StatusCode::OK
    );
    for (method, path, body) in [
        ("PUT", "teams/a", json!({})),
        ("PUT", "users/eve", json!({"role":"admin"})),
        ("PUT", "limits", json!({})),
        ("DELETE", "users/ada", json!({})),
        ("POST", "users/boss/link", json!({})),
        ("GET", "audit", json!({})),
    ] {
        for who in [&eve, &lead] {
            let (status, _) = gateway.as_user(who, method, path, body.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }
        if method != "GET" {
            let (status, _) = gateway.as_user(&viewer, method, path, body.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }

    // A form on another site can send the cookie, but not the header.
    let forged = gateway
        .client
        .delete(format!("{}/admin/api/keys/ada-1", gateway.url))
        .header("cookie", &boss)
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);

    // Turning access off ends sessions at once.
    gateway
        .ok("PUT", "users/ada", json!({"disabled":true}))
        .await;
    assert_eq!(
        gateway.as_user(&ada, "GET", "me", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
    let signed_out = gateway.as_user(&boss, "DELETE", "session", json!({})).await;
    assert_eq!(signed_out.0, StatusCode::OK);
    assert_eq!(
        gateway.as_user(&boss, "GET", "me", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn tokens_per_minute_and_parallel_requests_are_limited() {
    let gateway = start(json!({})).await;
    let limits = json!({"budget_micros":1_000_000,"tokens_per_minute":20});
    let key = gateway.key("tokens", limits).await;
    // Each answer uses 12 tokens, so the second one passes the limit.
    for _ in 0..2 {
        assert_eq!(gateway.chat_as(&key, "main").await.0, StatusCode::OK);
    }
    let (status, body) = gateway.chat_as(&key, "main").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body["error"]["message"],
        "This key has reached its tokens-per-minute limit of 20. It counts the last 60 seconds."
    );
}

#[tokio::test]
async fn a_key_stops_when_the_budget_or_the_person_behind_it_goes() {
    let gateway = start(json!({})).await;
    let budget = json!({"limits":{"budget_micros":1_000_000}});
    gateway.ok("PUT", "teams/a", budget.clone()).await;
    let key = gateway.key("shared", json!({"team":"a"})).await;
    assert_eq!(gateway.chat_as(&key, "main").await.0, StatusCode::OK);
    gateway.ok("PUT", "teams/a", json!({})).await;
    let (status, body) = gateway.chat_as(&key, "main").await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("has no budget"), "{message}");

    // A user keeps working, and can be turned off, after a route has left the config.
    gateway.ok("PUT", "users/bob", budget).await;
    let key = gateway.key("bob", json!({"user":"bob"})).await;
    let old = r#"{"limits":{"budget_micros":1000000},"allowed_routes":["gone","main"]}"#;
    let store = move |db: &mut super::db::Db| {
        let sql = "UPDATE gateway_groups SET settings=?1 WHERE name='bob'";
        db.execute(sql, super::db::args![old])
    };
    gateway.ledger.write(store).unwrap();
    let off = json!({"allowed_routes":["gone","main"],"disabled":true});
    gateway.ok("PUT", "users/bob", off).await;
    for path in ["messages/count_tokens", "chat/completions"] {
        let response = gateway
            .client
            .post(format!("{}/v1/{path}", gateway.url))
            .bearer_auth(&key)
            .json(&json!({"model":"main","messages":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

type Asked = Arc<Mutex<Vec<Value>>>;

/// A sign-in provider that says whatever the code asks for.
async fn identity_provider() -> (String, Asked) {
    provider_with("", json!({}), json!({})).await
}

/// The same, with a token endpoint of its own, claims it adds, and what it says about people when
/// asked. A null there makes it fail.
async fn provider_with(token: &str, defaults: Value, about_me: Value) -> (String, Asked) {
    let asked = Asked::default();
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", socket.local_addr().unwrap());
    let about = json!({"issuer":issuer,"authorization_endpoint":format!("{issuer}/authorize"),
        "token_endpoint":if token.is_empty() {format!("{issuer}/token")} else {token.to_owned()},"userinfo_endpoint":format!("{issuer}/me")});
    let own = issuer.clone();
    let quiet_about = defaults["quiet_about_verification"] == true;
    let app = Router::new()
        .route(
            "/me",
            get(move || async move {
                if about_me.is_null() {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                Ok(Json(about_me))
            }),
        )
        .route(
            "/.well-known/openid-configuration",
            get(move || async move { Json(about) }),
        )
        .route(
            "/token",
            post(
                move |State(asked): State<Asked>, Form(form): Form<Value>| async move {
                    let mut claims: Value =
                        serde_json::from_str(form["code"].as_str().unwrap()).unwrap();
                    for (field, value) in [
                        ("iss", json!(own)),
                        ("aud", json!("client")),
                        ("exp", json!(4_000_000_000_u64)),
                        ("email_verified", json!(true)),
                    ] {
                        if claims[field].is_null() && !(quiet_about && field == "email_verified") {
                            claims[field] = value;
                        }
                    }
                    asked.lock().unwrap().push(form);
                    let token = URL_SAFE_NO_PAD.encode(claims.to_string());
                    Json(json!({"id_token":format!("x.{token}.x"),"access_token":"t"}))
                },
            ),
        )
        .with_state(asked.clone());
    tokio::spawn(async move { axum::serve(socket, app).await });
    (issuer, asked)
}

/// Goes through a sign-in. Returns the session's cookie, or where a refusal leads.
async fn sign_in_at(gateway: &Harness, claims: Value, tamper: &str) -> Result<String, String> {
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let begun = browser
        .get(format!("{}/admin/login", gateway.url))
        .send()
        .await
        .unwrap();
    let sent = reqwest::Url::parse(begun.headers()["location"].to_str().unwrap()).unwrap();
    let sent: std::collections::BTreeMap<_, _> = sent.query_pairs().into_owned().collect();
    assert_eq!(sent["redirect_uri"], "http://localhost:1/admin/callback");
    assert_eq!(sent["code_challenge_method"], "S256");
    let cookie = begun.headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    let mut claims = claims;
    if claims["nonce"].is_null() {
        claims["nonce"] = json!(sent["nonce"]);
    }
    let state = if tamper == "state" {
        "x"
    } else {
        &sent["state"]
    };
    let cookie = if tamper == "cookie" {
        String::new()
    } else {
        cookie
    };
    let back = browser
        .get(format!("{}/admin/callback", gateway.url))
        .query(&[("code", claims.to_string().as_str()), ("state", state)])
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    let session = back
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .find(|cookie| cookie.starts_with("relayorb_session=rk-"))
        .map(str::to_owned);
    session.ok_or_else(|| back.headers()["location"].to_str().unwrap().to_owned())
}

#[tokio::test]
async fn people_sign_in_with_an_openid_provider() {
    std::env::set_var("SSO_TEST_SECRET", "secret");
    let (issuer, asked) = identity_provider().await;
    let gateway = start(json!({"sso":{"issuer":issuer,"client_id":"client",
        "client_secret_env":"SSO_TEST_SECRET","public_url":"http://localhost:1",
        "allowed_domains":["example.com"],"admins":["Boss@example.com"],
        "team_groups":{"g1":"a","g2":"b"},"new_user_limits":{"daily_budget_micros":5_000_000}}}))
    .await;
    for team in ["teams/a", "teams/b"] {
        gateway.ok("PUT", team, json!({})).await;
    }
    let sign_in = async |claims: Value, tamper: &str| sign_in_at(&gateway, claims, tamper).await;

    let ada = json!({"email":"Ada@Example.com","groups":["g1","elsewhere"]});
    let session = sign_in(ada.clone(), "").await.unwrap();
    let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
    assert_eq!(me["name"], "ada@example.com");
    assert_eq!(
        (&me["role"], &me["teams"]),
        (&json!("member"), &json!({"a":"member"}))
    );
    let form = asked.lock().unwrap()[0].clone();
    assert_eq!(form["code_verifier"].as_str().unwrap().len(), 67);

    // Groups at the provider decide about the teams they stand for on every sign-in.
    let moved = json!({"email":"ada@example.com","groups":["g2"]});
    let session = sign_in(moved, "").await.unwrap();
    let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
    assert_eq!(me["teams"], json!({"b":"member"}));
    let users = gateway.ok("GET", "users", json!({})).await;
    assert_eq!(users.as_array().unwrap().len(), 1);
    assert_eq!(users[0]["limits"]["daily_budget_micros"], 5_000_000);

    let boss = sign_in(json!({"email":"boss@example.com"}), "")
        .await
        .unwrap();
    let (status, _) = gateway.as_user(&boss, "GET", "audit", json!({})).await;
    assert_eq!(status, StatusCode::OK);

    for (claims, tamper) in [
        (json!({"email":"eve@evil.com"}), ""),
        (json!({"email":"eve@notexample.com"}), ""),
        (
            json!({"email":"ada@example.com","email_verified":false}),
            "",
        ),
        (json!({"email":"ada@example.com","aud":"another app"}), ""),
        (
            json!({"email":"ada@example.com","iss":"https://evil.com"}),
            "",
        ),
        (json!({"email":"ada@example.com","nonce":"old"}), ""),
        (json!({"email":"ada@example.com","exp":1}), ""),
        (ada.clone(), "state"),
        (ada, "cookie"),
    ] {
        let refused = sign_in(claims.clone(), tamper).await.unwrap_err();
        assert!(refused.starts_with("/admin#error="), "{claims}: {refused}");
    }
    // Providers leave the groups out for someone who is in none, or in too many to list.
    let many = json!({"email":"ada@example.com","_claim_names":{"groups":"src1"}});
    let session = sign_in(many, "").await.unwrap();
    let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
    assert_eq!(me["teams"], json!({"b":"member"}));
    let one = json!({"email":"ada@example.com","groups":"g1"});
    let session = sign_in(one, "").await.unwrap();
    let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
    assert_eq!(me["teams"], json!({"a":"member"}));
    let quiet = json!({"email":"ada@example.com"});
    let session = sign_in(quiet, "").await.unwrap();
    let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
    assert_eq!(me["teams"], json!({}));
    let unsure = json!({"email":"boss@example.com","email_verified":"unknown"});
    assert!(sign_in(unsure, "").await.is_err());
    // A mapped team that is gone locks nobody out.
    gateway.ok("DELETE", "teams/b", json!({})).await;
    let boss = json!({"email":"boss@example.com","groups":["g1","g2"]});
    assert!(sign_in(boss, "").await.is_ok());

    // Someone an admin added may sign in from any domain.
    gateway.ok("PUT", "users/eve@evil.com", json!({})).await;
    assert!(sign_in(json!({"email":"eve@evil.com"}), "").await.is_ok());

    // Whoever an admin removed stays out until an admin adds them again.
    gateway
        .ok("DELETE", "users/ada@example.com", json!({}))
        .await;
    let ada = json!({"email":"ada@example.com"});
    assert!(sign_in(ada.clone(), "").await.is_err());
    gateway.ok("PUT", "users/ada@example.com", json!({})).await;
    assert!(sign_in(ada, "").await.is_ok());

    // The next sign-in would undo this, so it says where the role comes from.
    let (status, body) = gateway
        .admin("PUT", "users/boss@example.com", json!({"role":"member"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("sso.admins"), "{body}");
}

fn sso(issuer: &str) -> Value {
    std::env::set_var("SSO_TEST_SECRET", "secret");
    json!({"sso":{"issuer":issuer,"client_id":"client","client_secret_env":"SSO_TEST_SECRET",
        "public_url":"http://localhost:1","allowed_domains":["example.com"]}})
}

#[tokio::test]
async fn a_verified_address_counts_only_for_itself() {
    let quiet = json!({"quiet_about_verification":true});
    let me = json!({"email":"mallory@example.com","email_verified":true});
    let (issuer, _) = provider_with("", quiet, me).await;
    let gateway = start(sso(&issuer)).await;
    let boss = json!({"email":"boss@example.com"});
    let refused = sign_in_at(&gateway, boss, "").await.unwrap_err();
    assert!(refused.contains("verified"), "{refused}");
    for claims in [json!({"email":"Mallory@example.com"}), json!({})] {
        assert!(sign_in_at(&gateway, claims, "").await.is_ok());
    }
}

#[tokio::test]
async fn sign_in_needs_https_and_an_answer_about_groups() {
    let (issuer, _) = provider_with("http://example.com/token", json!({}), json!({})).await;
    let gateway = start(sso(&issuer)).await;
    let begun = gateway
        .client
        .get(format!("{}/admin/api/sign-in", gateway.url))
        .send()
        .await
        .unwrap();
    assert!(begun.status().is_success());
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let begun = browser.get(format!("{}/admin/login", gateway.url)).send();
    let begun = begun.await.unwrap();
    let place = begun.headers()["location"].to_str().unwrap();
    assert!(place.starts_with("/admin#error="), "{place}");

    let (issuer, _) = provider_with("", json!({}), Value::Null).await;
    let mut settings = sso(&issuer);
    settings["sso"]["team_groups"] = json!({"g1":"a"});
    let gateway = start(settings).await;
    gateway.ok("PUT", "teams/a", json!({})).await;
    let ada = json!({"email":"ada@example.com"});
    let refused = sign_in_at(&gateway, ada, "").await.unwrap_err();
    assert!(refused.contains("groups"), "{refused}");
}

#[tokio::test]
async fn a_change_needs_the_access_that_its_sender_has_now() {
    let gateway = start(json!({})).await;
    gateway
        .ok(
            "PUT",
            "teams/a",
            json!({"limits":{"budget_micros":1_000_000}}),
        )
        .await;
    gateway
        .ok("PUT", "users/eve", json!({"role":"admin"}))
        .await;
    gateway
        .ok("PUT", "users/lee", json!({"teams":{"a":"lead"}}))
        .await;
    let key = gateway.key("k", json!({"team":"a"})).await;
    let actor = |name: &str| {
        let users = gateway.ledger.groups::<User>().unwrap();
        let user = users.into_iter().find(|user| user.name == name).unwrap();
        Actor::User(user.name, user.settings)
    };
    // Both were identified while they still had their roles.
    let (eve, lee) = (actor("eve"), actor("lee"));
    gateway.ok("PUT", "users/eve", json!({})).await;
    gateway.ok("DELETE", "teams/a/members/lee", json!({})).await;
    let config: Config = serde_json::from_value(json!({"routes":{},"admin_key_env":"X"})).unwrap();
    let back = |user: Option<User>| {
        let role = super::people::Role::Admin;
        Ok(User {
            role,
            ..user.unwrap_or_default()
        })
    };
    let refused = gateway
        .ledger
        .save_user(&eve, &config, "eve", back)
        .unwrap_err();
    assert!(
        refused.to_string().contains("access has changed"),
        "{refused}"
    );
    assert!(gateway.ledger.rotate_key(&lee, "k", None).is_err());
    assert!(gateway.ledger.revoke_key(&lee, "k").is_err());
    assert_eq!(gateway.chat_as(&key, "main").await.0, StatusCode::OK);

    // A form that was opened before someone else's change doesn't undo it.
    let was = json!({"limits":{}});
    gateway
        .ok("PUT", "users/lee", json!({"disabled":true}))
        .await;
    let late = json!({"limits":{"budget_micros":5},"was":was});
    let (status, _) = gateway.admin("PUT", "users/lee", late).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let fresh = json!({"disabled":true,"limits":{"budget_micros":5},"was":{"disabled":true}});
    gateway.ok("PUT", "users/lee", fresh).await;
}

#[tokio::test]
async fn a_members_own_budget_only_narrows_what_an_admin_gave() {
    let gateway = start(json!({})).await;
    let budget = json!({"limits":{"budget_micros":5_000_000}});
    gateway.ok("PUT", "teams/a", budget.clone()).await;
    gateway
        .ok("PUT", "users/ada", json!({"teams":{"a":"member"}}))
        .await;
    let ada = gateway.sign_in("ada").await;
    let settings = json!({"allowed_routes":["main"],"team":"a","user":"ada",
        "budget_micros":1_000_000_000_000_i64});
    let new = json!({"name":"own","settings":settings});
    let (status, made) = gateway.as_user(&ada, "POST", "keys", new).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let key = made["key"].as_str().unwrap();
    assert_eq!(gateway.chat_as(key, "main").await.0, StatusCode::OK);
    gateway.ok("PUT", "teams/a", json!({})).await;
    let (status, body) = gateway.chat_as(key, "main").await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    assert!(body.to_string().contains("not set by an admin"), "{body}");
    // Nor can she draw on what the whole gateway may spend.
    gateway.ok("PUT", "limits", budget.clone()).await;
    assert_eq!(
        gateway.chat_as(key, "main").await.0,
        StatusCode::PAYMENT_REQUIRED
    );
    gateway.ok("PUT", "limits", json!({})).await;
    // An admin's budget on the key itself is enough, also when it's the one she chose.
    let models = json!({"allowed_routes":["main","other"]});
    gateway.ok("PATCH", "keys/own", models.clone()).await;
    assert_eq!(
        gateway.chat_as(key, "main").await.0,
        StatusCode::PAYMENT_REQUIRED
    );
    let same = json!({"budget_micros":1_000_000_000_000_i64});
    gateway.ok("PATCH", "keys/own", same).await;
    assert_eq!(gateway.chat_as(key, "main").await.0, StatusCode::OK);
    // She can narrow it and keep it, and not raise it.
    gateway.ok("PUT", "teams/a", budget).await;
    let less = json!({"budget_micros":500_000,"daily_budget_micros":400_000});
    assert_eq!(
        gateway.as_user(&ada, "PATCH", "keys/own", less).await.0,
        StatusCode::OK
    );
    gateway.ok("PUT", "teams/a", json!({})).await;
    assert_eq!(gateway.chat_as(key, "main").await.0, StatusCode::OK);

    // For a ledger of v1.0.0, the audit log says what an admin gave.
    gateway
        .ok("PUT", "teams/a", json!({"limits":{"budget_micros":5}}))
        .await;
    let given = json!({"team":"a","user":"ada","budget_micros":50});
    gateway.key("given", given).await;
    let (status, _) = gateway.as_user(&ada, "PATCH", "keys/given", models).await;
    assert_eq!(status, StatusCode::OK);
    // Whoever was an admin then counts as one, and whoever became one later doesn't.
    gateway.ok("PUT", "users/bo", json!({"role":"admin"})).await;
    let bo = gateway.sign_in("bo").await;
    let made = json!({"name":"bos","settings":{"allowed_routes":["main"],"budget_micros":70}});
    let (status, _) = gateway.as_user(&bo, "POST", "keys", made).await;
    assert_eq!(status, StatusCode::CREATED);
    gateway.ok("PUT", "users/bo", json!({})).await;
    let promoted = json!({"role":"admin","teams":{"a":"member"}});
    gateway.ok("PUT", "users/ada", promoted).await;
    let granted = gateway.ledger.write(|db| {
        db.batch("UPDATE gateway_keys SET granted=NULL")?;
        super::keys::fill_grants(db)?;
        let sql = "SELECT granted FROM gateway_keys ORDER BY name";
        let rows = db.query(sql, Vec::new())?;
        rows.iter()
            .map(|row| row.get::<String>(0))
            .collect::<anyhow::Result<Vec<_>>>()
    });
    let granted = granted.unwrap();
    assert_eq!(granted[..2], ["[70,null,null,null]", "[50,null,null,null]"]);
    assert_eq!(granted[2], "null");
}

#[tokio::test]
async fn a_moved_key_is_paid_for_by_the_team_that_was_checked() {
    let gateway = start(json!({})).await;
    let budget = json!({"limits":{"budget_micros":1_000_000}});
    for team in ["teams/a", "teams/b"] {
        gateway.ok("PUT", team, budget.clone()).await;
    }
    let key = gateway.key("k", json!({"team":"a"})).await;
    let digest = super::config::digest(&key);
    let old = gateway.ledger.authenticate(&digest).unwrap().unwrap();
    gateway.ok("PATCH", "keys/k", json!({"team":"b"})).await;
    let route = serde_json::from_value(json!({"provider":"openai","model":"m"})).unwrap();
    let claim = |route: &super::config::RouteSettings| Claim {
        retry_of: None,
        alias: "main".to_owned(),
        served: route.into(),
        reserve: 700_000,
        record_shortfall: true,
        least: None,
    };
    let admitted = gateway.ledger.admit(&old, claim(&route)).await.unwrap();
    assert!(matches!(admitted, Admission::Accepted(_)));
    let scopes = || vec![Scope::Team("a".to_owned()), Scope::Team("b".to_owned())];
    let held = |totals: Vec<super::ledger::Totals>| (totals[0].held_micros, totals[1].held_micros);
    assert_eq!(
        held(gateway.ledger.all_totals(scopes()).unwrap()),
        (0, 700_000)
    );
    let refused = gateway.ledger.admit(&old, claim(&route)).await.unwrap();
    assert!(matches!(refused, Admission::OverBudget(..)));
}

#[tokio::test]
async fn money_held_for_someone_who_left_comes_back() {
    let gateway = start(json!({})).await;
    let key = gateway.key("k", json!({"budget_micros":1_000_000})).await;
    let digest = super::config::digest(&key);
    let caller = gateway.ledger.authenticate(&digest).unwrap().unwrap();
    let route: super::config::RouteSettings =
        serde_json::from_value(json!({"provider":"openai","model":"m"})).unwrap();
    for pause in [0, 0, 1, 3, 10] {
        let claim = Claim {
            retry_of: None,
            alias: "main".to_owned(),
            served: (&route).into(),
            reserve: 700_000,
            record_shortfall: true,
            least: None,
        };
        let mut asking = Box::pin(gateway.ledger.admit(&caller, claim));
        // It's asked once and then dropped, as when a client hangs up.
        let asked = futures_util::poll!(&mut asking);
        assert!(asked.is_pending());
        tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
        drop(asking);
        assert_eq!(gateway.ledger.totals("k").unwrap().held_micros, 0);
    }
}

#[tokio::test]
async fn an_odd_model_name_stops_nobody() {
    let gateway = start(json!({})).await;
    for name in ["\u{0}", "a\u{0}b\n", &"x".repeat(5_000)] {
        assert_eq!(gateway.chat(name).await.status(), StatusCode::FORBIDDEN);
    }
    // Even a value that does reach the database holds up only itself.
    let caller = Caller {
        name: "a\u{0}".to_owned(),
        app: super::config::App::default(),
        stored: false,
        tools: Default::default(),
        ..Caller::default()
    };
    gateway
        .ledger
        .reject(&caller, "route_denied", None)
        .unwrap();
    assert!(gateway.chat("main").await.status().is_success());
    assert_eq!(gateway.ledger.totals("app").unwrap().spent_micros, 14);
}

#[tokio::test]
async fn a_key_can_be_limited_after_its_route_left_the_config() {
    let gateway = start(json!({})).await;
    gateway.key("k", json!({"budget_micros":1_000_000})).await;
    let old = r#"{"allowed_routes":["main","gone"],"budget_micros":1000000}"#;
    let store = move |db: &mut super::db::Db| {
        let sql = "UPDATE gateway_keys SET settings=?1 WHERE name='k'";
        db.execute(sql, super::db::args![old])
    };
    gateway.ledger.write(store).unwrap();
    gateway
        .ok("PATCH", "keys/k", json!({"budget_micros":5}))
        .await;
    let more = json!({"allowed_routes":["main","gone","typo"]});
    let (status, body) = gateway.admin("PATCH", "keys/k", more).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("typo"), "{body}");
}

/// PostgreSQL's own settings and a backup in progress must not change what gateways do.
#[tokio::test]
async fn postgres_settings_and_backups_do_no_harm() {
    if std::env::var("RELAYORB_TEST_POSTGRES").is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = super::ledger::test_path(dir.path());
    let first = Ledger::open(&path).unwrap();
    first
        .write(|db| {
            db.batch(
                "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_transaction_isolation \
                 TO ''repeatable read'' ', current_database()); END $$",
            )
        })
        .unwrap();
    // Someone reads a table for a long time, as pg_dump does.
    let (reading, is_reading) = std::sync::mpsc::channel();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let place = path.clone();
    let backup = std::thread::spawn(move || {
        let mut db = super::db::Db::open(&place).unwrap();
        db.snapshot(|db| {
            db.query("SELECT 1 FROM gateway_requests, gateway_keys", Vec::new())?;
            reading.send(())?;
            let _ = stopped.recv();
            anyhow::Ok(())
        })
    });
    is_reading.recv().unwrap();
    let begun = std::time::Instant::now();
    let gateways: Vec<Ledger> = (0..3).map(|_| Ledger::open(&path).unwrap()).collect();
    assert!(begun.elapsed() < std::time::Duration::from_secs(5));
    stop.send(()).unwrap();
    backup.join().unwrap().unwrap();

    let caller = Caller {
        name: "app".to_owned(),
        app: serde_json::from_value(json!({"allowed_routes":["*"],"budget_micros":100})).unwrap(),
        stored: false,
        tools: Default::default(),
        ..Caller::default()
    };
    let route: super::config::RouteSettings =
        serde_json::from_value(json!({"provider":"openai","model":"m"})).unwrap();
    let asks = (0..90).map(|number| {
        let claim = Claim {
            retry_of: None,
            alias: "main".to_owned(),
            served: (&route).into(),
            reserve: 10,
            record_shortfall: false,
            least: None,
        };
        gateways[number % 3].admit(&caller, claim)
    });
    let answers = futures_util::future::join_all(asks).await;
    let accepted = answers
        .iter()
        .filter(|answer| matches!(answer, Ok(Admission::Accepted(_))))
        .count();
    assert_eq!(accepted, 10);
}

#[tokio::test]
async fn a_key_keeps_only_the_tools_that_someone_still_bounds() {
    use super::{
        config::App,
        people::{check_grant, Actor, User},
    };
    let gateway = start(json!({"mcp_servers":{"files":{"url":"http://127.0.0.1:1/mcp"}}})).await;
    let limits = json!({"budget_micros":1_000});
    let put = async |path: &str, tools: Value| {
        let body = json!({"limits":limits,"allowed_mcp":tools});
        gateway.ok("PUT", path, body).await;
    };
    put("teams/crew", json!(["*"])).await;
    let ann = json!({"limits":limits,"allowed_mcp":["*"],"teams":{"crew":"member"}});
    gateway.ok("PUT", "users/ann", ann.clone()).await;
    let settings = json!({"user":"ann","team":"crew","allowed_mcp":["files/read"]});
    gateway.key("k", settings).await;
    let list = || {
        let keys = gateway.ledger.read(super::keys::list).unwrap();
        keys.into_iter()
            .find(|key| key.name == "k")
            .unwrap()
            .settings
            .allowed_mcp
    };
    // The user has a list yet, and without its own the key could use all of that.
    put("teams/crew", Value::Null).await;
    assert_eq!(list(), Some(vec!["files/read".to_owned()]));
    let mut without = ann;
    without["allowed_mcp"] = Value::Null;
    gateway.ok("PUT", "users/ann", without.clone()).await;
    assert_eq!(list(), None);

    // A list that an admin gave stays with the team and user that it was for.
    let user: User = serde_json::from_value(without).unwrap();
    let ann = Actor::User("ann".into(), user);
    let app = |team: Value| -> App {
        let app = json!({"user":"ann","team":team,"allowed_routes":["*"],"allowed_mcp":["*"]});
        serde_json::from_value(app).unwrap()
    };
    let (given, moved) = (app(json!("crew")), app(Value::Null));
    let grant = |after: &App| {
        let (ann, before, after) = (ann.clone(), given.clone(), after.clone());
        gateway
            .ledger
            .write(move |db| check_grant(db, &ann, Some(&before), &after))
    };
    grant(&given).unwrap();
    let refused = grant(&moved).unwrap_err().to_string();
    assert!(refused.contains("one of your teams"), "{refused}");
}

#[tokio::test]
async fn groups_at_the_provider_give_roles() {
    let (issuer, _) = provider_with("", json!({}), json!({})).await;
    let mut settings = sso(&issuer);
    settings["sso"]["role_groups"] = json!({"platform":"admin","finance":"viewer"});
    let gateway = start(settings).await;
    let role = async |groups: Value| {
        let claims = json!({"email":"ada@example.com","email_verified":true,"groups":groups});
        sign_in_at(&gateway, claims, "").await.unwrap();
        let users = gateway.ledger.groups::<User>().unwrap();
        users[0].settings.role
    };
    use super::people::Role;
    assert_eq!(role(json!(["finance", "other"])).await, Role::Viewer);
    assert_eq!(role(json!(["finance", "platform"])).await, Role::Admin);
    assert_eq!(role(json!(["other"])).await, Role::Member);
}

#[tokio::test]
async fn nobody_leaves_the_budget_of_their_team() {
    let gateway = start(json!({})).await;
    let limits = json!({"budget_micros":1_000_000});
    for team in ["web", "ops"] {
        let team = format!("teams/{team}");
        gateway.ok("PUT", &team, json!({"limits":limits})).await;
    }
    let eve = |more: Value| {
        let mut eve = json!({"limits":limits,"teams":{"web":"member"}});
        eve.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        eve
    };
    gateway.ok("PUT", "users/eve", eve(json!({}))).await;
    let lead = json!({"teams":{"web":"lead"}});
    gateway.ok("PUT", "users/lee", lead).await;
    let eves = gateway.sign_in("eve").await;
    let lees = gateway.sign_in("lee").await;
    let make = |name: &str, team: Value| json!({"name":name,"settings":{"user":"eve","team":team,"allowed_routes":["*"]}});
    let ask = async |who: &str, method: &str, path: &str, body: Value| {
        gateway.as_user(who, method, path, body).await
    };

    let me = ask(&eves, "GET", "me", Value::Null).await.1;
    assert_eq!(me["needs_team"], true);
    let (status, body) = ask(&eves, "POST", "keys", make("own", Value::Null)).await;
    assert!(!status.is_success(), "{body}");
    assert!(body.to_string().contains("one of your teams"), "{body}");
    let (status, body) = ask(&eves, "POST", "keys", make("k", json!("web"))).await;
    assert!(status.is_success(), "{body}");
    let out = json!({"team":null});
    let (status, _) = ask(&eves, "PATCH", "keys/k", out.clone()).await;
    assert!(!status.is_success());

    // What the lead sets on the key holds, and can only get lower.
    let set = |micros: Value| json!({"budget_micros":micros});
    let (status, body) = ask(&lees, "PATCH", "keys/k", set(json!(1_000))).await;
    assert!(status.is_success(), "{body}");
    for more in [json!(5_000), Value::Null] {
        let (status, body) = ask(&eves, "PATCH", "keys/k", set(more)).await;
        assert!(!status.is_success(), "{body}");
        assert!(body.to_string().contains("lee set the limits"), "{body}");
    }
    for (who, micros) in [(&eves, 500), (&eves, 1_000), (&lees, 9_000), (&eves, 8_000)] {
        let (status, body) = ask(who, "PATCH", "keys/k", set(json!(micros))).await;
        assert!(status.is_success(), "{body}");
    }

    // The same goes for what an admin sets when they make the key for her.
    let mut given = make("given", json!("web"));
    given["settings"]["requests_per_minute"] = json!(10);
    gateway.ok("POST", "keys", given).await;
    let lift = json!({"requests_per_minute":null});
    let (status, body) = ask(&eves, "PATCH", "keys/given", lift.clone()).await;
    assert!(!status.is_success(), "{body}");
    // A lead isn't above the limits of a key of their own.
    let own = json!({"name":"lees","settings":{"user":"lee","team":"web","allowed_routes":["*"],
        "requests_per_minute":10}});
    gateway.ok("POST", "keys", own).await;
    let (status, body) = ask(&lees, "PATCH", "keys/lees", lift.clone()).await;
    assert!(!status.is_success(), "{body}");
    gateway.ok("PATCH", "keys/lees", lift).await;

    // Only an admin lets a key work without any budget.
    let free =
        |name: &str| json!({"name":name,"settings":{"allowed_routes":["*"],"no_budget":true}});
    let (status, body) = ask(&lees, "POST", "keys", free("no")).await;
    assert!(!status.is_success(), "{body}");
    let mut own = free("own2");
    own["settings"]["team"] = json!("web");
    own["settings"]["user"] = json!("lee");
    let (status, body) = ask(&lees, "POST", "keys", own).await;
    assert!(
        body.to_string().contains("without a budget"),
        "{status} {body}"
    );
    let made = gateway.ok("POST", "keys", free("free")).await;
    let (status, body) = gateway.chat_as(made["key"].as_str().unwrap(), "main").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // It can't be spent past a budget that an admin set beside it.
    let mut own = free("both");
    own["settings"]["user"] = json!("lee");
    own["settings"]["team"] = json!("web");
    own["settings"]["daily_budget_micros"] = json!(1);
    let both = gateway.ok("POST", "keys", own).await;
    let (status, _) = gateway.chat_as(both["key"].as_str().unwrap(), "main").await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    let bounded = json!({"no_budget":false});
    let (status, _) = gateway.admin("PATCH", "keys/free", bounded).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let may = eve(json!({"personal_keys":true}));
    gateway.ok("PUT", "users/eve", may).await;
    let (status, body) = ask(&eves, "PATCH", "keys/k", out).await;
    assert!(status.is_success(), "{body}");
}

/// An identity provider that speaks SAML.
struct SamlProvider {
    idp: samael::idp::IdentityProvider,
    metadata: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

const SAML_ISSUER: &str = "https://idp.example.com";

fn saml_identity() -> samael::idp::IdentityProvider {
    use samael::{crypto::KeySpec, idp::IdentityProvider, CertificateParams};
    let about = CertificateParams::new("idp.example.com", 30);
    let key = samael::PrivateKey::generate(KeySpec::EcP256).unwrap();
    IdentityProvider::with_self_signed(key, &about).unwrap()
}

impl SamlProvider {
    fn new() -> Self {
        let idp = saml_identity();
        let certificate = STANDARD.encode(idp.certificate().clone().into_der());
        let about = format!(
            r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" entityID="{SAML_ISSUER}">
            <md:IDPSSODescriptor protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol">
            <md:KeyDescriptor use="signing"><ds:KeyInfo xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
            <ds:X509Data><ds:X509Certificate>{certificate}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>
            <md:SingleSignOnService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-Redirect" Location="https://idp.example.com/sso"/>
            </md:IDPSSODescriptor></md:EntityDescriptor>"#
        );
        let dir = tempfile::tempdir().unwrap();
        let metadata = dir.path().join("idp.xml");
        std::fs::write(&metadata, about).unwrap();
        Self {
            idp,
            metadata,
            _dir: dir,
        }
    }

    fn settings(&self) -> Value {
        json!({"sso":{"name":"Okta","saml":{"metadata_file":self.metadata},
            "public_url":"http://localhost:1","allowed_domains":["example.com"],
            "team_groups":{"g1":"a"},"role_groups":{"bosses":"admin"}}})
    }
}

fn browser() -> reqwest::Client {
    let browser = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    browser.build().unwrap()
}

/// Starts a sign-in with SAML. Returns the browser's cookie and the ID of the request.
async fn begin_saml(gateway: &Harness) -> (String, String) {
    let begun = browser().get(format!("{}/admin/login", gateway.url)).send();
    let begun = begun.await.unwrap();
    let place = begun.headers()["location"].to_str().unwrap();
    assert!(
        place.starts_with("https://idp.example.com/sso?SAMLRequest="),
        "{place}"
    );
    let asked = samael::idp::UnverifiedAuthnRequest::from_redirect_url(place).unwrap();
    let asked = asked.unverified_request();
    let ours = "http://localhost:1/admin/saml";
    assert_eq!(asked.issuer.as_ref().unwrap().value.as_deref(), Some(ours));
    assert_eq!(asked.assertion_consumer_service_url.as_deref(), Some(ours));
    let cookie = begun.headers()["set-cookie"].to_str().unwrap();
    for part in ["HttpOnly", "Secure", "SameSite=None", "Path=/admin/saml"] {
        assert!(cookie.contains(part), "{cookie}");
    }
    let cookie = cookie.split(';').next().unwrap().to_owned();
    // The ID must not give the secret away.
    assert!(!asked.id.contains(cookie.split_once('=').unwrap().1));
    (cookie, asked.id.clone())
}

/// Brings an answer back. Returns the session's cookie, or where a refusal leads.
async fn bring_saml(gateway: &Harness, cookie: &str, answer: &str) -> Result<String, String> {
    let back = browser()
        .post(format!("{}/admin/saml", gateway.url))
        .form(&[
            ("SAMLResponse", STANDARD.encode(answer).as_str()),
            ("RelayState", ""),
        ])
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    let mut cookies = back.headers().get_all("set-cookie").iter();
    let session = cookies.find_map(|value| {
        let cookie = value.to_str().ok()?.split(';').next()?;
        (cookie.starts_with("relayorb_session=rk-")).then(|| cookie.to_owned())
    });
    session.ok_or_else(|| back.headers()["location"].to_str().unwrap().to_owned())
}

#[tokio::test]
async fn people_sign_in_with_saml() {
    use samael::idp::{AuthnResponseParams, ResponseAttribute, ResponseSigning};
    let provider = SamlProvider::new();
    let gateway = start(provider.settings()).await;
    gateway.ok("PUT", "teams/a", json!({})).await;
    let ours = "http://localhost:1/admin/saml";
    let answer = |id: &str, name: &str, attributes: &[ResponseAttribute], signing| {
        let mut params = AuthnResponseParams::new(SAML_ISSUER, ours, ours, name)
            .in_response_to(id)
            .signing(signing);
        params.attributes = attributes;
        params.name_id_format = "urn:oasis:names:tc:SAML:1.1:nameid-format:unspecified";
        provider.idp.sign_authn_response(&params).unwrap()
    };

    // The address and groups count under the names that providers give them.
    let microsoft = "http://schemas.microsoft.com/ws/2008/06/identity/claims/groups";
    let address = "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress";
    for (email, groups, signing) in [
        ("email", "groups", ResponseSigning::Response),
        (address, microsoft, ResponseSigning::Assertion),
    ] {
        let (cookie, id) = begin_saml(&gateway).await;
        let about = [
            ResponseAttribute::new(email, "Ada@Example.com"),
            ResponseAttribute::many(groups, &["g1", "elsewhere"]),
        ];
        let answer = answer(&id, "u-1", &about, signing);
        let session = bring_saml(&gateway, &cookie, &answer).await.unwrap();
        let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
        assert_eq!(me["name"], "ada@example.com");
        assert_eq!(me["role"], "member");
        assert_eq!(me["teams"], json!({"a":"member"}));
    }
    // Without groups, she is in none. The name can be the address.
    let (cookie, id) = begin_saml(&gateway).await;
    let plain = answer(&id, "ada@example.com", &[], ResponseSigning::Response);
    let session = bring_saml(&gateway, &cookie, &plain).await.unwrap();
    let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
    assert_eq!(me["teams"], json!({}));
    // Too many groups to list leave everything as it is.
    let (cookie, id) = begin_saml(&gateway).await;
    let boss = [ResponseAttribute::new("groups", "bosses")];
    let boss = answer(&id, "boss@example.com", &boss, ResponseSigning::Response);
    assert!(bring_saml(&gateway, &cookie, &boss).await.is_ok());
    let (cookie, id) = begin_saml(&gateway).await;
    let link = "http://schemas.microsoft.com/claims/groups.link";
    let link = [ResponseAttribute::new(link, "https://graph.windows.net/x")];
    let many = answer(&id, "boss@example.com", &link, ResponseSigning::Response);
    let session = bring_saml(&gateway, &cookie, &many).await.unwrap();
    let (_, me) = gateway.as_user(&session, "GET", "me", json!({})).await;
    assert_eq!(me["role"], "admin");

    // Someone from elsewhere, and someone without an address.
    for (name, why) in [("eve@evil.example", "no+access"), ("u-1", "email+address")] {
        let (cookie, id) = begin_saml(&gateway).await;
        let answer = answer(&id, name, &[], ResponseSigning::Response);
        let refused = bring_saml(&gateway, &cookie, &answer).await.unwrap_err();
        assert!(refused.contains(why), "{refused}");
    }

    // What a provider needs to know about the gateway.
    let about = gateway.client.get(format!("{}/admin/saml", gateway.url));
    let about = about.send().await.unwrap().text().await.unwrap();
    let about = samael::idp::SpMetadata::from_xml(&about).unwrap();
    assert_eq!(about.entity_id(), ours);
    assert_eq!(about.acs().unwrap().location, ours);
    // The other kind of sign-in is off.
    let other = browser().get(format!("{}/admin/callback?code=x&state=x", gateway.url));
    let other = other.send().await.unwrap();
    let other = other.headers()["location"].to_str().unwrap().to_owned();
    assert!(other.contains("OpenID"), "{other}");
}

#[tokio::test]
async fn saml_answers_count_only_as_the_provider_signed_them() {
    use samael::idp::{AuthnResponseParams, ResponseSigning};
    let provider = SamlProvider::new();
    let gateway = start(provider.settings()).await;
    let ours = "http://localhost:1/admin/saml";
    let params = |id: &'static str| {
        AuthnResponseParams::new(SAML_ISSUER, ours, ours, "ada@example.com").in_response_to(id)
    };
    let refused = async |cookie: &str, answer: &str, what: &str| {
        let place = bring_saml(&gateway, cookie, answer).await;
        let place = place.expect_err(what);
        assert!(place.starts_with("/admin#error="), "{what}: {place}");
        place
    };
    let (cookie, id) = begin_saml(&gateway).await;
    let id: &'static str = id.leak();
    let good = provider.idp.sign_authn_response(&params(id)).unwrap();

    // Another browser, or none that asked.
    let (other, _) = begin_saml(&gateway).await;
    refused(&other, &good, "another sign-in's cookie").await;
    let late = refused("", &good, "no cookie").await;
    assert!(late.contains("too+long"), "{late}");
    // Someone who saw the answer knows the ID, but not the secret behind it.
    let guess = format!("relayorb_saml={id}");
    refused(&guess, &good, "the ID as the secret").await;

    // Changed after it was signed.
    let changed = good.replace("ada@example.com", "bob@example.com");
    assert_ne!(changed, good);
    refused(&cookie, &changed, "another name").await;
    let start = good.find("<ds:Signature").unwrap();
    let end = good.rfind("</ds:Signature>").unwrap() + "</ds:Signature>".len();
    let bare = format!("{}{}", &good[..start], &good[end..]);
    refused(&cookie, &bare, "no signature").await;
    // The signed part moved aside, with a forged one in its place.
    let only = params(id).signing(ResponseSigning::Assertion);
    let only = provider.idp.sign_authn_response(&only).unwrap();
    let start = only.find("<saml2:Assertion").unwrap();
    let end = only.find("</saml2:Assertion>").unwrap() + "</saml2:Assertion>".len();
    let signed = &only[start..end];
    let forged = signed.replace("ada@example.com", "boss@example.com");
    for wrapped in [
        format!("{}{forged}{signed}{}", &only[..start], &only[end..]),
        format!("{}{signed}{forged}{}", &only[..start], &only[end..]),
    ] {
        refused(&cookie, &wrapped, "two assertions").await;
    }
    // A comment that splits the name.
    let split = good.replace("ada@example.com", "ada@example.com<!---->.evil.example");
    refused(&cookie, &split, "a comment").await;

    // Signed by someone else, or meant for someone else.
    let stranger = saml_identity().sign_authn_response(&params(id)).unwrap();
    refused(&cookie, &stranger, "another key").await;
    let mut elsewhere = params(id);
    elsewhere.audience = "https://other.example.com";
    let elsewhere = provider.idp.sign_authn_response(&elsewhere).unwrap();
    refused(&cookie, &elsewhere, "another audience").await;
    let mut elsewhere = params(id);
    elsewhere.acs_url = "https://other.example.com/saml";
    let elsewhere = provider.idp.sign_authn_response(&elsewhere).unwrap();
    refused(&cookie, &elsewhere, "another address").await;
    let hour_ago = samael::Timestamp::now() - samael::SignedDuration::from_hours(1);
    let old = provider
        .idp
        .sign_authn_response_at(&params(id), hour_ago)
        .unwrap();
    refused(&cookie, &old, "an old answer").await;
    refused(&cookie, "nonsense", "nonsense").await;

    // An answer that nobody asked for starts a sign-in from here.
    let unasked = AuthnResponseParams::new(SAML_ISSUER, ours, ours, "ada@example.com");
    let unasked = provider.idp.sign_authn_response(&unasked).unwrap();
    let place = bring_saml(&gateway, "", &unasked).await.unwrap_err();
    assert_eq!(place, "/admin/login");
    // Only once, so nobody goes around in circles.
    refused(&cookie, &unasked, "still not asked for").await;

    // The right browser with the right answer still gets in.
    assert!(bring_saml(&gateway, &cookie, &good).await.is_ok());
}

#[test]
fn saml_settings_are_complete_and_safe() {
    let check = |saml: Value, more: Value| {
        let mut sso = json!({"public_url":"https://ai.example.com","saml":saml});
        let more = more.as_object().unwrap().clone();
        sso.as_object_mut().unwrap().extend(more);
        let sso: super::sso::Sso = serde_json::from_value(sso).unwrap();
        sso.validate().map_err(|err| format!("{err:#}"))
    };
    let url = json!({"metadata_url":"https://idp.example.com/metadata"});
    assert_eq!(check(url.clone(), json!({})), Ok(()));
    for (saml, more, why) in [
        (json!({}), json!({}), "either"),
        (
            json!({"metadata_url":"https://a.b","metadata_file":"x"}),
            json!({}),
            "either",
        ),
        (
            json!({"metadata_url":"http://idp.example.com"}),
            json!({}),
            "https",
        ),
        (
            json!({"metadata_file":"x","key_file":"x"}),
            json!({}),
            "together",
        ),
        (url, json!({"client_id":"x"}), "saml alone"),
        (Value::Null, json!({"issuer":"https://a.b"}), "client_id"),
    ] {
        let refused = check(saml, more).unwrap_err();
        assert!(refused.contains(why), "{refused}");
    }
}

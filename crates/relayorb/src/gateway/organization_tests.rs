use axum::http::StatusCode;
use serde_json::{json, Value};

use super::{people_tests::start, routing_tests::Harness};

impl Harness {
    /// What the list says about an organization.
    async fn organization(&self, name: &str) -> Value {
        let all = self.ok("GET", "organizations", json!({})).await;
        let mut all = all.as_array().unwrap().iter();
        let found = all.find(|one| one["organization"]["name"] == name);
        found.cloned().unwrap()
    }

    /// Waits until the last answers are in the ledger.
    async fn spent_by(&self, name: &str) -> i64 {
        self.ledger
            .flush(std::time::Duration::from_secs(10))
            .unwrap();
        let one = self.organization(name).await;
        one["organization"]["spent_micros"].as_i64().unwrap()
    }
}

#[tokio::test]
async fn teams_share_what_their_organization_may_spend() {
    let gateway = start(json!({})).await;
    // Holds one request at a time, and a few that cost 14 each.
    let limits =
        json!({"limits":{"budget_micros":2_380},"per_model":{"other":{"requests_per_minute":1}}});
    gateway.ok("PUT", "organizations/acme", limits).await;
    for team in ["web", "ml"] {
        gateway
            .ok(
                "PUT",
                &format!("teams/{team}"),
                json!({"organization":"acme"}),
            )
            .await;
    }
    // The organization's budget is enough for a key without one.
    let web = gateway.key("web", json!({"team":"web"})).await;
    let ml = gateway.key("ml", json!({"team":"ml"})).await;
    let (status, body) = gateway.chat_as(&web, "main").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(gateway.spent_by("acme").await, 14);
    assert_eq!(gateway.chat_as(&ml, "other").await.0, StatusCode::OK);
    let (status, body) = gateway.chat_as(&web, "other").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    let mut served = 2;
    let refused = loop {
        gateway
            .ledger
            .flush(std::time::Duration::from_secs(10))
            .unwrap();
        let (status, body) = gateway.chat_as(&ml, "main").await;
        if status != StatusCode::OK {
            assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
            break body.to_string();
        }
        served += 1;
        assert!(served < 20);
    };
    assert!(refused.contains("acme"), "{refused}");
    // What the other teams spent isn't said.
    assert!(!refused.contains("is left"), "{refused}");
    assert_eq!(gateway.spent_by("acme").await, 14 * served);

    let usage = gateway
        .ok("GET", "usage?by=organization&split=team", json!({}))
        .await;
    let rows = usage.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{usage}");
    assert!(rows.iter().all(|row| row["name"] == "acme"));
    let sum: i64 = rows
        .iter()
        .map(|row| row["spent_micros"].as_i64().unwrap())
        .sum();
    assert_eq!(sum, 14 * served);
    let budgets = gateway.ok("GET", "budgets", json!({})).await;
    assert!(budgets.to_string().contains("\"organization\""));

    // A team that leaves takes nothing along, and what comes next isn't the organization's.
    let own = json!({"limits":{"budget_micros":1_000_000}});
    gateway.ok("PUT", "teams/ml", own).await;
    assert_eq!(gateway.chat_as(&ml, "main").await.0, StatusCode::OK);
    assert_eq!(gateway.spent_by("acme").await, 14 * served);

    let reset = json!({"kind":"organization","name":"acme"});
    gateway.ok("POST", "reset", reset).await;
    assert_eq!(gateway.spent_by("acme").await, 0);
    assert_eq!(gateway.chat_as(&web, "main").await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_organizations_budget_holds_when_many_ask_at_once() {
    let gateway = start(json!({})).await;
    let limits = json!({"limits":{"budget_micros":10_000}});
    gateway.ok("PUT", "organizations/acme", limits).await;
    let mut keys = Vec::new();
    for team in 0..5 {
        let settings = json!({"organization":"acme","limits":{"budget_micros":1_000_000}});
        gateway.ok("PUT", &format!("teams/t{team}"), settings).await;
        let name = format!("k{team}");
        keys.push(gateway.key(&name, json!({"team":format!("t{team}")})).await);
    }
    for _ in 0..4 {
        let all = (0..60).map(|place| gateway.chat_as(&keys[place % 5], "main"));
        for (status, body) in futures_util::future::join_all(all).await {
            assert!(
                [StatusCode::OK, StatusCode::PAYMENT_REQUIRED].contains(&status),
                "{body}"
            );
        }
    }
    let spent = gateway.spent_by("acme").await;
    assert!((14..=10_000).contains(&spent), "{spent}");
}

#[tokio::test]
async fn an_organization_bounds_what_its_teams_may_use() {
    let gateway = start(json!({})).await;
    let limits = json!({"allowed_routes":["main"],"limits":{"budget_micros":1_000_000}});
    gateway
        .ok("PUT", "organizations/acme", limits.clone())
        .await;
    let team = json!({"organization":"acme","allowed_routes":["main","other"]});
    gateway.ok("PUT", "teams/web", team.clone()).await;
    let key = gateway.key("web", json!({"team":"web"})).await;
    assert_eq!(gateway.chat_as(&key, "main").await.0, StatusCode::OK);
    let (status, _) = gateway.chat_as(&key, "other").await;
    assert!(status.is_client_error());

    let mut off = limits.clone();
    off["disabled"] = json!(true);
    gateway.ok("PUT", "organizations/acme", off).await;
    let (status, _) = gateway.chat_as(&key, "main").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    gateway.ok("PUT", "organizations/acme", limits).await;

    // Without it, its teams would have no limits.
    let (status, body) = gateway
        .admin("DELETE", "organizations/acme", json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("web"), "{body}");
    let (status, _) = gateway
        .admin("PUT", "teams/lost", json!({"organization":"nobody"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    gateway.ok("DELETE", "teams/web", json!({})).await;
    gateway.ok("DELETE", "organizations/acme", json!({})).await;
}

#[tokio::test]
async fn those_who_run_an_organization_manage_its_teams_and_no_others() {
    let gateway = start(json!({})).await;
    let budget = json!({"limits":{"budget_micros":1_000_000}});
    for name in ["acme", "rival"] {
        let place = format!("organizations/{name}");
        gateway.ok("PUT", &place, budget.clone()).await;
    }
    let of = |name: &str| json!({"organization":name});
    gateway.ok("PUT", "teams/theirs", of("rival")).await;
    gateway.ok("PUT", "teams/alone", json!({})).await;
    gateway
        .ok("PUT", "users/ada", json!({"organizations":["acme"]}))
        .await;
    gateway.ok("PUT", "users/bob", json!({})).await;
    gateway.ok("PUT", "users/gone", json!({})).await;
    gateway.ok("DELETE", "users/gone", json!({})).await;
    let ada = gateway.sign_in("ada").await;
    let ask = |method: &'static str, path: &'static str, body: Value| {
        let (gateway, ada) = (&gateway, &ada);
        async move { gateway.as_user(ada, method, path, body).await }
    };
    let ok = |(status, body): (StatusCode, Value)| assert!(status.is_success(), "{body}");
    let no = |(status, body): (StatusCode, Value)| assert!(status.is_client_error(), "{body}");

    let mut web = json!({"organization":"acme","limits":{"daily_budget_micros":5_000}});
    ok(ask("PUT", "teams/web", web.clone()).await);
    ok(ask("PUT", "teams/web/members/bob", json!({"role":"lead"})).await);
    // Someone new, but nobody whom an admin removed.
    ok(ask(
        "PUT",
        "teams/web/members/new@a.com",
        json!({"role":"member"}),
    )
    .await);
    no(ask("PUT", "teams/web/members/gone", json!({"role":"member"})).await);
    let settings = json!({"allowed_routes":["main"],"team":"web"});
    ok(ask("POST", "keys", json!({"name":"k","settings":settings})).await);

    // Not in other places, nor outside of all of them.
    no(ask("PUT", "teams/theirs", of("acme")).await);
    no(ask("PUT", "teams/theirs", of("rival")).await);
    no(ask("PUT", "teams/alone", of("acme")).await);
    no(ask("PUT", "teams/web", of("rival")).await);
    no(ask("PUT", "teams/web", json!({})).await);
    no(ask("PUT", "teams/new", json!({})).await);
    no(ask("DELETE", "teams/theirs", json!({})).await);
    no(ask("PUT", "teams/theirs/members/ada", json!({"role":"lead"})).await);
    no(ask("PUT", "organizations/acme", json!({})).await);
    no(ask("DELETE", "organizations/acme", json!({})).await);
    no(ask("PUT", "users/ada", json!({"role":"admin"})).await);
    no(ask("POST", "reset", json!({"kind":"team","name":"web"})).await);
    let settings = json!({"allowed_routes":["main"],"team":"theirs"});
    no(ask("POST", "keys", json!({"name":"no","settings":settings})).await);

    // She can't give what the organization doesn't have.
    web["allowed_mcp"] = json!(["*"]);
    no(ask("PUT", "teams/web", web.clone()).await);
    web["allowed_mcp"] = Value::Null;

    // She sees her own organization, its teams and their keys.
    let (status, log) = ask("GET", "audit", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let log = log.as_array().unwrap();
    let seen: std::collections::BTreeSet<_> = log
        .iter()
        .map(|row| {
            (
                row["action"].as_str().unwrap(),
                row["target"].as_str().unwrap(),
            )
        })
        .collect();
    for happened in [
        ("key.add", "k"),
        ("team.add", "web"),
        ("organization.add", "acme"),
    ] {
        assert!(seen.contains(&happened), "{seen:?}");
    }
    assert!(!seen
        .iter()
        .any(|(_, target)| ["rival", "theirs", "alone", "ada"].contains(target)));
    let (_, all) = ask("GET", "organizations", json!({})).await;
    assert_eq!(all.as_array().unwrap().len(), 1);
    assert_eq!(all[0]["teams"], json!(["web"]));
    assert_eq!(all[0]["admins"], json!(["ada"]));
    let (_, teams) = ask("GET", "teams", json!({})).await;
    assert_eq!(teams.as_array().unwrap().len(), 1, "{teams}");
    let (_, me) = ask("GET", "me", json!({})).await;
    assert_eq!(me["teams"], json!({"web":"lead"}));
    let (_, overview) = ask("GET", "overview", json!({})).await;
    assert_eq!(overview["apps"].as_array().unwrap().len(), 1);

    // Bob leads the team, which doesn't let him change it.
    let bob = gateway.sign_in("bob").await;
    no(gateway.as_user(&bob, "PUT", "teams/web", web.clone()).await);
    let (_, none) = gateway
        .as_user(&bob, "GET", "organizations", json!({}))
        .await;
    assert_eq!(none, json!([]));

    ok(ask("DELETE", "teams/web", json!({})).await);
    gateway.ok("PUT", "users/ada", json!({})).await;
    no(ask("PUT", "teams/web", web).await);
}

#[tokio::test]
async fn lists_of_an_organization_bound_those_of_its_teams() {
    let gateway =
        start(json!({"mcp_servers":{"files":{"command":"true"},"mail":{"command":"true"}}})).await;
    let list = |mcp: Value| json!({"limits":{"budget_micros":1_000_000},"allowed_mcp":mcp});
    gateway
        .ok("PUT", "organizations/acme", list(json!(["files"])))
        .await;
    gateway
        .ok("PUT", "users/ada", json!({"organizations":["acme"]}))
        .await;
    let ada = gateway.sign_in("ada").await;
    let team = json!({"organization":"acme","allowed_mcp":["files","mail"]});
    let (status, body) = gateway.as_user(&ada, "PUT", "teams/web", team).await;
    assert!(status.is_success(), "{body}");
    let key = gateway
        .key("web", json!({"team":"web","allowed_mcp":["*"]}))
        .await;
    let digest = super::config::digest(&key);
    let caller = gateway.ledger.authenticate(&digest).unwrap().unwrap();
    // Each list narrows the others.
    assert!(caller.tools.0.contains(&vec!["files".to_owned()]));

    // The team's list relied on this one.
    let (status, body) = gateway
        .admin("PUT", "organizations/acme", list(Value::Null))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let bare = json!({"organization":"acme"});
    gateway.ok("PUT", "teams/web", bare).await;
    gateway
        .ok("PUT", "organizations/acme", list(Value::Null))
        .await;
    // So did the key's.
    let caller = gateway.ledger.authenticate(&digest).unwrap().unwrap();
    assert_eq!(caller.app.allowed_mcp, None);
}

#[tokio::test]
async fn nobody_gets_around_what_an_admin_decided() {
    let gateway = start(json!({
        "mcp_servers":{"files":{"command":"true"},"mail":{"command":"true"}},
        "guardrails":{"pii":{"type":"personal_data","optional":true}}
    }))
    .await;
    let acme = json!({"limits":{"requests_per_minute":100},"allowed_mcp":["files"]});
    gateway.ok("PUT", "organizations/acme", acme.clone()).await;
    gateway.ok("PUT", "organizations/rival", json!({})).await;
    let ada = json!({"organizations":["acme"]});
    gateway.ok("PUT", "users/ada", ada).await;
    let of = |name: &str| json!({"organization":name});
    gateway.ok("PUT", "teams/legal", of("rival")).await;
    gateway.ok("DELETE", "teams/legal", json!({})).await;
    let mut web = of("acme");
    web["guardrails"] = json!(["pii"]);
    web["limits"] = json!({"daily_budget_micros":1_000_000});
    gateway.ok("PUT", "teams/web", web.clone()).await;
    let ada = gateway.sign_in("ada").await;
    let put = |path: &'static str, body: Value| {
        let (gateway, ada) = (&gateway, &ada);
        async move { gateway.as_user(ada, "PUT", path, body).await.0 }
    };

    // The name of someone else's old team, which would show what it did.
    assert_eq!(
        put("teams/legal", of("acme")).await,
        StatusCode::BAD_REQUEST
    );
    // Money that no admin gave.
    let mut rich = web.clone();
    rich["limits"] = json!({"daily_budget_micros":2_000_000});
    assert_eq!(
        put("teams/web", rich.clone()).await,
        StatusCode::BAD_REQUEST
    );
    rich["limits"] = json!({"monthly_budget_micros":1});
    assert_eq!(
        put("teams/web", rich.clone()).await,
        StatusCode::BAD_REQUEST
    );
    let mut new = of("acme");
    new["limits"] = json!({"budget_micros":1});
    assert_eq!(put("teams/new", new.clone()).await, StatusCode::BAD_REQUEST);
    web["limits"] = json!({"daily_budget_micros":500_000});
    assert_eq!(put("teams/web", web.clone()).await, StatusCode::OK);
    let mut paid = acme.clone();
    paid["limits"] = json!({"budget_micros":5_000_000});
    gateway.ok("PUT", "organizations/acme", paid).await;
    assert_eq!(put("teams/new", new).await, StatusCode::OK);
    // A guardrail doesn't go away with the team.
    let (status, _) = gateway
        .as_user(&ada, "DELETE", "teams/web", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(put("teams/web", of("acme")).await, StatusCode::BAD_REQUEST);
    web["allowed_mcp"] = json!(["*"]);
    assert_eq!(put("teams/web", web.clone()).await, StatusCode::OK);

    // Outside of the organization, her list would give everything.
    web["organization"] = json!("rival");
    let (status, body) = gateway.admin("PUT", "teams/web", web.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    web["allowed_mcp"] = json!(["mail"]);
    gateway.ok("PUT", "teams/web", web).await;
}

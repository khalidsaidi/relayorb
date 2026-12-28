use axum::http::StatusCode;
use serde_json::{json, Value};

use super::*;
use crate::gateway::routing_tests::Harness;

const TOKEN: &str = "a token for tests that is long enough";

async fn start(scim: Value) -> Harness {
    // Each test that needs it sets the same value.
    std::env::set_var("SCIM_TEST_TOKEN", TOKEN.replace(' ', "-"));
    let mut settings = json!({"key_env":"SCIM_TEST_TOKEN",
        "new_user_limits":{"daily_budget_micros":5_000_000}});
    for (name, value) in scim.as_object().unwrap() {
        settings[name] = value.clone();
    }
    Harness::start_with(
        json!({"scim":settings}),
        json!({"requests_per_minute":1000}),
        &[
            ("main", "openai", "good", json!({})),
            ("other", "openai", "good", json!({})),
        ],
    )
    .await
}

impl Harness {
    async fn scim(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let method = method.parse().unwrap();
        let mut call = self
            .client
            .request(method, format!("{}/scim/v2/{path}", self.url))
            .bearer_auth(TOKEN.replace(' ', "-"));
        if !body.is_null() {
            call = call.json(&body);
        }
        let answer = call.send().await.unwrap();
        let status = answer.status();
        let text = answer.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn synced(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, body) = self.scim(method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        body
    }

    async fn provision(&self, address: &str) -> String {
        let user = json!({"userName":address,"active":true});
        let user = self.synced("POST", "Users", user).await;
        user["id"].as_str().unwrap().to_owned()
    }

    fn user(&self, name: &str) -> Option<User> {
        let users = self.ledger.groups::<User>().unwrap();
        let mut users = users.into_iter();
        Some(users.find(|user| user.name == name)?.settings)
    }

    fn teams(&self, name: &str) -> Vec<String> {
        self.user(name).unwrap().teams.into_keys().collect()
    }

    async fn status_of(&self, key: &str) -> u16 {
        let call = self.client.get(format!("{}/v1/models", self.url));
        call.bearer_auth(key)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
}

fn patch(operations: Value) -> Value {
    json!({"schemas":["urn:ietf:params:scim:api:messages:2.0:PatchOp"],"Operations":operations})
}

#[tokio::test]
async fn a_directory_adds_people_and_turns_them_off() {
    let gateway = start(json!({})).await;
    let none = gateway
        .synced(
            "GET",
            "Users?filter=userName%20eq%20%22x%22&startIndex=1&count=100",
            Value::Null,
        )
        .await;
    assert_eq!(
        (&none["totalResults"], &none["Resources"]),
        (&json!(0), &json!([]))
    );
    let ada = json!({"userName":"Ada@Example.com","externalId":"00u1","active":true,"password":"p",
        "name":{"givenName":"Ada"},"phoneNumbers":[{"value":"1"}]});
    let (status, made) = gateway.scim("POST", "Users", ada.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(made["userName"], "Ada@Example.com");
    assert!(made.get("password").is_none() && made.get("phoneNumbers").is_none());
    let id = made["id"].as_str().unwrap();
    let (status, taken) = gateway.scim("POST", "Users", ada).await;
    assert_eq!(
        (status.as_u16(), &taken["scimType"]),
        (409, &json!("uniqueness"))
    );
    let found = gateway
        .synced(
            "GET",
            "Users?filter=userName%20eq%20%22ada%40example.com%22",
            Value::Null,
        )
        .await;
    assert_eq!(found["Resources"][0]["id"], id);

    let user = gateway.user("ada@example.com").unwrap();
    assert_eq!(user.limits.daily_budget_micros, Some(5_000_000));
    let key = gateway.key("k", json!({"user":"ada@example.com"})).await;
    assert_eq!(gateway.status_of(&key).await, 200);
    let place = format!("Users/{id}");
    let off = patch(json!([{"op":"Replace","path":"active","value":"False"}]));
    assert_eq!(
        gateway.synced("PATCH", &place, off.clone()).await["active"],
        false
    );
    assert_eq!(gateway.status_of(&key).await, 401);
    // Other changes don't let them in again, also without the field.
    let put = json!({"userName":"ada@example.com","externalId":"00u1"});
    assert_eq!(gateway.synced("PUT", &place, put).await["active"], false);
    assert_eq!(gateway.status_of(&key).await, 401);
    let on = patch(json!([{"op":"replace","value":{"active":true}}]));
    gateway.synced("PATCH", &place, on.clone()).await;
    assert_eq!(gateway.status_of(&key).await, 200);

    // Taking the field out doesn't, either.
    for value in [
        json!({"op":"remove","path":"active"}),
        json!({"op":"replace","path":"active","value":null}),
    ] {
        gateway.synced("PATCH", &place, off.clone()).await;
        gateway.synced("PATCH", &place, patch(json!([value]))).await;
        assert_eq!(gateway.status_of(&key).await, 401);
        gateway.synced("PATCH", &place, on.clone()).await;
    }

    // An admin who lets them in after that has decided, so the next block is theirs too.
    gateway.synced("PATCH", &place, off.clone()).await;
    for disabled in [false, true] {
        let choice = json!({"disabled":disabled});
        gateway.ok("PUT", "users/ada@example.com", choice).await;
    }
    gateway.synced("PATCH", &place, on.clone()).await;
    assert_eq!(gateway.status_of(&key).await, 401);

    // An admin's own block stays, whatever the directory does.
    let blocked = json!({"disabled":true});
    gateway.ok("PUT", "users/ada@example.com", blocked).await;
    for change in [&on, &off, &on] {
        gateway.synced("PATCH", &place, change.clone()).await;
        assert_eq!(gateway.status_of(&key).await, 401);
    }

    let (status, _) = gateway.scim("DELETE", &place, Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(gateway.user("ada@example.com").is_none());
    assert_eq!(
        gateway.scim("GET", &place, Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
    let audit = gateway.ok("GET", "audit", Value::Null).await;
    assert!(audit.to_string().contains("\"user sync\""), "{audit}");
}

#[tokio::test]
async fn groups_name_leads_and_admins_of_organizations() {
    let gateway = start(
        json!({"team_groups":{"Lab":"lab"},"lead_groups":{"Lab leads":"lab"},
        "organization_groups":{"Science heads":"science"}}),
    )
    .await;
    gateway.ok("PUT", "organizations/science", json!({})).await;
    gateway
        .ok("PUT", "teams/lab", json!({"organization":"science"}))
        .await;
    let ada = gateway.provision("ada@a.com").await;
    let group = |name: &str| json!({"displayName":name,"members":[{"value":ada}]});
    let place = |group: &Value| format!("Groups/{}", group["id"].as_str().unwrap());
    let leads = gateway.synced("POST", "Groups", group("Lab leads")).await;
    let user = || gateway.user("ada@a.com").unwrap();
    // Whoever leads a team is in it, even without the team's own group.
    assert_eq!(user().teams["lab"], TeamRole::Lead);
    gateway.synced("POST", "Groups", group("Lab")).await;
    assert_eq!(user().teams["lab"], TeamRole::Lead);
    let heads = gateway
        .synced("POST", "Groups", group("Science heads"))
        .await;
    assert!(user().organizations.contains("science"));
    assert!(!gateway.ledger.has_group::<Team>("Lab-leads").unwrap());
    // What a changed config no longer gives is taken away.
    let restart = |scim: Value| {
        let config =
            json!({"routes":{"main":{"provider":"openai","model":"gpt-6-luna"}},"scim":scim});
        let config: Config = serde_json::from_value(config).unwrap();
        catch_up(&gateway.ledger, &Arc::new(config)).unwrap();
    };
    restart(json!({"key_env":"SCIM_TEST_TOKEN","team_groups":{"Lab":"lab"},"create_teams":false}));
    assert_eq!(user().teams["lab"], TeamRole::Member);
    assert!(user().organizations.is_empty());
    restart(
        json!({"key_env":"SCIM_TEST_TOKEN","team_groups":{"Lab":"lab"},
        "lead_groups":{"Lab leads":"lab"},"organization_groups":{"Science heads":"science"}}),
    );
    assert_eq!(user().teams["lab"], TeamRole::Lead);
    assert!(user().organizations.contains("science"));

    // A team that an admin removed doesn't come back without its limits.
    gateway
        .ok(
            "PUT",
            "teams/old",
            json!({"limits":{"daily_budget_micros":5}}),
        )
        .await;
    gateway.ok("DELETE", "teams/old", Value::Null).await;
    gateway.synced("POST", "Groups", group("old")).await;
    assert!(!gateway.ledger.has_group::<Team>("old").unwrap());
    assert!(gateway.ledger.has_group::<Team>("old-2").unwrap());

    // Without the groups, both end.
    for group in [&leads, &heads] {
        gateway.synced("DELETE", &place(group), Value::Null).await;
    }
    assert_eq!(user().teams["lab"], TeamRole::Member);
    assert!(user().organizations.is_empty());
}

#[tokio::test]
async fn groups_become_teams_and_roles() {
    let gateway =
        start(json!({"team_groups":{"g-research":"research"},"role_groups":{"Bosses":"admin"}}))
            .await;
    gateway
        .ok(
            "PUT",
            "teams/research",
            json!({"limits":{"daily_budget_micros":1_000_000}}),
        )
        .await;
    let (ada, bob) = (
        gateway.provision("ada@a.com").await,
        gateway.provision("bob@a.com").await,
    );
    let group = |name: &str, external: &str, members: Value| json!({"displayName":name,"externalId":external,"members":members});
    let both = json!([{"value":ada},{"value":bob}]);
    let research = gateway
        .synced("POST", "Groups", group("R", "g-research", both))
        .await;
    assert_eq!(research["members"].as_array().unwrap().len(), 2);
    let sales = group("Sales & Co", "g2", json!([{"value":ada}]));
    let sales = gateway.synced("POST", "Groups", sales).await;
    let bosses = gateway
        .synced("POST", "Groups", group("Bosses", "g3", json!([])))
        .await;
    assert_eq!(gateway.teams("ada@a.com"), ["Sales---Co", "research"]);
    assert_eq!(gateway.teams("bob@a.com"), ["research"]);
    assert!(gateway.ledger.has_group::<Team>("Sales---Co").unwrap());
    assert!(!gateway.ledger.has_group::<Team>("Bosses").unwrap());
    let shown = gateway
        .synced("GET", &format!("Users/{ada}"), Value::Null)
        .await;
    assert_eq!(shown["groups"].as_array().unwrap().len(), 2);

    let place = |group: &Value| format!("Groups/{}", group["id"].as_str().unwrap());
    let promote = patch(json!([{"op":"Add","path":"members","value":[{"$ref":null,"value":bob}]}]));
    gateway.synced("PATCH", &place(&bosses), promote).await;
    assert_eq!(gateway.user("bob@a.com").unwrap().role, Role::Admin);

    // Leaving a team stops the keys in it, and only those.
    let of_team = gateway
        .key("t", json!({"team":"research","user":"ada@a.com"}))
        .await;
    let own = gateway.key("o", json!({"user":"ada@a.com"})).await;
    let leave = patch(json!([{"op":"remove","path":format!("members[value eq \"{ada}\"]")}]));
    gateway.synced("PATCH", &place(&research), leave).await;
    assert_eq!(gateway.teams("ada@a.com"), ["Sales---Co"]);
    assert_eq!(gateway.status_of(&of_team).await, 401);
    assert_eq!(gateway.status_of(&own).await, 200);

    // A new name changes nothing here, and a PUT without members leaves them alone.
    let renamed = json!({"displayName":"Selling","externalId":"g2"});
    let renamed = gateway.synced("PUT", &place(&sales), renamed).await;
    assert_eq!(renamed["members"][0]["value"], json!(ada));
    assert_eq!(gateway.teams("ada@a.com"), ["Sales---Co"]);
    let brief = "Groups?excludedAttributes=members&filter=displayName%20eq%20%22selling%22";
    let brief = gateway.synced("GET", brief, Value::Null).await;
    assert_eq!(brief["totalResults"], 1);
    assert!(brief["Resources"][0].get("members").is_none());
    let unknown = patch(json!([{"op":"add","path":"members","value":[{"value":"nobody"}]}]));
    let (status, _) = gateway.scim("PATCH", &place(&sales), unknown).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Without the group, the team stays, and an admin decides who is in it.
    gateway.synced("DELETE", &place(&sales), Value::Null).await;
    assert!(gateway.teams("ada@a.com").is_empty());
    gateway
        .ok(
            "PUT",
            "teams/Sales---Co/members/ada@a.com",
            json!({"role":"member"}),
        )
        .await;
    let rename = patch(json!([{"op":"replace","path":"displayName","value":"Ada"}]));
    gateway
        .synced("PATCH", &format!("Users/{ada}"), rename)
        .await;
    assert_eq!(gateway.teams("ada@a.com"), ["Sales---Co"]);

    // An admin's own choice isn't the directory's to undo.
    gateway.ok("PUT", "teams/extra", json!({})).await;
    gateway
        .ok(
            "PUT",
            "teams/extra/members/bob@a.com",
            json!({"role":"lead"}),
        )
        .await;

    // The config decides anew at each start.
    let config = json!({"routes":{"main":{"provider":"openai","model":"gpt-6-luna"}},
        "scim":{"key_env":"SCIM_TEST_TOKEN","team_groups":{"R":"Sales---Co"},"role_groups":{"Bosses":"admin"}}});
    let config: Config = serde_json::from_value(config).unwrap();
    let config = Arc::new(config);
    for _ in 0..2 {
        catch_up(&gateway.ledger, &config).unwrap();
        assert_eq!(gateway.teams("bob@a.com"), ["Sales---Co", "extra"]);
        assert_eq!(gateway.teams("ada@a.com"), ["Sales---Co"]);
    }
    // Without an entry, the group has a team of its own.
    let config = json!({"routes":{"main":{"provider":"openai","model":"gpt-6-luna"}},
        "scim":{"key_env":"SCIM_TEST_TOKEN"}});
    let config: Config = serde_json::from_value(config).unwrap();
    catch_up(&gateway.ledger, &Arc::new(config)).unwrap();
    assert_eq!(gateway.teams("bob@a.com"), ["Bosses", "R", "extra"]);
}

#[tokio::test]
async fn an_address_can_change_and_go_to_someone_else() {
    let gateway = start(json!({})).await;
    let first = gateway.provision("sam@a.com").await;
    let key = gateway.key("k", json!({"user":"sam@a.com"})).await;
    let new = patch(json!([{"op":"Replace","path":"userName","value":"sam.b@a.com"}]));
    gateway
        .synced("PATCH", &format!("Users/{first}"), new)
        .await;
    assert_eq!(gateway.status_of(&key).await, 200);
    let who = |address: &'static str| gateway.ledger.read(move |db| who(db, address));
    assert_eq!(who("sam.b@a.com").unwrap(), ("sam@a.com".to_owned(), true));
    // Nobody gets the first one's budget and keys with the address.
    assert!(who("sam@a.com").is_err());
    // The next name can't be one that somebody has.
    gateway.ok("PUT", "users/sam+2@a.com", json!({})).await;
    gateway.provision("sam@a.com").await;
    assert_eq!(who("sam@a.com").unwrap(), ("sam+3@a.com".to_owned(), true));
    assert_eq!(who("eve@a.com").unwrap(), ("eve@a.com".to_owned(), false));

    // Whoever was deleted doesn't come back with an address of their own.
    let place = format!("Users/{first}");
    gateway.synced("DELETE", &place, Value::Null).await;
    assert_eq!(who("sam.b@a.com").unwrap().0, "sam@a.com");
    let config = json!({"routes":{"main":{"provider":"openai","model":"gpt-6-luna"}}});
    let config: Config = serde_json::from_value(config).unwrap();
    let add = gateway
        .ledger
        .add_from_token(&config, "sam@a.com", Limits::default());
    assert!(add.unwrap_err().to_string().contains("removed"));
    // An admin can let them in again, and then no directory manages them.
    gateway.ok("PUT", "users/sam@a.com", json!({})).await;
    assert_eq!(who("sam.b@a.com").unwrap(), ("sam@a.com".to_owned(), false));
    assert_eq!(who("sam@a.com").unwrap().0, "sam+3@a.com");
    gateway.ok("DELETE", "users/sam@a.com", json!({})).await;
    // Unless the directory adds them again, as who they were.
    gateway.provision("sam.b@a.com").await;
    assert!(gateway.user("sam@a.com").is_some());
}

#[tokio::test]
async fn only_the_token_opens_it() {
    let gateway = start(json!({})).await;
    let place = format!("{}/scim/v2/Users", gateway.url);
    for key in ["", "app-key", "admin-key-for-tests-0123456789abcdef"] {
        let answer = gateway
            .client
            .get(&place)
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
    }
    for path in ["ServiceProviderConfig", "ResourceTypes", "Schemas"] {
        gateway.synced("GET", path, Value::Null).await;
    }
    let (status, wrong) = gateway
        .scim("GET", "Users?filter=userName", Value::Null)
        .await;
    assert_eq!(
        (status.as_u16(), &wrong["scimType"]),
        (400, &json!("invalidFilter"))
    );
    let odd = json!({"userName":"no spaces please"});
    assert_eq!(
        gateway.scim("POST", "Users", odd).await.0,
        StatusCode::BAD_REQUEST
    );
    assert!(gateway.user("no spaces please").is_none());
}

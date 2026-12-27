//! REST APIs as servers, tokens that people enter, and tools without MCP.

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::tests::{link_in, start, Setup};

pub const API: &str = r##"
openapi: 3.1.0
info: {title: Pets, version: "1.0", description: Pets for tests.}
paths:
  /pets/{id}:
    get:
      operationId: getPet
      summary: Look up a pet
      parameters:
        - {name: id, in: path, required: true, schema: {type: integer}}
        - {name: tag, in: query, schema: {type: array, items: {type: string}}}
      responses: {200: {description: ok}}
  /pets:
    post:
      operationId: addPet
      requestBody: {content: {application/json: {schema: {type: object, properties: {name: {type: string}}}}}}
      responses: {200: {description: ok}}
  /photo: {get: {operationId: photo, responses: {200: {description: ok}}}}
  /mine: {get: {operationId: mine, responses: {200: {description: ok}}}}
"##;

/// A gateway with the test API as the server `pets`.
async fn with_api(more: Value) -> Setup {
    let setup = start(json!({}), json!({})).await;
    let address = setup.world.lock().unwrap().address.clone();
    let mut server =
        json!({"url":format!("{address}/api"),"openapi":format!("{address}/api/openapi.yaml")});
    for (name, value) in more.as_object().unwrap() {
        server[name] = value.clone();
    }
    setup.gateway.ok("PUT", "mcp/pets", server).await;
    setup
}

async fn call(setup: &Setup, tool: &str, arguments: Value) -> Value {
    let params = json!({"name":tool,"arguments":arguments});
    let sent = setup.send("app-key", "/mcp", "tools/call", params).await;
    sent.1["result"].clone()
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{result}"))
}

#[tokio::test]
async fn a_rest_api_works_like_any_server() {
    let setup = with_api(json!({"blocked_tools":["mine"],"call_price_micros":3})).await;
    assert_eq!(
        setup.tools("app-key").await,
        ["pets-getPet", "pets-addPet", "pets-photo"]
    );
    let result = call(&setup, "pets-getPet", json!({"id":7,"tag":["a","b"]})).await;
    assert_eq!(result["isError"], false);
    assert!(
        text(&result).contains("GET /api/pets/7?tag=a&tag=b"),
        "{result}"
    );
    let result = call(&setup, "pets-addPet", json!({"body":{"name":"Rex"}})).await;
    assert!(text(&result).contains(r#"{\"name\":\"Rex\"}"#), "{result}");

    // The model reads what went wrong.
    let result = call(&setup, "pets-getPet", json!({"id":404})).await;
    assert_eq!(result["isError"], true);
    assert_eq!(text(&result), "HTTP 404 Not Found\nno such pet");
    let result = call(&setup, "pets-getPet", json!({})).await;
    assert_eq!(text(&result), "The argument id is missing.");
    let result = call(&setup, "pets-photo", json!({})).await;
    assert_eq!(result["content"][0]["mimeType"], "image/png");
    assert_eq!(result["content"][0]["data"], "AQL/");

    // Each call counts toward the budget, and blocked tools don't run.
    assert!(call(&setup, "pets-mine", json!({})).await.is_null());
    let rows = setup.gateway.ledger.report(None, 10).unwrap();
    let spent: i64 = rows.iter().filter_map(|row| row.cost_micros).sum();
    assert_eq!(spent, 5 * 3);
}

#[tokio::test]
async fn people_enter_tokens_of_their_own() {
    let token = json!({"user_token":{"header":"X-Api-Key","prefix":"",
        "help":"https://pets.example.com/tokens"}});
    let setup = with_api(token).await;
    let gateway = &setup.gateway;
    for user in ["ann", "bob"] {
        gateway.ok("PUT", &format!("users/{user}"), json!({})).await;
    }
    let key = |user: &str| json!({"allowed_mcp":["*"],"user":user,"budget_micros":100});
    let ann = gateway.key("ann-1", key("ann")).await;
    let bob = gateway.key("bob-1", key("bob")).await;
    setup
        .world
        .lock()
        .unwrap()
        .access
        .insert("good & \"new\"".into());

    // The file says what there is, so only calls need a token.
    assert_eq!(setup.tools(&ann).await.len(), 4);
    let link = link_in(&setup.call(&ann, "pets-mine").await);
    let browser = reqwest::Client::new();
    let page = browser
        .get(&link)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for part in [
        "type=\"password\"",
        "href=\"https://pets.example.com/tokens\"",
        "<b>ann</b>",
    ] {
        assert!(page.contains(part), "{part}: {page}");
    }
    for bad in ["", "  ", "a\nb"] {
        let sent = browser
            .post(&link)
            .form(&[("token", bad)])
            .send()
            .await
            .unwrap();
        assert_eq!(sent.status(), StatusCode::BAD_REQUEST);
    }
    let sent = browser.post(&link).form(&[("token", " good & \"new\" ")]);
    assert_eq!(sent.send().await.unwrap().status(), StatusCode::OK);
    assert!(setup
        .call(&ann, "pets-mine")
        .await
        .contains("GET /api/mine"));
    assert!(setup
        .call(&bob, "pets-mine")
        .await
        .contains("open this link"));

    // It's sealed, and it doesn't follow the server to another address.
    let sealed: Vec<Vec<u8>> = gateway
        .ledger
        .read(|db| {
            let rows = db.query(
                "SELECT sealed FROM gateway_mcp_accounts",
                Default::default(),
            )?;
            rows.iter().map(|row| row.get(0)).collect()
        })
        .unwrap();
    assert_eq!(sealed.len(), 1);
    assert!(!sealed[0].windows(4).any(|part| part == b"good"));
    let address = setup.world.lock().unwrap().address.clone();
    let moved = json!({"url":format!("{}/api", address.replace("127.0.0.1", "localhost")),
        "openapi":format!("{address}/api/openapi.yaml"),
        "user_token":{"header":"X-Api-Key","prefix":""}});
    gateway.ok("PUT", "mcp/pets", moved).await;
    let before = setup.world.lock().unwrap().seen.len();
    assert!(setup
        .call(&ann, "pets-mine")
        .await
        .contains("open this link"));
    assert_eq!(setup.world.lock().unwrap().seen.len(), before);
}

#[tokio::test]
async fn an_mcp_server_refuses_wrong_tokens_at_once() {
    let setup = start(json!({"account":{"user_token":{}}}), json!({})).await;
    setup.world.lock().unwrap().access.insert("right".into());
    assert_eq!(setup.tools("app-key").await, ["account-sign_in"]);
    let link = link_in(&setup.call("app-key", "account-sign_in").await);
    let browser = reqwest::Client::new();
    let sent = browser.post(&link).form(&[("token", "wrong")]);
    let sent = sent.send().await.unwrap();
    assert_eq!(sent.status(), StatusCode::BAD_REQUEST);
    assert!(sent.text().await.unwrap().contains("accept this token"));
    let sent = browser.post(&link).form(&[("token", "right")]);
    assert_eq!(sent.send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(setup.tools("app-key").await.len(), 4);
    assert_eq!(
        setup.call("app-key", "account-read").await,
        "account did read"
    );
    // One that doesn't work leaves the one that does alone.
    let sent = browser.post(&link).form(&[("token", "wrong")]);
    assert_eq!(sent.send().await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        setup.call("app-key", "account-read").await,
        "account did read"
    );
    // It stops working when the server takes it back.
    setup.world.lock().unwrap().access.clear();
    let answer = setup.call("app-key", "account-read").await;
    assert!(answer.contains("open this link"), "{answer}");
}

#[tokio::test]
async fn tools_work_without_the_protocol() {
    let servers = json!({"files":{"description":"All files"},"paid":{"call_price_micros":2_000_000},
        "account":{"oauth":{"sign_in":"user"}}});
    let setup = start(servers, json!({})).await;
    let gateway = &setup.gateway;
    let address = |path: &str| format!("{}/mcp-rest/tools/{path}", gateway.url);
    let list = async |query: &str| {
        let sent = gateway
            .client
            .get(address("list") + query)
            .bearer_auth("app-key");
        let response = sent.send().await.unwrap();
        (
            response.status().as_u16(),
            response.json::<Value>().await.unwrap(),
        )
    };
    let (_, all) = list("").await;
    assert_eq!(all["tools"].as_array().unwrap().len(), 9, "{all}");
    let (_, one) = list("?server_id=files").await;
    assert_eq!(one["tools"].as_array().unwrap().len(), 4);
    assert_eq!(one["tools"][0]["name"], "read");
    assert_eq!(one["tools"][0]["full_name"], "files-read");
    assert_eq!(one["tools"][0]["mcp_info"]["server_name"], "files");
    assert_eq!(list("?server_id=gone").await.0, 404);
    let sent = gateway.client.get(address("list")).send().await.unwrap();
    assert_eq!(sent.status(), 401);

    let call = async |body: Value| {
        let sent = gateway
            .client
            .post(address("call"))
            .header("x-litellm-api-key", "Bearer app-key");
        let response = sent.json(&body).send().await.unwrap();
        (
            response.status().as_u16(),
            response.json::<Value>().await.unwrap(),
        )
    };
    for body in [
        json!({"server_id":"files","name":"read","arguments":{}}),
        json!({"server_id":"files","name":"files-read"}),
        json!({"name":"files-read","arguments":null}),
    ] {
        let (status, answer) = call(body).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["content"][0]["text"], "files did read");
    }
    let (status, answer) = call(json!({"name":"files-fails"})).await;
    assert_eq!((status, &answer["isError"]), (200, &json!(true)));
    for (body, expected) in [
        (json!({"name":"files-gone","server_id":"gone"}), 404),
        (json!({"name":"gone-read"}), 404),
        (json!({"server_id":"files"}), 400),
        (json!({"name":"account-read"}), 401),
        // It costs more than the key's budget.
        (json!({"name":"paid-read"}), 403),
    ] {
        let (status, answer) = call(body.clone()).await;
        assert_eq!(status, expected, "{body}: {answer}");
        assert!(answer["error"]["message"].is_string());
    }
}

#[tokio::test]
async fn a_tool_whose_name_begins_like_its_server_can_be_called() {
    let setup = start(json!({"files":{}}), json!({})).await;
    setup.world.lock().unwrap().tools = vec!["files-search".into(), "read".into()];
    let gateway = &setup.gateway;
    for (name, expected) in [
        ("files-search", "files did files-search"),
        ("files-files-search", "files did files-search"),
        ("files-read", "files did read"),
        ("read", "files did read"),
    ] {
        let sent = gateway
            .client
            .post(format!("{}/mcp-rest/tools/call", gateway.url))
            .bearer_auth("app-key")
            .json(&json!({"server_id":"files","name":name}));
        let answer: Value = sent.send().await.unwrap().json().await.unwrap();
        assert_eq!(answer["content"][0]["text"], expected, "{name}: {answer}");
    }
}

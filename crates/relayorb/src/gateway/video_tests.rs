use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use serde_json::{json, Value};

use super::{batches, people_tests::start, routing_tests::Harness, videos};

/// Stands in for xAI, fal and Google, and says of every video what the test wants.
#[derive(Clone, Default)]
struct Studio {
    says: Arc<Mutex<Value>>,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

async fn studio(
    State(studio): State<Studio>,
    method: Method,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if path == "file.mp4" {
        // Anyone can read it, so no key belongs here.
        assert!(headers.get("authorization").is_none());
        return ([("content-type", "binary/octet-stream")], "MOVIE").into_response();
    }
    let key = ["authorization", "x-goog-api-key"]
        .into_iter()
        .find_map(|name| headers.get(name))
        .map(|key| key.to_str().unwrap().to_owned());
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let seen = format!("{method} {path} {}", key.unwrap_or_default());
    studio.seen.lock().unwrap().push((seen, body));
    let says = studio.says.lock().unwrap().clone();
    if method == Method::POST {
        if says == "refused" {
            let wrong = json!({"error":{"message":"no","type":"x"}});
            return (StatusCode::BAD_REQUEST, Json(wrong)).into_response();
        }
        return Json(json!({"request_id":"theirs-1","id":"theirs-1"})).into_response();
    }
    if says["missing"] == true {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(status) = says["refuses"]
        .as_u64()
        .filter(|_| !path.ends_with("/status"))
    {
        return StatusCode::from_u16(status as u16).unwrap().into_response();
    }
    if path.ends_with(":download") {
        let place = [("location", "/v1beta/files/a:real")];
        return (StatusCode::FOUND, place).into_response();
    }
    if path.ends_with(":real") {
        return if headers.contains_key("x-goog-api-key") {
            "FILE".into_response()
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        };
    }
    let part = if path.ends_with("/status") {
        "status_reply"
    } else {
        "reply"
    };
    Json(says[part].clone()).into_response()
}

struct Set {
    gateway: Harness,
    studio: Studio,
    url: String,
    key: String,
}

impl Set {
    async fn new(extra: Value) -> Self {
        let studio_ = Studio::default();
        let app = Router::new()
            .route("/{*path}", any(studio))
            .with_state(studio_.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
        let route = |provider: &str, model: &str, path: &str, prices: Value| {
            json!({"provider":provider,"model":model,"key_env":"PROVIDER",
                "base_url":format!("{url}{path}"),"context_tokens":1_000_000,
                "max_output_tokens":10_000,"prices":{"input_micros_per_million":1_000_000,
                "output_micros_per_million":1_000_000,"media":prices}})
        };
        let by_size = json!({"micros_per_video_second":{"480p":80_000,"720p":140_000},
            "micros_per_video_picture":10_000});
        let mut config = json!({"routes":{
            "grok":route("xai", "grok-imagine-video-1.5", "/v1", by_size.clone()),
            "wan":route("fal", "fal-ai/wan/v2.7/text-to-video", "",
                json!({"micros_per_video_second":{"any":100_000}})),
            "omni":route("gemini", "gemini-omni", "/v1beta/openai", by_size)}});
        for usual in ["main", "other"] {
            config["routes"][usual] = config["routes"]["wan"].clone();
        }
        for (name, value) in extra.as_object().unwrap() {
            config[name] = value.clone();
        }
        let gateway = start(config).await;
        let limits = json!({"allowed_routes":["grok","wan","omni"],"budget_micros":2_000_000});
        let key = gateway.key("films", limits).await;
        Self {
            gateway,
            studio: studio_,
            url,
            key,
        }
    }

    fn says(&self, value: Value) {
        *self.studio.says.lock().unwrap() = value;
    }

    fn last(&self) -> (String, Value) {
        self.studio.seen.lock().unwrap().last().cloned().unwrap()
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let ask = self
            .gateway
            .client
            .request(method, format!("{}/v1/videos{path}", self.gateway.url))
            .bearer_auth(&self.key);
        let ask = if body.is_null() { ask } else { ask.json(&body) };
        let answer = ask.send().await.unwrap();
        let status = answer.status();
        let bytes = answer.bytes().await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(json!(text)),
        )
    }

    /// Begins a video and returns its path here.
    async fn begin(&self, body: Value) -> String {
        let (status, video) = self.call(Method::POST, "", body).await;
        assert_eq!(status, StatusCode::OK, "{video}");
        assert_eq!(
            (&video["object"], &video["status"]),
            (&json!("video"), &json!("queued"))
        );
        format!("/{}", video["id"].as_str().unwrap())
    }

    async fn look(&self, place: &str) -> Value {
        self.call(Method::GET, place, Value::Null).await.1
    }

    /// What is held, and what the newest request cost.
    fn money(&self) -> (i64, Option<i64>, String) {
        let row = self.gateway.ledger.report(None, 1).unwrap().remove(0);
        let held = self.gateway.ledger.totals("films").unwrap().held_micros;
        (held, row.cost_micros, row.outcome)
    }
}

#[tokio::test]
async fn a_video_holds_its_price_until_it_is_done() {
    let set = Set::new(json!({})).await;
    let picture = "data:image/png;base64,aGk=";
    let place = set
        .begin(
            json!({"model":"grok","prompt":"A lighthouse","seconds":"6","size":"854x480",
            "input_reference":{"image_url":picture}}),
        )
        .await;
    let (path, sent) = set.last();
    assert!(path.starts_with("POST v1/videos/generations Bearer "));
    assert_eq!(
        sent,
        json!({"model":"grok-imagine-video-1.5","prompt":"A lighthouse","duration":6,
            "resolution":"480p","aspect_ratio":"16:9","image":{"url":picture}})
    );
    assert_eq!(set.money(), (490_000, None, "unresolved".to_owned()));
    // It survives a restart, and nobody can look at it with another key.
    set.gateway.ledger.recover().unwrap();
    assert_eq!(set.money().0, 490_000);
    let running = batches::still_needed(&set.gateway.ledger).unwrap();
    assert_eq!(running[0].key_variable(), Some("PROVIDER"));
    let other = json!({"allowed_routes":["grok"],"budget_micros":1});
    let other = set.gateway.key("other", other).await;
    let url = format!("{}/v1/videos", set.gateway.url);
    let ask = |url: String| set.gateway.client.get(url).bearer_auth(&other).send();
    let found = ask(format!("{url}{place}")).await.unwrap();
    assert_eq!(found.status(), StatusCode::NOT_FOUND);
    let listed: Value = ask(url).await.unwrap().json().await.unwrap();
    assert_eq!(listed["data"], json!([]));

    set.says(json!({"reply":{"status":"pending","progress":40}}));
    let video = set.look(&place).await;
    assert_eq!(
        (&video["status"], &video["progress"]),
        (&json!("in_progress"), &json!(40))
    );
    let content = format!("{place}/content");
    let early = set.call(Method::GET, &content, Value::Null).await;
    assert_eq!(early.0, StatusCode::CONFLICT);
    let early = set.call(Method::DELETE, &place, Value::Null).await;
    assert_eq!(early.0, StatusCode::CONFLICT);

    // Nobody asks, and it's settled anyway. It came out shorter than it could have been.
    set.says(
        json!({"reply":{"status":"done","video":{"url":format!("{}/file.mp4", set.url),
        "duration":5,"respect_moderation":true},"usage":{"cost_in_usd_ticks":1}}}),
    );
    set.gateway
        .ledger
        .write(|db| db.execute("UPDATE gateway_videos SET checked_ms=0", Vec::new()))
        .unwrap();
    let following = tokio::spawn(videos::follow(Arc::new(set.gateway.another())));
    for _ in 0..200 {
        if set.money().0 == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    following.abort();
    assert_eq!(set.money(), (0, Some(410_000), "completed".to_owned()));
    let row = set.gateway.ledger.report(None, 1).unwrap().remove(0);
    let media = row.usage.unwrap().media;
    assert_eq!(media.video_seconds, 5);
    let video = set.look(&place).await;
    assert_eq!(
        (&video["status"], &video["seconds"]),
        (&json!("completed"), &json!("5"))
    );
    assert!(!video.to_string().contains("lighthouse"));
    let (status, film) = set.call(Method::GET, &content, Value::Null).await;
    assert_eq!((status, film), (StatusCode::OK, json!("MOVIE")));
    assert_eq!(set.look("").await["data"][0]["id"], video["id"]);
    let gone = set.call(Method::DELETE, &place, Value::Null).await;
    assert_eq!(gone.1["deleted"], true);
    assert_eq!(set.look("").await["data"], json!([]));
}

#[tokio::test]
async fn every_way_a_video_can_fail_is_paid_for_as_it_should_be() {
    let set = Set::new(json!({})).await;
    let ask = json!({"model":"grok","prompt":"x","seconds":2});
    for (reply, cost) in [
        (json!({"status":"failed","error":{"message":"Broken"}}), 0),
        // The provider charges for what its moderation holds back.
        (
            json!({"status":"done","video":{"url":"","respect_moderation":false}}),
            280_000,
        ),
        (
            json!({"status":"failed","usage":{"cost_in_usd_ticks":5}}),
            280_000,
        ),
    ] {
        let place = set.begin(ask.clone()).await;
        set.says(json!({"reply":reply}));
        let video = set.look(&place).await;
        assert_eq!(video["status"], "failed", "{video}");
        assert!(video["error"]["message"].is_string());
        let outcome = if cost > 0 {
            "video_failed_estimate"
        } else {
            "video_failed"
        };
        assert_eq!(set.money(), (0, Some(cost), outcome.to_owned()));
        let content = format!("{place}/content");
        let none = set.call(Method::GET, &content, Value::Null).await;
        assert_eq!(none.0, StatusCode::CONFLICT);
    }
    // One that the provider doesn't know yet, and still doesn't after an hour.
    let place = set.begin(ask.clone()).await;
    set.says(json!({"missing":true}));
    assert_eq!(set.look(&place).await["status"], "queued");
    set.gateway
        .ledger
        .write(|db| db.execute("UPDATE gateway_videos SET created_ms=1", Vec::new()))
        .unwrap();
    assert_eq!(set.look(&place).await["status"], "failed");
    assert_eq!(set.money().1, Some(280_000));

    set.says(json!("refused"));
    let (status, _) = set.call(Method::POST, "", ask.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(set.money().1, Some(0));
    // 2 s at 720p for each of three so far, so 1.16 dollars are left.
    set.says(json!({}));
    let mut long = ask.clone();
    long["seconds"] = json!(9);
    let (status, body) = set.call(Method::POST, "", long).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
    for (field, value) in [
        ("size", json!("999x20")),
        ("size", json!("1920x1080")),
        ("seconds", json!("long")),
        ("seconds", json!(0)),
        ("input_reference", json!({"file_id":"file-1"})),
        ("input_reference", json!("file:///etc/passwd")),
        ("n", json!(4)),
        ("resolution", json!("720P")),
        ("model", json!("gpt")),
    ] {
        let mut wrong = ask.clone();
        wrong[field] = value;
        let (status, body) = set.call(Method::POST, "", wrong).await;
        assert!(status.is_client_error(), "{field}: {body}");
    }
    assert_eq!(set.money().0, 0);
}

#[tokio::test]
async fn fal_and_google_make_videos_in_their_own_formats() {
    let set = Set::new(json!({"guardrails":{"pii":{"type":"personal_data"}}})).await;
    let place = set
        .begin(
            json!({"model":"wan","prompt":"Mail to jane@example.com","seconds":"5",
            "size":"720x1280"}),
        )
        .await;
    let (path, sent) = set.last();
    assert!(path.starts_with("POST fal-ai/wan/v2.7/text-to-video Key "));
    assert!(!sent.to_string().contains("jane@"), "{sent}");
    assert_eq!(
        (
            &sent["duration"],
            &sent["resolution"],
            &sent["aspect_ratio"]
        ),
        (&json!("5"), &json!("720p"), &json!("9:16"))
    );
    set.says(json!({"status_reply":{"status":"IN_PROGRESS"}}));
    assert_eq!(set.look(&place).await["status"], "in_progress");
    // A finished video whose place doesn't answer for a moment isn't a failed one.
    set.says(json!({"status_reply":{"status":"COMPLETED"},"refuses":403}));
    assert_eq!(set.look(&place).await["status"], "in_progress");
    assert_eq!(set.money().0, 500_000);
    let film = format!("{}/file.mp4", set.url);
    set.says(json!({"status_reply":{"status":"COMPLETED"},
        "reply":{"video":{"url":film,"duration":5.4}}}));
    assert_eq!(set.look(&place).await["status"], "completed");
    let (path, _) = set.last();
    assert!(path.starts_with("GET fal-ai/wan/requests/theirs-1 Key "));
    assert_eq!(set.money(), (0, Some(500_000), "completed".to_owned()));

    // Google may think first, which is held as well.
    let place = set
        .begin(json!({"model":"omni","prompt":"A cat","seconds":4,"size":"1280x720"}))
        .await;
    let (path, sent) = set.last();
    assert!(path.starts_with("POST v1beta/interactions ") && !path.contains("Bearer"));
    assert_eq!(
        sent["response_format"],
        json!({"type":"video","duration":"4s","resolution":"720p","aspect_ratio":"16:9"})
    );
    assert!(set.money().0 > 560_000 + 8_192);
    let video = json!([{"type":"thought"},{"type":"model_output","content":[
        {"type":"video","mime_type":"video/mp4","data":"TU9WSUU="}]}]);
    set.says(json!({"reply":{"status":"completed","steps":video,"usage":{
        "total_input_tokens":100,"total_output_tokens":23_000,"total_thought_tokens":50,
        "output_tokens_by_modality":[{"modality":"video","tokens":22_900}]}}}));
    assert_eq!(set.look(&place).await["status"], "completed");
    assert_eq!(set.money(), (0, Some(560_250), "completed".to_owned()));
    let content = format!("{place}/content");
    let (_, film) = set.call(Method::GET, &content, Value::Null).await;
    assert_eq!(film, "MOVIE");

    // A long one is a file, behind an address that leads elsewhere.
    set.gateway
        .ledger
        .write(|db| db.execute("UPDATE gateway_requests SET cost_micros=0", Vec::new()))
        .unwrap();
    let place = set
        .begin(json!({"model":"omni","prompt":"A dog","seconds":4}))
        .await;
    let file = format!("{}/v1beta/files/a:download", set.url);
    set.says(
        json!({"reply":{"status":"completed","steps":[{"type":"model_output",
        "content":[{"type":"video","uri":file}]}]}}),
    );
    assert_eq!(set.look(&place).await["status"], "completed");
    // It didn't say how much it wrote.
    assert_eq!(set.money().2, "completed_estimate");
    let content = format!("{place}/content");
    let (_, film) = set.call(Method::GET, &content, Value::Null).await;
    assert_eq!(film, "FILE");

    // fal says at once when a job broke, and charges nothing.
    let place = set
        .begin(json!({"model":"wan","prompt":"x","seconds":"8s"}))
        .await;
    assert_eq!(set.last().1["duration"], "8s");
    set.says(json!({"status_reply":{"status":"COMPLETED","error":"Runner died"},"refuses":500}));
    let video = set.look(&place).await;
    assert_eq!(video["error"]["message"], "Runner died");
    assert_eq!(set.money(), (0, Some(0), "video_failed".to_owned()));
}

#[test]
fn a_resolution_is_named_wherever_the_price_depends_on_it() {
    let choose = |prices: Value, asked: Option<&str>| {
        let media = json!({"micros_per_video_second":prices});
        let media: super::media::MediaPrices = serde_json::from_value(media).unwrap();
        media.video_price(asked).ok()
    };
    let is = |name: &str, price| Some((Some(name.to_owned()), price));
    assert_eq!(choose(json!({"any":1}), None), Some((None, 1)));
    assert_eq!(choose(json!({"any":1}), Some("1080p")), is("1080p", 1));
    assert_eq!(choose(json!({"any":1,"1080p":2}), None), is("720p", 1));
    assert_eq!(
        choose(json!({"any":1,"1080p":2}), Some("1080p")),
        is("1080p", 2)
    );
    assert_eq!(choose(json!({"1080p":2,"480p":1}), None), is("480p", 1));
    assert_eq!(choose(json!({"1080p":2}), Some("4k")), None);
}

#[tokio::test]
async fn a_picture_can_come_as_a_file() {
    let set = Set::new(json!({})).await;
    let form = |bytes: &'static [u8]| {
        let part = reqwest::multipart::Part::bytes(bytes).file_name("a.png");
        let form = reqwest::multipart::Form::new()
            .text("model", "grok")
            .text("prompt", "Waves")
            .text("seconds", "4")
            .part("input_reference", part);
        let url = format!("{}/v1/videos", set.gateway.url);
        let ask = set.gateway.client.post(url).bearer_auth(&set.key);
        ask.multipart(form).send()
    };
    let made = form(b"\x89PNG\r\n\x1a\n").await.unwrap();
    assert_eq!(made.status(), StatusCode::OK);
    let sent = set.last().1;
    assert_eq!(sent["image"]["url"], "data:image/png;base64,iVBORw0KGgo=");
    assert_eq!(sent["resolution"], "720p");
    assert_eq!(set.money().0, 570_000);
    let refused = form(b"GIF89a").await.unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
}

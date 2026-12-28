//! Paths that the config hands to other servers as they are, each for a fixed price. Clients send
//! their RelayOrb key, and the gateway adds the headers with the server's own.

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{ensure, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{header, HeaderMap, HeaderName, Method, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};

use super::{
    batches::find_caller,
    config::{includes, is_private, Api},
    extras,
    http::{
        self, admit, check_unread, denial, error, internal, reject, with_cost, with_request_id,
        Gateway,
    },
    ledger::{Admission, Claim, Finish, Served, PASS_THROUGH},
    observe::Watch,
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PassThrough {
    /// Where requests go. What follows the path here follows this address too.
    pub url: String,
    /// The names of the keys that may use it. A name may end in `*`.
    pub keys: Vec<String>,
    /// What one request costs. The gateway can't know that by itself, so there is no default.
    pub price_micros: i64,
    /// Headers for the server. `${NAME}` stands for an environment variable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Headers of the client to pass on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward_headers: Vec<String>,
    /// Methods to allow, such as `GET`. All of them without any here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<String>,
    /// Leaves out the paths below this one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
}

/// Where the gateway's own pages and APIs are.
const OWN: [&str; 7] = [
    "/admin", "/health", "/mcp", "/metrics", "/v1", "/v1beta", "/v2",
];

impl PassThrough {
    pub fn validate(&self, path: &str) -> Result<()> {
        ensure!(
            path.len() > 1
                && path.starts_with('/')
                && !path.ends_with('/')
                && !path.contains("//")
                && path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/-_.".contains(&byte))
                && path.split('/').all(|part| part != "." && part != ".."),
            "a path must look like /name or /name/more"
        );
        ensure!(
            OWN.iter().all(|own| !is_under(own, path)),
            "RelayOrb uses that path itself"
        );
        let url = reqwest::Url::parse(&self.url).context("url is not a valid URL")?;
        ensure!(
            url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "url must contain only a scheme, host, port and path. Put keys in headers"
        );
        ensure!(
            url.scheme() == "https"
                || url.scheme() == "http" && (is_private(&url) || self.headers.is_empty()),
            "url must use https when headers go outside your own network"
        );
        ensure!(
            !self.keys.is_empty(),
            "name the keys that may use it, or \"*\" for all"
        );
        ensure!(self.price_micros >= 0, "price_micros can't be negative");
        extras::check_headers(&self.headers)?;
        extras::check_forwarded(&self.forward_headers)
    }

    /// The address for a request, if it stays below the one in the config.
    pub(super) fn address(&self, rest: &str, query: Option<&str>) -> Option<reqwest::Url> {
        if climbs(rest) {
            return None;
        }
        let base = self.url.trim_end_matches('/');
        let mut url = reqwest::Url::parse(&format!("{base}{rest}")).ok()?;
        let base = reqwest::Url::parse(base).ok()?;
        // Parsing resolves `..`, also when it's escaped.
        let inside = url.origin() == base.origin()
            && is_under(base.path().trim_end_matches('/'), url.path());
        url.set_query(query);
        inside.then_some(url)
    }
}

/// Whether a path has a `..` that a server could see after decoding it, even more than once.
fn climbs(path: &str) -> bool {
    let mut path = path.as_bytes().to_vec();
    for _ in 0..4 {
        let mut parts = path.split(|byte| b"/\\".contains(byte));
        // Servers for Java cut off what comes after a semicolon.
        if parts.any(|part| part == b".." || part.starts_with(b"..;")) {
            return true;
        }
        let decoded = decoded(&path);
        if decoded == path {
            return false;
        }
        path = decoded;
    }
    // Nothing honest is encoded this often.
    true
}

fn decoded(path: &[u8]) -> Vec<u8> {
    let digit = |byte: Option<&u8>| char::from(*byte?).to_digit(16);
    let (mut out, mut at) = (Vec::with_capacity(path.len()), 0);
    while let Some(byte) = path.get(at) {
        let pair = digit(path.get(at + 1)).zip(digit(path.get(at + 2)));
        match pair.filter(|_| *byte == b'%') {
            Some((high, low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            None => {
                out.push(*byte);
                at += 1;
            }
        }
    }
    out
}

fn is_under(path: &str, name: &str) -> bool {
    name.strip_prefix(path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Headers of an answer that are about the connection or the server's own site.
const DROPPED: [&str; 8] = [
    "connection",
    "content-length",
    "keep-alive",
    "set-cookie",
    "strict-transport-security",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Answers every path that isn't the gateway's own.
pub async fn send(
    State(state): State<Arc<Gateway>>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    client: HeaderMap,
    body: Bytes,
) -> Response {
    let api = Api::PassThrough;
    let live = state.live();
    let config = &live.config;
    // The longest path is the closest one.
    let found = config
        .pass_through
        .iter()
        .filter(|(path, target)| {
            is_under(path, uri.path()) && !(target.exact && path.as_str() != uri.path())
        })
        .max_by_key(|(path, _)| path.len());
    let Some((path, target)) = found else {
        return http::elsewhere(state, method, uri.path(), client, body).await;
    };
    let caller = match find_caller(&state, &client, api).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let watch = Watch::open(state.observer.as_ref(), api, &client);
    watch.caller(&caller);
    let refuse = |status, code, message| {
        let response = reject(
            &state.ledger,
            &watch,
            api,
            &caller,
            Some((path, None)),
            status,
            (code, message),
        );
        watch.answered(status);
        response
    };
    if !includes(&target.keys, &caller.name) {
        return refuse(
            StatusCode::FORBIDDEN,
            "route_denied",
            "This key can't use that path.",
        );
    }
    let allows = |name: &String| name.eq_ignore_ascii_case(method.as_str());
    if !target.methods.is_empty() && !target.methods.iter().any(allows) {
        let message = "That path doesn't take this method.";
        let status = StatusCode::METHOD_NOT_ALLOWED;
        return refuse(status, "unsupported_request", message);
    }
    let Some(url) = target.address(&uri.path()[path.len()..], uri.query()) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "unsupported_request",
            "That path leads out of the part that this gateway passes on.",
        );
    };
    if let Err(stop) = check_unread(
        &state,
        &live,
        &caller,
        "requests that are passed on as they are",
    ) {
        return refuse(stop.status(), stop.code, &stop.message);
    }
    let claim = Claim {
        retry_of: None,
        alias: path.clone(),
        served: Served {
            provider: PASS_THROUGH,
            model: format!("{method} {path}"),
            advice: "",
        },
        reserve: target.price_micros,
        record_shortfall: true,
        least: None,
    };
    let grant = match admit(&state.ledger, &caller, claim).await {
        Ok(Admission::Accepted(grant)) => grant,
        Ok(denied) => {
            let response = denial(&watch, api, path, denied);
            watch.answered(response.status());
            return response;
        }
        Err(_) => return internal(api),
    };
    let id = grant.id.clone();
    let mut bill = Bill {
        followed: watch.passed(&id, path, target.price_micros),
        state: state.clone(),
        id: id.clone(),
        price: target.price_micros,
        is_open: true,
    };

    let mut headers = HeaderMap::new();
    for name in [header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(value) = client.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    extras::forward_headers(&target.forward_headers, &client, &mut headers);
    if extras::add_headers(&target.headers, &mut headers).is_err() {
        bill.settle("upstream_error", 0);
        watch.answered(StatusCode::BAD_GATEWAY);
        let message = "A variable in this path's headers isn't set.";
        return error(api, StatusCode::BAD_GATEWAY, "missing_variable", message);
    }
    let request = state.client.request(method, url).headers(headers);
    let response = match request.body(body).send().await {
        Ok(response) => response,
        Err(err) => {
            // A request that never arrived costs nothing. Any other may have.
            let (outcome, cost) = if err.is_connect() || err.is_builder() {
                ("upstream_error", 0)
            } else {
                ("interrupted_estimate", target.price_micros)
            };
            bill.settle(outcome, cost);
            watch.answered(StatusCode::BAD_GATEWAY);
            let message = "RelayOrb could not get an answer from that server.";
            let response = error(api, StatusCode::BAD_GATEWAY, "upstream_connection", message);
            return with_request_id(response, &id);
        }
    };
    let status = response.status();
    let (outcome, cost) = if status.is_client_error() || status.is_server_error() {
        ("provider_rejected", 0)
    } else {
        ("completed", target.price_micros)
    };
    bill.settle(outcome, cost);
    watch.answered(status);
    let mut answered = Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap_or_default();
    for (name, value) in response.headers() {
        if !DROPPED.contains(&name.as_str()) && !is_own(name) {
            answered.headers_mut().append(name, value.clone());
        }
    }
    *answered.body_mut() = Body::from_stream(response.bytes_stream());
    with_cost(with_request_id(answered, &id), cost)
}

fn is_own(name: &HeaderName) -> bool {
    name.as_str().starts_with("x-relayorb-") || name.as_str().starts_with("access-control-")
}

/// Settles the price once, also when the client leaves before there is an answer.
struct Bill {
    state: Arc<Gateway>,
    followed: super::observe::Try,
    id: String,
    price: i64,
    is_open: bool,
}

impl Bill {
    fn settle(&mut self, outcome: &'static str, cost: i64) {
        self.is_open = false;
        let _ = self.state.ledger.finish(Finish {
            id: self.id.clone(),
            outcome,
            usage: None,
            tokens: 0,
            cost,
            counts_for: Vec::new(),
        });
        self.followed.settled(outcome, None, cost);
    }
}

impl Drop for Bill {
    fn drop(&mut self) {
        if self.is_open {
            self.settle("interrupted_estimate", self.price);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    fn target(settings: Value) -> PassThrough {
        let mut all = json!({"url":"https://api.example.com/v2/","keys":["*"],"price_micros":5});
        for (name, value) in settings.as_object().unwrap() {
            all[name] = value.clone();
        }
        serde_json::from_value(all).unwrap()
    }

    #[test]
    fn requests_stay_below_the_address() {
        let target = target(json!({}));
        let address = |rest| target.address(rest, Some("a=1")).map(String::from);
        let to = |path: &str| Some(format!("https://api.example.com/v2{path}?a=1"));
        assert_eq!(address("/x/y"), to("/x/y"));
        assert_eq!(address(""), to(""));
        for out in [
            "/../v1",
            "/%2e%2e/admin",
            "/x/../../v1",
            "/..",
            "/x/%2E%2e/%2e./y",
        ] {
            assert_eq!(address(out), None, "{out}");
        }
    }

    #[test]
    fn settings_are_checked() {
        let fine = target(json!({"headers":{"authorization":"Bearer ${KEY}"}}));
        fine.validate("/search/v2").unwrap();
        for path in [
            "search",
            "/",
            "/x/",
            "/v1/files",
            "/admin",
            "/mcp/a",
            "/a/../b",
            "/a b",
        ] {
            assert!(fine.validate(path).is_err(), "{path}");
        }
        for wrong in [
            json!({"url":"http://api.example.com","headers":{"x-key":"k"}}),
            json!({"url":"https://me:secret@example.com"}),
            json!({"url":"https://example.com/?key=1"}),
            json!({"keys":[]}),
            json!({"price_micros":-1}),
            json!({"headers":{"host":"x"}}),
            json!({"forward_headers":["authorization"]}),
        ] {
            assert!(target(wrong.clone()).validate("/x").is_err(), "{wrong}");
        }
    }
}

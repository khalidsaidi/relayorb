//! The pages on which people sign in to MCP servers.

use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Json,
};
use serde_json::Value;

use super::{
    oauth::{self, Invitation, Return},
    settings::{Server, UserToken},
    vault::Vault,
};
use crate::gateway::{
    a2a::Agent,
    config::{is_loopback, Config},
    http::{database, Gateway},
    sso,
};

/// The start of the name under which the ledger keeps sign-ins to an agent. No MCP server can have
/// a name like that.
pub const AGENT: &str = "a2a:";
const BROWSER: &str = "relayorb_mcp";

/// Where a browser reaches this gateway: what the config says, or this machine.
fn address(config: &Config, headers: &HeaderMap) -> Result<String> {
    if let Some(address) = config.address() {
        return Ok(address);
    }
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .context("the request has no Host header")?;
    let local = reqwest::Url::parse(&format!("http://{host}")).is_ok_and(|url| is_loopback(&url));
    ensure!(
        local,
        "set public_url in the config to the https address of this gateway, so that people can \
         sign in to MCP servers"
    );
    Ok(format!("http://{host}"))
}

fn vault(state: &Gateway) -> Result<Arc<Vault>> {
    state.mcp.vault.clone().context(
        "set admin_key_env in the config; the admin key protects people's sign-ins in the ledger",
    )
}

/// What people sign in to: an MCP server, or an agent, which is named `a2a:` and its name.
fn target(config: &Config, name: &str) -> Option<Server> {
    match name.strip_prefix(AGENT) {
        Some(agent) => config.agents.get(agent).map(Agent::as_server),
        None => config.mcp_servers.get(name).cloned(),
    }
}

/// The name of a target as people know it.
fn shown(name: &str) -> &str {
    name.strip_prefix(AGENT).unwrap_or(name)
}

/// Makes the next sign-in to a server register the gateway there again.
pub async fn register_again(state: &Gateway, headers: &HeaderMap, server: &str) -> Result<bool> {
    let config = state.config();
    let settings = target(&config, server)
        .with_context(|| format!("nothing to sign in to is named {}", shown(server)))?;
    let address = address(&config, headers)?;
    oauth::forget_registration(state.mcp.http(), &state.ledger, &settings, &address).await
}

/// A link with which someone can sign in to a server for `owner`.
pub async fn invite(
    state: &Gateway,
    headers: &HeaderMap,
    server: &str,
    owner: &str,
) -> Result<String> {
    let config = state.config();
    let settings = target(&config, server)
        .with_context(|| format!("nothing to sign in to is named {}", shown(server)))?;
    ensure!(
        settings.has_user_sign_in(),
        "nobody has to sign in to {}",
        shown(server)
    );
    let address = address(&config, headers)?;
    let invitation = Invitation {
        server: server.to_owned(),
        owner: owner.to_owned(),
    };
    let secret = invitation.write(&state.ledger, &*vault(state)?).await?;
    Ok(format!("{address}/admin/mcp/connect/{secret}"))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} – RelayOrb</title>\
         <link rel=\"stylesheet\" href=\"/admin/dashboard.css\"></head>\
         <body class=\"notice\"><main><h1>{title}</h1>{body}</main></body></html>",
        title = escape(title)
    );
    let mut response = (status, html).into_response();
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        // Browsers apply form-action to where a form's answer sends them, too.
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'self'; base-uri 'none'; frame-ancestors 'none'; \
             form-action 'self' https: http://localhost:* http://127.0.0.1:*",
        ),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn problem(err: &anyhow::Error) -> Response {
    page(
        StatusCode::BAD_REQUEST,
        "This sign-in didn't work",
        &format!("<p>{}</p>", escape(&format!("{err:#}"))),
    )
}

/// Reads an invitation, and checks that this browser may use it.
async fn invited(
    state: &Gateway,
    headers: &HeaderMap,
    secret: &str,
) -> Result<(Invitation, Server), Response> {
    let read = async {
        let vault = vault(state)?;
        let invitation = Invitation::read(&state.ledger, &vault, secret).await?;
        let config = state.config();
        let server = target(&config, &invitation.server);
        let server = server.context("What this link signs in to isn't there any more.")?;
        Ok((invitation, server))
    };
    let (invitation, server) = read.await.map_err(|err| problem(&err))?;
    // A link that someone else sent must not put this person's account under their name.
    let user = invitation.owner.strip_prefix("user:");
    if let (Some(user), true) = (user, state.file.sso.is_some()) {
        let session = sso::cookie(headers, sso::SESSION);
        let ledger = state.ledger.clone();
        let current = match session {
            Some(secret) => database(move || ledger.session(&secret))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        if current.is_none_or(|(name, _)| name != user) {
            return Err(page(
                StatusCode::FORBIDDEN,
                "Sign in to RelayOrb first",
                &format!(
                    "<p>This link is for <b>{}</b>. Sign in to the <a href=\"/admin\" \
                     target=\"_blank\">dashboard</a> as them, and then reload this page.</p>",
                    escape(user)
                ),
            ));
        }
    }
    Ok((invitation, server))
}

/// The page on which people enter a token of their own.
fn token_page(
    name: &str,
    token: &UserToken,
    host: &str,
    whose: &str,
    problem: Option<&str>,
) -> Response {
    let status = match problem {
        Some(_) => StatusCode::BAD_REQUEST,
        None => StatusCode::OK,
    };
    let problem = problem.map_or(String::new(), |problem| {
        format!(
            "<p class=\"problem\" role=\"alert\">{}</p>",
            escape(problem)
        )
    });
    let help = token.help.as_ref().map_or(String::new(), |help| {
        // Only an address on its own becomes a link.
        let is_link = help.starts_with("https://") && !help.contains(char::is_whitespace);
        let help = escape(help);
        match is_link {
            true => format!(
                "<p>Get one at <a href=\"{help}\" target=\"_blank\" rel=\"noopener noreferrer\">\
                 {help}</a>.</p>"
            ),
            false => format!("<p>{help}</p>"),
        }
    });
    let safe = escape(name);
    page(
        status,
        &format!("Your token for {name}"),
        &format!(
            "{problem}<p>RelayOrb keeps it encrypted and sends it only to <b>{}</b>. After that, \
             {whose} can use {safe} with it.</p>{help}\
             <p>Go on only if you asked for this link yourself.</p>\
             <form method=\"post\"><label for=\"token\">Token</label>\
             <input id=\"token\" name=\"token\" type=\"password\" autocomplete=\"off\" required \
             autofocus><button class=\"primary\">Save</button></form>",
            escape(host)
        ),
    )
}

/// Keeps a token that someone entered, if the server doesn't refuse it.
async fn take_token(
    state: &Arc<Gateway>,
    invitation: &Invitation,
    server: &Server,
    form: &[u8],
) -> Result<()> {
    let fields = format!("http://x/?{}", std::str::from_utf8(form)?);
    let fields = reqwest::Url::parse(&fields)?;
    let token = fields.query_pairs().find(|(name, _)| name == "token");
    let token = token.map_or(String::new(), |(_, token)| token.trim().to_owned());
    ensure!(!token.is_empty(), "Enter your token.");
    ensure!(
        token.len() <= 8_000 && HeaderValue::from_str(&token).is_ok(),
        "This can't be a token."
    );
    let Invitation {
        server: name,
        owner,
    } = invitation;
    let vault = vault(state)?;
    // The one that they have may still work.
    ensure!(
        !state.mcp.refuses(&state.ledger, name, server, &token).await,
        "{} didn't accept this token.",
        shown(name)
    );
    oauth::keep_token(&state.ledger, &vault, invitation, server, &token).await?;
    state.mcp.forget(name, owner);
    Ok(())
}

pub async fn ask(
    State(state): State<Arc<Gateway>>,
    Path(secret): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (invitation, server) = match invited(&state, &headers, &secret).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let (host, whose) = (host(&server), whose(&invitation));
    let shown = shown(&invitation.server);
    let name = escape(shown);
    if let Some(token) = &server.user_token {
        return token_page(shown, token, &host, &whose, None);
    }
    page(
        StatusCode::OK,
        &format!("Sign in to {shown}"),
        &format!(
            "<p>You will sign in at <b>{}</b>. After that, {whose} can use {name} with your \
             account.</p><p>Go on only if you asked for this link yourself.</p>\
             <form method=\"post\"><button class=\"primary\">Continue to {name}</button></form>",
            escape(&host)
        ),
    )
}

fn whose(invitation: &Invitation) -> String {
    match invitation.owner.split_once(':') {
        Some(("user", user)) => format!("all RelayOrb keys of <b>{}</b>", escape(user)),
        Some((_, key)) => format!("the RelayOrb key <b>{}</b>", escape(key)),
        None => String::new(),
    }
}

fn host(server: &Server) -> String {
    server
        .url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

fn done(name: &str) -> Response {
    let safe = escape(name);
    page(
        StatusCode::OK,
        &format!("Signed in to {name}"),
        &format!("<p>You can close this page and go on. {safe} is ready to use.</p>"),
    )
}

pub async fn go(
    State(state): State<Arc<Gateway>>,
    Path(secret): Path<String>,
    headers: HeaderMap,
    form: Bytes,
) -> Response {
    let (invitation, server) = match invited(&state, &headers, &secret).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if let Some(token) = &server.user_token {
        let name = shown(&invitation.server);
        return match take_token(&state, &invitation, &server, &form).await {
            Ok(()) => done(name),
            Err(err) => {
                let (host, whose) = (host(&server), whose(&invitation));
                token_page(name, token, &host, &whose, Some(&format!("{err:#}")))
            }
        };
    }
    let begun = async {
        let address = address(&state.config(), &headers)?;
        let vault = vault(&state)?;
        let (url, browser) = oauth::begin(
            state.mcp.http(),
            &state.ledger,
            &vault,
            invitation,
            &server,
            &address,
        )
        .await?;
        anyhow::Ok((url, browser, address.starts_with("https:")))
    };
    match begun.await {
        Ok((url, browser, secure)) => sso::with_cookie(
            Redirect::to(&url).into_response(),
            BROWSER,
            &browser,
            900,
            secure,
        ),
        Err(err) => problem(&err),
    }
}

pub async fn callback(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(answer): Query<Return>,
) -> Response {
    let finished = async {
        let vault = vault(&state)?;
        let browser = sso::cookie(&headers, BROWSER);
        oauth::finish(state.mcp.http(), &state.ledger, &vault, answer, browser).await
    };
    match finished.await {
        Ok(invitation) => {
            state.mcp.forget(&invitation.server, &invitation.owner);
            done(shown(&invitation.server))
        }
        Err(err) => problem(&err),
    }
}

/// The gateway's description for sign-in servers that ask it directly.
pub async fn document(State(state): State<Arc<Gateway>>) -> Response {
    let Some(address) = state.config().address() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut description: Value =
        oauth::description(&format!("{address}/admin/mcp/callback"), "web");
    description["client_id"] = format!("{address}{}", oauth::DOCUMENT).into();
    Json(description).into_response()
}

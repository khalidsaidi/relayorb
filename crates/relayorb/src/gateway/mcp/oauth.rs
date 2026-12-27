//! Signs in to MCP servers: as the gateway itself, or as each person who uses one.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::{
    settings::{Oauth, Server, UserToken},
    upstream::Failure,
    vault::Vault,
    wire,
};
use crate::{
    gateway::{
        config::{self, digest, is_loopback},
        db::{args, Db},
        http::database,
        keys::generate,
        ledger::Ledger,
    },
    store::now_ms,
};

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS gateway_mcp_accounts (
        server TEXT NOT NULL,
        owner TEXT NOT NULL,
        sealed BLOB NOT NULL,
        updated_ms INTEGER NOT NULL,
        PRIMARY KEY (server, owner)
    );";

/// How long someone has to finish signing in.
const SIGN_IN_MS: i64 = 15 * 60_000;
/// Tokens are renewed this long before they end.
const EARLY_MS: i64 = 60_000;
const ANSWER: Duration = Duration::from_secs(20);
/// How long a person's tokens are used without another look at the ledger, where they may have
/// signed out through another gateway.
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// A client that the gateway is at a sign-in server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Registration {
    issuer: String,
    client_id: String,
    secret: Option<String>,
    redirect_uri: String,
}

/// Someone's access to a server, as the ledger keeps it, encrypted.
#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    access: String,
    refresh: Option<String>,
    /// None if the server didn't say.
    expires_ms: Option<i64>,
    token_url: String,
    /// The address that the tokens are for.
    resource: String,
    client: Registration,
    scope: Option<String>,
    /// Whether the sign-in server is told which server the tokens are for.
    #[serde(default = "yes")]
    names_resource: bool,
}

/// What rows from before there was a choice mean.
fn yes() -> bool {
    true
}

impl Tokens {
    fn is_fresh(&self) -> bool {
        self.expires_ms
            .is_none_or(|expires| expires > now_ms() + EARLY_MS)
    }

    fn has_ended(&self) -> bool {
        self.expires_ms.is_some_and(|expires| expires <= now_ms())
    }
}

/// Whoever signs in to a server on behalf of callers.
pub struct Account {
    server: String,
    /// `user:<name>` or `key:<name>`; None when the gateway signs in as itself.
    owner: Option<String>,
    ledger: Ledger,
    vault: Option<Arc<Vault>>,
    http: reqwest::Client,
    url: String,
    how: How,
    /// The tokens, and when they were read.
    tokens: Mutex<Option<(Tokens, Instant)>>,
    /// Set for a token that isn't saved yet, because the server may refuse it.
    is_trial: bool,
}

enum How {
    Oauth(Oauth),
    /// People enter their tokens themselves.
    Token(UserToken),
}

impl Account {
    pub fn new(
        name: &str,
        server: &Server,
        owner: Option<String>,
        ledger: Ledger,
        vault: Option<Arc<Vault>>,
        http: reqwest::Client,
    ) -> Option<Self> {
        let how = match (&server.oauth, &server.user_token) {
            (Some(oauth), _) => How::Oauth(oauth.clone()),
            (None, Some(token)) => How::Token(token.clone()),
            (None, None) => return None,
        };
        Some(Self {
            server: name.to_owned(),
            owner: owner.filter(|_| server.has_user_sign_in()),
            ledger,
            vault,
            http,
            url: server.url.clone().unwrap_or_default(),
            how,
            tokens: Mutex::default(),
            is_trial: false,
        })
    }

    /// The account that someone would have with this token.
    pub fn trying(mut self, token: &str) -> Self {
        let tokens = entered(&self.url, token);
        self.tokens = Mutex::new(Some((tokens, Instant::now())));
        self.is_trial = true;
        self
    }

    /// The header that says whose request it is.
    pub fn header(&self) -> HeaderName {
        match &self.how {
            How::Oauth(_) => header::AUTHORIZATION,
            How::Token(token) => {
                HeaderName::from_bytes(token.header.as_bytes()).unwrap_or(header::AUTHORIZATION)
            }
        }
    }

    /// What to send in it. `refused` is something that the server didn't accept.
    pub async fn secret(&self, refused: Option<&HeaderValue>) -> Result<HeaderValue, Failure> {
        let prefix = match &self.how {
            How::Oauth(_) => "Bearer ",
            How::Token(token) => &token.prefix,
        };
        let mut held = self.tokens.lock().await;
        // Whoever comes second finds that the token has been renewed already.
        let usable = held.as_ref().filter(|(tokens, read)| {
            let refused = refused.is_some_and(|header| {
                header.as_bytes().strip_prefix(prefix.as_bytes()) == Some(tokens.access.as_bytes())
            });
            let current = self.owner.is_none() || self.is_trial || read.elapsed() < LOOK_AGAIN;
            tokens.is_fresh() && !refused && current
        });
        let access = match usable {
            Some((tokens, _)) => tokens.access.clone(),
            None if self.is_trial => return Err(Failure::SignIn(REFUSED_TOKEN.to_owned())),
            None => {
                let last = held.take().map(|(tokens, _)| tokens.access);
                let tokens = match self.owner {
                    Some(_) => self.persons(last.filter(|_| refused.is_some())).await?,
                    None => self
                        .own()
                        .await
                        .map_err(|err| Failure::SignIn(format!("{err:#}")))?,
                };
                let access = tokens.access.clone();
                *held = Some((tokens, Instant::now()));
                access
            }
        };
        let mut value = HeaderValue::from_str(&format!("{prefix}{access}"))
            .map_err(|_| Failure::SignIn("the sign-in server sent an unusable token".into()))?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// Signs in as the gateway itself.
    async fn own(&self) -> Result<Tokens> {
        let How::Oauth(oauth) = &self.how else {
            bail!("only people sign in to this server");
        };
        let (client_id, variable) = oauth
            .client_id
            .clone()
            .zip(oauth.client_secret_env.as_ref())
            .context("oauth needs client_id and client_secret_env")?;
        let secret = config::secret(variable)?;
        let (issuer, token_url, resource, scope) = match &oauth.token_url {
            Some(url) => (url.clone(), url.clone(), self.url.clone(), None),
            None => {
                let found = Authority::find(&self.http, &self.url, oauth).await?;
                (found.issuer, found.token_url, found.resource, found.scope)
            }
        };
        // Whether the server minds is found out by asking.
        let names_resource = oauth.names_resource.unwrap_or(true);
        let scope = match oauth.scopes.is_empty() {
            true => scope,
            false => Some(oauth.scopes.join(" ")),
        };
        let client = Registration {
            issuer,
            client_id,
            secret: Some(secret),
            redirect_uri: String::new(),
        };
        let mut form = vec![("grant_type", "client_credentials")];
        form.extend(scope.iter().map(|scope| ("scope", scope.as_str())));
        let wanted = names_resource.then_some(resource.as_str());
        let (answer, names_resource) =
            token_for(&self.http, &token_url, &client, &form, wanted).await?;
        let tokens = read_tokens(&answer, None, token_url, resource, client, scope)?;
        Ok(Tokens {
            names_resource,
            ..tokens
        })
    }

    /// Reads or renews a person's tokens. `refused` is the token that the server didn't accept.
    async fn persons(&self, refused: Option<String>) -> Result<Tokens, Failure> {
        let (Some(owner), Some(vault)) = (&self.owner, &self.vault) else {
            return Err(nobody());
        };
        let renewal = Renewal {
            place: Place::new(&self.server, owner),
            ledger: self.ledger.clone(),
            vault: vault.clone(),
            http: self.http.clone(),
            url: self.url.clone(),
            names_resource: match &self.how {
                How::Oauth(oauth) => oauth.names_resource,
                How::Token(_) => None,
            },
            is_entered: matches!(self.how, How::Token(_)),
        };
        // It goes on when the caller hangs up: a refresh token often works only once, and what
        // came for it has to be saved.
        tokio::spawn(async move { renewal.tokens(refused).await })
            .await
            .map_err(|err| Failure::Unreachable(err.to_string()))?
    }
}

fn nobody() -> Failure {
    Failure::SignIn("nobody has signed in to it yet".to_owned())
}

fn failed(err: anyhow::Error) -> Failure {
    Failure::Unreachable(format!("{err:#}"))
}

const RENEWS: &str = "mcp renewal";
/// How long a gateway has to renew tokens before another may try. It asks the sign-in server
/// twice at most.
const RENEWS_MS: i64 = 2 * ANSWER.as_millis() as i64 + 10_000;

/// What it takes to read a person's tokens, and to renew them.
struct Renewal {
    place: Place,
    ledger: Ledger,
    vault: Arc<Vault>,
    http: reqwest::Client,
    url: String,
    names_resource: Option<bool>,
    /// Whether the person entered the token, so that there is nothing to renew.
    is_entered: bool,
}

impl Renewal {
    async fn tokens(&self, refused: Option<String>) -> Result<Tokens, Failure> {
        let is_usable =
            |saved: &Tokens| saved.is_fresh() && refused.as_ref() != Some(&saved.access);
        let (first, _) = self.saved().await?;
        if is_usable(&first) {
            return Ok(first);
        }
        if first.refresh.is_none() {
            let why = match self.is_entered {
                true => REFUSED_TOKEN,
                false => "the sign-in has ended",
            };
            return Err(Failure::SignIn(why.to_owned()));
        }
        // Sign-in servers can end a sign-in whose refresh token is used twice, so only one of the
        // gateways on a ledger renews it.
        let turn = generate();
        while !self.take_turn(&turn).await.map_err(failed)? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let renewed = async {
            let (saved, sealed) = self.saved().await?;
            // Another gateway may have renewed them already. Its tokens may be too short-lived to
            // ever count as fresh.
            let is_new = saved.access != first.access && !saved.has_ended();
            if is_usable(&saved) || is_new {
                return Ok(saved);
            }
            self.renew(saved, sealed).await
        };
        let renewed = renewed.await;
        // If this fails, the turn ends by itself.
        let _ = self.end_turn(turn).await;
        renewed
    }

    async fn saved(&self) -> Result<(Tokens, Vec<u8>), Failure> {
        let saved = self.place.load(&self.ledger, &self.vault).await;
        // Whoever moves a server to another address doesn't take along what was meant for the
        // old one.
        let is_for = |saved: &Tokens| {
            reqwest::Url::parse(&self.url).is_ok_and(|url| covers(&saved.resource, &url))
        };
        saved
            .map_err(failed)?
            .filter(|(saved, _)| is_for(saved))
            .ok_or_else(nobody)
    }

    fn turn(&self) -> Vec<u8> {
        digest(&format!("{RENEWS} {}", self.place.seal())).to_vec()
    }

    /// Whether this is the one that may renew the tokens now.
    async fn take_turn(&self, turn: &str) -> Result<bool> {
        let now = now_ms();
        let args = args![self.turn(), RENEWS, turn, now + RENEWS_MS, now];
        let ledger = self.ledger.clone();
        database(move || {
            ledger.write(move |db| {
                let taken = db.execute(
                    "INSERT INTO gateway_sessions VALUES (?1,?2,?3,?4)
                     ON CONFLICT (digest) DO UPDATE
                     SET member=excluded.member, expires_ms=excluded.expires_ms
                     WHERE gateway_sessions.expires_ms < ?5",
                    args,
                )?;
                Ok(taken > 0)
            })
        })
        .await
    }

    async fn end_turn(&self, turn: String) -> Result<()> {
        let args = args![self.turn(), RENEWS, turn];
        let ledger = self.ledger.clone();
        database(move || {
            ledger.write(move |db| {
                db.execute(
                    "DELETE FROM gateway_sessions WHERE digest=?1 AND kind=?2 AND member=?3",
                    args,
                )?;
                Ok(())
            })
        })
        .await
    }

    async fn renew(&self, saved: Tokens, sealed: Vec<u8>) -> Result<Tokens, Failure> {
        let refresh = saved.refresh.clone().unwrap_or_default();
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.as_str()),
        ];
        let wanted = self
            .names_resource
            .unwrap_or(saved.names_resource)
            .then_some(saved.resource.as_str());
        let answer = token_for(&self.http, &saved.token_url, &saved.client, &form, wanted).await;
        let (answer, names_resource) = match answer {
            Ok(answer) => answer,
            Err(err) => {
                if is_unknown_client(&err) {
                    // Whoever signs in next registers again.
                    let _ = forget_client(&self.ledger, &self.vault, &saved.client).await;
                }
                return Err(match err.downcast_ref::<Refused>() {
                    Some(_) => Failure::SignIn(format!("the sign-in can't be renewed: {err:#}")),
                    None => failed(err),
                });
            }
        };
        let tokens = read_tokens(
            &answer,
            Some(refresh),
            saved.token_url,
            saved.resource,
            saved.client,
            saved.scope,
        )
        .map_err(failed)?;
        let tokens = Tokens {
            names_resource,
            ..tokens
        };
        let (ledger, vault) = (&self.ledger, &self.vault);
        let replaced = self.place.replace(ledger, vault, &tokens, sealed).await;
        if !replaced.map_err(failed)? {
            // The person signed out in the meantime, or signed in again.
            return self.saved().await.map(|(saved, _)| saved);
        }
        Ok(tokens)
    }
}

/// Where someone's tokens are kept.
pub struct Place {
    server: String,
    owner: String,
}

impl Place {
    pub fn new(server: &str, owner: &str) -> Self {
        Self {
            server: server.to_owned(),
            owner: owner.to_owned(),
        }
    }

    fn seal(&self) -> String {
        format!("{} {}", self.server, self.owner)
    }

    /// The tokens, also as the ledger has them.
    async fn load(&self, ledger: &Ledger, vault: &Vault) -> Result<Option<(Tokens, Vec<u8>)>> {
        let args = args![&self.server, &self.owner];
        let ledger = ledger.clone();
        let sealed: Option<Vec<u8>> = database(move || {
            ledger.read(move |db| {
                db.query(
                    "SELECT sealed FROM gateway_mcp_accounts WHERE server=?1 AND owner=?2",
                    args,
                )?
                .first()
                .map(|row| row.get(0))
                .transpose()
            })
        })
        .await?;
        // One that can't be read any more is as good as none: signing in again replaces it.
        Ok(sealed.and_then(|sealed| Some((vault.open(&self.seal(), &sealed).ok()?, sealed))))
    }

    /// Saves renewed tokens, if the old ones are still there.
    async fn replace(
        &self,
        ledger: &Ledger,
        vault: &Vault,
        tokens: &Tokens,
        old: Vec<u8>,
    ) -> Result<bool> {
        let sealed = vault.seal(&self.seal(), tokens)?;
        let args = args![&self.server, &self.owner, old, sealed, now_ms()];
        let ledger = ledger.clone();
        database(move || {
            ledger.write(move |db| {
                let replaced = db.execute(
                    "UPDATE gateway_mcp_accounts SET sealed=?4, updated_ms=?5
                     WHERE server=?1 AND owner=?2 AND sealed=?3",
                    args,
                )?;
                Ok(replaced > 0)
            })
        })
        .await
    }

    async fn save(&self, ledger: &Ledger, vault: &Vault, tokens: Tokens) -> Result<()> {
        let sealed = vault.seal(&self.seal(), &tokens)?;
        let args = args![&self.server, &self.owner, sealed, now_ms()];
        let ledger = ledger.clone();
        database(move || {
            ledger.write(move |db| {
                db.execute(
                    "INSERT INTO gateway_mcp_accounts VALUES (?1,?2,?3,?4)
                     ON CONFLICT (server, owner) DO UPDATE
                     SET sealed=excluded.sealed, updated_ms=excluded.updated_ms",
                    args,
                )?;
                Ok(())
            })
        })
        .await
    }
}

const REFUSED_TOKEN: &str = "it didn't accept the token";

/// A token that someone entered for the server at this address.
fn entered(url: &str, token: &str) -> Tokens {
    Tokens {
        access: token.to_owned(),
        refresh: None,
        expires_ms: None,
        token_url: String::new(),
        resource: url.to_owned(),
        client: Registration {
            issuer: String::new(),
            client_id: String::new(),
            secret: None,
            redirect_uri: String::new(),
        },
        scope: None,
        names_resource: true,
    }
}

/// Keeps a token that someone entered.
pub async fn keep_token(
    ledger: &Ledger,
    vault: &Vault,
    whose: &Invitation,
    server: &Server,
    token: &str,
) -> Result<()> {
    let tokens = entered(server.url.as_deref().unwrap_or_default(), token);
    Place::new(&whose.server, &whose.owner)
        .save(ledger, vault, tokens)
        .await
}

/// The servers that someone has signed in to.
pub fn signed_in(ledger: &Ledger, owner: &str) -> Result<Vec<String>> {
    let args = args![owner];
    ledger.read(move |db| {
        db.query(
            "SELECT server FROM gateway_mcp_accounts WHERE owner=?1 ORDER BY server",
            args,
        )?
        .iter()
        .map(|row| row.get(0))
        .collect()
    })
}

/// Removes the sign-ins of a key or user that is gone.
pub fn forget_owner(db: &mut Db, owner: &str) -> Result<()> {
    db.execute(
        "DELETE FROM gateway_mcp_accounts WHERE owner=?1",
        args![owner],
    )?;
    Ok(())
}

pub fn sign_out(ledger: &Ledger, server: &str, owner: &str) -> Result<bool> {
    let args = args![server, owner];
    ledger.write(move |db| {
        Ok(db.execute(
            "DELETE FROM gateway_mcp_accounts WHERE server=?1 AND owner=?2",
            args,
        )? > 0)
    })
}

/// The sign-in server said no, so asking again doesn't help.
#[derive(Debug)]
struct Refused {
    code: String,
    detail: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(format!("{} {}", self.code, self.detail).trim())
    }
}

impl std::error::Error for Refused {}

/// Whether the sign-in server has forgotten the gateway, as some do with clients that registered
/// themselves.
fn is_unknown_client(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Refused>()
        .is_some_and(|refused| refused.code == "invalid_client")
}

/// Asks for tokens for a server, and says whether that server was named. Some sign-in servers,
/// such as Microsoft Entra, refuse requests that name it.
async fn token_for(
    http: &reqwest::Client,
    url: &str,
    client: &Registration,
    form: &[(&str, &str)],
    resource: Option<&str>,
) -> Result<(Value, bool)> {
    if let Some(resource) = resource {
        let mut named = form.to_vec();
        named.push(("resource", resource));
        let err = match token(http, url, client, &named).await {
            Ok(answer) => return Ok((answer, true)),
            Err(err) => err,
        };
        let other =
            |refused: &Refused| matches!(refused.code.as_str(), "invalid_grant" | "invalid_client");
        if err.downcast_ref::<Refused>().is_none_or(other) {
            return Err(err);
        }
    }
    Ok((token(http, url, client, form).await?, false))
}

fn encoded(form: &[(&str, &str)]) -> Result<String> {
    Ok(reqwest::Url::parse_with_params("http://x", form)?
        .query()
        .unwrap_or_default()
        .to_owned())
}

/// Asks a sign-in server for tokens.
async fn token(
    http: &reqwest::Client,
    url: &str,
    client: &Registration,
    form: &[(&str, &str)],
) -> Result<Value> {
    let mut form = form.to_vec();
    let encode = |text: &str| -> Result<String> { Ok(encoded(&[("", text)])?[1..].to_owned()) };
    let ask = |form: Vec<(&str, &str)>, basic: Option<(String, String)>| {
        let body = encoded(&form);
        async move {
            let mut call = http
                .post(url)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ACCEPT, "application/json")
                .timeout(ANSWER)
                .body(body?);
            if let Some((name, secret)) = basic {
                call = call.basic_auth(name, Some(secret));
            }
            let answer = call
                .send()
                .await
                .map_err(reqwest::Error::without_url)
                .context("the sign-in server didn't answer")?;
            let status = answer.status();
            let body = answer.bytes().await.unwrap_or_default();
            // GitHub answers as a form unless asked otherwise, and gives errors status 200.
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            anyhow::Ok((status, value))
        }
    };
    form.push(("client_id", &client.client_id));
    let (mut status, mut value) = match &client.secret {
        None => ask(form.clone(), None).await?,
        Some(secret) => {
            let mut with_secret = form.clone();
            with_secret.push(("client_secret", secret));
            ask(with_secret, None).await?
        }
    };
    // Some servers take the secret only in the header.
    let unknown = value["error"] == "invalid_client" || status.as_u16() == 401;
    if let Some(secret) = client.secret.as_ref().filter(|_| unknown) {
        let basic = (encode(&client.client_id)?, encode(secret)?);
        form.pop();
        (status, value) = ask(form, Some(basic)).await?;
    }
    if let Some(error) = value["error"].as_str() {
        let detail = value["error_description"].as_str().unwrap_or_default();
        return Err(Refused {
            code: error.to_owned(),
            detail: detail.to_owned(),
        }
        .into());
    }
    ensure!(
        status.is_success(),
        "the sign-in server answered with HTTP status {}",
        status.as_u16()
    );
    Ok(value)
}

fn read_tokens(
    answer: &Value,
    refresh: Option<String>,
    token_url: String,
    resource: String,
    client: Registration,
    scope: Option<String>,
) -> Result<Tokens> {
    let text = |name: &str| answer[name].as_str().map(str::to_owned);
    let access = text("access_token").context("the sign-in server sent no access token")?;
    ensure!(
        text("token_type").is_none_or(|kind| kind.eq_ignore_ascii_case("bearer")),
        "the sign-in server sent a kind of token that RelayOrb can't use"
    );
    Ok(Tokens {
        access,
        // Servers that rotate them send a new one. The others go on with the old one.
        refresh: text("refresh_token").or(refresh),
        expires_ms: answer["expires_in"]
            .as_i64()
            .or_else(|| answer["expires_in"].as_str()?.parse().ok())
            .map(|seconds| now_ms().saturating_add(seconds.saturating_mul(1000))),
        token_url,
        resource,
        client,
        scope: text("scope").or(scope),
        names_resource: true,
    })
}

/// Where to sign in to a server.
#[derive(Clone, Debug)]
struct Authority {
    issuer: String,
    authorize_url: String,
    token_url: String,
    register_url: Option<String>,
    resource: String,
    /// Whether the server says what sign-ins to it are for. One that doesn't is older than the
    /// rule that requests name it.
    is_described: bool,
    scope: Option<String>,
    /// Whether it reads a client's description from the client's own address.
    reads_documents: bool,
    says_issuer: bool,
    knows_pkce: bool,
}

/// One parameter of a `WWW-Authenticate: Bearer` header.
fn challenge(headers: &HeaderMap, name: &str) -> Option<String> {
    let header = headers.get(header::WWW_AUTHENTICATE)?.to_str().ok()?;
    let mut rest = header;
    loop {
        let place = rest.find(name)?;
        let starts = place == 0 || matches!(rest.as_bytes()[place - 1], b' ' | b',' | b'\t');
        rest = &rest[place + name.len()..];
        let Some(value) = rest.trim_start().strip_prefix('=').filter(|_| starts) else {
            continue;
        };
        let value = value.trim_start();
        return Some(match value.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next()?.to_owned(),
            None => value.split([',', ' ']).next()?.to_owned(),
        });
    }
}

/// Secrets go to these addresses, so they must be safe ones.
fn safe(url: &str, near: &reqwest::Url) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("{url} isn't a valid URL"))?;
    ensure!(
        parsed.scheme() == "https"
            || (parsed.scheme() == "http" && is_loopback(&parsed) && is_loopback(near)),
        "the sign-in address {url} doesn't use https"
    );
    Ok(parsed)
}

async fn document(http: &reqwest::Client, url: reqwest::Url) -> Option<Value> {
    let answer = http
        .get(url)
        .header(header::ACCEPT, "application/json")
        .timeout(ANSWER)
        .send()
        .await
        .ok()?;
    if !answer.status().is_success() {
        return None;
    }
    let body = answer.bytes().await.ok()?;
    serde_json::from_slice(&body).ok().filter(Value::is_object)
}

fn well_known(base: &reqwest::Url, name: &str, with_path: bool) -> reqwest::Url {
    let path = base.path().trim_end_matches('/');
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    url.set_path(&format!(
        "/.well-known/{name}{}",
        if with_path { path } else { "" }
    ));
    url
}

impl Authority {
    async fn find(http: &reqwest::Client, server: &str, oauth: &Oauth) -> Result<Self> {
        let server = reqwest::Url::parse(server)?;
        let hello = wire::request(
            &json!(1),
            "initialize",
            json!({"protocolVersion":wire::LEGACY[0],"capabilities":{},
                "clientInfo":{"name":"relayorb","version":env!("CARGO_PKG_VERSION")}}),
        );
        let answer = http
            .post(server.clone())
            .header(header::ACCEPT, "application/json, text/event-stream")
            .timeout(ANSWER)
            .json(&hello)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("the server didn't answer")?;
        let headers = answer.headers().clone();
        drop(answer);
        let mut places = Vec::new();
        if let Some(url) = challenge(&headers, "resource_metadata") {
            places.push(safe(&url, &server)?);
        }
        places.push(well_known(&server, "oauth-protected-resource", true));
        places.push(well_known(&server, "oauth-protected-resource", false));
        let mut described = None;
        for place in places {
            described = document(http, place).await;
            if described.is_some() {
                break;
            }
        }
        let mut resource = server.to_string();
        if server.path() == "/" {
            resource.truncate(resource.trim_end_matches('/').len());
        }
        let mut issuer = None;
        let mut scope = challenge(&headers, "scope");
        if let Some(described) = &described {
            if let Some(named) = described["resource"].as_str() {
                ensure!(
                    covers(named, &server),
                    "the server says that sign-ins are for {named}, which is another server"
                );
                named.clone_into(&mut resource);
            }
            issuer = described["authorization_servers"][0]
                .as_str()
                .map(str::to_owned);
            scope = scope.or_else(|| {
                let scopes = described["scopes_supported"].as_array()?;
                let scopes: Vec<&str> = scopes.iter().filter_map(Value::as_str).collect();
                (!scopes.is_empty()).then(|| scopes.join(" "))
            });
        }
        // Before there was such a description, the server itself was where people signed in.
        let origin = server.origin().ascii_serialization();
        let named = issuer.is_some();
        let issuer = issuer.unwrap_or_else(|| origin.clone());
        let base = safe(&issuer, &server)?;
        let mut metadata = None;
        let mut appended = base.clone();
        appended.set_path(&format!(
            "{}/.well-known/openid-configuration",
            base.path().trim_end_matches('/')
        ));
        for place in [
            well_known(&base, "oauth-authorization-server", true),
            well_known(&base, "openid-configuration", true),
            appended,
        ] {
            if let Some(found) = document(http, place).await {
                if found["issuer"]
                    .as_str()
                    .map(|issuer| issuer.trim_end_matches('/'))
                    == Some(issuer.trim_end_matches('/'))
                {
                    metadata = Some(found);
                    break;
                }
            }
        }
        let own =
            |name: &str| -> Option<String> { metadata.as_ref()?[name].as_str().map(str::to_owned) };
        let guess = |path: &str| (!named && metadata.is_none()).then(|| format!("{origin}{path}"));
        let lost = || {
            format!(
                "{issuer} doesn't describe how to sign in. Set oauth.authorize_url and \
                 oauth.token_url"
            )
        };
        let authorize_url = oauth
            .authorize_url
            .clone()
            .or_else(|| own("authorization_endpoint"))
            .or_else(|| guess("/authorize"))
            .with_context(lost)?;
        let token_url = oauth
            .token_url
            .clone()
            .or_else(|| own("token_endpoint"))
            .or_else(|| guess("/token"))
            .with_context(lost)?;
        let register_url = own("registration_endpoint").or_else(|| guess("/register"));
        for url in [&authorize_url, &token_url]
            .into_iter()
            .chain(&register_url)
        {
            safe(url, &server)?;
        }
        let flag = |name: &str| metadata.as_ref().is_some_and(|it| it[name] == true);
        Ok(Self {
            authorize_url,
            token_url,
            register_url,
            resource,
            is_described: described.is_some(),
            scope,
            reads_documents: flag("client_id_metadata_document_supported"),
            says_issuer: flag("authorization_response_iss_parameter_supported"),
            knows_pkce: metadata.as_ref().is_none_or(|metadata| {
                let methods = metadata["code_challenge_methods_supported"].as_array();
                methods.is_some_and(|methods| methods.iter().any(|method| method == "S256"))
            }),
            issuer: own("issuer").unwrap_or(issuer),
        })
    }

    /// The gateway as a client of this sign-in server.
    async fn client(
        &self,
        http: &reqwest::Client,
        ledger: &Ledger,
        vault: &Vault,
        oauth: &Oauth,
        public_url: &str,
    ) -> Result<Registration> {
        let redirect_uri = format!("{public_url}/admin/mcp/callback");
        if let Some(client_id) = &oauth.client_id {
            let secret = oauth.client_secret_env.as_deref().map(config::secret);
            return Ok(Registration {
                issuer: self.issuer.clone(),
                client_id: client_id.clone(),
                secret: secret.transpose()?,
                redirect_uri,
            });
        }
        if self.reads_documents && public_url.starts_with("https://") {
            return Ok(Registration {
                issuer: self.issuer.clone(),
                client_id: format!("{public_url}{DOCUMENT}"),
                secret: None,
                redirect_uri,
            });
        }
        // Registering once is enough for everyone who signs in there.
        let place = client_place(&self.issuer, &redirect_uri);
        if let Some((client, expires)) = known_client(ledger, vault, &place).await? {
            if expires.is_none_or(|expires| expires > now_ms() + SIGN_IN_MS) {
                return Ok(client);
            }
        }
        let url = self.register_url.as_ref().with_context(|| {
            format!(
                "{} doesn't let clients register themselves. Make an OAuth app there with the \
                 redirect address {redirect_uri}, and set oauth.client_id and \
                 oauth.client_secret_env",
                self.issuer
            )
        })?;
        let local = reqwest::Url::parse(public_url).is_ok_and(|url| is_loopback(&url));
        let answer = http
            .post(url)
            .timeout(ANSWER)
            .json(&description(
                &redirect_uri,
                if local { "native" } else { "web" },
            ))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("the sign-in server didn't answer")?;
        let status = answer.status();
        let answer: Value = answer.json().await.unwrap_or(Value::Null);
        let client_id = answer["client_id"].as_str().filter(|_| status.is_success());
        let client_id = client_id.with_context(|| {
            let reason = answer["error_description"]
                .as_str()
                .or(answer["error"].as_str())
                .unwrap_or(status.as_str());
            format!(
                "{} didn't register RelayOrb as a client: {reason}",
                self.issuer
            )
        })?;
        let client = Registration {
            issuer: self.issuer.clone(),
            client_id: client_id.to_owned(),
            secret: answer["client_secret"].as_str().map(str::to_owned),
            redirect_uri,
        };
        let expires = answer["client_secret_expires_at"]
            .as_i64()
            .filter(|seconds| *seconds > 0)
            .map(|seconds| seconds.saturating_mul(1000));
        let sealed = vault.seal(&place, &(&client, expires))?;
        let args = args![&place, sealed, now_ms()];
        let ledger = ledger.clone();
        database(move || {
            ledger.write(move |db| {
                db.execute(
                    "INSERT INTO gateway_mcp_accounts VALUES (?1,'client',?2,?3)
                     ON CONFLICT (server, owner) DO UPDATE
                     SET sealed=excluded.sealed, updated_ms=excluded.updated_ms",
                    args,
                )?;
                Ok(())
            })
        })
        .await?;
        Ok(client)
    }
}

/// Where the ledger keeps the gateway's own registration at a sign-in server.
fn client_place(issuer: &str, redirect_uri: &str) -> String {
    format!("{issuer} {redirect_uri}")
}

async fn known_client(
    ledger: &Ledger,
    vault: &Vault,
    place: &str,
) -> Result<Option<(Registration, Option<i64>)>> {
    let args = args![place];
    let ledger = ledger.clone();
    let sealed: Option<Vec<u8>> = database(move || {
        ledger.read(move |db| {
            db.query(
                "SELECT sealed FROM gateway_mcp_accounts WHERE server=?1 AND owner='client'",
                args,
            )?
            .first()
            .map(|row| row.get(0))
            .transpose()
        })
    })
    .await?;
    Ok(sealed.and_then(|sealed| vault.open(place, &sealed).ok()))
}

/// Forgets a registration that the sign-in server doesn't know any more.
async fn forget_client(ledger: &Ledger, vault: &Vault, client: &Registration) -> Result<()> {
    let place = client_place(&client.issuer, &client.redirect_uri);
    let known = known_client(ledger, vault, &place).await?;
    // There may be a new one already.
    if known.is_some_and(|(known, _)| known.client_id == client.client_id) {
        let ledger = ledger.clone();
        database(move || sign_out(&ledger, &place, "client")).await?;
    }
    Ok(())
}

/// Makes the next sign-in to a server register the gateway again. Says whether it had registered.
pub async fn forget_registration(
    http: &reqwest::Client,
    ledger: &Ledger,
    server: &Server,
    public_url: &str,
) -> Result<bool> {
    let oauth = server
        .oauth
        .as_ref()
        .context("this server has no sign-in")?;
    let url = server.url.as_deref().unwrap_or_default();
    let authority = Authority::find(http, url, oauth).await?;
    let place = client_place(
        &authority.issuer,
        &format!("{public_url}/admin/mcp/callback"),
    );
    let ledger = ledger.clone();
    database(move || sign_out(&ledger, &place, "client")).await
}

/// Where the gateway describes itself to sign-in servers that read such documents.
pub const DOCUMENT: &str = "/admin/mcp/client.json";

pub fn description(redirect_uri: &str, kind: &str) -> Value {
    json!({
        "client_name": "RelayOrb",
        "client_uri": "https://relayorb.com",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": kind,
    })
}

/// Whether tokens for this resource are meant for a server at this address.
fn covers(resource: &str, server: &reqwest::Url) -> bool {
    reqwest::Url::parse(resource).is_ok_and(|resource| {
        let path = resource.path().trim_end_matches('/');
        resource.origin() == server.origin()
            && server
                .path()
                .strip_prefix(path)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// A sign-in that someone has begun in a browser.
#[derive(Serialize, Deserialize)]
struct Begun {
    server: String,
    owner: String,
    /// Ties the answer to the browser that began.
    browser: String,
    verifier: String,
    token_url: String,
    resource: String,
    scope: Option<String>,
    client: Registration,
    says_issuer: bool,
    #[serde(default = "yes")]
    names_resource: bool,
}

const INVITED: &str = "mcp invitation";
const BEGUN: &str = "mcp sign-in";

/// Keeps something under a random name that works once, or until it's too old.
async fn keep(
    ledger: &Ledger,
    vault: &Vault,
    kind: &'static str,
    it: &impl Serialize,
) -> Result<String> {
    let secret = generate();
    let sealed = URL_SAFE_NO_PAD.encode(vault.seal(kind, it)?);
    let args = args![&digest(&secret), kind, sealed, now_ms() + SIGN_IN_MS];
    let ledger = ledger.clone();
    database(move || {
        ledger.write(move |db| {
            db.execute(
                "DELETE FROM gateway_sessions WHERE kind=?1 AND expires_ms < ?2",
                args![kind, now_ms()],
            )?;
            db.execute("INSERT INTO gateway_sessions VALUES (?1,?2,?3,?4)", args)?;
            Ok(())
        })
    })
    .await?;
    Ok(secret)
}

async fn find<T: serde::de::DeserializeOwned>(
    ledger: &Ledger,
    vault: &Vault,
    kind: &'static str,
    secret: &str,
    use_up: bool,
) -> Result<T> {
    let args = args![&digest(secret), kind, now_ms()];
    let ledger = ledger.clone();
    let found: Option<String> = database(move || {
        let sql = "FROM gateway_sessions WHERE digest=?1 AND kind=?2 AND expires_ms > ?3";
        if use_up {
            ledger.write(move |db| {
                db.query(&format!("DELETE {sql} RETURNING member"), args)?
                    .first()
                    .map(|row| row.get(0))
                    .transpose()
            })
        } else {
            ledger.read(move |db| {
                db.query(&format!("SELECT member {sql}"), args)?
                    .first()
                    .map(|row| row.get(0))
                    .transpose()
            })
        }
    })
    .await?;
    let found = found.context("This link has been used or is too old. Ask for a new one.")?;
    vault.open(kind, &URL_SAFE_NO_PAD.decode(found)?)
}

/// Someone who may sign in to a server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Invitation {
    pub server: String,
    pub owner: String,
}

impl Invitation {
    /// The secret part of a link that lets its holder sign in.
    pub async fn write(&self, ledger: &Ledger, vault: &Vault) -> Result<String> {
        keep(ledger, vault, INVITED, self).await
    }

    pub async fn read(ledger: &Ledger, vault: &Vault, secret: &str) -> Result<Self> {
        find(ledger, vault, INVITED, secret, false).await
    }
}

/// Begins a sign-in. Returns where to send the browser, and what it must remember.
pub async fn begin(
    http: &reqwest::Client,
    ledger: &Ledger,
    vault: &Vault,
    invitation: Invitation,
    server: &Server,
    public_url: &str,
) -> Result<(String, String)> {
    let oauth = server
        .oauth
        .as_ref()
        .context("this server has no sign-in")?;
    let url = server.url.as_deref().unwrap_or_default();
    let authority = Authority::find(http, url, oauth).await?;
    // A client that the admin registered by hand is their choice.
    ensure!(
        authority.knows_pkce || oauth.client_id.is_some(),
        "{} doesn't say that it protects sign-ins with PKCE. If you trust it, make an OAuth app \
         there and set oauth.client_id",
        authority.issuer
    );
    let client = authority
        .client(http, ledger, vault, oauth, public_url)
        .await?;
    let (browser, verifier) = (generate(), generate());
    let scope = match oauth.scopes.is_empty() {
        true => authority.scope.clone(),
        false => Some(oauth.scopes.join(" ")),
    };
    let names_resource = oauth.names_resource.unwrap_or(authority.is_described);
    let begun = Begun {
        server: invitation.server,
        owner: invitation.owner,
        browser: browser.clone(),
        verifier: verifier.clone(),
        token_url: authority.token_url,
        resource: authority.resource.clone(),
        scope: scope.clone(),
        client: client.clone(),
        says_issuer: authority.says_issuer,
        names_resource,
    };
    let state = keep(ledger, vault, BEGUN, &begun).await?;
    let challenge = URL_SAFE_NO_PAD.encode(digest(&verifier));
    let mut url = reqwest::Url::parse(&authority.authorize_url)?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &client.client_id)
            .append_pair("redirect_uri", &client.redirect_uri)
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        if names_resource {
            query.append_pair("resource", &authority.resource);
        }
        if let Some(scope) = &scope {
            query.append_pair("scope", scope);
        }
    }
    Ok((url.into(), browser))
}

/// What the sign-in server sends the browser back with.
#[derive(Deserialize)]
pub struct Return {
    code: Option<String>,
    state: Option<String>,
    iss: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Finishes a sign-in, and says to which server and whose it was.
pub async fn finish(
    http: &reqwest::Client,
    ledger: &Ledger,
    vault: &Vault,
    answer: Return,
    browser: Option<String>,
) -> Result<Invitation> {
    let state = answer
        .state
        .context("The answer is incomplete. Try again.")?;
    let begun: Begun = find(ledger, vault, BEGUN, &state, true).await?;
    ensure!(
        browser
            .is_some_and(|browser| config::matches_key(&digest(&browser), &digest(&begun.browser))),
        "This sign-in began in another browser. Open the link again in this one."
    );
    match &answer.iss {
        Some(issuer) => ensure!(
            *issuer == begun.client.issuer,
            "The answer comes from another sign-in server than expected, so it isn't used."
        ),
        None => ensure!(
            !begun.says_issuer,
            "The answer doesn't say which sign-in server it's from, so it isn't used."
        ),
    }
    if let Some(error) = answer.error {
        let detail = answer.error_description.unwrap_or_default();
        if error == "invalid_client" || error == "unauthorized_client" {
            forget_client(ledger, vault, &begun.client).await?;
        }
        let hint = match error.as_str() {
            "invalid_target" | "invalid_request" if begun.names_resource => {
                " Some sign-in servers refuse requests that name the MCP server. For those, an \
                 admin can set oauth.names_resource to false."
            }
            _ => "",
        };
        bail!("The sign-in was refused: {error} {detail}{hint}");
    }
    let code = answer
        .code
        .context("The answer is incomplete. Try again.")?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", &begun.client.redirect_uri),
        ("code_verifier", &begun.verifier),
    ];
    let wanted = begun.names_resource.then_some(begun.resource.as_str());
    let answer = token_for(http, &begun.token_url, &begun.client, &form, wanted).await;
    let (answer, names_resource) = match answer {
        Err(err) if is_unknown_client(&err) => {
            forget_client(ledger, vault, &begun.client).await?;
            bail!(
                "The sign-in server doesn't know RelayOrb any more: {err:#}. Open the link again \
                 to register it once more."
            );
        }
        answer => answer?,
    };
    let tokens = read_tokens(
        &answer,
        None,
        begun.token_url,
        begun.resource,
        begun.client,
        begun.scope,
    )?;
    let tokens = Tokens {
        names_resource,
        ..tokens
    };
    Place::new(&begun.server, &begun.owner)
        .save(ledger, vault, tokens)
        .await?;
    Ok(Invitation {
        server: begun.server,
        owner: begun.owner,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_are_read() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::WWW_AUTHENTICATE,
            r#"Bearer error="x", resource_metadata="https://a.b/c, d", scope=read"#
                .parse()
                .unwrap(),
        );
        let read = |name| challenge(&headers, name);
        assert_eq!(read("resource_metadata").unwrap(), "https://a.b/c, d");
        assert_eq!(read("scope").unwrap(), "read");
        assert_eq!(read("metadata"), None);
    }

    #[test]
    fn tokens_go_only_to_the_server_they_are_for() {
        let server = reqwest::Url::parse("https://a.b/tools/mcp").unwrap();
        for (resource, expected) in [
            ("https://a.b/tools/mcp", true),
            ("https://a.b/tools", true),
            ("https://a.b", true),
            ("https://a.b/", true),
            ("https://a.b/too", false),
            ("https://a.b.c", false),
            ("http://a.b/tools", false),
        ] {
            assert_eq!(covers(resource, &server), expected, "{resource}");
        }
    }
}

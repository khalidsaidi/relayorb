//! Single sign-on for the dashboard, with any OpenID Connect provider. `saml` has the other kind.
//!
//! Uses the authorization code flow with PKCE. The ID token comes straight from the provider over
//! TLS, which OpenID Connect accepts in place of checking its signature (Core 1.0, 3.1.3.7).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{bail, ensure, Context, Result};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{IntoResponse, Redirect, Response},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    config::{self, digest, Limits},
    http::Gateway,
    keys::generate,
    people::{Role, Team, TeamRole, User},
    saml::{self, Saml},
};
use crate::store::now_ms;

pub const SESSION: &str = "relayorb_session";
const LOGIN: &str = "relayorb_login";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sso {
    /// Shown on the sign-in button.
    #[serde(default = "default_name")]
    pub name: String,
    /// The provider's address, such as `https://accounts.google.com`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub issuer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_secret_env: String,
    /// For a provider that uses SAML, in place of the three above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saml: Option<Saml>,
    /// Where browsers reach this gateway. The provider sends them back to `/admin/callback` there.
    pub public_url: String,
    /// Anyone with an email address in these domains may sign in. Without any, only users that an
    /// admin added can.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_domains: BTreeSet<String>,
    /// Email addresses that are admins from their first sign-in.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub admins: BTreeSet<String>,
    /// The claim that lists a person's groups.
    #[serde(default = "default_groups")]
    pub groups_claim: String,
    /// Puts members of a group at the provider in a team here, and takes them out again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub team_groups: BTreeMap<String, String>,
    /// The role of a group's members at the provider: `admin` or `viewer`. Everyone else becomes a
    /// member at their next sign-in, apart from those in `admins`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_groups: BTreeMap<String, Role>,
    /// Accepts addresses that the provider doesn't say it verified. Only for providers where
    /// people can't choose their own address, such as a Microsoft Entra tenant you manage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_unverified_email: bool,
    /// Limits for people who sign in for the first time.
    #[serde(default, skip_serializing_if = "is_unlimited")]
    pub new_user_limits: Limits,
}

fn is_unlimited(limits: &Limits) -> bool {
    !limits.any()
}

fn default_name() -> String {
    "single sign-on".to_owned()
}

fn default_groups() -> String {
    "groups".to_owned()
}

impl Sso {
    pub fn validate(&self) -> Result<()> {
        let of_openid = [
            ("issuer", &self.issuer),
            ("client_id", &self.client_id),
            ("client_secret_env", &self.client_secret_env),
        ];
        for (field, value) in of_openid {
            ensure!(
                value.is_empty() == self.saml.is_some(),
                "sso needs issuer, client_id and client_secret_env for OpenID Connect, or saml \
                 alone. Look at {field}"
            );
        }
        if let Some(saml) = &self.saml {
            saml.validate()?;
        }
        let addresses = [("issuer", &self.issuer), ("public_url", &self.public_url)];
        for (field, value) in addresses {
            if field == "issuer" && self.saml.is_some() {
                continue;
            }
            let url = reqwest::Url::parse(value)
                .with_context(|| format!("sso.{field} is not a valid URL"))?;
            ensure!(is_safe(&url), "sso.{field} must use https");
            ensure!(
                field == "issuer" || url.path() == "/",
                "sso.public_url can't have a path; give the gateway a host name of its own"
            );
        }
        self.new_user_limits.check("sso's new_user_limits:")
    }

    /// The provider's address, where that is known.
    pub fn issuer(&self) -> Option<&str> {
        Some(self.issuer.as_str()).filter(|issuer| !issuer.is_empty())
    }

    fn reads_groups(&self) -> bool {
        !self.team_groups.is_empty() || !self.role_groups.is_empty()
    }

    fn redirect_uri(&self) -> String {
        format!("{}/admin/callback", self.public_url.trim_end_matches('/'))
    }

    /// Whether the config makes this person an admin.
    pub fn makes_admin(&self, email: &str) -> bool {
        self.admins
            .iter()
            .any(|admin| admin.eq_ignore_ascii_case(email))
    }

    fn admits(&self, email: &str) -> bool {
        self.makes_admin(email)
            || email.rsplit_once('@').is_some_and(|(_, domain)| {
                self.allowed_domains
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(domain))
            })
    }
}

#[derive(Deserialize)]
struct Provider {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

async fn discover(state: &Gateway, sso: &Sso) -> Result<Provider> {
    let issuer = sso.issuer.trim_end_matches('/');
    let url = format!("{issuer}/.well-known/openid-configuration");
    let found: Provider = state
        .client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .with_context(|| format!("read {url}"))?;
    ensure!(
        found.issuer.trim_end_matches('/') == issuer,
        "sso.issuer is {issuer}, but the provider there calls itself {}. Use that address",
        found.issuer
    );
    // The ID token is trusted because it comes over TLS, and the secret travels the same way.
    for address in [&found.authorization_endpoint, &found.token_endpoint]
        .into_iter()
        .chain(&found.userinfo_endpoint)
    {
        ensure!(
            reqwest::Url::parse(address).is_ok_and(|url| is_safe(&url)),
            "the sign-in provider at {issuer} names {address}, which isn't https"
        );
    }
    Ok(found)
}

pub fn is_safe(url: &reqwest::Url) -> bool {
    url.scheme() == "https" || (url.scheme() == "http" && config::is_loopback(url))
}

/// Sends the browser to the provider.
pub async fn login(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let Some(sso) = &state.file.sso else {
        return back("Single sign-on isn't set up on this gateway.");
    };
    if let Some(saml) = &sso.saml {
        return saml::login(&state, sso, saml).await.unwrap_or_else(|err| {
            eprintln!("relayorb gateway: single sign-on: {err:#}");
            back("The sign-in provider can't be used yet. The gateway's log says why.")
        });
    }
    let provider = match discover(&state, sso).await {
        Ok(provider) => provider,
        Err(err) => {
            eprintln!("relayorb gateway: single sign-on: {err:#}");
            return back("The sign-in provider didn't answer. The gateway's log says more.");
        }
    };
    // The cookie ties the answer to this browser. Nothing else has to be remembered.
    let (state_code, nonce, verifier) = (generate(), generate(), generate());
    let challenge = URL_SAFE_NO_PAD.encode(digest(&verifier));
    let url = reqwest::Url::parse_with_params(
        &provider.authorization_endpoint,
        [
            ("response_type", "code"),
            ("client_id", &sso.client_id),
            ("redirect_uri", &sso.redirect_uri()),
            ("scope", "openid email profile"),
            ("state", &state_code),
            ("nonce", &nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    );
    let Ok(url) = url else {
        return back("The sign-in provider's address isn't valid.");
    };
    with_cookie(
        Redirect::to(url.as_str()).into_response(),
        LOGIN,
        &format!("{state_code}.{nonce}.{verifier}"),
        600,
        is_secure(&headers, Some(sso)),
    )
}

#[derive(Deserialize)]
pub struct Answer {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Receives the browser back from the provider.
pub async fn callback(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(answer): Query<Answer>,
) -> Response {
    let sso = state.file.sso.as_ref();
    let Some(sso) = sso.filter(|sso| sso.saml.is_none()) else {
        return back("Single sign-on with OpenID Connect isn't set up on this gateway.");
    };
    match finish(&state, sso, &headers, answer).await {
        Ok(secret) => {
            let secure = is_secure(&headers, Some(sso));
            let response = with_session(Redirect::to("/admin").into_response(), &secret, secure);
            with_cookie(response, LOGIN, "", 0, secure)
        }
        Err(err) => {
            eprintln!("relayorb gateway: single sign-on: {err:#}");
            back(&err.to_string())
        }
    }
}

async fn finish(state: &Gateway, sso: &Sso, headers: &HeaderMap, answer: Answer) -> Result<String> {
    if let Some(error) = answer.error {
        let detail = answer.error_description.unwrap_or_default();
        bail!("The sign-in provider refused: {error} {detail}");
    }
    let sent = cookie(headers, LOGIN).context("This sign-in took too long. Try again.")?;
    let parts: Vec<&str> = sent.split('.').collect();
    let (Some(code), &[expected, nonce, verifier]) = (answer.code, parts.as_slice()) else {
        bail!("The sign-in provider's answer was incomplete. Try again.");
    };
    ensure!(
        answer.state.as_deref() == Some(expected),
        "This answer belongs to another sign-in. Try again."
    );
    let provider = discover(state, sso)
        .await
        .context("The sign-in provider didn't answer.")?;
    let claims = claims(state, sso, &provider, &code, verifier, nonce).await?;
    let email = claims["email"]
        .as_str()
        .context("The sign-in provider didn't share an email address. Allow the email scope.")?
        .to_ascii_lowercase();
    ensure!(
        sso.trust_unverified_email
            || claims["email_verified"] == true
            || claims["email_verified"] == "true",
        "The sign-in provider doesn't say that it verified {email}. If people there can't choose \
         their own address, set sso.trust_unverified_email."
    );
    admit(state, sso, email, &claims).await
}

/// Lets someone in whom the provider vouches for, with the teams and role that their groups give.
pub async fn admit(state: &Gateway, sso: &Sso, email: String, claims: &Value) -> Result<String> {
    let (ledger, config) = (state.ledger.clone(), state.config());
    let settings = sso.clone();
    let groups = groups(sso, claims);
    tokio::task::spawn_blocking(move || {
        let name = email.clone();
        let mut mapped = BTreeMap::new();
        for (group, team) in &settings.team_groups {
            if ledger.has_group::<Team>(team)? {
                mapped.insert(group.clone(), team.clone());
            } else {
                eprintln!(
                    "relayorb gateway: sso.team_groups names team {team}, which doesn't exist"
                );
            }
        }
        ledger.sign_in_with_sso(&config, &email, move |here, user, is_synced| {
            let mut user = match user {
                Some(user) => user,
                None if settings.admits(&name) => User {
                    limits: settings.new_user_limits.clone(),
                    ..User::default()
                },
                None => bail!("{name} has no access here yet. Ask an admin to add you."),
            };
            ensure!(!user.disabled, "{name}'s access was turned off.");
            // What the directory sends counts, because a sign-in can be without groups.
            let groups = groups.filter(|_| !is_synced);
            if let Some(groups) = groups.as_ref().filter(|_| !settings.role_groups.is_empty()) {
                let has = |role| {
                    let mut all = settings.role_groups.iter();
                    all.any(|(group, given)| *given == role && groups.contains(group))
                };
                user.role = match (has(Role::Admin), has(Role::Viewer)) {
                    (true, _) => Role::Admin,
                    (_, true) => Role::Viewer,
                    _ => Role::Member,
                };
            }
            if settings.makes_admin(&name) || settings.makes_admin(here) {
                user.role = Role::Admin;
            }
            if let Some(groups) = groups {
                let teams: BTreeSet<&String> = mapped
                    .iter()
                    .filter(|(group, _)| groups.contains(*group))
                    .map(|(_, team)| team)
                    .collect();
                for team in mapped.values().filter(|team| !teams.contains(team)) {
                    user.teams.remove(team);
                }
                for team in teams {
                    user.teams.entry(team.clone()).or_insert(TeamRole::Member);
                }
            }
            Ok(user)
        })
    })
    .await?
}

fn too_many_groups(sso: &Sso, claims: &Value) -> bool {
    !claims["_claim_names"][&sso.groups_claim].is_null()
        || claims["hasgroups"] == true
        || claims["hasgroups"] == "true"
}

/// The groups that the provider says someone is in. Many leave the claim out when there are none.
/// None if it says that there are too many to list.
fn groups(sso: &Sso, claims: &Value) -> Option<BTreeSet<String>> {
    match &claims[&sso.groups_claim] {
        Value::Array(groups) => Some(
            groups
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ),
        Value::String(group) => Some([group.clone()].into()),
        _ if too_many_groups(sso, claims) => {
            if sso.reads_groups() {
                eprintln!(
                    "relayorb gateway: single sign-on: the provider says someone is in too many \
                     groups to list, so their teams and role stay as they are"
                );
            }
            None
        }
        _ => Some(BTreeSet::new()),
    }
}

/// Trades the code for an ID token and checks that it's meant for this sign-in.
async fn claims(
    state: &Gateway,
    sso: &Sso,
    provider: &Provider,
    code: &str,
    verifier: &str,
    nonce: &str,
) -> Result<Value> {
    let secret = config::secret(&sso.client_secret_env)?;
    let redirect_uri = sso.redirect_uri();
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &redirect_uri),
        ("code_verifier", verifier),
        ("client_id", &sso.client_id),
    ];
    let methods = &provider.token_endpoint_auth_methods_supported;
    let basic = methods.is_empty() || methods.iter().any(|name| name == "client_secret_basic");
    let mut request = state.client.post(&provider.token_endpoint);
    if basic {
        let encode = |text: &str| -> String {
            reqwest::Url::parse_with_params("http://x", [("", text)])
                .ok()
                .and_then(|url| url.query().map(|query| query[1..].to_owned()))
                .unwrap_or_default()
        };
        request = request.basic_auth(encode(&sso.client_id), Some(encode(&secret)));
    } else {
        form.push(("client_secret", &secret));
    }
    let body = reqwest::Url::parse_with_params("http://x", &form)?
        .query()
        .unwrap_or_default()
        .to_owned();
    let response = request
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT, "application/json")
        .body(body)
        .send()
        .await
        .context("The sign-in provider didn't answer.")?;
    let status = response.status();
    let tokens: Value = response
        .json()
        .await
        .context("The sign-in provider's answer wasn't JSON.")?;
    ensure!(
        status.is_success(),
        "The sign-in provider refused this gateway ({}). Check sso.client_id and the secret in {}.",
        tokens["error"].as_str().unwrap_or(status.as_str()),
        sso.client_secret_env
    );
    let payload = tokens["id_token"]
        .as_str()
        .and_then(|token| token.split('.').nth(1))
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok())
        .context("The sign-in provider sent no ID token.")?;
    let mut claims: Value = serde_json::from_slice(&payload)?;
    let audience = &claims["aud"];
    let for_us = audience == &sso.client_id
        || audience
            .as_array()
            .is_some_and(|all| all.len() == 1 && all[0] == sso.client_id.as_str());
    ensure!(
        claims["iss"].as_str().map(|iss| iss.trim_end_matches('/'))
            == Some(provider.issuer.trim_end_matches('/'))
            && for_us
            && claims["nonce"] == nonce
            && claims["exp"]
                .as_i64()
                .is_some_and(|exp| exp * 1000 > now_ms() - 60_000),
        "The sign-in provider's answer isn't meant for this sign-in. Try again."
    );
    let wants_groups = sso.reads_groups() && claims[&sso.groups_claim].is_null();
    if claims["email"].is_null()
        || (claims["email_verified"].is_null() && !sso.trust_unverified_email)
        || wants_groups
    {
        if let (Some(url), Some(token)) =
            (&provider.userinfo_endpoint, tokens["access_token"].as_str())
        {
            let answer = state.client.get(url).bearer_auth(token).send().await;
            let more: Value = match answer.and_then(reqwest::Response::error_for_status) {
                Ok(answer) => answer.json().await?,
                Err(_) if wants_groups && !too_many_groups(sso, &claims) => {
                    bail!("The sign-in provider didn't say which groups you are in. Try again.")
                }
                Err(_) => return Ok(claims),
            };
            ensure!(
                more["sub"] == claims["sub"],
                "The sign-in provider answered for someone else."
            );
            // Whether an address is verified counts only for that same address.
            let (sent, known) = (claims["email"].as_str(), more["email"].as_str());
            let same = sent
                .zip(known)
                .is_some_and(|(sent, known)| sent.eq_ignore_ascii_case(known));
            if claims["email"].is_null() {
                claims["email"] = more["email"].clone();
                claims["email_verified"] = more["email_verified"].clone();
            } else if same && claims["email_verified"].is_null() {
                claims["email_verified"] = more["email_verified"].clone();
            }
            for field in [sso.groups_claim.as_str(), "_claim_names", "hasgroups"] {
                if claims[field].is_null() {
                    claims[field] = more[field].clone();
                }
            }
        }
    }
    Ok(claims)
}

/// Returns to the dashboard, which shows the message.
pub fn back(message: &str) -> Response {
    let url = reqwest::Url::parse_with_params("http://x/admin", [("error", message)]);
    let path = url
        .ok()
        .and_then(|url| Some(format!("/admin#{}", url.query()?)))
        .unwrap_or_else(|| "/admin".to_owned());
    Redirect::to(&path).into_response()
}

pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(found, value)| *found == name && !value.is_empty())
        .map(|(_, value)| value.to_owned())
}

pub fn with_cookie(
    mut response: Response,
    name: &str,
    value: &str,
    seconds: u32,
    secure: bool,
) -> Response {
    let secure = if secure { "; Secure" } else { "" };
    let cookie =
        format!("{name}={value}; Path=/admin; HttpOnly; SameSite=Lax; Max-Age={seconds}{secure}");
    if let Ok(cookie) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// Whether the browser came over https, as the config or the proxy in front says.
pub fn is_secure(headers: &HeaderMap, sso: Option<&Sso>) -> bool {
    sso.is_some_and(|sso| sso.public_url.starts_with("https:"))
        || headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
}

pub fn with_session(response: Response, secret: &str, secure: bool) -> Response {
    with_cookie(response, SESSION, secret, 12 * 3600, secure)
}

pub fn without_session(response: Response) -> Response {
    with_cookie(response, SESSION, "", 0, false)
}

/// Checks the provider's address before anyone tries to sign in.
pub async fn check(state: &Gateway) {
    if let Some(sso) = &state.file.sso {
        let found = match &sso.saml {
            Some(saml) => saml::check(state, sso, saml).await,
            None => discover(state, sso).await.map(|_| ()),
        };
        if let Err(err) = found {
            eprintln!("Single sign-on won't work yet: {err:#}");
        }
    }
}

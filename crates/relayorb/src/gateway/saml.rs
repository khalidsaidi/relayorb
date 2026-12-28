//! Single sign-on with SAML 2.0, for identity providers that don't speak OpenID Connect.
//!
//! The browser goes to the provider with a request, and comes back with a signed answer. The ID of
//! the request is the digest of a secret that only this browser has, in a cookie. So an answer
//! counts once, in the browser that asked for it, and nothing has to be remembered here.

use std::{path::PathBuf, sync::Arc};

use anyhow::{bail, ensure, Context, Result};
use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use samael::{
    prelude::{
        Binding, Certificate, DecryptionConfig, EntityDescriptor, ExpectedRequest, PrivateKey,
        ServiceProvider, SigningCredentials, ToXmlDocument, VerifiedAssertion,
    },
    schema::Response as Answered,
    service_provider::SpConfig,
    SignedDuration,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    config::digest,
    http::Gateway,
    keys::generate,
    sso::{self, is_safe, Sso},
};

const LOGIN: &str = "relayorb_saml";
/// Where the provider's answers arrive. The same address names the gateway and describes it.
pub const PATH: &str = "/admin/saml";
/// How long someone may take to sign in.
const PATIENCE: u32 = 600;

/// What providers call the email address when nobody chose a name.
const EMAIL: [&str; 5] = [
    "email",
    "mail",
    "emailAddress",
    "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress",
    "urn:oid:0.9.2342.19200300.100.1.3",
];
/// What Microsoft calls the groups, and the link that it sends when there are too many of them.
const MICROSOFT_GROUPS: &str = "http://schemas.microsoft.com/ws/2008/06/identity/claims/groups";
const MICROSOFT_LINK: &str = "http://schemas.microsoft.com/claims/groups.link";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Saml {
    /// Where the provider describes itself, with its address and certificates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_url: Option<String>,
    /// A file with the same, for providers that only offer it as a download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_file: Option<PathBuf>,
    /// The name of this gateway at the provider. Usually the address where its answers arrive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    /// The attribute with a person's email address, if it has an unusual name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_attribute: Option<String>,
    /// A certificate and its key, both as PEM. Then requests are signed, and answers can come
    /// encrypted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
}

impl Saml {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.metadata_url.is_some() != self.metadata_file.is_some(),
            "sso.saml needs either metadata_url or metadata_file"
        );
        if let Some(url) = &self.metadata_url {
            let url =
                reqwest::Url::parse(url).context("sso.saml.metadata_url isn't a valid URL")?;
            // It says whose signatures count.
            ensure!(is_safe(&url), "sso.saml.metadata_url must use https");
        }
        ensure!(
            self.certificate_file.is_some() == self.key_file.is_some(),
            "sso.saml needs certificate_file and key_file together"
        );
        Ok(())
    }
}

/// This gateway, as a provider sees it.
fn ourselves(sso: &Sso, saml: &Saml) -> Result<SpConfig> {
    let address = format!("{}{PATH}", sso.public_url.trim_end_matches('/'));
    let name = saml.entity_id.as_ref().unwrap_or(&address);
    // Providers import the description once.
    let mut builder = ServiceProvider::builder(name.as_str(), address.as_str())
        .metadata_valid_duration(SignedDuration::from_hours(10 * 365 * 24));
    if let (Some(certificate), Some(key)) = (&saml.certificate_file, &saml.key_file) {
        let read = |path: &PathBuf| {
            std::fs::read(path).with_context(|| format!("read {}", path.display()))
        };
        let credentials = SigningCredentials::new(
            PrivateKey::from_pem(&read(key)?)
                .with_context(|| format!("{} holds no private key", key.display()))?,
            Certificate::from_pem(&read(certificate)?)
                .with_context(|| format!("{} holds no certificate", certificate.display()))?,
        )
        .context("sso.saml's certificate and key don't belong together")?;
        // Only RSA keys can decrypt.
        if let Ok(decryption) = DecryptionConfig::from_credentials(&credentials) {
            builder = builder.decryption(decryption);
        }
        builder = builder
            .signing_credentials(credentials)
            .authn_requests_signed(true);
    }
    builder.build_config().context("sso.saml isn't complete")
}

/// The gateway together with its provider, whose certificates can change at any time.
async fn both(state: &Gateway, sso: &Sso, saml: &Saml) -> Result<ServiceProvider> {
    let text = match (&saml.metadata_url, &saml.metadata_file) {
        (Some(url), _) => {
            let answer = state.client.get(url).send().await?.error_for_status()?;
            // A redirect may not lead to an address that others can change on the way.
            ensure!(
                is_safe(answer.url()),
                "{url} leads to an address without https"
            );
            answer.text().await?
        }
        (_, Some(path)) => tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("read {}", path.display()))?,
        _ => bail!("sso.saml names no metadata"),
    };
    let provider = EntityDescriptor::from_xml(text.trim_start_matches('\u{feff}'))
        .context("the provider's metadata can't be read")?;
    let both = ourselves(sso, saml)?
        .with_idp(provider)
        .context("the provider's metadata isn't usable")?;
    ensure!(
        address(&both).is_some(),
        "the provider's metadata has no https address for sign-in with HTTP-Redirect"
    );
    Ok(both)
}

/// Where browsers are sent to sign in.
fn address(both: &ServiceProvider) -> Option<&str> {
    let address = both.idp_sso_url(Binding::HttpRedirect)?;
    reqwest::Url::parse(address)
        .is_ok_and(|url| is_safe(&url))
        .then_some(address)
}

pub async fn check(state: &Gateway, sso: &Sso, saml: &Saml) -> Result<()> {
    both(state, sso, saml).await.map(|_| ())
}

fn request_id(secret: &str) -> String {
    format!("_{}", hex::encode(digest(secret)))
}

/// Sends the browser to the provider.
pub async fn login(state: &Gateway, sso: &Sso, saml: &Saml) -> Result<Response> {
    let both = both(state, sso, saml).await?;
    let address = address(&both).context("the provider has no address")?;
    let secret = generate();
    let mut request = both.make_authn_request(address)?;
    request.id = request_id(&secret);
    let url = both.redirect_authn_request(&request, "")?;
    Ok(with_cookie(
        Redirect::to(&url).into_response(),
        &secret,
        PATIENCE,
    ))
}

/// The provider's page sends the answer, so the cookie has to come along from another site.
/// Browsers only allow that over https, or on this machine.
fn with_cookie(mut response: Response, value: &str, seconds: u32) -> Response {
    let cookie =
        format!("{LOGIN}={value}; Path={PATH}; HttpOnly; Secure; SameSite=None; Max-Age={seconds}");
    if let Ok(cookie) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// Describes this gateway to the provider.
pub async fn metadata(State(state): State<Arc<Gateway>>) -> Response {
    let Some((sso, saml)) = settings(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let about = ourselves(sso, saml).and_then(|own| Ok(own.metadata()?.to_xml_document()?));
    match about {
        Ok(about) => (
            [(header::CONTENT_TYPE, "application/samlmetadata+xml")],
            about,
        )
            .into_response(),
        Err(err) => {
            eprintln!("relayorb gateway: single sign-on: {err:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn settings(state: &Gateway) -> Option<(&Sso, &Saml)> {
    let sso = state.file.sso.as_ref()?;
    Some((sso, sso.saml.as_ref()?))
}

#[derive(Deserialize)]
pub struct Answer {
    #[serde(rename = "SAMLResponse")]
    answer: String,
}

/// Receives the browser back from the provider.
pub async fn callback(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Form(Answer { answer }): Form<Answer>,
) -> Response {
    let Some((sso, saml)) = settings(&state) else {
        return sso::back("Single sign-on with SAML isn't set up on this gateway.");
    };
    // Someone who starts at the provider's own page brings an answer that nobody asked for. That
    // could be another person's, so the sign-in starts again from here. The provider knows them
    // already and answers at once. Only once, or a provider that never names the request would send
    // them around forever.
    if sso::cookie(&headers, LOGIN).is_none() && is_unasked(&answer) {
        return Redirect::to("/admin/login").into_response();
    }
    match finish(&state, sso, saml, &headers, &answer).await {
        Ok(secret) => {
            let secure = sso::is_secure(&headers, Some(sso));
            let response = Redirect::to("/admin").into_response();
            with_cookie(sso::with_session(response, &secret, secure), "", 0)
        }
        Err(err) => {
            eprintln!("relayorb gateway: single sign-on: {err:#}");
            sso::back(&err.to_string())
        }
    }
}

/// Whether an answer names no request. Nothing in it is trusted.
fn is_unasked(answer: &str) -> bool {
    let bare: String = answer.split_ascii_whitespace().collect();
    let text = STANDARD.decode(bare).ok();
    let text = text.and_then(|text| String::from_utf8(text).ok());
    text.and_then(|text| Answered::from_xml(&text).ok())
        .is_some_and(|answer| answer.in_response_to.is_none())
}

async fn finish(
    state: &Gateway,
    sso: &Sso,
    saml: &Saml,
    headers: &HeaderMap,
    answer: &str,
) -> Result<String> {
    let secret = sso::cookie(headers, LOGIN).context("This sign-in took too long. Try again.")?;
    let both = both(state, sso, saml)
        .await
        .context("The sign-in provider can't be reached. The gateway's log says more.")?;
    let person = both
        .parse_post_response(answer, ExpectedRequest::One(&request_id(&secret)))
        .context(
            "The sign-in provider's answer wasn't accepted. Try again. The gateway's log says why.",
        )?;
    let claims = claims(sso, saml, &person);
    let email = claims["email"].as_str().context(
        "The sign-in provider didn't share an email address. Send it as the attribute email.",
    )?;
    sso::admit(state, sso, email.to_ascii_lowercase(), &claims).await
}

/// What a verified answer says about someone, in the words of OpenID Connect.
fn claims(sso: &Sso, saml: &Saml, person: &VerifiedAssertion) -> Value {
    let first = |name: &str| {
        let value = person.attribute(name).map(str::trim);
        value.filter(|value| value.contains('@'))
    };
    let email = match &saml.email_attribute {
        Some(name) => first(name),
        None => EMAIL.iter().find_map(|name| first(name)).or_else(|| {
            let name = person.subject_name_id().map(str::trim);
            name.filter(|name| name.contains('@'))
        }),
    };
    let mut names = vec![sso.groups_claim.as_str()];
    if sso.groups_claim == "groups" {
        names.push(MICROSOFT_GROUPS);
    }
    let groups: Vec<&str> = names
        .into_iter()
        .flat_map(|name| person.attribute_values(name))
        .map(str::trim)
        .collect();
    let mut claims = json!({"email":email});
    if !groups.is_empty() {
        claims[&sso.groups_claim] = json!(groups);
    } else if person.attribute(MICROSOFT_LINK).is_some() {
        claims["hasgroups"] = json!(true);
    }
    claims
}

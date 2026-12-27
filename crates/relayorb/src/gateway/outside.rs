//! Keys that RelayOrb didn't make: tokens of an identity provider, and keys that another service
//! vouches for. Budgets hold for them as for every other key.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    config::{self, valid_label, App, Config, Limits},
    http::database,
    ledger::{Caller, Ledger},
    people::{Team, User},
    scim,
    sso::{is_safe, Sso},
};
use crate::store::now_ms;

/// How long a key that was refused isn't asked about again.
const REFUSED: Duration = Duration::from_secs(10);
/// How far the clocks of the provider and the gateway may be apart.
const LEEWAY_MS: i64 = 60_000;
const KEYS_LAST: Duration = Duration::from_secs(3_600);
/// A token with an unknown key can't make the gateway ask for the keys more often than this.
const KEYS_AGAIN: Duration = Duration::from_secs(30);
const MOST_KNOWN: usize = 50_000;

/// Another service that says which keys are valid.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Webhook {
    pub url: String,
    /// The variable with a secret that RelayOrb sends as a bearer token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    /// How long an answer counts. Zero asks for every request.
    #[serde(default = "a_minute")]
    pub cache_seconds: u32,
    #[serde(default = "five_seconds")]
    pub timeout_seconds: u32,
}

fn a_minute() -> u32 {
    60
}

fn five_seconds() -> u32 {
    5
}

impl Webhook {
    pub fn validate(&self) -> Result<()> {
        let url = reqwest::Url::parse(&self.url).context("key_webhook.url is not a valid URL")?;
        ensure!(
            is_safe(&url),
            "key_webhook.url must use https, because people's keys go there"
        );
        ensure!(
            self.cache_seconds <= 3_600 && (1..=60).contains(&self.timeout_seconds),
            "key_webhook needs cache_seconds up to 3600 and timeout_seconds from 1 to 60"
        );
        Ok(())
    }
}

/// An identity provider whose tokens work as keys.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Jwt {
    /// The provider's address. Without it, the one for single sign-on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// Who the tokens must be for, which is the `aud` in them.
    pub audience: String,
    /// Where the provider's public keys are, if it doesn't say so itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_url: Option<String>,
    /// The claim with the name of the user here.
    #[serde(default = "email")]
    pub user_claim: String,
    /// The claim with the person's teams or groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_claim: Option<String>,
    /// The team for each group. Without any, groups and teams have the same names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub team_groups: BTreeMap<String, String>,
    /// Adds people who aren't users yet. Otherwise their tokens are refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_users: bool,
    /// Limits for the people it adds.
    #[serde(default, skip_serializing_if = "is_unlimited")]
    pub new_user_limits: Limits,
    /// What tokens may use. Their user and team can narrow it.
    #[serde(default = "everything", skip_serializing_if = "is_everything")]
    pub allowed_routes: Vec<String>,
    /// Accepts addresses that the provider doesn't say it verified, as in `sso`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_unverified_email: bool,
}

fn email() -> String {
    "email".to_owned()
}

fn is_unlimited(limits: &Limits) -> bool {
    !limits.any()
}

fn everything() -> Vec<String> {
    vec!["*".to_owned()]
}

fn is_everything(routes: &Vec<String>) -> bool {
    *routes == everything()
}

impl Jwt {
    pub fn validate(&self, sso: Option<&Sso>) -> Result<()> {
        let issuer = self.issuer(sso)?;
        for (field, address) in [
            ("issuer", Some(issuer)),
            ("jwks_url", self.jwks_url.as_deref()),
        ] {
            let Some(address) = address else { continue };
            ensure!(
                reqwest::Url::parse(address).is_ok_and(|url| is_safe(&url)),
                "jwt.{field} must be a URL with https"
            );
        }
        ensure!(!self.audience.is_empty(), "jwt needs an audience");
        self.new_user_limits.check("jwt's")
    }

    fn issuer<'a>(&'a self, sso: Option<&'a Sso>) -> Result<&'a str> {
        let own = self.issuer.as_deref();
        let issuer = own.or(sso.map(|sso| sso.issuer.as_str()));
        Ok(issuer.context("jwt needs an issuer")?.trim_end_matches('/'))
    }
}

/// Whose keys are whose, by their digests, and until when that counts.
type Known = HashMap<[u8; 32], (Instant, Option<Caller>)>;

/// What other services said about keys lately.
#[derive(Default)]
pub struct Outside {
    known: Mutex<Known>,
    keys: Mutex<Keys>,
    /// Whoever holds this asks the provider for its keys. The others go on with those they know.
    asking: tokio::sync::Mutex<()>,
}

#[derive(Clone, Default)]
struct Keys {
    /// When the provider was last asked, whether or not it answered.
    tried: Option<Instant>,
    fetched: Option<Instant>,
    all: Arc<Vec<Value>>,
}

impl Keys {
    fn are_old(&self) -> bool {
        self.fetched.is_none_or(|time| time.elapsed() > KEYS_LAST)
    }

    /// Whether it's time to ask the provider again. It gets a rest after each try, so that tokens
    /// that nobody signed, or a provider that is away, don't hold up the rest.
    fn may_ask(&self) -> bool {
        let rest = if self.fetched.is_some() {
            KEYS_AGAIN
        } else {
            REFUSED
        };
        self.tried.is_none_or(|time| time.elapsed() > rest)
    }
}

impl Outside {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, digest: [u8; 32], lifetime: Duration, caller: Option<Caller>) {
        let mut known = self.known();
        let now = Instant::now();
        if known.len() >= MOST_KNOWN {
            known.retain(|_, (until, _)| *until > now);
            if known.len() >= MOST_KNOWN {
                known.clear();
            }
        }
        known.insert(digest, (now + lifetime, caller));
    }

    /// Finds out whose key this is. None if nobody vouches for it.
    pub async fn identify(
        &self,
        config: &Config,
        ledger: &Ledger,
        client: &reqwest::Client,
        key: &str,
    ) -> Result<Option<Caller>> {
        if config.jwt.is_none() && config.key_webhook.is_none() {
            return Ok(None);
        }
        let digest = config::digest(key);
        if let Some((_, caller)) = self
            .known()
            .get(&digest)
            .filter(|(until, _)| *until > Instant::now())
        {
            return Ok(caller.clone());
        }
        let is_token = key.starts_with("eyJ") && key.split('.').count() == 3;
        if let Some(jwt) = config.jwt.as_ref().filter(|_| is_token) {
            match self.token(config, jwt, ledger, client, key).await {
                Ok((caller, lifetime)) => {
                    self.remember(digest, lifetime, Some(caller.clone()));
                    return Ok(Some(caller));
                }
                // Whoever sent it learns only that it doesn't work.
                Err(err) if config.key_webhook.is_none() => {
                    eprintln!("relayorb gateway: refused a token: {err:#}");
                    self.remember(digest, REFUSED, None);
                    return Ok(None);
                }
                Err(_) => {}
            }
        }
        let Some(webhook) = &config.key_webhook else {
            return Ok(None);
        };
        let found = ask(webhook, client, key).await.inspect_err(|err| {
            eprintln!("relayorb gateway: key_webhook: {err:#}");
        })?;
        let lasts = |until: &Option<i64>| until.is_none_or(|until| until > now_ms());
        let found = found.filter(|(_, until_ms)| lasts(until_ms));
        let lifetime = match &found {
            Some((_, until_ms)) => {
                let left = until_ms.map_or(i64::MAX, |until| until - now_ms());
                let most = Duration::from_secs(webhook.cache_seconds.into());
                most.min(Duration::from_millis(u64::try_from(left).unwrap_or(0)))
            }
            None => REFUSED.min(Duration::from_secs(webhook.cache_seconds.into())),
        };
        let caller = found.map(|(caller, _)| caller);
        self.remember(digest, lifetime, caller.clone());
        Ok(caller)
    }

    async fn token(
        &self,
        config: &Config,
        jwt: &Jwt,
        ledger: &Ledger,
        client: &reqwest::Client,
        token: &str,
    ) -> Result<(Caller, Duration)> {
        let issuer = jwt.issuer(config.sso.as_ref())?;
        let claims = self.claims(jwt, issuer, client, token).await?;
        let lifetime = check_claims(&claims, issuer, &jwt.audience, now_ms())?;
        let name = claims[&jwt.user_claim]
            .as_str()
            .with_context(|| format!("it has no {} claim", jwt.user_claim))?
            .to_ascii_lowercase();
        ensure!(
            jwt.user_claim != "email"
                || jwt.trust_unverified_email
                || claims["email_verified"] == true
                || claims["email_verified"] == "true",
            "the provider doesn't say that it verified {name}; set jwt.trust_unverified_email if \
             people there can't choose their own address, or name another claim in jwt.user_claim"
        );
        let groups: Vec<String> = match jwt.team_claim.as_ref().map(|claim| &claims[claim]) {
            Some(Value::String(group)) => vec![group.clone()],
            Some(Value::Array(groups)) => groups
                .iter()
                .filter_map(|group| Some(group.as_str()?.to_owned()))
                .collect(),
            _ => Vec::new(),
        };
        let teams: Vec<String> = groups
            .into_iter()
            .filter_map(|group| match jwt.team_groups.is_empty() {
                true => Some(group),
                false => jwt.team_groups.get(&group).cloned(),
            })
            .collect();
        let (settings, file, ledger) = (jwt.clone(), config.clone(), ledger.clone());
        let caller = database(move || {
            let name = match settings.user_claim.as_str() {
                "email" => ledger.read(move |db| Ok(scim::who(db, &name)?.0))?,
                _ => name,
            };
            if !ledger.has_group::<User>(&name)? {
                if !settings.create_users {
                    eprintln!("relayorb gateway: a token names {name}, who is no user here");
                    return Ok(None);
                }
                ledger.add_from_token(&file, &name, settings.new_user_limits)?;
            }
            let mut team = None;
            for name in teams {
                if ledger.has_group::<Team>(&name)? {
                    team = Some(name);
                    break;
                }
            }
            Ok(Some(Caller {
                // No key that RelayOrb makes can have a colon in its name.
                name: format!("jwt:{name}"),
                app: App {
                    allowed_routes: settings.allowed_routes,
                    user: Some(name),
                    team,
                    ..App::default()
                },
                ..Caller::default()
            }))
        });
        let caller = caller.await?.context("its user has no access")?;
        Ok((caller, lifetime.min(Duration::from_secs(60))))
    }

    fn keys(&self) -> MutexGuard<'_, Keys> {
        self.keys.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The provider's keys. `anew` asks for them again, because those known don't fit.
    async fn current_keys(
        &self,
        anew: bool,
        jwt: &Jwt,
        issuer: &str,
        client: &reqwest::Client,
    ) -> Result<Arc<Vec<Value>>> {
        let known = self.keys().clone();
        let wanted = |keys: &Keys| (anew || keys.are_old()) && keys.may_ask();
        if known.fetched.is_some() && !wanted(&known) {
            return Ok(known.all);
        }
        let _turn = if known.fetched.is_none() || anew {
            self.asking.lock().await
        } else if let Ok(turn) = self.asking.try_lock() {
            turn
        } else {
            return Ok(known.all);
        };
        // Another token may have asked in the meantime.
        if wanted(&self.keys()) {
            let found = fetch_keys(jwt, issuer, client).await;
            let mut keys = self.keys();
            keys.tried = Some(Instant::now());
            match found {
                Ok(all) => {
                    keys.fetched = keys.tried;
                    keys.all = Arc::new(all);
                }
                // Old keys are better than none while the provider is away.
                Err(err) if keys.fetched.is_none() => return Err(err),
                Err(err) => eprintln!("relayorb gateway: {err:#}"),
            }
        }
        let keys = self.keys();
        ensure!(
            keys.fetched.is_some(),
            "the provider's keys couldn't be read a moment ago"
        );
        Ok(keys.all.clone())
    }

    /// The claims of a token that the provider signed.
    async fn claims(
        &self,
        jwt: &Jwt,
        issuer: &str,
        client: &reqwest::Client,
        token: &str,
    ) -> Result<Value> {
        let (signed, signature) = token.rsplit_once('.').context("it isn't a token")?;
        let (head, payload) = signed.split_once('.').context("it isn't a token")?;
        let part = |text: &str| -> Result<Vec<u8>> {
            Ok(URL_SAFE_NO_PAD.decode(text.trim_end_matches('='))?)
        };
        let head: Value = serde_json::from_slice(&part(head)?)?;
        let signature = part(signature)?;
        let algorithm = head["alg"].as_str().unwrap_or_default();
        for again in [false, true] {
            let keys = self.current_keys(again, jwt, issuer, client).await?;
            let all = keys.iter();
            let mut fitting = all.filter(|key| head["kid"].is_null() || key["kid"] == head["kid"]);
            if fitting.any(|key| is_signed(key, algorithm, signed.as_bytes(), &signature)) {
                return Ok(serde_json::from_slice(&part(payload)?)?);
            }
        }
        bail!("none of the provider's keys signed it")
    }
}

/// Checks who a token is from and for, and says how long it still counts.
fn check_claims(claims: &Value, issuer: &str, audience: &str, now: i64) -> Result<Duration> {
    ensure!(
        claims["iss"].as_str().map(|iss| iss.trim_end_matches('/')) == Some(issuer),
        "it comes from another issuer"
    );
    let named = &claims["aud"];
    ensure!(
        named == audience
            || named
                .as_array()
                .is_some_and(|all| all.iter().any(|one| one == audience)),
        "it's for another audience"
    );
    let time = |name: &str| {
        claims[name]
            .as_f64()
            .map(|seconds| (seconds * 1_000.0) as i64)
    };
    let left = time("exp").context("it never expires")? + LEEWAY_MS - now;
    ensure!(left > 0, "it has expired");
    ensure!(
        time("nbf").is_none_or(|start| start <= now + LEEWAY_MS),
        "it isn't valid yet"
    );
    Ok(Duration::from_millis(left.unsigned_abs()))
}

async fn fetch_keys(jwt: &Jwt, issuer: &str, client: &reqwest::Client) -> Result<Vec<Value>> {
    let get = async |url: &str| -> Result<Value> {
        let answer = client
            .get(url)
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        let answer = answer.and_then(reqwest::Response::error_for_status);
        let answer = answer.with_context(|| format!("read {url}"))?;
        answer.json().await.with_context(|| format!("read {url}"))
    };
    let url = match &jwt.jwks_url {
        Some(url) => url.clone(),
        None => {
            let about = get(&format!("{issuer}/.well-known/openid-configuration")).await?;
            let named = about["issuer"].as_str().unwrap_or_default();
            ensure!(
                named.trim_end_matches('/') == issuer,
                "jwt.issuer is {issuer}, but the provider there calls itself {named}"
            );
            let url = about["jwks_uri"].as_str();
            let url = url.context("the identity provider doesn't say where its keys are")?;
            ensure!(
                reqwest::Url::parse(url).is_ok_and(|url| is_safe(&url)),
                "the identity provider's keys aren't at an https address"
            );
            url.to_owned()
        }
    };
    let mut found = get(&url).await?;
    match found["keys"].take() {
        Value::Array(keys) => Ok(keys),
        _ => bail!("{url} has no keys"),
    }
}

/// Whether a public key made this signature. The key decides which algorithms count, so a token
/// can't choose a weaker one.
fn is_signed(key: &Value, algorithm: &str, message: &[u8], signature: &[u8]) -> bool {
    let part = |name: &str| {
        let text = key[name].as_str()?;
        URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
    };
    if key["use"].as_str().is_some_and(|purpose| purpose != "sig")
        || key["alg"].as_str().is_some_and(|its| its != algorithm)
    {
        return false;
    }
    let check = |algorithm: &'static dyn signature::VerificationAlgorithm, key: Vec<u8>| {
        let key = UnparsedPublicKey::new(algorithm, key);
        key.verify(message, signature).is_ok()
    };
    match (key["kty"].as_str(), key["crv"].as_str(), algorithm) {
        (Some("RSA"), _, _) => {
            let parameters = match algorithm {
                "RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
                "RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
                "RS512" => &signature::RSA_PKCS1_2048_8192_SHA512,
                "PS256" => &signature::RSA_PSS_2048_8192_SHA256,
                "PS384" => &signature::RSA_PSS_2048_8192_SHA384,
                "PS512" => &signature::RSA_PSS_2048_8192_SHA512,
                _ => return false,
            };
            let (Some(n), Some(e)) = (part("n"), part("e")) else {
                return false;
            };
            let key = RsaPublicKeyComponents { n, e };
            key.verify(parameters, message, signature).is_ok()
        }
        (Some("EC"), Some(curve), _) => {
            let algorithm: &'static dyn signature::VerificationAlgorithm = match (curve, algorithm)
            {
                ("P-256", "ES256") => &signature::ECDSA_P256_SHA256_FIXED,
                ("P-384", "ES384") => &signature::ECDSA_P384_SHA384_FIXED,
                _ => return false,
            };
            let (Some(x), Some(y)) = (part("x"), part("y")) else {
                return false;
            };
            check(algorithm, [&[4][..], &x, &y].concat())
        }
        (Some("OKP"), Some("Ed25519"), "EdDSA") => {
            part("x").is_some_and(|key| check(&signature::ED25519, key))
        }
        _ => false,
    }
}

/// Asks the other service about a key. None if it says no.
async fn ask(
    webhook: &Webhook,
    client: &reqwest::Client,
    key: &str,
) -> Result<Option<(Caller, Option<i64>)>> {
    let mut request = client
        .post(&webhook.url)
        .timeout(Duration::from_secs(webhook.timeout_seconds.into()))
        .json(&json!({"key":key}));
    if let Some(variable) = &webhook.secret_env {
        request = request.bearer_auth(config::secret(variable)?);
    }
    // The error could repeat the address, but never the key.
    let answer = request.send().await.context("it didn't answer")?;
    let status = answer.status();
    if [401, 403, 404].contains(&status.as_u16()) {
        return Ok(None);
    }
    ensure!(status.is_success(), "it answered with {status}");
    let answer = answer.json().await.context("its answer isn't JSON")?;
    vouched(answer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vouched {
    name: String,
    #[serde(default)]
    settings: Value,
    #[serde(default)]
    expires_ms: Option<i64>,
}

fn vouched(answer: Value) -> Result<(Caller, Option<i64>)> {
    let Vouched {
        name,
        settings,
        expires_ms,
    } = serde_json::from_value(answer).context("its answer needs a name and settings")?;
    ensure!(
        valid_label(&name) && name.len() <= 128,
        "its answer needs a name of up to 128 characters"
    );
    let mut settings = match settings {
        Value::Null => json!({}),
        settings => settings,
    };
    ensure!(settings.is_object(), "settings must be an object");
    if settings["allowed_routes"].is_null() {
        settings["allowed_routes"] = json!(["*"]);
    }
    let app: App = serde_json::from_value(settings).context("its settings")?;
    ensure!(app.key_env.is_none(), "key_env is only for the config file");
    let limits = app.per_model.values().cloned().chain([app.limits()]);
    for limits in limits {
        limits.check("the key's")?;
    }
    Ok((
        Caller {
            name: format!("webhook:{name}"),
            app,
            ..Caller::default()
        },
        expires_ms,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_must_be_from_the_issuer_for_us_and_in_time() {
        let good = json!({"iss":"https://id.example.com/","aud":["x","us"],"exp":2_000,"nbf":900});
        let check = |change: Value| {
            let mut claims = good.clone();
            for (name, value) in change.as_object().unwrap() {
                claims[name] = value.clone();
            }
            check_claims(&claims, "https://id.example.com", "us", 1_000_000)
        };
        assert_eq!(check(json!({})).unwrap(), Duration::from_secs(1_060));
        assert!(check(json!({"aud":"us"})).is_ok());
        for wrong in [
            json!({"iss":"https://other.example.com"}),
            json!({"iss":null}),
            json!({"aud":"them"}),
            json!({"aud":null}),
            json!({"exp":900}),
            json!({"exp":null}),
            json!({"nbf":1_100}),
        ] {
            assert!(check(wrong.clone()).is_err(), "{wrong}");
        }
    }

    /// Made once with a key that no longer exists.
    #[test]
    fn a_signature_counts_only_for_its_key_and_algorithm() {
        let key = json!({"kty":"RSA","e":"AQAB","n":"3wpprVLOIwcQuSiEoaN97MXvVU6r3zN-dh6wKsNS8_Qhf3rXQa6Zfu07cV1WuP0WtzdiKpMfwUXBUcsR4i8pu4kvML3-XxvZFScCx6igLY8sOxLD9bLxziVs9u6pBJ81MsFwrTcDxjMAvEVixUul01EM4WBtDJ78nCESOlGrPH337RHIo46WKsHCfC5yXIBJnOueDnUjt2GC8IaiPyMnyaoy63Kgvd_fCj814xMu1LkYtY_L-KDLHJ4Rziy8qqOar_n_IQK1_dkR2sMXWFCl5KGCFz_yFORlFqiCATk6oqCTFhw-keXk_jgW7ExcG0AxeuJRgFmtU5LVbJHaqdPn2w"});
        let rs = "E5jV5PZm8VK4-nxNH4zvDOGTTlm47Nn5Jr-RwE95au7e5QSUxbuYX5mpDh5jbv3nJzEoy5vCL2rBnZsv-Qgsdvw4VweugShS8UWi858dUgfaFz4O39DlIRNHIQQZw8TPqGO1SpCx7fpHVRzsU6w2nkPtegNfFG-cq1hNxS4JoCrfQoPAbwAMMg-xDimqpzMs7unkVXDS6KoNRVSe8RDWqq_QqtHkwmyiCwlTaOeWKKv1PNFE9qq9N3EhWoNUpr1KgCFMFbG9HatnbZxUOx4A5sJOEGqMdrEkP5T7QlkrO-OETg3v5y9lXsw-QIm4sAxrewGe3wPqENEUDU0oocQEzA";
        let ps = "aEswjvE13Y1mqZ7RxT-lJICMzuTocqYktripg4dgrx0FDOVc10UG2VWoy7DuPV14Lo7ZMzqhTCXKOIxF5Dsb2aLpCgMCSrE5Z9nhnTHGesX0FOn_oAsEZYWeR5U3WTTbQrZ-5WopS4o2I_JcdGg6fGW57_mtz7OOK0S6dTcUhvRrH5O3fttRPfCoFHlynf-1Y4K61u1AMim867zZkSRlZtMzQxliGtkcN_adyhLb5GN-e1eFzNvKuO4aFHoREy2K4-5F5EzIOxhVA8m4w8-UBtLDaipNC9qFeMAaSCnmgiTAJuMveRjEv36xd2eiqfIYpIyavnGDyLLnWmSTzeex4g";
        let check = |key: &Value, algorithm: &str, message: &[u8], signature: &str| {
            let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
            is_signed(key, algorithm, message, &signature)
        };
        let message = b"head.payload";
        assert!(check(&key, "RS256", message, rs));
        assert!(check(&key, "PS256", message, ps));
        assert!(!check(&key, "RS256", b"head.other", rs));
        // A token can't pick an algorithm that uses the public key as a password, or none at all.
        for algorithm in ["HS256", "none", "", "PS256", "ES256", "RS512"] {
            assert!(!check(&key, algorithm, message, rs), "{algorithm}");
        }
        let mut other = key.clone();
        other["alg"] = json!("PS256");
        assert!(!check(&other, "RS256", message, rs));
        let mut encrypts = key;
        encrypts["use"] = json!("enc");
        assert!(!check(&encrypts, "RS256", message, rs));
    }

    #[test]
    fn a_service_can_vouch_only_for_sound_settings() {
        let (caller, until) =
            vouched(json!({"name":"shop","settings":{"team":"web"},"expires_ms":5})).unwrap();
        assert_eq!(caller.name, "webhook:shop");
        assert_eq!(caller.app.allowed_routes, ["*"]);
        assert_eq!((caller.app.team.as_deref(), until), (Some("web"), Some(5)));
        for wrong in [
            json!({"settings":{}}),
            json!({"name":""}),
            json!({"name":"a","settings":{"key_env":"X"}}),
            json!({"name":"a","settings":{"budget_micros":-1}}),
            json!({"name":"a","settings":{"unknown":1}}),
        ] {
            assert!(vouched(wrong.clone()).is_err(), "{wrong}");
        }
    }

    #[tokio::test]
    async fn a_provider_that_is_away_holds_up_nobody_whose_key_is_known() {
        // It takes connections and never answers.
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/keys", socket.local_addr().unwrap());
        let jwt: Jwt = serde_json::from_value(json!({"audience":"a","jwks_url":url})).unwrap();
        let (outside, client) = (Outside::default(), reqwest::Client::new());
        let Some(then) = Instant::now().checked_sub(KEYS_LAST + KEYS_AGAIN) else {
            // The computer just started.
            return;
        };
        *outside.keys() = Keys {
            tried: Some(then),
            fetched: Some(then),
            all: Arc::new(vec![json!({"kid":"1"})]),
        };
        let ask = async |anew: bool| {
            let begun = Instant::now();
            let keys = outside.current_keys(anew, &jwt, "", &client).await.unwrap();
            assert_eq!(keys.len(), 1);
            begun.elapsed()
        };
        let others = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            ask(false).await
        };
        let (first, other) = tokio::join!(ask(true), others);
        assert!(first > Duration::from_secs(5), "{first:?}");
        assert!(other < Duration::from_secs(2), "{other:?}");
        // After that try, the provider gets a rest.
        assert!(ask(true).await < Duration::from_secs(2));
    }
}

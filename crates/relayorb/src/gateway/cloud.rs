//! Credentials, request signing and stream framing for the cloud platforms.

use std::{
    collections::BTreeMap,
    env, fs,
    path::PathBuf,
    sync::{Arc, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use ring::{hmac, rand::SystemRandom, signature};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

/// Encodes everything outside RFC 3986's unreserved characters, as AWS requires.
pub fn percent_encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(byte.into());
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// AWS credentials, renewed before they expire where the platform hands out temporary ones.
pub struct AwsAccount {
    client: reqwest::Client,
    source: AwsSource,
    /// The keys, and when they expire.
    latest: std::sync::Mutex<Option<(Arc<AwsKeys>, Instant)>>,
    /// Whoever holds this gets new keys. It has the time of the last failure.
    refresh: Mutex<Option<Instant>>,
}

enum AwsSource {
    Fixed(Arc<AwsKeys>),
    /// A role that a Kubernetes service account or another identity provider may take.
    WebIdentity {
        role: String,
        token_file: PathBuf,
        address: String,
    },
    /// ECS tasks and EKS pods.
    Container {
        address: String,
        token: Option<String>,
        token_file: Option<PathBuf>,
    },
    /// The role of an EC2 instance.
    Instance(&'static str),
}

/// How long to use keys that are still good after AWS didn't give new ones.
const TRY_AGAIN: Duration = Duration::from_secs(30);

/// Where EC2 instances learn about themselves.
const INSTANCE: &str = "http://169.254.169.254";

impl AwsAccount {
    pub fn from_env(client: reqwest::Client) -> Result<Self> {
        Self::from_variables(client, &super::config::variable)
    }

    /// For reading secrets, with credentials that don't come from there themselves.
    pub fn for_stores(client: reqwest::Client) -> Result<Self> {
        Self::from_variables(client, &super::config::own_variable)
    }

    fn from_variables(
        client: reqwest::Client,
        read: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let source = Self::source(read)?.context(
            "found no AWS credentials. Set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or run \
             where AWS gives the gateway a role",
        )?;
        Ok(Self::new(client, source))
    }

    pub fn fixed(client: reqwest::Client, id: String, secret: String) -> Self {
        let keys = AwsKeys {
            id,
            secret,
            session: None,
        };
        Self::new(client, AwsSource::Fixed(Arc::new(keys)))
    }

    fn new(client: reqwest::Client, source: AwsSource) -> Self {
        Self {
            client,
            source,
            latest: std::sync::Mutex::new(None),
            refresh: Mutex::new(None),
        }
    }

    /// Whether both have the same fixed keys, or both ask for temporary ones.
    pub fn is_same(&self, other: &Self) -> bool {
        match (&self.source, &other.source) {
            (AwsSource::Fixed(one), AwsSource::Fixed(other)) => {
                (&one.id, &one.secret, &one.session) == (&other.id, &other.secret, &other.session)
            }
            (AwsSource::Fixed(_), _) | (_, AwsSource::Fixed(_)) => false,
            _ => true,
        }
    }

    /// Looks in the places that AWS's own tools look in, in the same order.
    fn source(read: &dyn Fn(&str) -> Option<String>) -> Result<Option<AwsSource>> {
        if let Some(id) = read("AWS_ACCESS_KEY_ID") {
            return Ok(Some(AwsSource::Fixed(Arc::new(AwsKeys {
                id,
                secret: read("AWS_SECRET_ACCESS_KEY")
                    .context("set the AWS_SECRET_ACCESS_KEY environment variable")?,
                session: read("AWS_SESSION_TOKEN"),
            }))));
        }
        let file = |name| read(name).map(PathBuf::from);
        if let (Some(role), Some(token_file)) =
            (read("AWS_ROLE_ARN"), file("AWS_WEB_IDENTITY_TOKEN_FILE"))
        {
            let region = read("AWS_REGION").or_else(|| read("AWS_DEFAULT_REGION"));
            let address = read("AWS_ENDPOINT_URL_STS").unwrap_or_else(|| match region {
                Some(region) => format!("https://sts.{region}.{}", aws_domain(&region)),
                None => "https://sts.amazonaws.com".to_owned(),
            });
            return Ok(Some(AwsSource::WebIdentity {
                role,
                token_file,
                address,
            }));
        }
        let relative = read("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
            .map(|path| format!("http://169.254.170.2{path}"));
        if let Some(address) = relative.or_else(|| read("AWS_CONTAINER_CREDENTIALS_FULL_URI")) {
            return Ok(Some(AwsSource::Container {
                address,
                token: read("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
                token_file: file("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"),
            }));
        }
        // Only an instance of EC2 has something to ask, and asking elsewhere takes long to fail.
        let vendor = fs::read_to_string("/sys/devices/virtual/dmi/id/sys_vendor");
        let on_ec2 = vendor.is_ok_and(|vendor| vendor.contains("Amazon"));
        Ok(on_ec2.then_some(AwsSource::Instance(INSTANCE)))
    }

    pub async fn keys(&self) -> Result<Arc<AwsKeys>> {
        if let AwsSource::Fixed(keys) = &self.source {
            return Ok(keys.clone());
        }
        let left = |longer: u64| {
            let latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
            let latest = latest.as_ref();
            let soon = Instant::now() + Duration::from_secs(longer);
            latest.and_then(|(keys, expires)| (soon < *expires).then(|| keys.clone()))
        };
        if let Some(keys) = left(300) {
            return Ok(keys);
        }
        // Holding the lock while refreshing lets waiting requests share the new ones. While the old
        // ones are still good, nobody has to wait for that.
        let mut failed = match (self.refresh.try_lock(), left(0)) {
            (Ok(turn), _) => turn,
            (Err(_), Some(keys)) => return Ok(keys),
            (Err(_), None) => self.refresh.lock().await,
        };
        if let Some(keys) = left(300) {
            return Ok(keys);
        }
        let just_failed = failed.is_some_and(|when| when.elapsed() < TRY_AGAIN);
        if let Some(keys) = left(0).filter(|_| just_failed) {
            return Ok(keys);
        }
        match self.fresh().await {
            Ok((keys, expires)) => {
                let keys = Arc::new(keys);
                let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
                *latest = Some((keys.clone(), expires));
                *failed = None;
                Ok(keys)
            }
            // What is left of the old ones may bridge a short outage.
            Err(err) => {
                *failed = Some(Instant::now());
                left(0).ok_or_else(|| err.context("couldn't get AWS credentials"))
            }
        }
    }

    async fn fresh(&self) -> Result<(AwsKeys, Instant)> {
        match &self.source {
            AwsSource::Fixed(_) => bail!("fixed keys need no refresh"),
            AwsSource::WebIdentity {
                role,
                token_file,
                address,
            } => self.take_role(role, token_file, address).await,
            AwsSource::Container {
                address,
                token,
                token_file,
            } => {
                let token = match token_file {
                    // The file is replaced from time to time.
                    Some(path) => Some(fs::read_to_string(path).context("read the AWS token")?),
                    None => token.clone(),
                };
                let mut request = self.client.get(address);
                if let Some(token) = token {
                    request = request.header("authorization", token.trim());
                }
                parse_aws(&aws_answer(request).await?)
            }
            AwsSource::Instance(address) => self.instance(address).await,
        }
    }

    async fn take_role(
        &self,
        role: &str,
        token_file: &std::path::Path,
        address: &str,
    ) -> Result<(AwsKeys, Instant)> {
        let token = fs::read_to_string(token_file).context("read the AWS identity token")?;
        let request = self.client.post(address).form(&[
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", role),
            ("RoleSessionName", "relayorb"),
            ("WebIdentityToken", token.trim()),
        ]);
        let answer = aws_answer(request).await?;
        let field = |name: &str| {
            let (_, rest) = answer.split_once(&format!("<{name}>"))?;
            let (value, _) = rest.split_once('<')?;
            Some(value.replace("&amp;", "&"))
        };
        let keys = AwsKeys {
            id: field("AccessKeyId").context("AWS gave no key")?,
            secret: field("SecretAccessKey").context("AWS gave no secret key")?,
            session: field("SessionToken"),
        };
        Ok((keys, until(&field("Expiration").unwrap_or_default())))
    }

    async fn instance(&self, address: &str) -> Result<(AwsKeys, Instant)> {
        let token = self
            .client
            .put(format!("{address}/latest/api/token"))
            .header("x-aws-ec2-metadata-token-ttl-seconds", "300");
        let token = aws_answer(token).await?;
        let get = |path: String| {
            self.client
                .get(format!(
                    "{address}/latest/meta-data/iam/security-credentials/{path}"
                ))
                .header("x-aws-ec2-metadata-token", &token)
        };
        let roles = aws_answer(get(String::new())).await?;
        let role = roles.lines().next().context("this instance has no role")?;
        parse_aws(&aws_answer(get(role.trim().to_owned())).await?)
    }
}

async fn aws_answer(request: reqwest::RequestBuilder) -> Result<String> {
    let response = request
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| anyhow!("AWS didn't answer"))?;
    let status = response.status();
    ensure!(status.is_success(), "AWS answered {status}");
    Ok(response.text().await?)
}

fn parse_aws(answer: &str) -> Result<(AwsKeys, Instant)> {
    let answer: Value =
        serde_json::from_str(answer).map_err(|_| anyhow!("AWS's answer isn't JSON"))?;
    let field = |name: &str| answer[name].as_str().map(str::to_owned);
    let keys = AwsKeys {
        id: field("AccessKeyId").context("AWS gave no key")?,
        secret: field("SecretAccessKey").context("AWS gave no secret key")?,
        session: field("Token"),
    };
    Ok((keys, until(&field("Expiration").unwrap_or_default())))
}

/// When a time such as `2026-12-26T10:00:00Z` comes. Ten minutes from now if it isn't one.
fn until(time: &str) -> Instant {
    let left = parse_time(time).map(|time| time - crate::store::now_ms() / 1_000);
    let left = left.and_then(|left| u64::try_from(left).ok());
    Instant::now() + Duration::from_secs(left.unwrap_or(600))
}

/// Seconds since 1970 of a time in UTC.
pub fn parse_time(text: &str) -> Option<i64> {
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    // Counts years from March, so that a leap day comes last.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 1;
    Some((days - 719_468) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// China's regions have a domain of their own.
pub fn aws_domain(region: &str) -> &'static str {
    if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    }
}

pub struct AwsKeys {
    id: String,
    secret: String,
    session: Option<String>,
}

/// A request without a query string that AWS has to believe.
pub struct ToSign<'a> {
    pub method: &'a str,
    pub url: &'a reqwest::Url,
    pub region: &'a str,
    pub service: &'a str,
    pub body: &'a [u8],
    /// `x-amz-*` headers of the request, which AWS wants signed.
    pub more: &'a [(&'static str, String)],
}

impl AwsKeys {
    /// Signature Version 4 headers, with those in `more`.
    /// `now_ms` is a parameter so the result can be checked against published vectors.
    pub fn sign(&self, request: &ToSign, now_ms: i64) -> Result<HeaderMap> {
        let ToSign {
            method,
            url,
            region,
            service,
            body,
            more,
        } = *request;
        let digits: String = crate::show::format_utc(now_ms)
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        let (date, time) = digits.split_at(8);
        let timestamp = format!("{date}T{}Z", &time[..6]);
        let host = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            _ => bail!("missing AWS host"),
        };
        // The path is already encoded once, and AWS encodes it again for signing. S3 doesn't.
        let path = match service {
            "s3" => url.path().to_owned(),
            _ => url
                .path()
                .split('/')
                .map(percent_encode)
                .collect::<Vec<_>>()
                .join("/"),
        };
        let mut signed = vec![("host", host), ("x-amz-date", timestamp.clone())];
        signed.extend(more.iter().cloned());
        if let Some(session) = &self.session {
            signed.push(("x-amz-security-token", session.clone()));
        }
        let hash = hex::encode(Sha256::digest(body));
        if service == "s3" {
            signed.push(("x-amz-content-sha256", hash.clone()));
        }
        signed.sort_by_key(|(name, _)| *name);
        let names = signed
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(";");
        let lines: String = signed
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect();
        let request = format!("{method}\n{path}\n\n{lines}\n{names}\n{hash}");
        let scope = format!("{date}/{region}/{service}/aws4_request");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
            hex::encode(Sha256::digest(request))
        );
        let mut key = format!("AWS4{}", self.secret).into_bytes();
        for part in [date, region, service, "aws4_request", &to_sign] {
            let signer = hmac::Key::new(hmac::HMAC_SHA256, &key);
            key = hmac::sign(&signer, part.as_bytes()).as_ref().to_vec();
        }
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}",
            self.id,
            hex::encode(key)
        );
        let mut headers = HeaderMap::new();
        for (name, value) in signed
            .into_iter()
            .filter(|(name, _)| *name != "host")
            .chain([("authorization", authorization)])
        {
            let mut value = HeaderValue::from_str(&value)?;
            value.set_sensitive(true);
            headers.insert(HeaderName::from_static(name), value);
        }
        Ok(headers)
    }
}

/// Google access tokens from Application Default Credentials, reused until they near expiry.
pub struct GoogleTokens {
    client: reqwest::Client,
    source: GoogleSource,
    current: Mutex<Option<(HeaderValue, Instant)>>,
}

enum GoogleSource {
    ServiceAccount {
        email: String,
        token_url: String,
        key: Box<signature::RsaKeyPair>,
    },
    User(Value),
    Metadata,
}

const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const METADATA_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";

impl GoogleTokens {
    pub fn from_env(client: reqwest::Client) -> Result<Self> {
        let path = env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
            .map(PathBuf::from)
            .or_else(|| {
                let default = if cfg!(windows) {
                    PathBuf::from(env::var_os("APPDATA")?).join("gcloud")
                } else {
                    PathBuf::from(env::var_os("HOME")?).join(".config/gcloud")
                }
                .join("application_default_credentials.json");
                default.exists().then_some(default)
            });
        let source = match path {
            None => GoogleSource::Metadata,
            Some(path) => {
                let text = fs::read(&path)
                    .with_context(|| format!("read Google credentials {}", path.display()))?;
                GoogleSource::parse(
                    serde_json::from_slice(&text).context("Google credentials aren't JSON")?,
                )?
            }
        };
        Ok(Self {
            client,
            source,
            current: Mutex::new(None),
        })
    }

    /// Whether this is a person's login. Some of Google's APIs then want to know whose quota counts.
    pub fn is_user(&self) -> bool {
        matches!(self.source, GoogleSource::User(_))
    }

    pub async fn authorization(&self) -> Result<HeaderValue> {
        // Holding the lock while refreshing lets waiting requests share one new token.
        let mut current = self.current.lock().await;
        if let Some((value, expires)) = &*current {
            if Instant::now() + Duration::from_secs(120) < *expires {
                return Ok(value.clone());
            }
        }
        let request = match &self.source {
            GoogleSource::Metadata => self
                .client
                .get(METADATA_URL)
                .header("Metadata-Flavor", "Google"),
            GoogleSource::User(fields) => self.client.post(GOOGLE_TOKEN_URL).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", fields["client_id"].as_str().unwrap_or("")),
                (
                    "client_secret",
                    fields["client_secret"].as_str().unwrap_or(""),
                ),
                (
                    "refresh_token",
                    fields["refresh_token"].as_str().unwrap_or(""),
                ),
            ]),
            GoogleSource::ServiceAccount {
                email,
                token_url,
                key,
            } => self.client.post(token_url).form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                (
                    "assertion",
                    &assertion(email, token_url, key, crate::store::now_ms() / 1000)?,
                ),
            ]),
        };
        let response = request
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| anyhow!("couldn't reach Google to get an access token"))?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "Google refused the credentials with status {status}"
        );
        let body: Value = response.json().await.context("invalid Google token")?;
        let token = body["access_token"]
            .as_str()
            .context("missing Google token")?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        let lifetime = Duration::from_secs(body["expires_in"].as_u64().unwrap_or(0));
        *current = Some((value.clone(), Instant::now() + lifetime));
        Ok(value)
    }
}

impl GoogleSource {
    fn parse(credentials: Value) -> Result<Self> {
        let field = |name: &str| {
            credentials[name]
                .as_str()
                .with_context(|| format!("Google credentials lack {name}"))
        };
        match credentials["type"].as_str() {
            Some("service_account") => {
                let pem: String = field("private_key")?
                    .lines()
                    .filter(|line| !line.starts_with("-----"))
                    .collect();
                let der = STANDARD
                    .decode(pem.trim())
                    .map_err(|_| anyhow!("invalid Google private key"))?;
                Ok(Self::ServiceAccount {
                    email: field("client_email")?.to_owned(),
                    token_url: credentials["token_uri"]
                        .as_str()
                        .unwrap_or(GOOGLE_TOKEN_URL)
                        .to_owned(),
                    key: Box::new(
                        signature::RsaKeyPair::from_pkcs8(&der)
                            .map_err(|_| anyhow!("invalid Google private key"))?,
                    ),
                })
            }
            Some("authorized_user") => {
                field("refresh_token")?;
                Ok(Self::User(credentials))
            }
            _ => bail!("Google credentials must be a service account or a user login"),
        }
    }
}

fn assertion(email: &str, audience: &str, key: &signature::RsaKeyPair, now: i64) -> Result<String> {
    let encode = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    let unsigned = format!(
        "{}.{}",
        encode(json!({"alg":"RS256","typ":"JWT"})),
        encode(
            json!({"iss":email,"aud":audience,"iat":now,"exp":now + 3600,
            "scope":"https://www.googleapis.com/auth/cloud-platform"})
        )
    );
    let mut signed = vec![0; key.public().modulus_len()];
    key.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        unsigned.as_bytes(),
        &mut signed,
    )
    .map_err(|_| anyhow!("couldn't sign the Google token request"))?;
    Ok(format!("{unsigned}.{}", URL_SAFE_NO_PAD.encode(signed)))
}

const IBM_TOKEN_URL: &str = "https://iam.cloud.ibm.com/identity/token";

/// Access tokens for the API keys of IBM Cloud, reused until they near expiry.
pub struct IbmTokens {
    client: reqwest::Client,
    url: String,
    current: std::sync::Mutex<BTreeMap<Vec<u8>, Arc<Mutex<IbmToken>>>>,
}

/// What IBM said last for one API key.
#[derive(Default)]
struct IbmToken {
    token: Option<(HeaderValue, Instant)>,
    failure: Option<(String, Instant)>,
}

impl IbmTokens {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            url: IBM_TOKEN_URL.to_owned(),
            current: std::sync::Mutex::default(),
        }
    }

    pub async fn authorization(&self, key: &HeaderValue) -> Result<HeaderValue> {
        /// Those that waited meanwhile don't ask again after a failure.
        const SHARED: Duration = Duration::from_secs(2);
        let own = {
            let mut all = self.current.lock().unwrap_or_else(PoisonError::into_inner);
            all.entry(key.as_bytes().to_vec()).or_default().clone()
        };
        // Holding the lock while refreshing lets waiting requests share one new token.
        let mut own = own.lock().await;
        let left = |own: &IbmToken, least: u64| {
            let (value, expires) = own.token.as_ref()?;
            let is_good = Instant::now() + Duration::from_secs(least) < *expires;
            is_good.then(|| value.clone())
        };
        if let Some(value) = left(&own, 120) {
            return Ok(value);
        }
        let recent = own.failure.as_ref().filter(|(_, at)| at.elapsed() < SHARED);
        let failed = match recent {
            Some((reason, _)) => reason.clone(),
            None => match self.ask(key).await {
                Ok(token) => {
                    let value = token.0.clone();
                    (own.token, own.failure) = (Some(token), None);
                    return Ok(value);
                }
                Err(err) => {
                    let reason = format!("{err:#}");
                    own.failure = Some((reason.clone(), Instant::now()));
                    reason
                }
            },
        };
        // The old one works until its last moment.
        left(&own, 5).ok_or_else(|| anyhow!(failed))
    }

    async fn ask(&self, key: &HeaderValue) -> Result<(HeaderValue, Instant)> {
        let text = key.to_str().context("the watsonx key isn't plain text")?;
        let response = self
            .client
            .post(&self.url)
            .header("accept", "application/json")
            .form(&[
                ("grant_type", "urn:ibm:params:oauth:grant-type:apikey"),
                ("apikey", text),
            ])
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| anyhow!("couldn't reach IBM Cloud to get an access token"))?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "IBM Cloud refused the API key with status {status}"
        );
        let body: Value = response.json().await.context("invalid IBM token")?;
        let token = body["access_token"].as_str().context("missing IBM token")?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        let lifetime = Duration::from_secs(body["expires_in"].as_u64().unwrap_or(0));
        Ok((value, Instant::now() + lifetime))
    }
}

/// Splits AWS's binary event stream into messages.
#[derive(Default)]
pub struct EventStream {
    buffer: Vec<u8>,
}

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

impl EventStream {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// The next message: what went wrong, if it says that something did, and its content.
    pub fn frame(&mut self) -> Result<Option<(Option<String>, Vec<u8>)>> {
        // Total length, header length and a checksum, then headers, payload and a checksum.
        let word = |bytes: &[u8], at: usize| {
            u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes")) as usize
        };
        if self.buffer.len() < 12 {
            return Ok(None);
        }
        let (total, header_length) = (word(&self.buffer, 0), word(&self.buffer, 4));
        ensure!(
            (16..=MAX_FRAME_BYTES).contains(&total) && header_length <= total - 16,
            "invalid AWS event frame"
        );
        if self.buffer.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.buffer.drain(..total).collect();
        let headers = &frame[12..12 + header_length];
        let failure = string_header(headers, ":exception-type")
            .or_else(|| string_header(headers, ":error-code"));
        let payload = frame[12 + header_length..total - 4].to_vec();
        Ok(Some((failure, payload)))
    }

    /// Returns the next Claude event as JSON text, or an error event for a Bedrock exception.
    pub fn next(&mut self) -> Result<Option<String>> {
        let Some((failure, payload)) = self.frame()? else {
            return Ok(None);
        };
        let payload: Value =
            serde_json::from_slice(&payload).context("invalid Bedrock event payload")?;
        if let Some(kind) = failure {
            let message = payload["message"].as_str().unwrap_or(&kind);
            return Ok(Some(
                json!({"type":"error","error":{"type":kind,"message":message}}).to_string(),
            ));
        }
        let encoded = payload["bytes"]
            .as_str()
            .context("missing Bedrock event data")?;
        let decoded = STANDARD
            .decode(encoded)
            .context("invalid Bedrock event data")?;
        Ok(Some(
            String::from_utf8(decoded).context("invalid Bedrock event text")?,
        ))
    }
}

fn string_header(mut bytes: &[u8], wanted: &str) -> Option<String> {
    while let Some((&name_length, rest)) = bytes.split_first() {
        let (name, rest) = rest.split_at_checked(name_length.into())?;
        let (&kind, rest) = rest.split_first()?;
        let (length, rest) = match kind {
            0 | 1 => (0, rest),
            2 => (1, rest),
            3 => (2, rest),
            4 => (4, rest),
            5 | 8 => (8, rest),
            9 => (16, rest),
            6 | 7 => {
                let (length, rest) = rest.split_at_checked(2)?;
                (u16::from_be_bytes([length[0], length[1]]).into(), rest)
            }
            _ => return None,
        };
        let (value, rest) = rest.split_at_checked(length)?;
        if kind == 7 && name == wanted.as_bytes() {
            return String::from_utf8(value.to_vec()).ok();
        }
        bytes = rest;
    }
    None
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn keys(session: Option<&str>) -> AwsKeys {
        AwsKeys {
            id: "AKIDEXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session: session.map(str::to_owned),
        }
    }

    #[test]
    fn signature_matches_the_aws_test_suite() {
        // "get-vanilla" from the AWS Signature Version 4 test suite, 2015-08-30T12:36:00Z.
        let url = "https://example.amazonaws.com/".parse().unwrap();
        let headers = keys(None)
            .sign(
                &ToSign {
                    method: "GET",
                    url: &url,
                    region: "us-east-1",
                    service: "service",
                    body: b"",
                    more: &[],
                },
                1_440_938_160_000,
            )
            .unwrap();
        assert_eq!(
            headers["authorization"],
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert_eq!(headers["x-amz-date"], "20150830T123600Z");
    }

    #[test]
    fn times_become_seconds() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2024-02-29T23:59:59.123Z"), Some(1_709_251_199));
        assert_eq!(parse_time("2026-12-26T10:00:00Z"), Some(1_798_279_200));
        assert_eq!(parse_time("soon"), None);
    }

    /// Stands in for STS, the credentials address of a container and that of an instance.
    #[tokio::test]
    async fn roles_give_temporary_keys_that_are_reused() {
        use axum::{extract::Request, response::IntoResponse, Router};
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let answer = move |request: Request| async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, 10_000).await.unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            let path = parts.uri.path().to_owned();
            let header = |name| {
                let value = parts.headers.get(name);
                value.map(|value: &HeaderValue| value.to_str().unwrap().to_owned())
            };
            seen.lock().unwrap().push(path.clone());
            let json = |id: &str| {
                json!({"AccessKeyId":id,"SecretAccessKey":"s","Token":"t",
                    "Expiration":"2100-01-01T00:00:00Z"})
                .to_string()
            };
            match path.as_str() {
                "/sts" => {
                    assert!(body.contains("RoleArn=arn%3Aaws%3Aiam%3A%3A1%3Arole%2Fgateway"));
                    assert!(body.contains("WebIdentityToken=identity"));
                    "<R><Credentials><AccessKeyId>web</AccessKeyId><SecretAccessKey>s\
                     </SecretAccessKey><SessionToken>t</SessionToken>\
                     <Expiration>2100-01-01T00:00:00Z</Expiration></Credentials></R>"
                        .into_response()
                }
                "/container" => {
                    assert_eq!(header("authorization").as_deref(), Some("identity"));
                    json("container").into_response()
                }
                "/latest/api/token" => "session".into_response(),
                "/latest/meta-data/iam/security-credentials/" => {
                    assert_eq!(
                        header("x-aws-ec2-metadata-token").as_deref(),
                        Some("session")
                    );
                    "role".into_response()
                }
                "/latest/meta-data/iam/security-credentials/role" => {
                    json("instance").into_response()
                }
                other => panic!("unexpected {other}"),
            }
        };
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, Router::new().fallback(answer)).await });
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        fs::write(&token, "identity\n").unwrap();
        let token = token.to_str().unwrap().to_owned();
        let web = [
            ("AWS_ROLE_ARN", "arn:aws:iam::1:role/gateway".to_owned()),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", token.clone()),
            ("AWS_ENDPOINT_URL_STS", format!("{url}/sts")),
        ];
        let container = [
            (
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                format!("{url}/container"),
            ),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", token),
        ];
        let read = |all: &[(&str, String)]| {
            let source = AwsAccount::source(&|name| {
                let found = all.iter().find(|(known, _)| *known == name);
                found.map(|(_, value)| value.clone())
            });
            source.unwrap().unwrap()
        };
        let address: &'static str = Box::leak(url.into_boxed_str());
        for (source, id) in [
            (read(&web), "web"),
            (read(&container), "container"),
            (AwsSource::Instance(address), "instance"),
        ] {
            let account = AwsAccount::new(reqwest::Client::new(), source);
            let keys = account.keys().await.unwrap();
            assert_eq!((keys.id.as_str(), keys.session.as_deref()), (id, Some("t")));
            let before = calls.lock().unwrap().len();
            account.keys().await.unwrap();
            assert_eq!(calls.lock().unwrap().len(), before);
        }
    }

    pub fn frame(headers: &[(&str, &str)], payload: &str) -> Vec<u8> {
        let mut encoded = Vec::new();
        for (name, value) in headers {
            encoded.push(name.len() as u8);
            encoded.extend(name.as_bytes());
            encoded.push(7);
            encoded.extend((value.len() as u16).to_be_bytes());
            encoded.extend(value.as_bytes());
        }
        let total = 16 + encoded.len() + payload.len();
        let mut frame = (total as u32).to_be_bytes().to_vec();
        frame.extend((encoded.len() as u32).to_be_bytes());
        frame.extend([0; 4]);
        frame.extend(encoded);
        frame.extend(payload.as_bytes());
        frame.extend([0; 4]);
        frame
    }

    pub fn chunk(event: &Value) -> Vec<u8> {
        frame(
            &[(":event-type", "chunk"), (":message-type", "event")],
            &json!({"bytes":STANDARD.encode(event.to_string())}).to_string(),
        )
    }

    #[test]
    fn event_stream_survives_any_split() {
        let event = json!({"type":"message_stop"});
        let mut bytes = chunk(&event);
        bytes.extend(frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "throttlingException"),
            ],
            r#"{"message":"slow down"}"#,
        ));
        for size in 1..bytes.len() {
            let (mut stream, mut seen) = (EventStream::default(), Vec::new());
            for part in bytes.chunks(size) {
                stream.push(part);
                while let Some(text) = stream.next().unwrap() {
                    seen.push(serde_json::from_str::<Value>(&text).unwrap());
                }
            }
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0], event);
            assert_eq!(seen[1]["error"]["message"], "slow down");
        }
        let mut broken = EventStream::default();
        broken.push(&[0xff; 12]);
        assert!(broken.next().is_err());
    }

    #[test]
    fn model_ids_are_encoded_for_the_path() {
        assert_eq!(percent_encode("us.a.claude-v1:0"), "us.a.claude-v1%3A0");
    }

    #[tokio::test]
    async fn one_ibm_token_serves_a_key_until_it_nears_its_end() {
        use axum::{response::IntoResponse, Form, Router};
        use std::collections::HashMap;
        let made = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = made.clone();
        let give = move |Form(form): Form<HashMap<String, String>>| {
            assert_eq!(form["grant_type"], "urn:ibm:params:oauth:grant-type:apikey");
            let key = form["apikey"].clone();
            let mut made = seen.lock().unwrap();
            made.push(key.clone());
            let lifetime = if key == "short" { 60 } else { 3_600 };
            let answer = match key.as_str() {
                "wrong" => axum::http::StatusCode::BAD_REQUEST.into_response(),
                _ => axum::Json(json!({"access_token":format!("{key}-{}", made.len()),
                    "expires_in":lifetime}))
                .into_response(),
            };
            let pause = Duration::from_millis(if key == "slow" { 1_000 } else { 0 });
            async move {
                tokio::time::sleep(pause).await;
                answer
            }
        };
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut tokens = IbmTokens::new(reqwest::Client::new());
        tokens.url = format!("http://{}/", socket.local_addr().unwrap());
        let app = Router::new().fallback(axum::routing::post(give));
        tokio::spawn(async move { axum::serve(socket, app).await });
        let key = HeaderValue::from_static;
        for (asked, given) in [
            ("one", "Bearer one-1"),
            ("one", "Bearer one-1"),
            ("two", "Bearer two-2"),
            ("one", "Bearer one-1"),
            ("short", "Bearer short-3"),
            ("short", "Bearer short-4"),
        ] {
            assert_eq!(tokens.authorization(&key(asked)).await.unwrap(), given);
        }
        // One key that waits for an answer doesn't hold up the others.
        let started = Instant::now();
        let slow = key("slow");
        let (_, quick) = tokio::join!(tokens.authorization(&slow), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            tokens.authorization(&key("one")).await.unwrap();
            started.elapsed()
        });
        assert!(quick < Duration::from_millis(300), "{quick:?}");
        let refused = tokens.authorization(&key("wrong")).await.unwrap_err();
        assert!(!refused.to_string().contains("wrong"), "{refused}");
    }

    #[tokio::test]
    async fn keys_that_are_still_good_bridge_an_outage_without_waiting() {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        let answer = move || async move {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        };
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", socket.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(socket, app).await });
        let source = AwsSource::Container {
            address,
            token: None,
            token_file: None,
        };
        let account = Arc::new(AwsAccount::new(reqwest::Client::new(), source));
        assert!(account.keys().await.is_err());
        let first = asked.load(std::sync::atomic::Ordering::SeqCst);
        let old = Arc::new(AwsKeys {
            id: "old".to_owned(),
            secret: "s".to_owned(),
            session: None,
        });
        *account.latest.lock().unwrap() = Some((old, Instant::now() + Duration::from_secs(60)));
        *account.refresh.lock().await = None;
        let refreshing = tokio::spawn({
            let account = account.clone();
            async move { account.keys().await.unwrap().id.clone() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // One asks, and nobody waits for it, now or right after it failed.
        let began = Instant::now();
        assert_eq!(account.keys().await.unwrap().id, "old");
        assert!(began.elapsed() < Duration::from_millis(150));
        assert_eq!(refreshing.await.unwrap(), "old");
        let began = Instant::now();
        assert_eq!(account.keys().await.unwrap().id, "old");
        assert!(began.elapsed() < Duration::from_millis(150));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), first * 2);
    }
}

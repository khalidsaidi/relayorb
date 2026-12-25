//! Credentials, request signing and stream framing for the cloud platforms.

use std::{
    env, fs,
    path::PathBuf,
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

pub struct AwsKeys {
    id: String,
    secret: String,
    session: Option<String>,
}

impl AwsKeys {
    pub fn from_env() -> Result<Self> {
        let read = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
        Ok(Self {
            id: read("AWS_ACCESS_KEY_ID").context(
                "bedrock routes need key_env, or AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY",
            )?,
            secret: read("AWS_SECRET_ACCESS_KEY")
                .context("set the AWS_SECRET_ACCESS_KEY environment variable")?,
            session: read("AWS_SESSION_TOKEN"),
        })
    }

    /// Signature Version 4 headers for a request without a query string.
    /// `now_ms` is a parameter so the result can be checked against published vectors.
    pub fn sign(
        &self,
        method: &str,
        url: &reqwest::Url,
        region: &str,
        service: &str,
        body: &[u8],
        now_ms: i64,
    ) -> Result<HeaderMap> {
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
        // The path is already encoded once, and AWS encodes it again for signing.
        let path = url
            .path()
            .split('/')
            .map(percent_encode)
            .collect::<Vec<_>>()
            .join("/");
        let mut signed = vec![("host", host), ("x-amz-date", timestamp.clone())];
        if let Some(session) = &self.session {
            signed.push(("x-amz-security-token", session.clone()));
        }
        let names = signed
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(";");
        let lines: String = signed
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect();
        let request = format!(
            "{method}\n{path}\n\n{lines}\n{names}\n{}",
            hex::encode(Sha256::digest(body))
        );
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
            .skip(1)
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

    /// Returns the next Claude event as JSON text, or an error event for a Bedrock exception.
    pub fn next(&mut self) -> Result<Option<String>> {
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
            "invalid Bedrock event frame"
        );
        if self.buffer.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.buffer.drain(..total).collect();
        let headers = &frame[12..12 + header_length];
        let payload: Value = serde_json::from_slice(&frame[12 + header_length..total - 4])
            .context("invalid Bedrock event payload")?;
        if let Some(kind) = string_header(headers, ":exception-type")
            .or_else(|| string_header(headers, ":error-code"))
        {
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
            .sign("GET", &url, "us-east-1", "service", b"", 1_440_938_160_000)
            .unwrap();
        assert_eq!(
            headers["authorization"],
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert_eq!(headers["x-amz-date"], "20150830T123600Z");
    }

    fn frame(headers: &[(&str, &str)], payload: &str) -> Vec<u8> {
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
}

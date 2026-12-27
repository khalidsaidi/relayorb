//! Keys that live in a secret manager instead of the environment: AWS Secrets Manager, Google
//! Secret Manager, Azure Key Vault and HashiCorp Vault.
//!
//! The config says which variable stands for which secret. Everything that names a variable then
//! gets the secret's value. Values are only ever in memory.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{anyhow, ensure, Context, Result};
use axum::http::HeaderValue;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(not(test))]
use super::cloud::GoogleTokens;
use super::{
    cloud::{aws_domain, AwsAccount, ToSign},
    config::{self, own_variable as variable},
    http::{database, Gateway},
    observe::settings::address,
};
use crate::store::now_ms;

const TIMEOUT: Duration = Duration::from_secs(10);
/// Keys in files can change without anything being fetched.
const FILES: Duration = Duration::from_secs(60);
/// Where Kubernetes puts the token of a pod's account.
const POD_TOKEN: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";

/// The `secrets` part of the config.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Secrets {
    /// How often to look whether a secret has changed.
    #[serde(default = "five_minutes")]
    pub refresh_seconds: u32,
    /// Where the value of each variable is.
    pub variables: BTreeMap<String, Location>,
}

fn five_minutes() -> u32 {
    300
}

/// One of the first four, by the name that the secret manager knows it under.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Location {
    /// A secret's name or ARN in AWS Secrets Manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws: Option<String>,
    /// `projects/PROJECT/secrets/NAME`, which means the latest version, in Google Secret Manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google: Option<String>,
    /// `https://VAULT.vault.azure.net/secrets/NAME` in Azure Key Vault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure: Option<String>,
    /// A path such as `secret/data/llm` in HashiCorp Vault or OpenBao.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<String>,
    /// Which of the values to take, if the secret holds several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// The AWS region, unless AWS_REGION says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

impl Location {
    fn kind(&self) -> &'static str {
        if self.aws.is_some() {
            "AWS Secrets Manager"
        } else if self.google.is_some() {
            "Google Secret Manager"
        } else if self.azure.is_some() {
            "Azure Key Vault"
        } else {
            "HashiCorp Vault"
        }
    }

    /// The secret itself, which several variables can share.
    fn whole(&self) -> Self {
        Self {
            field: None,
            ..self.clone()
        }
    }

    fn validate(&self) -> Result<()> {
        let named = [&self.aws, &self.google, &self.azure, &self.vault];
        let named: Vec<&String> = named.into_iter().flatten().collect();
        ensure!(
            named.len() == 1 && !named[0].is_empty(),
            "needs one of aws, google, azure and vault"
        );
        if let Some(name) = &self.google {
            let parts: Vec<&str> = name.split('/').collect();
            ensure!(
                matches!(
                    parts[..],
                    ["projects", _, "secrets", _] | ["projects", _, "secrets", _, "versions", _]
                ) && plain(name),
                "google must look like projects/PROJECT/secrets/NAME"
            );
        }
        if let Some(name) = &self.azure {
            let url = address("azure", name)?;
            ensure!(
                url.path().starts_with("/secrets/") && url.query().is_none(),
                "azure must look like https://VAULT.vault.azure.net/secrets/NAME"
            );
        }
        if let Some(path) = &self.vault {
            ensure!(
                plain(path) && !path.starts_with('/') && !path.contains(".."),
                "vault must be a path such as secret/data/llm"
            );
        }
        ensure!(
            self.region.is_none() || self.aws.is_some(),
            "region is only for aws"
        );
        Ok(())
    }
}

fn plain(path: &str) -> bool {
    path.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"/-_.:@".contains(&byte))
}

impl Secrets {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.refresh_seconds >= 30,
            "secrets.refresh_seconds must be at least 30"
        );
        for (name, location) in &self.variables {
            location
                .validate()
                .with_context(|| format!("secrets.variables {name}"))?;
        }
        Ok(())
    }

    /// Reads every secret once.
    async fn fetch(&self, stores: &Stores) -> Result<BTreeMap<String, String>> {
        let wanted: BTreeSet<Location> = self.variables.values().map(Location::whole).collect();
        let fetched = wanted.into_iter().map(|location| async {
            let found = stores.get(&location).await.with_context(|| {
                let names = self.variables.iter();
                let names = names.filter(|(_, there)| there.whole() == location);
                let names: Vec<&str> = names.map(|(name, _)| name.as_str()).collect();
                format!("read {} from {}", names.join(", "), location.kind())
            });
            found.map(|found| (location, found))
        });
        let fetched = futures_util::future::try_join_all(fetched).await?;
        let fetched: BTreeMap<Location, Value> = fetched.into_iter().collect();
        self.variables
            .iter()
            .map(|(name, location)| {
                let value = pick(&fetched[&location.whole()], location.field.as_deref(), name);
                let value = value.with_context(|| format!("the secret for {name}"))?;
                Ok((name.clone(), value))
            })
            .collect()
    }
}

/// Takes one value out of a secret. A message can name fields, and never says what they hold.
fn pick(secret: &Value, field: Option<&str>, variable: &str) -> Result<String> {
    let text = |value: &Value| match value {
        Value::String(text) => Some(text.trim_end_matches(['\r', '\n']).to_owned()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    let parsed;
    // AWS and others keep several values as one JSON text.
    let fields = match secret {
        Value::String(whole) => {
            parsed = serde_json::from_str::<Value>(whole).unwrap_or_default();
            match (parsed.as_object(), field) {
                (Some(fields), _) => fields,
                (None, None) => return text(secret).context("is empty"),
                (None, Some(field)) => {
                    return Err(anyhow!("has no fields, so leave out the field {field}"))
                }
            }
        }
        Value::Object(fields) => fields,
        _ => return Err(anyhow!("is empty")),
    };
    let only = (fields.len() == 1)
        .then(|| fields.values().next())
        .flatten();
    let found = match field {
        Some(field) => fields.get(field),
        None => fields.get(variable).or(only),
    };
    found.and_then(text).with_context(|| {
        let names: Vec<&str> = fields.keys().map(String::as_str).collect();
        match field {
            Some(field) => format!("has no field {field}, but {}", names.join(", ")),
            None => format!("needs a field: one of {}", names.join(", ")),
        }
    })
}

/// How to reach the secret managers.
struct Stores {
    client: reqwest::Client,
}

impl Stores {
    fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(TIMEOUT)
            .build()?;
        Ok(Self { client })
    }

    async fn get(&self, location: &Location) -> Result<Value> {
        if let Some(name) = &location.aws {
            self.aws(name, location.region.as_deref()).await
        } else if let Some(name) = &location.google {
            self.google(name).await
        } else if let Some(name) = &location.azure {
            self.azure(name).await
        } else {
            self.vault(location.vault.as_deref().unwrap_or_default())
                .await
        }
    }

    async fn aws(&self, name: &str, region: Option<&str>) -> Result<Value> {
        // An ARN names its region.
        let from_arn = name
            .strip_prefix("arn:")
            .and_then(|arn| arn.split(':').nth(2));
        let region = region
            .or(from_arn)
            .map(str::to_owned)
            .or_else(|| variable("AWS_REGION"))
            .or_else(|| variable("AWS_DEFAULT_REGION"))
            .context("set region, or AWS_REGION")?;
        let base = variable("AWS_ENDPOINT_URL_SECRETS_MANAGER")
            .unwrap_or_else(|| format!("https://secretsmanager.{region}.{}", aws_domain(&region)));
        let url = address("AWS_ENDPOINT_URL_SECRETS_MANAGER", &base)?;
        let body = json!({"SecretId":name}).to_string();
        let keys = AwsAccount::for_stores(self.client.clone())?.keys().await?;
        let more = [("x-amz-target", "secretsmanager.GetSecretValue".to_owned())];
        let request = ToSign {
            method: "POST",
            url: &url,
            region: &region,
            service: "secretsmanager",
            body: body.as_bytes(),
            more: &more,
        };
        let headers = keys.sign(&request, now_ms())?;
        let request = self.client.post(url).headers(headers).body(body);
        let answer = answer(request.header("content-type", "application/x-amz-json-1.1")).await?;
        if let Some(text) = answer["SecretString"].as_str() {
            return Ok(json!(text));
        }
        decoded(&answer["SecretBinary"])
    }

    async fn google(&self, name: &str) -> Result<Value> {
        let version = if name.contains("/versions/") {
            name.to_owned()
        } else {
            format!("{name}/versions/latest")
        };
        let (base, token) = self.google_access().await?;
        let request = self.client.get(format!("{base}/v1/{version}:access"));
        let request = request.header("authorization", token);
        decoded(&answer(request).await?["payload"]["data"])
    }

    #[cfg(not(test))]
    async fn google_access(&self) -> Result<(String, HeaderValue)> {
        let tokens = GoogleTokens::from_env(self.client.clone())?;
        let base = "https://secretmanager.googleapis.com".to_owned();
        Ok((base, tokens.authorization().await?))
    }

    #[cfg(test)]
    async fn google_access(&self) -> Result<(String, HeaderValue)> {
        let base = variable("TEST_GOOGLE").context("no server")?;
        Ok((base, HeaderValue::from_static("Bearer google-token")))
    }

    async fn azure(&self, name: &str) -> Result<Value> {
        let token = self.azure_token().await?;
        let request = self.client.get(name).query(&[("api-version", "7.4")]);
        Ok(answer(request.bearer_auth(token)).await?["value"].take())
    }

    /// Signs in to Azure as an app with a secret, as a Kubernetes account or as the machine.
    async fn azure_token(&self) -> Result<String> {
        const SCOPE: &str = "https://vault.azure.net";
        let scope = format!("{SCOPE}/.default");
        let client = variable("AZURE_CLIENT_ID");
        let request = if let (Some(tenant), Some(client)) = (variable("AZURE_TENANT_ID"), &client) {
            let host = variable("AZURE_AUTHORITY_HOST")
                .unwrap_or_else(|| "https://login.microsoftonline.com".to_owned());
            let host = address("AZURE_AUTHORITY_HOST", &host)?.to_string();
            let mut form = vec![
                ("grant_type", "client_credentials".to_owned()),
                ("client_id", client.clone()),
                ("scope", scope),
            ];
            match (
                variable("AZURE_CLIENT_SECRET"),
                variable("AZURE_FEDERATED_TOKEN_FILE"),
            ) {
                (Some(secret), _) => form.push(("client_secret", secret)),
                (None, Some(path)) => {
                    let kind = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
                    let token = std::fs::read_to_string(path).context("read the Azure token")?;
                    form.push(("client_assertion_type", kind.to_owned()));
                    form.push(("client_assertion", token.trim().to_owned()));
                }
                (None, None) => {
                    return Err(anyhow!(
                        "set AZURE_CLIENT_SECRET, or AZURE_FEDERATED_TOKEN_FILE"
                    ))
                }
            }
            let host = host.trim_end_matches('/');
            self.client
                .post(format!("{host}/{tenant}/oauth2/v2.0/token"))
                .form(&form)
        } else if let Some(url) = variable("IDENTITY_ENDPOINT") {
            // Container Apps and App Service.
            self.client
                .get(url)
                .query(&[("api-version", "2019-08-01"), ("resource", SCOPE)])
                .query(&client.map(|id| [("client_id", id)]))
                .header(
                    "x-identity-header",
                    variable("IDENTITY_HEADER").unwrap_or_default(),
                )
        } else {
            self.client
                .get("http://169.254.169.254/metadata/identity/oauth2/token")
                .query(&[("api-version", "2018-02-01"), ("resource", SCOPE)])
                .query(&client.map(|id| [("client_id", id)]))
                .header("metadata", "true")
        };
        let answer = answer(request).await.context("sign in to Azure")?;
        let token = answer["access_token"].as_str();
        Ok(token.context("Azure gave no token")?.to_owned())
    }

    async fn vault(&self, path: &str) -> Result<Value> {
        let base = variable("VAULT_ADDR").context("set VAULT_ADDR")?;
        let base = address("VAULT_ADDR", &base)?.to_string();
        let base = base.trim_end_matches('/').to_owned();
        let space = variable("VAULT_NAMESPACE");
        let with_space = |request: reqwest::RequestBuilder| match &space {
            Some(space) => request.header("x-vault-namespace", space),
            None => request,
        };
        let sign_in = |mount: String, body: Value| {
            let request = self.client.post(format!("{base}/v1/auth/{mount}/login"));
            with_space(request.json(&body))
        };
        let token = if let Some(token) = variable("VAULT_TOKEN") {
            token
        } else {
            let request = if let Some(role) = variable("VAULT_ROLE_ID") {
                let body = json!({"role_id":role,"secret_id":variable("VAULT_SECRET_ID")});
                sign_in("approle".to_owned(), body)
            } else if let Some(role) = variable("VAULT_KUBERNETES_ROLE") {
                let token = std::fs::read_to_string(POD_TOKEN).context("read the pod's token")?;
                let mount = variable("VAULT_KUBERNETES_MOUNT");
                let body = json!({"role":role,"jwt":token.trim()});
                sign_in(mount.unwrap_or_else(|| "kubernetes".to_owned()), body)
            } else {
                return Err(anyhow!(
                    "set VAULT_TOKEN, VAULT_ROLE_ID and VAULT_SECRET_ID, or VAULT_KUBERNETES_ROLE"
                ));
            };
            let answer = answer(request).await.context("sign in to Vault")?;
            let token = answer["auth"]["client_token"].as_str();
            token.context("Vault gave no token")?.to_owned()
        };
        let request = self.client.get(format!("{base}/v1/{path}"));
        let mut answer = answer(with_space(request).header("x-vault-token", token))
            .await
            .with_context(|| {
                if path.contains("/data/") {
                    path.to_owned()
                } else {
                    format!("{path} (in a KV store of version 2, data comes after its name)")
                }
            })?;
        // Version 2 of the key-value store has the values one level deeper.
        let data = &mut answer["data"];
        Ok(match data.get("metadata") {
            Some(_) if data["data"].is_object() => data["data"].take(),
            _ => data.take(),
        })
    }
}

fn decoded(value: &Value) -> Result<Value> {
    let text = value.as_str().context("the secret has no value")?;
    let bytes = STANDARD
        .decode(text)
        .map_err(|_| anyhow!("the secret isn't valid base64"))?;
    let text = String::from_utf8(bytes).map_err(|_| anyhow!("the secret isn't text"))?;
    Ok(json!(text))
}

/// Sends a request. What comes back can hold a secret, so errors only quote the store's own
/// message.
async fn answer(request: reqwest::RequestBuilder) -> Result<Value> {
    let response = request.send().await.map_err(|err| {
        let host = err.url().and_then(reqwest::Url::host_str);
        anyhow!("{} doesn't answer", host.unwrap_or("the secret manager"))
    })?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    if status.is_success() {
        return Ok(body);
    }
    let said = [
        &body["error"]["message"],
        &body["message"],
        &body["Message"],
        &body["errors"][0],
        &body["error_description"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .or_else(|| body["__type"].as_str())
    .unwrap_or_default();
    let said: String = said.chars().take(200).collect();
    Err(anyhow!("answered {}: {said}", status.as_u16()))
}

/// Fetches what the config says, for commands and before a gateway starts.
pub async fn load(settings: Option<&Secrets>) -> Result<()> {
    if let Some(settings) = settings.filter(|settings| !settings.variables.is_empty()) {
        config::keep_secrets(settings.fetch(&Stores::new()?).await?);
    }
    Ok(())
}

/// When the secrets were last read, and why the last try failed.
#[derive(Default)]
pub struct Freshness(Mutex<(Option<i64>, Option<String>)>);

impl Freshness {
    fn set(&self, error: Option<String>) {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if error.is_none() {
            last.0 = Some(now_ms());
        }
        last.1 = error;
    }

    /// For the dashboard.
    pub fn shown(&self, settings: Option<&Secrets>) -> Option<Value> {
        let settings = settings.filter(|settings| !settings.variables.is_empty())?;
        let kinds: BTreeSet<&str> = settings.variables.values().map(Location::kind).collect();
        let last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Some(
            json!({"from":kinds,"variables":settings.variables.keys().collect::<Vec<_>>(),
            "read_ms":last.0,"error":last.1}),
        )
    }
}

/// Takes over keys that change in a secret manager or in a file, while the gateway runs.
pub async fn follow(gateway: Arc<Gateway>) {
    let settings = gateway.file.secrets.clone();
    let settings = settings.filter(|settings| !settings.variables.is_empty());
    let pause = settings.as_ref().map_or(FILES, |settings| {
        Duration::from_secs(settings.refresh_seconds.into())
    });
    if settings.is_some() {
        gateway.freshness.set(None);
    }
    loop {
        tokio::time::sleep(pause).await;
        if let Some(settings) = &settings {
            let read = async { settings.fetch(&Stores::new()?).await };
            match read.await {
                Ok(fresh) => {
                    config::keep_secrets(fresh);
                    gateway.freshness.set(None);
                }
                Err(err) => {
                    eprintln!("Kept the keys that were read before: {err:#}");
                    gateway.freshness.set(Some(format!("{err:#}")));
                }
            }
        }
        let state = gateway.clone();
        let _ = database(move || {
            state.renew_keys();
            Ok(())
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use axum::{extract::Request, response::IntoResponse, Json, Router};

    use super::*;

    /// Stands in for all four, each with its own way to sign in.
    async fn stores(request: Request) -> axum::response::Response {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 10_000).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        let header = |name: &str| {
            let value = parts.headers.get(name);
            value.map_or("", |value| value.to_str().unwrap()).to_owned()
        };
        let answer = match parts.uri.path() {
            "/aws/" => {
                assert_eq!(header("x-amz-target"), "secretsmanager.GetSecretValue");
                assert!(header("authorization").contains("x-amz-date;x-amz-target,"));
                assert_eq!(body, r#"{"SecretId":"prod/llm"}"#);
                json!({"SecretString":r#"{"openai":"from-aws","other":"x"}"#})
            }
            "/v1/projects/p/secrets/llm/versions/latest:access" => {
                assert_eq!(header("authorization"), "Bearer google-token");
                json!({"payload":{"data":STANDARD.encode("from-google\n")}})
            }
            "/tenant/oauth2/v2.0/token" => {
                assert!(body.contains("client_secret=azure-secret"));
                json!({"access_token":"azure-token"})
            }
            "/secrets/llm" => {
                assert_eq!(header("authorization"), "Bearer azure-token");
                assert_eq!(parts.uri.query(), Some("api-version=7.4"));
                json!({"value":"from-azure"})
            }
            "/v1/auth/approle/login" => {
                assert_eq!(body, r#"{"role_id":"role","secret_id":"vault-secret"}"#);
                json!({"auth":{"client_token":"vault-token"}})
            }
            "/v1/secret/data/llm" => {
                assert_eq!(header("x-vault-token"), "vault-token");
                json!({"data":{"data":{"VAULT_KEY":"from-vault","more":"y"},"metadata":{}}})
            }
            other => {
                let error = json!({"errors":[format!("no secret at {other}")]});
                return (axum::http::StatusCode::NOT_FOUND, Json(error)).into_response();
            }
        };
        Json(answer).into_response()
    }

    #[tokio::test]
    async fn every_store_gives_its_secret() {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, Router::new().fallback(stores)).await });
        // Everything reads its variables the same way, so the test can put them here.
        let set = [
            ("AWS_ACCESS_KEY_ID", "id"),
            ("AWS_SECRET_ACCESS_KEY", "key"),
            ("AWS_ENDPOINT_URL_SECRETS_MANAGER", &format!("{url}/aws/")),
            ("TEST_GOOGLE", &url),
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "app"),
            ("AZURE_CLIENT_SECRET", "azure-secret"),
            ("AZURE_AUTHORITY_HOST", &url),
            ("VAULT_ADDR", &url),
            ("VAULT_ROLE_ID", "role"),
            ("VAULT_SECRET_ID", "vault-secret"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let lines = set.map(|(name, value)| format!("{name}={value}\n"));
        std::fs::write(dir.path().join("relayorb.env"), lines.concat()).unwrap();
        config::load_variables(&dir.path().join("relayorb.json")).unwrap();
        // What a store holds must not decide how to sign in to a store the next time.
        let last = ["AWS_SECRET_ACCESS_KEY", "AZURE_CLIENT_SECRET", "VAULT_ADDR"];
        let last = last.map(|name| (name.to_owned(), "from-a-store".to_owned()));
        config::keep_secrets(BTreeMap::from(last));
        let read = |variables: Value| {
            let settings: Secrets = serde_json::from_value(json!({"variables":variables})).unwrap();
            async move {
                settings.validate()?;
                settings.fetch(&Stores::new()?).await
            }
        };
        let all = read(json!({
            "AWS_ONE":{"aws":"prod/llm","field":"openai","region":"eu-west-1"},
            "GOOGLE_ONE":{"google":"projects/p/secrets/llm"},
            "AZURE_ONE":{"azure":format!("{url}/secrets/llm")},
            "VAULT_KEY":{"vault":"secret/data/llm"},
        }));
        let all: Vec<String> = all.await.unwrap().into_values().collect();
        assert_eq!(all, ["from-aws", "from-azure", "from-google", "from-vault"]);

        let wrong = read(json!({"KEY":{"vault":"secret/data/llm"}})).await;
        let wrong = format!("{:#}", wrong.unwrap_err());
        assert_eq!(
            wrong,
            "the secret for KEY: needs a field: one of VAULT_KEY, more"
        );
        let missing = read(json!({"KEY":{"vault":"secret/llm"}})).await;
        let missing = format!("{:#}", missing.unwrap_err());
        assert!(missing.starts_with("read KEY from HashiCorp Vault: secret/llm (in a KV"));
        assert!(missing.ends_with("answered 404: no secret at /v1/secret/llm"));
        config::keep_secrets(BTreeMap::new());
        std::fs::write(dir.path().join("relayorb.env"), "").unwrap();
        config::load_variables(&dir.path().join("relayorb.json")).unwrap();

        for bad in [
            json!({"K":{}}),
            json!({"K":{"aws":"a","vault":"b"}}),
            json!({"K":{"google":"llm"}}),
            json!({"K":{"azure":"http://vault.example.com/secrets/llm"}}),
            json!({"K":{"vault":"../sys/seal"}}),
        ] {
            assert!(read(bad.clone()).await.is_err(), "{bad}");
        }
    }
}

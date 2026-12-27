---
title: Kubernetes, Cloud Run and secrets
description: Run RelayOrb with the Helm chart or the Terraform module for Google Cloud Run, and take keys from AWS, Google, Azure, Vault or files.
---
For one machine, the [Docker image](/docs/start#docker) is enough. For several gateways, all you need is a load balancer and [one PostgreSQL database](/docs/scale#postgres).

## Kubernetes {#kubernetes}

```sh
helm install relayorb oci://ghcr.io/khalidsaidi/charts/relayorb --values values.yaml
```

```yaml title="values.yaml"
config:
  admin_key_env: RELAYORB_ADMIN_KEY
  routes:
    fast: { provider: openai, model: gpt-6-luna }
existingSecrets: [provider-keys]     # a Secret with OPENAI_API_KEY and RELAYORB_ADMIN_KEY
replicas: 3
database:
  existingSecret: relayorb-database  # a Secret whose entry "url" is postgres://...
ingress:
  enabled: true
  className: nginx
  host: llm.example.com
  tlsSecret: llm-tls
```

Without `database`, the chart runs one gateway with its records on a volume, which stays when you uninstall. Without any Secret, it makes up an admin key and says how to read it.

The chart waits for `/health/ready` before it sends requests to a gateway, and a gateway that stops finishes its answers first, so updates cause no failed requests. A changed config starts the gateways again, one after the other. All settings are in [values.yaml](https://github.com/khalidsaidi/relayorb/blob/main/deploy/helm/relayorb/values.yaml).

Some ingresses cut or hold back long answers. For ingress-nginx, set these annotations:

```yaml
ingress:
  annotations:
    nginx.ingress.kubernetes.io/proxy-read-timeout: "3600"
    nginx.ingress.kubernetes.io/proxy-buffering: "off"
    nginx.ingress.kubernetes.io/proxy-body-size: 50m
```

## Google Cloud Run {#cloud-run}

The Terraform module makes the service, a Cloud SQL database, an account with only the rights it needs, and the secrets. It is in beta: its plan is checked, but we haven't run it in a real project.

```hcl
module "relayorb" {
  source  = "github.com/khalidsaidi/relayorb//deploy/terraform/cloud-run"
  project = "my-project"
  region  = "europe-west1"
  image   = "europe-west1-docker.pkg.dev/my-project/ghcr/khalidsaidi/relayorb:1.1.0"
  config  = { routes = { fast = { provider = "openai", model = "gpt-6-luna" } } }
  secrets = { OPENAI_API_KEY = "openai-key" } # its name in Secret Manager
}
```

Cloud Run doesn't read images from ghcr.io, so make a remote repository for `https://ghcr.io` in Artifact Registry and use its address. For models on Vertex AI, set `vertex = true` and no key is needed.

## Keys from a secret manager {#secrets}

The config names variables, such as `key_env`. `secrets` says where a variable's value is, and then it needs no value in the environment:

```json
"secrets": {
  "refresh_seconds": 300,
  "variables": {
    "OPENAI_API_KEY": { "aws": "prod/llm", "field": "openai", "region": "eu-west-1" },
    "ANTHROPIC_API_KEY": { "vault": "secret/data/llm", "field": "anthropic" },
    "MISTRAL_API_KEY": { "google": "projects/my-project/secrets/mistral" },
    "GROQ_API_KEY": { "azure": "https://my-vault.vault.azure.net/secrets/groq" }
  }
}
```

`field` picks one value from a secret that holds several. Without it, the gateway takes the one with the variable's name, or the only one.

| Where | How the gateway signs in |
|---|---|
| AWS Secrets Manager | `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, or the role of the pod, task or instance |
| HashiCorp Vault, OpenBao | `VAULT_ADDR`, with `VAULT_ROLE_ID` and `VAULT_SECRET_ID`, `VAULT_TOKEN`, or `VAULT_KUBERNETES_ROLE` in a pod. `VAULT_NAMESPACE` if you have namespaces |
| Google Secret Manager (beta) | Google's usual credentials, or the account of the service, pod or machine |
| Azure Key Vault (beta) | `AZURE_TENANT_ID` and `AZURE_CLIENT_ID` with `AZURE_CLIENT_SECRET`, a workload identity, or a managed identity |

AWS was tested with a stand-in and Vault with the real server. The other two were only tested against our own copies of their answers, which is why they are in beta.

The gateway reads all secrets when it starts and refuses to start without them. Then it looks every `refresh_seconds` and takes over a provider's key that has changed, without a restart. If the secret manager can't be reached, it goes on with the keys it has, and the dashboard says so under **Settings**. Other keys, such as the admin key and those for logging and sign-in, are read at the start only.

## Keys from files {#files}

For any variable, `NAME_FILE` can name a file with the value, which is how Docker and Kubernetes mount secrets:

```sh
OPENAI_API_KEY_FILE=/run/secrets/openai relayorb gateway serve
```

This works for `RELAYORB_DB_FILE` too, whose address holds a password. A provider's key that changes in its file is taken over within a minute.

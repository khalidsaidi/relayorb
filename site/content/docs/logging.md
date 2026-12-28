---
title: Logging, metrics and alerts
description: Send usage and costs to Prometheus, OpenTelemetry, Langfuse, S3, webhooks and Datadog (beta), and alerts to email, Slack, Teams and PagerDuty. Prompts are never logged unless you turn that on.
---
Add what you use to `relayorb.json`, or [add destinations while the gateway runs](#running). Secrets are read from environment variables or from `relayorb.env` next to the file.

```json
"logging": {
  "prometheus": { "token_env": "METRICS_TOKEN" },
  "opentelemetry": { "endpoint": "http://collector:4318" },
  "langfuse": {
    "url": "https://cloud.langfuse.com",
    "project": "YOUR_PROJECT_ID",
    "secret_key_env": "LANGFUSE_SECRET_KEY"
  },
  "datadog": { "site": "datadoghq.com", "api_key_env": "DD_API_KEY", "ml_app": "relayorb" },
  "webhooks": [
    { "url": "https://example.com/hook", "secret_env": "HOOK_SECRET", "requests": true, "alerts": true }
  ],
  "s3": { "bucket": "my-logs", "region": "eu-west-1", "prefix": "relayorb/" },
  "slack": { "webhook_env": "SLACK_WEBHOOK_URL" },
  "email": {
    "server": "smtp.example.com:587",
    "username": "relayorb",
    "password_env": "SMTP_PASSWORD",
    "from": "relayorb@example.com",
    "to": ["ops@example.com"]
  },
  "microsoft_teams": { "webhook_env": "TEAMS_WEBHOOK_URL" },
  "pagerduty": { "routing_key_env": "PAGERDUTY_KEY" },
  "alerts": { "budget_percent": [80, 100], "providers": true, "prices": true, "dropped_events": true }
}
```

Datadog, Slack, Microsoft Teams and PagerDuty are in beta. They follow those services' documentation and pass our tests with stand-ins, but we have not run them with a real account yet.

Send a sample to each destination and see what happened:

```sh
relayorb gateway logging test --config relayorb.json
```

## Prompts and answers {#content}

They are left out by default. `"content": true` sends them to OpenTelemetry, Langfuse, the other tracing tools, Datadog, S3 and webhooks, up to `content_bytes` of each. Prometheus and the ones that only get alerts never get them. A client can keep a single request out with the header `x-relayorb-log-content: false`.

`content` on a destination overrides the setting for that one alone, so prompts can go to your own Langfuse and nowhere else.

### Read them in the dashboard {#keep}

```json
"logging": { "keep_content_days": 30 }
```

This keeps prompts and answers in RelayOrb's own database for 30 days and then removes them. Open a request under **Requests** to read them, or ask `GET /admin/api/requests/ID/content`. It's off by default and doesn't depend on `content`.

- Whoever may see a request may read its text: admins and viewers all of them, team admins those of their team, and members those of their own keys.
- Text is kept as [guardrails](/docs/guardrails) left it, so what they masked stays masked. It's cut at `content_bytes`, and the header above keeps a request out.
- Images, sound and files aren't kept.
- It isn't encrypted by RelayOrb, and it's in your backups of the database too. The database grows with it.
- If you turn the setting off, nothing more is kept, and what is there goes when its days are over.

### Find requests {#find}

**Overview** shows how often each model failed in the last 24 hours and how long its answers took, and `GET /admin/api/performance?hours=24` has the same.

**Requests** finds one request by its ID, here or at the provider. It filters by time, team, key, result, and models or tools, and saves what it shows as CSV with all token counts. `GET /admin/api/requests` takes the same: `since_ms`, `until_ms`, `team`, `app`, `outcome` and `kind=tools`.

## A destination for some teams {#teams}

All of them except Prometheus take a list as well as a single destination, as webhooks do. `only` and `except` choose whose requests each one gets, by team or by key. A name may end in `*`.

```json
"langfuse": [
  { "project": "pk-lf-shared", "secret_key_env": "LANGFUSE_SECRET_KEY", "except": { "teams": ["research"] } },
  { "project": "pk-lf-research", "secret_key_env": "LANGFUSE_RESEARCH_KEY", "only": { "teams": ["research"] }, "content": true }
],
"slack": [
  { "webhook_env": "SLACK_WEBHOOK_URL" },
  { "webhook_env": "SLACK_RESEARCH_URL", "only": { "teams": ["research"] } }
]
```

A webhook or a place for alerts with `only` hears about the budgets of those teams and keys, and not about providers, prices or the whole gateway. Metrics are about the whole gateway too, so OpenTelemetry and Datadog get none with `only` or `except`. A second OpenTelemetry server takes its keys from the variable that `headers_env` names, written as in `OTEL_EXPORTER_OTLP_HEADERS`. The headers in `OTEL_EXPORTER_OTLP_HEADERS` itself go only to the server in `OTEL_EXPORTER_OTLP_ENDPOINT`, or to the one in the config file if it's the only one there.

## Add a destination while the gateway runs {#running}

Admins add, change and remove destinations under **Settings** in the dashboard, with `PUT /admin/api/logging/destinations/NAME`, or here:

```sh
relayorb gateway logging set research-langfuse --team research \
  '{"type":"langfuse","project":"pk-lf-research","secret_key_env":"RELAYORB_LOG_RESEARCH"}'
relayorb gateway logging list
relayorb gateway logging remove research-langfuse
```

Every gateway on the same database uses it within seconds. `type` is `langfuse`, `opentelemetry`, `tracing`, `webhook`, `s3`, `datadog`, `slack`, `microsoft_teams`, `pagerduty` or `email`, and the other settings are those of the config file. Without `--team` or `--key`, it gets everyone's requests.

Keys are never entered here, only the name of a variable where the gateway runs. The name has to start with `RELAYORB_LOG_`, unless the config file already uses that variable for the same server. This way nobody can send another key of the gateway to a server of their own. A new variable needs a restart, except in a [secret manager](/docs/deploy). If a variable isn't set, the dashboard says so and the other destinations go on.

Metrics go only to destinations in the config file.

## S3 and other storage {#s3}

Every event becomes a line of JSON in a file such as `relayorb/2026-12-26/101502-ID.jsonl`, which Athena, DuckDB and Spark can read. Events wait up to `every_seconds` for others to go into the same file. That is 10 by default.

The gateway uses the usual AWS credentials: `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, or the role of the pod, task or instance it runs on. It needs only `s3:PutObject`. For Cloudflare R2, MinIO, Backblaze or Google Cloud Storage, give the address and the names of variables with keys:

```json
"s3": {
  "bucket": "my-logs",
  "region": "auto",
  "endpoint": "https://ACCOUNT_ID.r2.cloudflarestorage.com",
  "access_key_id_env": "R2_KEY_ID",
  "secret_access_key_env": "R2_SECRET"
}
```

## LangSmith, Braintrust, Arize, Phoenix, PostHog, MLflow, Weave and Opik {#tracing}

Name the tool, and RelayOrb knows its address and headers:

```json
"tracing": [
  { "service": "langsmith", "project": "my-app", "api_key_env": "LANGSMITH_API_KEY" },
  { "service": "phoenix", "url": "http://phoenix:6006", "project": "my-app" }
]
```

| `service` | `project` | `space` | In Europe |
| --- | --- | --- | --- |
| `langsmith` | Its name | | `https://eu.api.smith.langchain.com/otel` |
| `braintrust` | Its name, or `project_id:ID` | | `https://api-eu.braintrust.dev/otel` |
| `arize` | Its name | The space ID | `https://otlp.eu-west-1a.arize.com` |
| `phoenix` | Its name | | Your server's address |
| `posthog` | Comes from the key | | `https://eu.i.posthog.com` |
| `mlflow` | The ID of the experiment | | Your server's address, MLflow 3.6 or later with a database |
| `weave` | Its name | The entity, your team or user name | |
| `opik` | Its name | The workspace. Not needed for a server of your own | `http://localhost:5173/api/v1/private/otel` |

`url` is for another region or a server of your own. Each trace has the model, tokens, cost, key and team. The text comes only with [`content`](#content). We tested Phoenix and MLflow with real servers. The others are in beta: they follow each tool's documentation, but we have not run them with a real account yet.

## Prometheus {#prometheus}

`GET /metrics` needs the token as a bearer token. It has at least 32 characters and can read nothing else.

```yaml title="prometheus.yml"
scrape_configs:
  - job_name: relayorb
    authorization: { credentials_file: /etc/prometheus/relayorb-token }
    static_configs: [{ targets: ["relayorb:8787"] }]
```

For Grafana, import [this dashboard](https://github.com/khalidsaidi/relayorb/blob/main/deploy/grafana/relayorb.json). It shows spending, budgets, traffic, speed and the state of each provider. [These rules](https://github.com/khalidsaidi/relayorb/blob/main/deploy/grafana/alerts.yml) make Prometheus warn about failing providers, budgets that run out and lost logs.

| Metric | What it tells |
|---|---|
| `relayorb_spend_usd_total`, `relayorb_key_requests_total`, `relayorb_key_tokens_total` | What each key, team and user costs and uses, by model |
| `relayorb_budget_limit_usd`, `relayorb_budget_remaining_usd` | Every budget and what is left of it |
| `relayorb_requests_total`, `relayorb_tokens_total`, `relayorb_web_searches_total` | Finished requests by result, and their tokens by kind |
| `relayorb_refusals_total`, `relayorb_guardrail_hits_total` | What RelayOrb refused, for which key and why, and what guardrails did |
| `relayorb_request_duration_seconds`, `relayorb_time_to_first_token_seconds`, `relayorb_time_per_token_seconds` | How fast models answer |
| `relayorb_time_before_provider_seconds` | What RelayOrb itself adds before a request goes out |
| `relayorb_provider_errors_total`, `relayorb_retries_total`, `relayorb_fallbacks_total` | Failures at providers and what was done about them |
| `relayorb_open_requests`, `relayorb_route_open_requests`, `relayorb_route_cooling_down` | What runs now, and which models are tried last after failures |
| `relayorb_ledger_up`, `relayorb_price_list_age_seconds`, `relayorb_build_info` | The database, the prices and the version |
| `relayorb_log_events_sent_total`, `relayorb_log_events_dropped_total`, `relayorb_log_events_waiting` | Logs on their way to other tools |

## OpenTelemetry {#opentelemetry}

Traces and metrics follow the conventions for generative AI and go out as OTLP over HTTP with JSON. gRPC and Protobuf aren't supported here, but [the tools above](#tracing) get Protobuf. The usual `OTEL_*` variables work too.

Each request says its key, team, user, `customer` and `tags`, in every destination.

## Alerts {#alerts}

Email, Slack, Microsoft Teams, PagerDuty and webhooks can tell you when a budget reaches the percentages you choose, a provider keeps failing, a price changes a lot, or events were dropped. The alert about a provider comes within 20 seconds if every request to a model fails, and after a minute if it's only the rate limit.

- **Email** goes through any mail server or service that speaks SMTP, such as Amazon SES, SendGrid, Resend, Microsoft 365 or Gmail. On port 465 the connection is encrypted from the start. On others it switches to encryption before anything is sent, and only a server in your own network may go without. For a certificate authority of your own, name its file in `RELAYORB_SMTP_CA`. With `"owners": true`, people also hear about their own budgets and those of their keys, if their name in RelayOrb is their email address. A team's leads hear about its budget, and all its members when it's used up. An organization's admins hear about the organization's. With a [`public_url`](/docs/configuration#other), the email has a link to the dashboard.
- **Microsoft Teams**: in the channel's **Workflows**, choose the one that posts when a webhook request is received, and put its address in the variable.
- **PagerDuty**: add an **Events API v2** integration to a service and put its key in the variable. A used-up budget and a failing provider are critical, the rest are warnings. Accounts in Europe also need `"url": "https://events.eu.pagerduty.com/v2/enqueue"`.

A webhook gets requests and alerts, unless `"requests": false` or `"alerts": false` leaves one out. Webhooks are signed as [Standard Webhooks](https://www.standardwebhooks.com) describes, so its libraries can check them. `headers_env` names a variable with headers to send as well, written as `name=value,name2=value2`.

## If a destination is down {#delivery}

Requests don't wait for logging. Each destination has a queue of 10,000 events or 64 MB and tries again. Beyond that, events are dropped, counted and announced. A gateway that is told to stop delivers what it has first. One that is killed loses the events of its last seconds. The amounts in RelayOrb's own database are always complete.

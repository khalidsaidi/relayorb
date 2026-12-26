---
title: Logging, metrics and alerts
description: Send usage and costs to Prometheus, OpenTelemetry, Langfuse, webhooks, Datadog (beta) and Slack (beta). Prompts are never logged unless you turn that on.
---
Add what you use to `relayorb.json`, or set it up with the dashboard's hints. Secrets are read from environment variables or from `relayorb.env` next to the file.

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
  "slack": { "webhook_env": "SLACK_WEBHOOK_URL" },
  "alerts": { "budget_percent": [80, 100], "providers": true, "prices": true, "dropped_events": true }
}
```

Datadog and Slack are in beta. They follow those services' documentation and pass our tests with stand-ins, but we have not run them with a real account yet.

Send a sample to each destination and see what happened:

```sh
relayorb gateway logging test --config relayorb.json
```

## Prompts and answers {#content}

They are left out by default. `"content": true` sends them to OpenTelemetry, Langfuse, Datadog and webhooks, up to `content_bytes` of each. Slack, Prometheus and RelayOrb's own database never get them. A client can keep a single request out with the header `x-relayorb-log-content: false`.

## Prometheus {#prometheus}

`GET /metrics` needs the token as a bearer token. It has at least 32 characters and can read nothing else.

```yaml title="prometheus.yml"
scrape_configs:
  - job_name: relayorb
    authorization: { credentials_file: /etc/prometheus/relayorb-token }
    static_configs: [{ targets: ["relayorb:8787"] }]
```

## OpenTelemetry {#opentelemetry}

Traces and metrics follow the conventions for generative AI and go out as OTLP over HTTP with JSON. gRPC and Protobuf aren't supported. The usual `OTEL_*` variables work too.

## Alerts {#alerts}

Slack and webhooks can tell you when a budget reaches the percentages you choose, a provider fails or recovers, a price changes a lot, or events were dropped.

Webhooks are signed as [Standard Webhooks](https://www.standardwebhooks.com) describes, so its libraries can check them.

## If a destination is down {#delivery}

Requests don't wait for logging. Each destination has a queue of 10,000 events or 64 MB and tries again. Beyond that, events are dropped, counted and announced. The amounts in RelayOrb's own database are always complete.

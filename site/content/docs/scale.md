---
title: Scale and PostgreSQL
description: One RelayOrb gateway needs no database server. For several gateways, share one PostgreSQL database and keep exact budgets.
---
One gateway keeps its records in a SQLite file. That is enough for most teams: see the [measured speed](/testing#measured). Use several gateways when one machine may fail, or for updates without a pause.

## Several gateways {#postgres}

Give each the same configuration and the same PostgreSQL database:

```sh
export RELAYORB_DB=postgres://relayorb:PASSWORD@db.example.com/relayorb
relayorb gateway serve --config relayorb.json --listen 0.0.0.0:8787 --allow-remote
```

RelayOrb creates its tables. Put any load balancer in front, and use `/health/ready` to check [each gateway](#health). Redis isn't needed. Gateways can also [share a cache](/docs/cache#store).

All gateways check the same budgets in one place, so together they can't exceed them. If the database can't be reached, requests are refused with status 503 rather than sent without a check, so give it a standby if you need to go on without it. Let your monitoring watch `/health/ready`, which says no as soon as the database is gone. A change to a key, user, team or limit works everywhere at once, and one to a model or MCP server from the dashboard within 2 seconds. A change to the configuration file needs a restart of each gateway.

The connection is encrypted when the database offers it. Add `?sslmode=require` to the address to refuse anything else. For a certificate authority of your own, name its file in `RELAYORB_DB_CA`.

```yaml title="compose.yaml"
services:
  relayorb:
    image: ghcr.io/khalidsaidi/relayorb:latest
    command: gateway serve --config /data/relayorb.json --listen 0.0.0.0:8787 --allow-remote
    environment:
      RELAYORB_DB: postgres://postgres:${DB_PASSWORD}@db/postgres
      OPENAI_API_KEY: ${OPENAI_API_KEY}
      RELAYORB_ADMIN_KEY: ${RELAYORB_ADMIN_KEY}
    volumes: ["./relayorb.json:/data/relayorb.json:ro"]
    ports: ["8787"]
    deploy: { replicas: 3 }
    depends_on: { db: { condition: service_healthy } }
  db:
    image: postgres:17
    environment: { POSTGRES_PASSWORD: "${DB_PASSWORD}" }
    volumes: ["db:/var/lib/postgresql/data"]
    healthcheck: { test: ["CMD", "pg_isready", "-U", "postgres"], interval: 2s, retries: 30 }
volumes: { db: {} }
```

On Kubernetes or Google Cloud Run, use the [chart or the module](/docs/deploy).

## Health {#health}

| Address | What it says |
|---|---|
| `/health/live` | `ok` for as long as the process runs. `/health` says the same |
| `/health/ready` | 200 if the database answers, and 503 if it doesn't. No request is served without the database, so take a gateway that isn't ready out of the load balancer |
| `/health/models` | For a RelayOrb key: the models that it can use, and whether each worked when it was last checked |

The first two need no key. `/health/liveliness` and `/health/readiness` work too.

To check whether each model works, press **Check models** in the dashboard, or run:

```sh
relayorb gateway check
relayorb gateway check claude-haiku-5-5 fast --json
```

Each model gets the smallest request that it can answer, so a check costs almost nothing: one token of text, one short text for embeddings and reranking, the word “Hi” for speech, and a second of silence for transcription. The command ends with an error if a model doesn't work, so it fits in a deployment script. Even one small image or page costs real money, so a model that makes images or reads documents is checked only when you name it, as in `relayorb gateway check gpt-image-1`. Realtime models aren't checked. The dashboard and the command say so for each. Of a route such as `openai/*`, which stands for many models, check the ones you use by name.

The gateway can also check by itself:

```json
"health_checks": { "every_seconds": 300, "routes": ["*"], "daily_budget_micros": 1000000 }
```

A model that fails a check is tried last until it works again, and failing repeatedly sends an [alert](/docs/logging#alerts). A model that answered a request in the meantime isn't asked again. Checks are recorded under the key `health checks`, and `daily_budget_micros` is the most that they can spend each day, which is $1 if you don't set it.

## Backups {#backup}

Back up PostgreSQL as usual. For SQLite, this makes a safe copy while the gateway runs:

```sh
sqlite3 ~/.relayorb/gateway.db "VACUUM INTO 'gateway-backup.db'"
```

## Updates {#updates}

Run the new version in place of the old one. Configurations and databases from v0.5 and v0.6 work without changes. When a gateway is told to stop, it finishes the requests it has first.

With PostgreSQL, it also goes on taking requests for 5 seconds while `/health/ready` already answers 503, so a load balancer that checks every second or two sends nothing to a gateway that is gone. If yours checks less often, raise `drain_seconds` in the configuration, and give the container at least that much time and 20 seconds more to stop, such as `docker stop --time 40`.

## Metrics {#metrics}

See [logging](/docs/logging#prometheus) for Prometheus and OpenTelemetry.

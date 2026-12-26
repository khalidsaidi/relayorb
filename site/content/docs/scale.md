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

RelayOrb creates its tables. Put any load balancer in front, and use `/health` to check each gateway. Redis isn't needed.

All gateways check the same budgets in one place, so together they can't exceed them. If the database can't be reached, requests are refused rather than sent without a check. A change to a key, user, team or limit works everywhere at once. A change to the configuration file needs a restart of each gateway.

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

## Backups {#backup}

Back up PostgreSQL as usual. For SQLite, this makes a safe copy while the gateway runs:

```sh
sqlite3 ~/.relayorb/gateway.db "VACUUM INTO 'gateway-backup.db'"
```

## Updates {#updates}

Run the new version in place of the old one. Configurations and databases from v0.5 and v0.6 work without changes. When a gateway is told to stop, it finishes the requests it has first.

## Metrics {#metrics}

See [logging](/docs/logging#prometheus) for Prometheus and OpenTelemetry.

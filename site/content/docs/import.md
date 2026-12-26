---
title: Import an existing setup
description: Turn an existing proxy config into RelayOrb with one command. Models, keys, budgets, teams, users, fallbacks and load balancing come along, and clients keep their keys.
---
`relayorb gateway import litellm` reads a LiteLLM `config.yaml`, and its database if you have one. It changes nothing there, so you can try RelayOrb next to it and go back at any time.

## 1. Look first {#look}

Run this where the variables of your proxy, such as `OPENAI_API_KEY`, are set:

```sh
npx @khalidsaidi/relayorb gateway import litellm config.yaml \
  --database "$DATABASE_URL" --dry-run
```

Without a database, leave out `--database`. It is only read, and it brings keys, teams, users, budgets and what they have spent.

You get a list of everything that would be different. Nothing is dropped quietly.

```txt title="A real example"
Wrote relayorb.json with 4 routes and 3 pools
Wrote relayorb.env with 1 secret. Keep it private
Everything together may spend $500.00 a month. Change it with `relayorb gateway limits --monthly-usd 500`

Not the same as before:
  litellm_params.temperature (backup): isn't added to requests; send it from the client
  router_settings.routing_strategy (usage-based-routing-v2): became weighted choice
  rpm and tpm of a deployment (chat, cheap): became weights; limits apply to keys, users, teams and the whole gateway

Not needed here: api_version, database_url, redis_host

Start it with:
  relayorb gateway serve --config relayorb.json
It listens on port 4000, as LiteLLM does.
```

## 2. Import and start {#import}

```sh
npm install -g @khalidsaidi/relayorb   # or write npx @khalidsaidi/relayorb below
relayorb gateway import litellm config.yaml --database "$DATABASE_URL"
relayorb gateway serve --config relayorb.json --listen 127.0.0.1:4001
```

Port 4001 lets both run side by side. Point one client there and try it.

## 3. Move the clients {#clients}

Stop the old proxy and start RelayOrb without `--listen`. It uses the same port, 4000. Clients keep their address, their keys and their model names. The master key works as a client key.

If other machines connect, add `--listen 0.0.0.0:4000 --allow-remote`.

## What comes along {#converted}

| In the old config | In RelayOrb |
|---|---|
| `model_list`, wildcards, `model_group_alias` | Routes and pools with the same names |
| Several deployments of one model | A pool, with `weight`, `rpm` or `tpm` as weights |
| `fallbacks`, `context_window_fallbacks`, `num_retries`, `timeout`, `cooldown_time` | The same on routes and pools |
| Keys, teams, users, budgets, spending, model access | The same, with the same key values |
| `max_budget` of the proxy | A limit on everything together |
| Prices of your own | Prices on the route |
| Langfuse, OpenTelemetry, Prometheus, Datadog (beta), Slack (beta) | [Logging](/docs/logging) |

## What is different {#different}

- **Budget periods.** The old periods roll from when a key was made. RelayOrb uses UTC days, weeks from Monday and calendar months. The import picks the nearest one.
- **Unknown prices.** RelayOrb refuses a model without a known price until you set one. The import tells you which ones.
- **Reservations.** A request that could cost more than the rest of the budget is refused, also when it would probably cost less. Set `max_tokens` to what you need. See [how budgets hold](/docs/budgets#how).
- **A limit on everything.** Without a budget in the old config, the import sets $100 a month for everything together. Choose another with `--monthly-usd`.

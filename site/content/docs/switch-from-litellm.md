---
title: Switch from LiteLLM
description: Turn a LiteLLM Proxy setup into RelayOrb with one command. Models, keys, budgets, teams, users, fallbacks and load balancing come along, and clients keep their keys.
---
One command reads your `config.yaml`, and LiteLLM's database if you have one. LiteLLM isn't changed, so you can try RelayOrb next to it and go back at any time.

## 1. Look first {#look}

Run this where your LiteLLM variables, such as `OPENAI_API_KEY`, are set:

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

Port 4001 lets it run next to LiteLLM. Point one client there and try it.

## 3. Move the clients {#clients}

Stop LiteLLM and start RelayOrb without `--listen`. It uses port 4000, as LiteLLM does. Clients keep their address, their keys and their model names. The master key works as a client key.

If other machines connect, add `--listen 0.0.0.0:4000 --allow-remote`.

## What comes along {#converted}

| LiteLLM | RelayOrb |
|---|---|
| `model_list`, wildcards, `model_group_alias` | Routes and pools with the same names |
| Several deployments of one model | A pool, with `weight`, `rpm` or `tpm` as weights |
| `fallbacks`, `context_window_fallbacks`, `num_retries`, `timeout`, `cooldown_time` | The same on routes and pools |
| Keys, teams, users, budgets, spending, model access | The same, with the same key values |
| `max_budget` of the proxy | A limit on everything together |
| Prices of your own | Prices on the route |
| Langfuse, OpenTelemetry, Prometheus, Datadog (beta), Slack (beta) | [Logging](/docs/logging) |

## What is different {#different}

- **Budget periods.** LiteLLM's periods roll from when a key was made. RelayOrb uses UTC days, weeks from Monday and calendar months. The import picks the nearest one.
- **Unknown prices.** LiteLLM lets a model without a known price through at no cost. RelayOrb refuses it until you set a price. The import tells you which ones.
- **Reservations.** A request that could cost more than the rest of the budget is refused, also when it would probably cost less. Set `max_tokens` to what you need. See [how budgets hold](/docs/budgets#how).
- **A limit on everything.** Without a budget in LiteLLM, the import sets $100 a month for everything together. Choose another with `--monthly-usd`.

## Where LiteLLM is the better choice {#stay}

Stay with LiteLLM if you need:

- a provider outside [these 34](/docs/providers) that has no OpenAI-compatible API
- guardrails, such as masking personal data or blocking prompts
- an MCP gateway, agents, vector stores, video, or realtime audio
- routing by latency or cost, or a semantic cache
- to call LiteLLM's own management API or its Python SDK
- organizations above teams, tags or budgets for end customers

The [comparison](/litellm) has the measured numbers.

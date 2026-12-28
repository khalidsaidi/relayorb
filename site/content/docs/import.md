---
title: Import an existing setup
description: Turn an existing proxy config into RelayOrb with one command. Models, keys, budgets, teams, users, MCP servers, agents, guardrails and fallbacks come along, and clients keep their keys.
---
`relayorb gateway import litellm` reads a LiteLLM `config.yaml`, and its database if you have one. It changes nothing there, so you can try RelayOrb next to it and go back at any time.

## 1. Look first {#look}

Run this where the variables of your proxy, such as `OPENAI_API_KEY`, are set:

```sh
npx @khalidsaidi/relayorb gateway import litellm config.yaml \
  --database "$DATABASE_URL" --dry-run
```

Without a database, leave out `--database`. It is only read, and it brings keys, teams, users, budgets and what they have spent.

It also brings the models and shared credentials that were added in LiteLLM's dashboard. LiteLLM encrypts them, so set `LITELLM_SALT_KEY` to the same value as there, or `LITELLM_MASTER_KEY` if it has no salt key. Models that belong to one team are listed, and not imported.

You get a list of everything that would be different. Nothing is dropped quietly.

```txt title="A real example"
Wrote relayorb.json with 4 routes and 3 pools
Wrote relayorb.env with 1 secret. Keep it private
Everything together may spend $500.00 a month. Change it with `relayorb gateway limits --monthly-usd 500`

Not the same as before:
  router_settings.routing_strategy (usage-based-routing-v2): became `least_busy`, the nearest strategy here
  rpm and tpm of a deployment (chat, cheap): became weights; to enforce them, set a limit on the route under Settings in the dashboard, or with `relayorb gateway limits --model-limit`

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

These also work as they are, so most clients need no change:

- **Keys** in `x-litellm-api-key` and `api-key`, besides the [usual headers](/docs/clients).
- **Addresses** under `/anthropic/v1/messages` and `/openai/deployments/MODEL/…`.
- **`num_retries`** (up to 5), **`timeout`**, **`stream_timeout`** and **`caching: false`** in a request. `mock_response` is refused.

## In Docker {#docker}

Run the import on the host, in a folder of its own. `relayorb.env` can only be read by you, so let the container run as you:

```sh
docker run -d --name relayorb --restart unless-stopped \
  --user "$(id -u):$(id -g)" -v "$PWD:/data" -p 4000:4000 \
  ghcr.io/khalidsaidi/relayorb \
  gateway serve --config relayorb.json --listen 0.0.0.0:4000 --allow-remote
docker exec relayorb relayorb gateway usage
```

The database is `gateway.db` in the same folder. If you imported keys and teams, name that file in the import too: `relayorb gateway --db gateway.db import …`.

## Import again {#replace}

`--replace` writes the config again, for example after a change on the old side. The admin key and webhook secrets stay the same, and your earlier config is kept as `relayorb.before.json`.

## What comes along {#converted}

| In the old config | In RelayOrb |
|---|---|
| `model_list`, wildcards, `model_group_alias` | Routes and pools with the same names |
| Several deployments of one model | A pool, with `weight`, `rpm` or `tpm` as weights |
| `fallbacks`, `context_window_fallbacks`, `content_policy_fallbacks`, `num_retries`, `timeout`, `cooldown_time`, `allowed_fails` | The same on routes and pools. Keys fall back only to models they may use |
| `temperature` and other settings of a deployment, `extra_headers`, `forward_client_headers_to_llm_api` | [What a route adds](/docs/configuration#defaults) |
| `routing_strategy`, `session_affinity`, `silent_model`, `tags` with `enable_tag_filtering` | [Load balancing](/docs/configuration#routing) |
| `auto_router/complexity_router` | A pool with [`hard_routes`](/docs/configuration#difficulty) |
| `pass_through_endpoints` | [`pass_through`](/docs/configuration#pass-through). Each needs a key now |
| Keys, teams, users, budgets, spending, model access | The same, with the same key values |
| Members' budgets in a team, limits on single models, customers, tags | The same, with their spending |
| `access_groups` | [Lists of models](/docs/configuration#model-groups) with the same names |
| `provider_budget_config`, `max_budget` of a deployment, `max_end_user_budget` | Limits on providers, on models and for each customer |
| `cost_discount_config`, `cost_margin_config` | [Discounts and margins](/docs/configuration#adjust), without fixed amounts for each request |
| `cache` in memory or Redis, also by meaning | The same, for each key. See [cache](/docs/cache) |
| `enable_jwt_auth` | [Tokens as keys](/docs/teams#jwt), if `JWT_ISSUER` and `JWT_AUDIENCE` are set |
| Teams with `opted_out_global_guardrails` or `disable_global_guardrails` | [`except`](/docs/guardrails#who) on those guardrails |
| `max_budget` of the proxy | A limit on everything together |
| Prices of your own | Prices on the route |
| `generic_api` callbacks | [Webhooks](/docs/logging), signed with a secret that the import makes |
| Langfuse, LangSmith, Braintrust, Arize, Phoenix, PostHog, MLflow, Weave, Opik, OpenTelemetry, Prometheus, S3, Datadog (beta), Slack (beta), a Langfuse project per team | [Logging](/docs/logging) |
| `key_management_system` for AWS, Google, Azure and Vault | [Secrets](/docs/deploy#secrets) |
| `mcp_servers`, also with `spec_path` or `is_byok`, and `mcp_semantic_tool_filter` | [MCP gateway](/docs/tools). Tools of a REST API keep the names in its file, with capital letters |
| Agents that speak A2A, from the config and the database, with prices, limits, headers and who may use them | [Agents](/docs/agents). LangGraph's are reached over A2A, which its server speaks too. Agents that speak only an API of their own are listed as not converted |
| `guardrails` for content filters, secrets, Presidio, moderation, Bedrock, tool permissions, prompt injection and the generic API | [Guardrails](/docs/guardrails). Others are listed as not converted, and nothing does their work until you choose something else |
| `prompts` in the config or in `.prompt` files | [Prompts](/docs/prompts) |
| `background_health_checks` | [Health checks](/docs/scale#health) |

## What is different {#different}

- **Error codes.** A budget that is used up gives 402 with the code `over_budget`, and a model that a key may not use gives 403 with `route_denied`. Clients that look for the old ones need a change. [All codes](/docs/troubleshooting#requests).
- **Without its database, RelayOrb stops.** It can't count what a request costs then. Requests wait up to 10 seconds for a PostgreSQL that restarts, and after that they get a 503. Run PostgreSQL with a standby if that matters to you.
- **Small budgets.** The last cents of a budget often stay unspent, because a request has to fit in full.
- **The admin API.** Scripts that call `/key/generate`, `/key/update`, `/key/delete`, `/key/block`, `/key/list`, `/team/new`, `/team/update`, `/team/delete`, `/team/list`, `/team/member_add`, `/user/new`, `/user/update`, `/user/delete` or `/user/list` keep working with the gateway's admin key in place of the master key, which only calls models here. The same goes for `/key/info`, `/team/info`, `/user/info`, `/spend/logs` and `/global/spend`. Teams and users keep the IDs they had, next to their names. `budget_duration` can be a day, a week or a month, `"spend": 0` starts the spending of a key, team or user again, and a field that RelayOrb doesn't have is refused instead of dropped. `/model/new` is `PUT /admin/api/routes/NAME`. `/openapi.json` describes [all of it](/docs/api).
- **Budget periods.** The old periods roll from when a key was made. RelayOrb uses UTC days, weeks from Monday and calendar months. The import picks the nearest one.
- **Unknown prices.** RelayOrb refuses a model without a known price until you set one, also under a `*` such as `openai/*`, unless that route has a price for [models that aren't listed](/docs/configuration#prices). That can be a dated version or a `-latest` name. `GET /v1/models` lists what is covered. The import tells you which models of your config need a price.
- **Reservations.** A request that could cost more than the rest of the budget is refused, also when it would probably cost less. Set `max_tokens` to what you need. See [how budgets hold](/docs/budgets#how).
- **Difficulty.** Routers with four levels, or that ask a model, become two levels, easy and hard, with fixed rules.
- **A limit on everything.** Without a budget in the old config, the import sets $100 a month for everything together, or what the budgets of your teams, users and keys add up to if that is more. Choose another with `--monthly-usd`.

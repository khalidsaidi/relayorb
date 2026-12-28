---
title: Configuration
description: The relayorb.json file, with routes, load balancing, fallbacks, timeouts, prices and limits, and every field.
---
`relayorb start` writes `~/.relayorb/relayorb.json`, and the dashboard can add providers, models and pools without touching it. Edit the file to keep your setup in version control. It holds the names of environment variables, never keys. Restart the gateway after a change.

```json title="relayorb.json"
{
  "listen": "127.0.0.1:8787",
  "admin_key_env": "RELAYORB_ADMIN_KEY",
  "routes": {
    "claude-*": { "provider": "anthropic", "model": "claude-*" },
    "fast": { "provider": "groq", "model": "openai/gpt-oss-120b" },
    "luna": { "provider": "openai", "model": "gpt-6-luna", "fallbacks": ["fast"] }
  }
}
```

```sh
relayorb gateway serve --config relayorb.json
```

## Routes {#routes}

Routes and pools of this file can also be changed under **Models** in the dashboard, without a restart. The change counts instead of the file until you press **Put back**, also when the file changes later.

A route is a model name that clients can use. It needs a `provider` and a `model`. The provider's usual key variable is used unless `key_env` names another. `*` at the end stands for every model of that provider with a known price.

| Field | Meaning |
|---|---|
| `provider`, `model` | See the [list of providers](/docs/providers) |
| `key_env` | The variable with the provider's key |
| `base_url` | Another server with the same API. For OpenAI-style servers it includes `/v1` |
| `allow_http` | A key is only sent over HTTPS, or to this machine and private networks. `true` also allows plain HTTP to a public address |
| `region`, `project` | For Bedrock, SageMaker, Vertex and watsonx.ai. Bedrock and SageMaker use `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, or the role of the pod, task or instance |
| `retries` | Extra attempts after a temporary failure. 1 by default |
| `timeout_seconds` | How long to wait for an answer to begin |
| `fallbacks` | Routes to try, in order, when this one fails, refuses the prompt for its content, or can't fit it |
| `cooldown_seconds` | How long a failing route is tried last. 30 by default |
| `allowed_failures` | Failed attempts within a minute that don't start that yet. 0 by default |
| `max_output_tokens` | The most output one request may ask for, and what is reserved when it doesn't say. `relayorb start` sets 32,000, or 64,000 for Claude, when the model can write more |
| `context_tokens` | The model's context window, if the price list doesn't have it |
| `max_web_searches` | Hosted searches in one request. 3 by default. With 0, the search is left out of requests that also have other tools |
| `max_web_fetches`, `run_code` | [Web fetch and code](/docs/clients#hosted-tools) at the provider. Off by default |
| `max_file_searches`, `vector_store_gb` | [Vector stores](/docs/clients#vector-stores) |
| `cache_prompt` | Asks Claude to cache long prompts |
| `defaults`, `headers`, `forward_headers`, `extra_fields` | See [what a route adds](#defaults) |
| `tags`, `mirror` | See [load balancing](#routing) |
| `prices`, `price_as`, `unlisted` | See [prices](#prices) |

## What a route adds to requests {#defaults}

```json
"support": {
  "provider": "openai",
  "model": "gpt-6-luna",
  "defaults": { "temperature": 0.2, "system": "You answer questions about our shop." },
  "headers": { "X-Team": "support", "X-Gate": "Bearer ${GATE_TOKEN}" },
  "forward_headers": ["x-trace-*"],
  "extra_fields": ["safety_level"]
}
```

- **`defaults`** apply when the client sends nothing for that setting. They can be `system`, `temperature`, `top_p`, `max_tokens`, `reasoning_effort`, `verbosity`, `stop`, `seed`, the penalties, `parallel_tool_calls`, `response_format`, `service_tier`, `user`, and anything in `extra_fields`.
- **`headers`** go to the provider. `${NAME}` stands for a variable. In the dashboard, its name must start with `RELAYORB_ROUTE_`.
- **`forward_headers`** names headers of the client to pass on. `*` at the end stands for the rest of a name. Keys and cookies never go on.
- **`extra_fields`** names fields that only this provider knows, which are otherwise refused. `["*"]` allows any on a server of your own, or another one whose `prices` are in the file. Fields that decide the cost, such as `n` or `max_tokens`, are always read by RelayOrb.

## Load balancing {#routing}

A pool spreads requests over routes by weight:

```json
"pools": {
  "chat": {
    "routes": { "luna-openai": 3, "luna-azure": 1 },
    "fallbacks": ["claude-haiku-5-5"]
  }
}
```

Clients use the name `chat` as the model. After a connection failure, a rate limit or an outage, RelayOrb tries the other routes at once, then the same ones again after a pause, then the fallbacks. Each attempt has its own reservation, so retries can't exceed a budget. The `x-relayorb-route` header names the route that answered. A stream that breaks partway isn't tried again. A key that may use a pool may use everything in it, unless `fallbacks_need_access` is set.

`strategy` changes how a pool chooses. The weights still decide between equals:

| `strategy` | The next request goes to |
|---|---|
| `weighted` | A route drawn by weight. The default |
| `fastest` | The route whose answers began soonest in the last five minutes. A route that nobody measured lately is tried first |
| `cheapest` | The route where this request costs least |
| `least_busy` | The route with the fewest requests under way, for its weight |

Speed and load are what this gateway sees. Several gateways on one database each keep their own numbers.

| Field of a pool | Meaning |
|---|---|
| `fallbacks_need_access` | Skips the fallbacks that a key may not use by itself |
| `session_affinity` | Keeps each conversation on one route, so that the provider's prompt cache works. RelayOrb reads the session from Claude Code, Codex, `x-relayorb-session`, `prompt_cache_key`, `metadata.session_id` or `user` |
| `hard_routes` | The routes of the pool for hard prompts. The others take the easy ones. See [below](#difficulty) |
| `mirror` | `{ "route": "new-model", "percent": 5 }` sends a copy of 5% of the requests to another model, to compare it in the logs. Clients never wait for it or see its answer. The key pays for the copy, within its budget. A route can have one too |

### Tags {#tags}

Give routes in a pool `tags`, such as `["eu"]`. A request with the header `x-relayorb-tags: eu`, or with `metadata.tags`, goes to the routes with that tag. If there are none, it goes to those without tags, and otherwise it is refused. Requests without tags use the routes without tags.

A key can have `tags` too, in the dashboard or in the file. They always apply, whatever the request says. To keep someone away from a model, use the key's `allowed_routes` instead.

### Easy and hard prompts {#difficulty}

```json
"auto": {
  "routes": { "gpt-6-luna": 1, "claude-sonnet-5-6": 1 },
  "hard_routes": ["claude-sonnet-5-6"]
}
```

The rules are simple enough to foresee. A prompt is hard with two points:

| Points | For |
|---|---|
| 2 | A request over 24 KB, or high reasoning effort |
| 1 or 2 | One word, or more, such as prove, debug, optimize, compare, algorithm, step by step |
| 1 | Code in the question |
| 1 | A question over 1,000 characters |

Only the newest message of the user counts for words, code and length. The answer's header says why, as in `x-relayorb-difficulty: hard: code, reasoning`. If the chosen routes fail, the others take over.

## Prices {#prices}

RelayOrb comes with a [list of prices and limits](/prices) from the providers' own pages. A job compares it with them every day, a person reviews each change, and gateways fetch the new list daily. A new price applies to new requests. The download sends nothing about you. Turn it off with `"price_updates": false`, or point `price_list_url` at a copy.

```sh
relayorb gateway prices --config relayorb.json
relayorb gateway prices update --config relayorb.json
```

If a price changes more than threefold, the higher one counts until you check it and run `prices update --accept`. A model that leaves the list keeps its last price, with a warning.

Your own `prices` on a route win. Use them for negotiated rates and models that aren't listed. They are in millionths of a dollar for a million tokens, so $2.00 is `2000000`:

```json
"my-model": {
  "provider": "openai",
  "base_url": "https://models.example.com/v1",
  "model": "my-model",
  "key_env": "MY_MODEL_KEY",
  "context_tokens": 128000,
  "max_output_tokens": 8000,
  "prices": { "input_micros_per_million": 2000000, "output_micros_per_million": 10000000 }
}
```

| Optional price | For |
|---|---|
| `cache_read_micros_per_million`, `cache_write_micros_per_million`, `cache_write_1h_micros_per_million` | Prompt caching |
| `web_search_micros_per_call` | One hosted web search |
| `long_context` | Other rates once the input passes `above_input_tokens` |
| `batch` | A whole price table for batches, which `service_tier: "flex"` uses too |
| `priority` | A whole price table for `service_tier: "priority"`. Without it, OpenAI is asked for its default tier |
| `media` | `micros_per_image`, `image_input_micros_per_million`, `image_output_micros_per_million`, `image_output_tokens`, `audio_input_micros_per_million`, `audio_output_micros_per_million`, `characters_micros_per_million`, `audio_micros_per_hour`, `minimum_audio_seconds`, `rerank_micros_per_search`, `micros_per_video_second`, `micros_per_video_picture`, `micros_per_page`, `micros_per_annotated_page` |

A route with `*` only takes models with a known price. With `unlisted`, it also takes new ones, at the price that you give. Choose a high one, because budgets count with it:

```json
"openai/*": {
  "provider": "openai",
  "model": "*",
  "unlisted": { "prices": { "input_micros_per_million": 10000000, "output_micros_per_million": 50000000 } }
}
```

Once a model is on the list, its own price counts. `context_tokens` is 200,000 and `max_output_tokens` 32,000 there, unless `unlisted` says otherwise.

On Azure, `price_as` names the model that a deployment runs, such as `gpt-6-luna`, or `gpt-6-luna:data-zone-us`.

### Discounts and margins {#adjust}

```json
"price_adjustments": {
  "openai": { "discount_percent": 5 },
  "*": { "margin_percent": 10 }
}
```

A discount is what a provider takes off its list prices for you. A margin is what you add for the people who use the gateway. Both change what requests cost in budgets and reports. `*` stands for all providers without an entry of their own. `prices` on a route are changed too, so leave out a discount that they already have.

## Lists of models {#model-groups}

A list gives several routes and pools one name for access and limits:

```json
"model_groups": { "cheap-ones": ["fast", "luna"] }
```

Keys, users and teams can then have `cheap-ones` in their routes, and a new model in the list reaches all of them. The dashboard can make lists too. Clients still ask for the models by their own names.

## Keys in the file {#apps}

Keys are usually made with [commands or the dashboard](/docs/budgets). An app can also be in the file, with its key in a variable:

```json
"apps": {
  "billing": {
    "key_env": "BILLING_KEY",
    "allowed_routes": ["luna"],
    "requests_per_minute": 60,
    "daily_budget_micros": 5000000
  }
}
```

Other fields are `weekly_budget_micros`, `monthly_budget_micros`, `budget_micros`, `tokens_per_minute`, `parallel_requests`, `team`, `user`, `tags`, `note`, `metadata`, `blocked`, `cache_ttl_seconds`, `cache_similarity` and `per_model`, which has limits by model: `"per_model": { "luna": { "requests_per_minute": 10 } }`.

## Passing other paths through {#pass-through}

Clients can reach any HTTP API through RelayOrb, with their RelayOrb key. The API's own key stays in the gateway:

```json
"pass_through": {
  "/search": {
    "url": "https://api.example.com/v2",
    "headers": { "Authorization": "Bearer ${SEARCH_API_KEY}" },
    "keys": ["*"],
    "price_micros": 5000
  }
}
```

`GET /search/web?q=x` then goes to `https://api.example.com/v2/web?q=x`. Each request reserves `price_micros` and counts toward budgets. An error costs nothing. RelayOrb can't read what such an API charges, so set the most that one request can cost. `keys` names the keys that may use the path. `methods`, `forward_headers` and `"exact": true`, for this path without those below it, are optional.

## Other fields {#other}

| Field | Meaning |
|---|---|
| `listen` | Address and port. `127.0.0.1:8787` by default |
| `allow_remote` | Must be `true` for an address that other machines can reach |
| `own_model_names` | `true` shows clients only the names in this file, in the list of models and in answers, and not which model is behind them |
| `drain_seconds` | How long to go on after being [told to stop](/docs/scale#updates) |
| `admin_key_env` | The variable with the dashboard's admin key, at least 32 characters. Without it there is no dashboard |
| `sso` | [Single sign-on](/docs/teams#sso) |
| `scim` | [Users and teams from your directory](/docs/teams#scim) |
| `jwt` | [Tokens of an identity provider as keys](/docs/teams#jwt) |
| `key_webhook` | [Another service that knows keys](/docs/teams#webhook) |
| `cache` | [Where answers are kept](/docs/cache#store) |
| `model_groups` | [Lists of models](#model-groups) |
| `price_adjustments` | [Discounts and margins](#adjust) |
| `logging` | [Logging and alerts](/docs/logging) |
| `secrets` | [Keys from a secret manager](/docs/deploy#secrets) |
| `prompts` | [Prompts that requests use by name](/docs/prompts) |
| `mcp_servers`, `mcp` | [MCP servers and their tools](/docs/tools) |
| `agents`, `a2a` | [Agents that speak A2A](/docs/agents) |
| `stored_responses` | [Going on from a response by its ID](/docs/clients#stored), on any model |
| `health_checks` | [Checking whether each model works](/docs/scale#health) |
| `pass_through` | [Other APIs](#pass-through) |

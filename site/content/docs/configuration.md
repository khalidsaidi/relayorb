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

A route is a model name that clients can use. It needs a `provider` and a `model`. The provider's usual key variable is used unless `key_env` names another. `*` at the end stands for every model of that provider with a known price.

| Field | Meaning |
|---|---|
| `provider`, `model` | See the [list of providers](/docs/providers) |
| `key_env` | The variable with the provider's key |
| `base_url` | Another server with the same API. For OpenAI-style servers it includes `/v1` |
| `region`, `project` | For Bedrock and Vertex |
| `retries` | Extra attempts after a temporary failure. 1 by default |
| `timeout_seconds` | How long to wait for an answer to begin |
| `fallbacks` | Routes to try, in order, when this one fails or the prompt is too long for it |
| `cooldown_seconds` | How long a failing route is tried last. 30 by default |
| `max_output_tokens` | The most output one request may ask for, and what is reserved when it doesn't say. `relayorb start` sets 32,000, or 64,000 for Claude, when the model can write more |
| `context_tokens` | The model's context window, if the price list doesn't have it |
| `max_web_searches` | Hosted searches in one request. 3 by default, 0 to turn them off |
| `cache_prompt` | Asks Claude to cache long prompts |
| `prices`, `price_as` | See [prices](#prices) |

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

Clients use the name `chat` as the model. After a connection failure, a rate limit or an outage, RelayOrb tries the route again, then the other routes, then the fallbacks. Each attempt has its own reservation, so retries can't exceed a budget. The `x-relayorb-route` header names the route that answered. A stream that breaks partway isn't tried again. A key that may use a pool may use everything in it.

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
| `batch` | A whole price table for batches |
| `media` | `micros_per_image`, `image_input_micros_per_million`, `image_output_micros_per_million`, `image_output_tokens`, `audio_input_micros_per_million`, `audio_output_micros_per_million`, `characters_micros_per_million`, `audio_micros_per_hour`, `minimum_audio_seconds`, `rerank_micros_per_search` |

On Azure, `price_as` names the model that a deployment runs, such as `gpt-6-luna`, or `gpt-6-luna:data-zone-us`.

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

Other limits are `weekly_budget_micros`, `monthly_budget_micros`, `budget_micros`, `tokens_per_minute`, `parallel_requests`, `team`, `user` and `cache_ttl_seconds`.

## Other fields {#other}

| Field | Meaning |
|---|---|
| `listen` | Address and port. `127.0.0.1:8787` by default |
| `allow_remote` | Must be `true` for an address that other machines can reach |
| `admin_key_env` | The variable with the dashboard's admin key, at least 32 characters. Without it there is no dashboard |
| `sso` | [Single sign-on](/docs/teams#sso) |
| `logging` | [Logging and alerts](/docs/logging) |

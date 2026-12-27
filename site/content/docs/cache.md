---
title: Cache
description: Answer repeated questions without paying again. Exact or by meaning, in memory, PostgreSQL or Redis, with control for each request.
---
```sh
relayorb gateway key update reports --cache-ttl 600
```

The key now gets the same answer to an identical request for 10 minutes, at no cost and also as a stream. The cache is off by default. Each key has its own answers and never sees those of another. Such an answer carries the header `x-relayorb-cache: hit`.

## One cache for several gateways {#store}

Each gateway keeps answers in memory. To share them, choose a store in `relayorb.json`:

```json
"cache": { "store": "ledger" }
```

| `store` | Answers are kept in |
|---|---|
| `memory` | Each gateway's memory, until it stops |
| `ledger` | The database with the budgets, which gateways can [share](/docs/scale#postgres) |
| `redis` | Redis or Valkey, at the address in the variable that `redis_url_env` names |

```json
"cache": { "store": "redis", "redis_url_env": "REDIS_URL" }
```

Use `rediss://` in the address for an encrypted connection. For a certificate authority of your own, name its file in `RELAYORB_DB_CA`. Redis Cluster and Sentinel don't work. If the store can't be reached, requests go to the model as usual. Budgets never depend on it.

With `ledger` and `redis`, answers are written to that database until they expire.

## Questions that mean the same {#similar}

"What is the capital of France?" and "France's capital?" can share an answer. This needs a route for embeddings, and a key that asks for it:

```json
"routes": {
  "vectors": { "provider": "openai", "model": "text-embedding-3-small" }
},
"cache": { "semantic_route": "vectors" }
```

```sh
relayorb gateway key update reports --cache-ttl 600 --cache-similarity 0.95
```

1 is the same meaning, and 0.5 is the lowest you can set. Start high: similar questions can have different answers, and a low number gives wrong ones. Only the last message may differ. The model, the settings and everything before it must be the same.

Each question costs one embedding, which counts toward the key's budgets. The header is `x-relayorb-cache: similar`.

## Decide for one request {#request}

| Header | `cache` in the request | Effect |
|---|---|---|
| `x-relayorb-cache-ttl: 60` | `{"ttl": 60}` | Keep the answer for 60 seconds, also if the key has no cache. 0 turns it off |
| | `{"use-cache": true}` | Use the cache, for 10 minutes if the key has no time of its own |
| `cache-control: no-cache` | `{"no-cache": true}` | Ask the model, and keep the new answer |
| `cache-control: no-store` | `{"no-store": true}` | Don't keep the answer |
| `cache-control: max-age=30` | `{"s-maxage": 30}` | Take only answers from the last 30 seconds |
| | `{"namespace": "v2"}` | Keep these answers apart from the others |

With OpenAI's SDK for Python, put it in `extra_body`.

This is separate from [prompt caching](/docs/configuration#routes) at the provider, which makes long prompts cheaper but still calls the model.

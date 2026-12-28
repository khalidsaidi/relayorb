---
title: Fix a problem
description: What RelayOrb's messages mean and what to do about them, from a port in use to refused requests.
---
Every message says what to change. This page has more detail. Start with this, which explains the last request:

```sh
relayorb gateway diagnose
```

## It doesn't start {#start}

| Message | What to do |
|---|---|
| Another program uses the address | `relayorb start --listen 127.0.0.1:8788` |
| Another gateway is serving this ledger | It runs already. Use it, or run `relayorb stop` first |
| … isn't set | The configuration names a key that this terminal doesn't have. Export it, or put it in `relayorb.env` next to the file |
| `relayorb.json` line …, column … | Fix that place in the file |
| `relayorb`: command not found | Use `npx @khalidsaidi/relayorb`, or open a new terminal after installing |

## A request is refused {#requests}

| Status | Code | What to do |
|---|---|---|
| 401 | `invalid_api_key` | Send a RelayOrb key, not the provider's. It may have been revoked or have expired |
| 403 | `route_denied` | The key may not use this model. See `GET /v1/models`, or change the key's `--route` |
| 402 | `over_budget` | The message names the budget. Raise it, or lower `max_tokens` so that [less is reserved](/docs/budgets#reserved) |
| 402 | `storage_limit` | [Vector stores](/docs/clients#vector-stores) could grow beyond `vector_store_gb` |
| 429 | `rate_limited` | The key's own limit. Raise `--rpm`, `--tpm` or `--parallel` |
| 400 | `unpriced_request` | No known price. Run `relayorb gateway prices update`, or [set one](/docs/configuration#prices) |
| 400 | `missing_provider_key` | The provider's key isn't set. Set its variable, or [enter it](/docs/providers#keys) while the gateway runs |
| 400 | `unsupported_request` | The message names the field that [can't be priced](/docs/clients#refused) |
| 502 | `upstream_connection` | The provider couldn't be reached, also after retries and fallbacks |

An error with another code comes from the provider and is passed on unchanged. A 401 like that means the provider's key is wrong. The header `x-relayorb-request-id` is on every request that RelayOrb recorded.

## Claude Code or Codex doesn't use the gateway {#tools}

Start them with `relayorb claude` or `relayorb codex`. If you set the address by hand and nothing shows up in `relayorb gateway usage`, Claude Code's settings file probably names another address.

## Spending looks too high {#spending}

Requests that were cancelled count as a high estimate. They end in `_estimate` in the usage list. [Correct them](/docs/budgets#usage) after checking the provider's bill.

## Still stuck {#help}

[Open an issue](https://github.com/khalidsaidi/relayorb/issues) with the message and `relayorb --version`. Leave out keys.

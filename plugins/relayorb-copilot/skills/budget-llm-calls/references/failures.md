# Failures

Messages are quoted from RelayOrb 1.0.1. Startup messages are printed to standard error
with the prefix `relayorb: `. HTTP errors have the body
`{"error":{"code":"<code>","type":"<code>","message":"<message>"}}`.

## The gateway does not start

| Message | Cause | Fix |
|---|---|---|
| `<VARIABLE> isn't set. Export it, or add …` | A `key_env` variable is not set in the shell that starts the gateway | The developer sets it there. Do not set it for them with a real value |
| `<VARIABLE> must contain an ASCII key without spaces` | The value is empty or has a space, a quote left in by a `.env` loader, or a non-ASCII character | The developer corrects the value |
| `each app must have a distinct key` | Two apps' key variables hold the same value | One generated key per app |
| `another gateway is serving this ledger` | A gateway process already holds the ledger's lock | Use the running gateway, or stop it. A separate ledger is selected with `--db <path>` or `RELAYORB_DB` |
| `listen must be a local loopback address unless allow_remote is true` | `listen` is not on `127.0.0.1` or `::1` | Put it back, unless the developer wants to share the gateway |
| `relayorb.json line L, column C: …` | Invalid JSON, a wrong type, or a field the config does not have | Fix that position. Remove any added field |
| `configure at least one route, or set admin_key_env …` | `routes` is empty | Add one |
| `route R has a missing model or credential variable`, or `invalid token limits …` | Empty `model` or `key_env`, a token limit of 0, or `max_output_tokens` above `context_tokens` | Correct the field, or leave a limit out to use the price list |
| `route R: token prices must be positive for input and output and nonnegative for cache` | A price set by hand is `0` or negative | Leave `prices` out to use the price list, or get the price from the developer |
| `cache_prompt requires Claude cache read and write prices` | `cache_prompt` is on without both cache prices, or on an OpenAI route | Add both prices, or remove `cache_prompt` |
| `app A has invalid limits or unknown allowed routes` | A limit of 0, no budget, an empty `allowed_routes`, or an alias that is not under `routes` | Correct the app |
| `another program uses <address>` | Another process has the port | Stop it or change the port in `listen` and in the client's base URL |

## A request is refused by the gateway

None of these reach a provider.

| Status and code | Message | Cause | Fix |
|---|---|---|---|
| 401 `invalid_api_key` | "Supply a valid RelayOrb app key in the Authorization or x-api-key header." | The client sends no key, the provider key, a revoked or expired key, or a key the gateway was not started with | The client reads the app's `key_env` variable, and it holds the same value in both environments |
| 400 `invalid_json` | "Expected a JSON request body." | The body is not JSON | Fix the caller |
| 400 `missing_model` | "Choose a model or route in the model field." | No `model` | Send the route alias |
| 403 `route_denied` | "This key cannot use the model or route …" | The model is not one of the app's aliases or their model IDs | Use the alias, or add the route to `allowed_routes` if the developer wants this app to have it |
| 400 `unsupported_request` | "this gateway doesn't support … in chat completions. Leave it out" | A top-level field outside the allowed set | Remove the field at the call site. The [fit check](fit-check.md) lists the allowed set. If the application needs the field, that call site does not fit |
| 400 `unsupported_request` | "the output limit must be from 1 to N tokens on this route" | The requested cap is 0 or above the route's `max_output_tokens` | Lower the cap in code, or raise the route's cap and size the budget again |
| 400 `unsupported_request` | Any other message | A rule in the [fit check](fit-check.md), which lists each message | As listed there |
| 400 `unpriced_request` | "no known price for …" or another message about the price list | The route leaves out its prices and the list doesn't cover its model, deployment or server | Run `relayorb gateway prices update --config relayorb.json`. If it still isn't listed, set `context_tokens`, `max_output_tokens` and `prices` from the provider's pages. On `azure`, set `price_as` |
| 400 `unpriced_request` | "Cannot reserve a reliable upper cost for this request." | The hold does not fit the ledger's number range | Check the route's prices and token limits |
| 429 `rate_limited` | "This key has reached its requests-per-minute limit.", or a team, user or the gateway instead of the key, and `tokens-per-minute` or `parallel requests` | `requests_per_minute` requests were admitted for this app in the last 60 seconds. The response has `Retry-After: 60` | Raise `requests_per_minute` to the real peak and restart the gateway, or slow the caller |
| 402 `over_budget` | "… It could cost up to …, and … of … is left." | Spent plus held plus this request's hold is above the budget the message names, which can also be the team's, the user's or the gateway's | See below |
| 500 `ledger_error` | "RelayOrb could not complete a local accounting operation." | The ledger file could not be written | Check disk space and permissions on the ledger's directory |

## Working through 402 over_budget

1. Get the ledger's view:
   `relayorb gateway usage --config relayorb.json --json > usage.json`.
   Each app has its budgets, `spent_micros`, `spent_today_micros`,
   `spent_this_month_micros`, `reserved_micros` and `remaining_micros`. Each request has an `id`, an `outcome` and either `cost_micros`
   or `reserved_micros`.
2. Size again with it:
   `python3 scripts/size_budget.py relayorb.json --prices prices.json --usage usage.json --app <app>=<n>`.
3. Read the result:
   - The spend is near the budget: it is used up. A daily or monthly budget starts again
     with the next UTC day or month. Only the developer decides to raise a budget.
   - `reserved_micros` is 0 and the app is `TOO SMALL`: the budget never covered the
     concurrency. Use the options in [config and sizing](config-and-sizing.md).
   - Spend looks too high after cancelled requests: outcomes ending in `_estimate` are high
     estimates, because the provider reported no usage. Give the developer the request `id`
     and `provider_request_id`. After the developer has looked up the provider's charge,
     they correct it: `relayorb gateway reconcile <request-id> --cost-micros <amount>`.
     Do not run this yourself, and do not propose an amount.

## The request reached the provider

The gateway adds the header `x-relayorb-request-id` to these responses.

| Seen | Meaning |
|---|---|
| The provider's own error status and body, for example 401, 404 or 429 | The provider refused the request: a wrong provider key, a model ID the account cannot use, or the provider's own rate limit. The body is the provider's, so its `error.code` is not `rate_limited`. The ledger outcome is `provider_rejected` with a cost of 0. Fix the route's `model` or the provider key |
| 502 `upstream_connection`, "RelayOrb could not complete the connection to the model provider." | No connection to the provider after retries and fallbacks |
| 502 `upstream_body`, "The model provider response was interrupted." or "The model provider returned an invalid completion." | The answer was cut off or unreadable |
| 502 `upstream_stream`, "The model provider returned an unexpected stream format." | A streaming request did not get an event stream back |

## Ledger outcomes in `gateway usage`

| `outcome` | Meaning |
|---|---|
| `completed` | Answered; `cost_micros` is the cost computed from reported usage |
| `pending` | In flight; holds `reserved_micros` |
| `completed_estimate`, `interrupted_estimate` | The provider reported no usage, for example after a cancellation. `cost_micros` is a high estimate |
| `cached` | Answered from the response cache; cost 0 |
| `upstream_error` | The provider could not be reached or failed; a later attempt may have answered |
| `unresolved` | The ledger could not be updated; keeps its hold until the gateway restarts or `gateway reconcile` |
| `reconciled` | Corrected by `gateway reconcile` |
| `provider_rejected` | The provider refused it; cost 0 |
| `provider_error` | The provider answered with an error status and reported usage |
| `interrupted` | A stream ended early, after usage was reported |
| `over_reservation` | The cost was above the hold. A price or `context_tokens` in the route is too low; correct it from the provider's pages |
| `rate_limited`, `over_budget`, `route_denied`, `unsupported_request`, `invalid_json`, `missing_model`, `unpriced_request` | Refused by the gateway, as above |

# Config and sizing

## The config file

`relayorb.json` is read by `relayorb gateway serve --config relayorb.json`. The bundled
[example](../assets/relayorb.example.json) is a copy of
`site/public/gateway.example.json` from RelayOrb 1.2.2. Unknown fields are refused
("relayorb.json line L, column C: …"), and JSON has no comments, so the file
cannot carry notes.

| Field | Meaning |
|---|---|
| `listen` | Address and port. Default `127.0.0.1:8787` |
| `allow_remote` | Optional. Must be true to listen beyond loopback |
| `admin_key_env` | Optional. Name of the variable holding the dashboard's admin key |
| `apps.<name>.key_env` | Name of the variable holding this app's key. Each app needs a different key value |
| `apps.<name>.allowed_routes` | Route aliases this app may use. Each must exist under `routes` |
| `apps.<name>.requests_per_minute` | Admitted requests allowed in any 60 seconds. Greater than 0 |
| `apps.<name>.budget_micros` | Lifetime budget in USD micros. 1 dollar is 1,000,000. The app, its team, its user or the gateway needs a budget |
| `apps.<name>.daily_budget_micros`, `weekly_budget_micros`, `monthly_budget_micros` | Optional budgets for each UTC day, week from Monday, and month |
| `apps.<name>.cache_ttl_seconds` | Optional. Answers identical requests from memory for this long |
| `routes.<alias>.provider` | One of the 49 [providers](https://relayorb.com/docs/providers), such as `openai`, `anthropic`, `gemini` or `groq` |
| `routes.<alias>.model` | The provider's model ID, or the Azure deployment name |
| `routes.<alias>.key_env` | Name of the variable holding the provider key. Optional when it is the usual one, such as `OPENAI_API_KEY`. Not used by `vertex` and local servers |
| `routes.<alias>.base_url` | Required for `azure`. Optional for other servers that speak the provider's API; include `/v1` for OpenAI-style ones |
| `routes.<alias>.region`, `project` | `bedrock` needs `region`; `vertex` needs `project` |
| `routes.<alias>.retries`, `cooldown_seconds`, `fallbacks` | Optional. Default 1, 30 and none |
| `routes.<alias>.max_web_searches` | Optional. Default 3; 0 turns web search off |
| `routes.<alias>.price_as` | Name of the price list entry. Required for `azure` unless the prices and limits are set by hand |
| `routes.<alias>.context_tokens` | Optional. The model's documented context window. From the price list when unset |
| `routes.<alias>.max_output_tokens` | Largest output cap a request may ask for; at most `context_tokens`. The model's maximum when unset |
| `routes.<alias>.prices` | Optional. Replaces every listed price for the route. The price list is used when unset |
| `routes.<alias>.prices.input_micros_per_million` | Required in `prices`. USD micros per million input tokens. Greater than 0, unless the route has a `base_url` |
| `routes.<alias>.prices.output_micros_per_million` | Required in `prices`. USD micros per million output tokens. The same rule applies |
| `routes.<alias>.prices.cache_read_micros_per_million` | Optional. Price of cached input |
| `routes.<alias>.prices.cache_write_micros_per_million` | Optional. Price of writing to the cache. 1.25 times the input price when unset |
| `routes.<alias>.prices.cache_write_1h_micros_per_million` | Optional. Price of one-hour cache writes. Twice the input price when unset |
| `routes.<alias>.prices.web_search_micros_per_call` | Optional. Default 10,000 |
| `routes.<alias>.prices.long_context` | Optional. `above_input_tokens` and the rates that apply to the whole request past it |
| `routes.<alias>.cache_prompt` | Optional, Claude routes only. Needs both cache prices |
| `price_updates` | Optional. `false` stops the daily refresh of the price list |
| `pools.<name>` | Optional. `routes` maps route names to weights; `fallbacks` lists routes to try after them |

A provider price of $0.75 per million tokens is `750000`.

## Choices to make from the inventory

- **One app per service.** Name the app after the service and give it its own variable,
  for example `RELAYORB_WORKER_KEY`. The developer generates each value with
  `openssl rand -hex 32` and sets it in the shell that starts the gateway and in that
  service's environment.
- **One route per model in use.** Use a short alias that says what the route is for. An
  app may request a route by alias or by model ID; an alias wins.
- **`max_output_tokens`** is the largest cap any call site of that route sends. A request
  asking for more is refused. A request with no cap is given this value, or less when its
  prompt is long, and held for it, so do not leave it at a model maximum the code never needs.
- **Prices and `context_tokens`** come from the [price list](https://relayorb.com/prices)
  when you leave them out. `relayorb gateway prices --config relayorb.json` shows each
  route's price, its source and when it was checked.
- **Prices and windows are never guessed.** For a model the list doesn't cover, ask the
  developer for the values on the provider's own pages. Until the route has them, the gateway
  refuses its requests with `unpriced_request`. `context_tokens` caps what a prompt can be
  held for, so a number that is too low weakens the budget.
- **`requests_per_minute`** is at least the real peak per minute from the inventory.

## What a request holds

Before a request is sent, the gateway holds this amount against the app's budget
(`Prices::reserve` in `crates/relayorb/src/gateway/config.rs`):

```text
input   = min(context_tokens, bytes of the request body + 2,048)
ceiling = max(input price, cache read price, cache write price)
hold    = ceil((input × ceiling + output cap × output price) / 1,000,000)
```

- Documents, stored conversations, and images on routes other than Claude hold the whole
  `context_tokens`. A Claude image adds 4,784 tokens.
- Allowed web searches multiply the input, because the model rereads it after each one,
  and add 20,000 tokens per result and the search fee.
- `n` answers hold the output cap `n` times.
- The output cap is the request's own limit, or the route's `max_output_tokens`.
- `long_context` rates apply when the input passes their threshold.

The request is admitted only if, for every budget the app has,

```text
spent in the period + held by other requests + hold ≤ budget
```

When the provider reports usage, the hold is replaced by the actual cost.

## Worked example

The bundled example takes its prices from the list. On December 25, 2026, its `claude`
route had a cache write price of 2,500,000 and an output price of 10,000,000, with a
1,024-token cap. A request body of 8,000 bytes holds

```text
hold = ((8,000 + 2,048) × 2,500,000 + 1,024 × 10,000,000) / 1,000,000 = 35,360 micros
```

That is about 4 cents. A prompt that fills the 1,000,000-token window holds 2,510,240
micros, $2.51, so a budget of 5,000,000 admits only one of those at a time.

## Running the sizer

```sh
relayorb gateway prices --config relayorb.json --json > prices.json
python3 scripts/size_budget.py relayorb.json --prices prices.json --app my-app=3
```

```text
app my-app: lifetime budget 5000000 micros ($5.000000), spent 0, held 0
  route openai: holds up to 263268 micros ($0.263268) per in-flight request
  route claude: holds up to 2510240 micros ($2.510240) per in-flight request
  admits 1 concurrent request(s) on its most expensive route (claude)
  concurrency 3 needs a budget of at least 7530720 micros ($7.530720): TOO SMALL by 2530720 micros
```

With `--prompt-bytes 8000`, the same app fits:

```text
app my-app: lifetime budget 5000000 micros ($5.000000), spent 0, held 0
  route openai: holds up to 1768 micros ($0.001768) per in-flight request
  route claude: holds up to 35360 micros ($0.035360) per in-flight request
  admits 141 concurrent request(s) on its most expensive route (claude)
  concurrency 3 needs a budget of at least 106080 micros ($0.106080): OK, 4893920 micros can be spent before this concurrency is denied
```

- `--prices FILE` takes the output of `relayorb gateway prices --config relayorb.json
  --json`. You can leave it out if every route sets its own prices and limits.
- `--prompt-bytes N` is the size of the largest request body the code sends. Leave it out
  when prompts have no known bound.
- `--searches N` counts hosted web searches one request may run.
- `--concurrency N` sets one number for every app; `--app NAME=N` sets it per app.
- `--usage FILE` takes the output of `relayorb gateway usage --config relayorb.json
  --json` and counts what the ledger has already spent and still holds, which is what
  decides admission on a gateway that has been running.
- `--json` prints the same report as JSON.
- Exit status 0: every app fits. 1: at least one is too small. 2: the config could not
  be sized; the message names the field.

The sizer assumes the worst case, every in-flight request on the app's most expensive
route at the route's full output cap. The minimum it prints only admits the requests;
the budget must also cover what the developer wants to spend. With the `OK` verdict it
prints how much can be spent before that concurrency starts to be denied.

When the result is `TOO SMALL`, the options are: raise the budget; lower the
concurrency in the code; lower `max_output_tokens`; or move the service to a model with
a smaller window or lower price. Lowering `context_tokens` below the real window is not
an option.

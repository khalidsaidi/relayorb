# Config and sizing

## The config file

`relayorb.json` is read by `relayorb gateway serve --config relayorb.json`. The bundled
[example](../assets/relayorb.example.json) is a copy of
`site/public/gateway.example.json` from RelayOrb 0.4.0. Unknown fields are refused
("invalid gateway config at line L, column C"), and JSON has no comments, so the file
cannot carry notes.

| Field | Meaning |
|---|---|
| `listen` | Loopback address and port. Default `127.0.0.1:8787` |
| `apps.<name>.key_env` | Name of the variable holding this app's key. Each app needs a different key value |
| `apps.<name>.allowed_routes` | Route aliases this app may use. Each must exist under `routes` |
| `apps.<name>.requests_per_minute` | Admitted requests allowed in any 60 seconds. Greater than 0 |
| `apps.<name>.budget_micros` | Lifetime budget in USD micros. 1 dollar is 1,000,000. Greater than 0 |
| `routes.<alias>.provider` | `openai` or `anthropic` |
| `routes.<alias>.model` | The provider's model ID |
| `routes.<alias>.key_env` | Name of the variable holding the provider key |
| `routes.<alias>.context_tokens` | The model's documented context window |
| `routes.<alias>.max_output_tokens` | Largest output cap a request may ask for; at most `context_tokens` |
| `routes.<alias>.prices.input_micros_per_million` | USD micros per million input tokens. Greater than 0 |
| `routes.<alias>.prices.output_micros_per_million` | USD micros per million output tokens. Greater than 0 |
| `routes.<alias>.prices.cache_read_micros_per_million` | Optional. Price of cached input |
| `routes.<alias>.prices.cache_write_micros_per_million` | Optional. Price of writing to the cache |
| `routes.<alias>.cache_prompt` | Optional, Anthropic routes only. Needs both cache prices |

A provider price of $0.75 per million tokens is `750000`.

## Choices to make from the inventory

- **One app per service.** Name the app after the service and give it its own variable,
  for example `RELAYORB_WORKER_KEY`. The developer generates each value with
  `openssl rand -hex 32` and sets it in the shell that starts the gateway and in that
  service's environment.
- **One route per model in use.** Use a short alias that says what the route is for, and
  do not give two routes the same `model` within one app's `allowed_routes`: the gateway
  refuses that as ambiguous. An alias must not equal another route's model ID.
- **`max_output_tokens`** is the largest cap any call site of that route sends. A request
  asking for more is refused. A request with no cap is given this value, and held for
  it, so do not leave it at a model maximum the code never needs.
- **`context_tokens`** is the provider's documented context window. The gateway does not
  count prompt tokens before sending; it relies on this number as the upper bound.
- **Prices and windows are never guessed.** Ask the developer for the provider's price
  page values. Until you have them, write `0`. The gateway then refuses to start
  ("token prices must be positive for input and output and nonnegative for cache", or
  "route R has a missing model, credential variable or invalid token limits"), and
  `size_budget.py` names the unfilled field.
- **`requests_per_minute`** is at least the real peak per minute from the inventory.

## What a request holds

Before a request is sent, the gateway holds this amount against the app's budget
(`Prices::reserve` in `crates/relayorb/src/gateway/config.rs`):

```text
ceiling = max(input price, cache read price, cache write price)
hold    = ceil((context_tokens × ceiling + output cap × output price) / 1,000,000)
```

The output cap is the request's `max_completion_tokens` or `max_tokens`, or the route's
`max_output_tokens` when the request has none. The request is admitted only if

```text
spent + held by other requests + hold ≤ budget_micros
```

When the provider reports usage, the hold is replaced by the actual cost.

## Worked example

In the bundled example, the `claude` route has a 1,000,000-token window, a cache write
price of 2,500,000 and an output price of 10,000,000 with a 1,024-token cap:

```text
hold = (1,000,000 × 2,500,000 + 1,024 × 10,000,000) / 1,000,000 = 2,510,240 micros
```

That is $2.51 held for each in-flight request, against a budget of 5,000,000. One
request fits. A second concurrent request needs 5,020,480 and gets `402 over_budget`,
although neither request may cost more than a few cents. The `openai` route holds
304,608 micros.

## Running the sizer

```sh
python3 scripts/size_budget.py relayorb.json --app my-app=3
```

```text
app my-app: budget 5000000 micros ($5.000000), spent 0, held 0
  route openai: holds 304608 micros ($0.304608) per in-flight request
  route claude: holds 2510240 micros ($2.510240) per in-flight request
  admits 1 concurrent request(s) on its most expensive route (claude)
  concurrency 3 needs a budget of at least 7530720 micros ($7.530720): TOO SMALL by 2530720 micros
```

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

When the result is `TOO SMALL`, the options are: raise `budget_micros`; lower the
concurrency in the code; lower `max_output_tokens`; or move the service to a model with
a smaller window or lower price. Lowering `context_tokens` below the real window is not
an option.

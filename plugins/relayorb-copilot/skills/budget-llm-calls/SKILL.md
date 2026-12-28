---
name: budget-llm-calls
description: Routes a repository's model calls (OpenAI, Anthropic, Gemini, Azure, Bedrock, Groq and others) through a local RelayOrb gateway with a per-service key, allowed models, a rate limit and a spending budget sized to the code's real concurrency, then proves the policy without spending. Use when a developer wants a hard spending cap or model allow-list for LLM calls made by their own code, or when a RelayOrb gateway answers 400 unsupported_request, 402 over_budget, 403 route_denied or 429.
---

# Route this repository's LLM calls through a budgeted local gateway

RelayOrb's gateway is one process, on a loopback address by default. It serves OpenAI's
and Anthropic's APIs, for text, embeddings, images, audio, reranking and batches, and forwards
each admitted request to the route's provider with the developer's credentials. Before
forwarding, it holds the most the request could cost against the calling app's budget, so
the budget holds as long as its prices and limits are right. They come from the
[RelayOrb price list](https://relayorb.com/prices) or from the config. This skill fits
that gateway to the code in the current repository. Everything here matches RelayOrb 1.5.0, the release `npm install -g @khalidsaidi/relayorb` installs.

Paths such as `scripts/size_budget.py` are relative to this skill's directory.

## When to use

- The repository calls models on a supported provider and the developer wants a spending cap,
  a per-service key or a model allow-list enforced outside the application code.
- A gateway is already configured and returns an error listed under [Failures](#failures).

## When not to use

- The calls do not fit the gateway (step 1). Say so and stop.
- The developer wants usage reports only. The gateway always enforces a budget.
- The calls run somewhere the gateway cannot: a serverless function, an edge runtime, or a
  browser. The gateway is a long-running local process with a ledger on disk.

## Inputs

- The repository, with read and write access.
- From the developer: which services to cover, a budget in US dollars for each, and prices
  for any model the price list doesn't cover. Never guess a price.
- Tools on the machine: `relayorb` 1.5.0 (`relayorb --version`), `python3`, `sh` and `curl`.
  On Windows, run the scripts in Git Bash or WSL. If one is missing, name it and stop.

## Procedure

1. **Check the fit before changing anything.** Apply every rule in the
   [fit check](references/fit-check.md) to the call sites found in step 2. The gateway
   refuses what it cannot price, such as hosted tools other than web search. One failed
   rule on a call site means that call site does not fit. Then decide:
   - every call site fits: continue;
   - some fit: list the ones that do not, ask whether to cover only the ones that fit,
     and leave the others exactly as they are;
   - none fit, or the application cannot reach the gateway: report
     the rule that failed, with file and line, and stop. Do not integrate part of a
     call path.

2. **Take inventory.** Use the search patterns in the [inventory](references/inventory.md)
   to record, for each service: where the SDK client is built, how it gets its base URL
   and key, every model ID, every output cap, every request field, and the real
   concurrency. Concurrency is the number of requests that can be in flight at once:
   worker processes times the calls each can have open. If the code has no bound, for
   example a `Promise.all` or `asyncio.gather` over a list of unknown size, do not make
   up a number. Ask for the largest batch, or propose a limiter and wait for the answer.

3. **Write `relayorb.json`** at the repository root, starting from the bundled
   [example](assets/relayorb.example.json) and following
   [config and sizing](references/config-and-sizing.md). Use one app per service, each
   with its own `key_env`. Add one route per model actually used, and give each app only
   the routes its code uses. Set `max_output_tokens` to the largest cap that service
   requests. Leave out `context_tokens` and `prices`, then run
   `relayorb gateway prices --config relayorb.json`. A route that says
   `Refuses requests` isn't on the price list: ask the developer for its context window and
   prices, or take them from the provider's own pages. Keep any price the developer already
   set by hand.

4. **Size the budget.** Run:

   ```sh
   relayorb gateway prices --config relayorb.json --json > prices.json
   python3 scripts/size_budget.py relayorb.json --prices prices.json --app <app>=<concurrency> --prompt-bytes <largest body>
   ```

   Each in-flight request holds the cost of its prompt, counting one token per byte, plus
   its output cap. Leave out `--prompt-bytes` when prompts have no known bound, or contain
   documents or images: those can hold a full context window. An app whose budget is below `concurrency × hold` gets
   `402 over_budget` on requests it could afford. If the script prints `TOO SMALL`, show
   the developer the numbers and offer the three real options: raise the budget,
   lower the concurrency in the code, or lower `max_output_tokens`. Do not set
   `context_tokens` below the model's real window to make the numbers fit; that removes
   the guarantee. Exit status 0 is required before step 5.

5. **Edit the client.** At each client construction in scope: set the base URL to
   `http://<listen>/v1` for an OpenAI SDK or `http://<listen>` for an Anthropic SDK, read the API key from the app's `key_env` variable, and replace
   each model ID with its route alias. An
   `AzureOpenAI` client becomes a plain `OpenAI` client. Add the
   variable names, without values, to `.env.example`. The application's environment no
   longer needs the provider key; only the process that runs the gateway does.

6. **Verify without spending. This gate is required.** Write each distinct request body
   the edited code will send to a temporary JSON file, then run:

   ```sh
   sh scripts/verify_gateway.sh -r [responses:|messages:|embeddings:]<request.json> relayorb.json <APP_KEY_ENV> <alias>...
   ```

   The script starts a throwaway gateway from a copy of the config with 1-micro budgets,
   placeholder keys and a temporary ledger, so nothing can reach a provider. It must
   print `PASS` for every line: the gateway starts, the app key lists the aliases, a wrong
   key gets `401 invalid_api_key`, a model outside the app's routes gets
   `403 route_denied`, and each request body is refused only for budget. Run it once per
   app. Fix every `FAIL` with the [failures](references/failures.md) table and run it
   again. Do not report the integration as done before this passes.

7. **Offer one paid request, and send it only after the developer says yes.** The
   developer starts the real gateway in their own shell, with the real keys set:
   `relayorb gateway serve --config relayorb.json`. Run one call through the
   application, then `relayorb gateway usage --config relayorb.json --json`. Expect the
   newest request to have `"outcome": "completed"` and a `cost_micros`, and the app to
   show `reserved_micros` of 0.

Report the files changed, the sizing output, the verification output, and whether the
paid request was run.

## Failures

| Seen | Cause | Fix |
|---|---|---|
| `<VARIABLE> isn't set` at startup | A `key_env` variable is not set where the gateway starts | The developer sets it in that shell |
| `each app must have a distinct key` at startup | Two apps' key variables hold the same value | Generate one key per app: `openssl rand -hex 32` |
| `another gateway is serving this ledger` at startup | A gateway already runs on the same ledger file | Use the running one, or stop it first |
| 400 `unsupported_request`, "this gateway doesn't support … in chat completions" | A chat completion has a field outside the allowed set | Remove the field at the call site, or leave that call site out |
| 400 `unsupported_request`, "the output limit must be a positive number of tokens" | The requested cap is 0 or not a number. One above the route's `max_output_tokens` is lowered to it | Correct the cap in code, then repeat step 4 |
| 400 `unpriced_request`, "no known price" | The price list doesn't cover the route's model | Run `relayorb gateway prices update --config relayorb.json`, or set the route's prices and limits from the provider's pages |
| 402 `over_budget` | Spent plus held plus this request's hold exceeds the budget the message names | Repeat step 4 with `--usage` |
| 429 `rate_limited` | The app reached `requests_per_minute` in the last 60 seconds | Raise the limit to the real peak, or slow the caller |

Every other startup message, status and ledger outcome is in
[failures](references/failures.md).

## Hard limits

- Never write a key value into a file, a command line or the chat. Files hold variable
  names only. Do not read the developer's key variables.
- Never move `listen` off a loopback address or set `allow_remote` unless the developer
  asks to share the gateway. It serves plain HTTP.
- Never run `relayorb gateway reconcile` unless the developer asks for it and has checked
  the provider's charge for that request.
- Never send a request that reaches a provider without the developer's explicit yes.
- Never guess a price or a context window.

---
name: relayorb
description: >-
  Set up and run RelayOrb, a self-hosted gateway that puts AI models from any provider, MCP tools
  and A2A agents behind one address and one key. Use when someone wants one endpoint for several
  providers, fallbacks, load balancing, cost tracking or logs; wants to share provider keys with
  teammates or apps without handing them out; wants a daily or monthly dollar limit for Claude Code,
  Codex, an app or an agent; fears or got a surprise bill for model APIs, or has agents that loop;
  wants to share MCP tools or agents, or to hide personal data from models; or mentions RelayOrb,
  its keys, or a request it refused. Also covers recording MCP servers.
---

# RelayOrb

Use the [docs](https://relayorb.com/docs), also as [one Markdown file](https://relayorb.com/llms-full.txt),
for RelayOrb 1.7.0. Give the user a command to run locally, or their specific config.
Ask for `relayorb --version` when it matters. Keep credentials in environment variables
and use sanitized excerpts of logs, configuration, and usage output.

When the RelayOrb MCP tools are available, use `build_gateway_config` for a
single-app configuration and `estimate_gateway_reservation` to calculate a
hold. Send only the selected fields the tool accepts. Keep model prompts,
credentials, complete configurations from existing installs, and raw MCP
recordings out of hosted tool inputs.

## Start a gateway

If no gateway runs on this machine yet, follow the `setup` skill. The user installs RelayOrb,
then the skill starts it and has them connect a provider in the dashboard. Then:

- `relayorb claude` and `relayorb codex` run those tools through the gateway, with a key and budget
  of their own. `--daily-usd 10` sets the budget, and `--model NAME` picks a model. The tool's own
  settings aren't changed, so only sessions started this way are limited. This needs an API key
  from a provider. Someone signed in with a Claude or ChatGPT plan pays through the plan, which
  RelayOrb doesn't limit.
- `relayorb dashboard` opens the dashboard, signed in. **Models**, **Connect a provider** checks a
  key and adds that provider's models.
- `relayorb start --background` starts the gateway on `127.0.0.1:8787`, and `relayorb stop` stops it.
  The configuration is `~/.relayorb/relayorb.json`.

A route needs a provider and a model, for example
`"claude-haiku": { "provider": "anthropic", "model": "claude-haiku-5-5" }`. The
[provider pages](https://relayorb.com/docs/providers) show each one. Leave out prices and
limits when the [price list](https://relayorb.com/prices) covers the model. On `azure`, set
`price_as` to the model the deployment runs. A model server on the user's own network needs
only its `base_url`. For other models, take prices from the provider's own pages.
`relayorb gateway prices` shows what each route uses.

OpenAI SDKs use `http://127.0.0.1:8787/v1`, and Anthropic SDKs `http://127.0.0.1:8787`,
with a RelayOrb key. Gemini SDKs use `http://127.0.0.1:8787` too. Any text model works
through all of them. Sending a request can incur provider charges; `GET /v1/models` does not.
[Clients](https://relayorb.com/docs/clients) has guides for editors and chat apps, and covers
images, speech, transcripts, videos, PDFs, embeddings and reranking.

Provider keys come from environment variables, or the user enters them in the dashboard or
with `relayorb gateway provider-key set`, which stores them encrypted and needs no restart.
They should type a key there themselves, not in the chat.

Models without a search of their own can search the web through a search service in the
config. An admin can turn on `stored_responses`, so `previous_response_id` and background
responses work on every text model.

## Import an existing setup

`relayorb gateway import litellm config.yaml --dry-run` shows what would be converted, and
what can't be. Without `--dry-run` it writes the configuration. `--database "$DATABASE_URL"`
also brings keys, teams, users, budgets and spending. The old setup is only read. See the
[guide](https://relayorb.com/docs/import).

## Manage keys and budgets

`relayorb gateway key create NAME --daily-usd 10 --monthly-usd 100 --route ROUTE` prints a
new key once. `key update`, `key revoke` and `key list` take effect without a restart.
Budgets can be daily, weekly, monthly (all UTC) and lifetime. `gateway team set` and
`gateway user set` give teams and users limits, and `gateway limits` the whole gateway. A
request must fit every one that is set. A key needs a budget of its own, its
team's, its user's or the gateway's, unless it was created with `--no-budget`.
`gateway organization` puts limits above several teams.

The gateway answers only its own machine unless started with `--listen` and
`--allow-remote`. Recommend those only when the user wants to share it, with TLS in
front. Several gateways can share a PostgreSQL ledger with `--db`. The dashboard at `/admin`
needs the admin key, or [single sign-on](https://relayorb.com/docs/teams#sso) with OpenID
Connect or SAML once it is set up. A company directory can add people and teams with
[SCIM](https://relayorb.com/docs/teams#scim).

## Share MCP servers and add guardrails

`mcp_servers` in the config, or **MCP servers** in the dashboard, puts MCP servers and REST APIs
with an OpenAPI file behind `/mcp`, with the same keys. `allowed_mcp` on a key names the servers
and tools it may use. See the [MCP gateway](https://relayorb.com/docs/tools).

`guardrails` in the config, or **Guardrails** in the dashboard, hides personal data and secrets
from models, blocks prompt attacks, limits what tools are called with, and asks checks of the
user's own. `relayorb gateway guardrail try "TEXT"` shows what they do without a model. See
[guardrails](https://relayorb.com/docs/guardrails).

## Put agents behind the gateway

`agents` in the config, or **Agents** in the dashboard, puts agents that speak A2A 1.0 or 0.3
behind `/a2a/NAME`, with the same keys. See [agents](https://relayorb.com/docs/agents).

- `relayorb gateway agent` lists the agents and says which ones answer.
- A key can use no agent until its own list, its team's or its user's names one:
  `relayorb gateway key create NAME --agent research --daily-usd 5`.
- What an agent may use for its callers is in its `models`, `mcp` and `agents`. It then gets a
  pass in the `x-relayorb-pass` header of each message, and uses it as its RelayOrb key. All it
  does with the pass counts toward the first caller's budget. A key of the agent's own needs
  `--needs-pass`, or the agent could spend outside that budget.
- `max_cost_micros` limits what one message may cost with all it leads to. Loops stop at
  `a2a.max_depth` (8) and `a2a.max_calls` (250).
- `relayorb gateway chain REQUEST_ID` shows each step of a chain and its cost. A refused
  message is a JSON-RPC error with status 200, and its `reason` says why.

## Diagnose

- `relayorb gateway usage --app <name> --json` shows recent outcomes and spent, reserved
  and remaining budget. One dollar is 1,000,000 USD micros. The request rate uses a
  rolling 60-second window.
- For RelayOrb's own errors, 401 means the key is unknown, revoked or expired. 403 means
  the model is outside the key's routes. 429 with `rate_limited` is the local limit.
  Distinguish a provider error from a gateway denial before suggesting a policy change.
- 402 with `over_budget` means the most this request could cost doesn't fit the budget
  named in the message. That amount covers the prompt size, output cap and allowed web
  searches. Requests still in flight count too. Lowering the requested output helps, and
  so does lowering `max_output_tokens` or `max_web_searches` on the route.
- `missing_provider_key` means the route's provider has no key yet.
- 400 with `unpriced_request` means the route has no known price. Run
  `relayorb gateway prices update`, or set `context_tokens`, `max_output_tokens` and
  `prices` on the route.
- If the dashboard or `relayorb gateway prices` warns about a large price change, the
  higher price counts until someone accepts it. Have the user check the provider's page before `prices update --accept`.
- 400 with `unsupported_request` means the request asks for something the gateway can't
  price or the route doesn't allow. `max_web_fetches` and `run_code` on a route turn on web
  fetch and code that runs at the provider.
- Cancelled requests settle themselves. An outcome ending in `_estimate` is a high
  estimate. After the owner checks the provider's charge and asks for the change, correct
  it with `relayorb gateway reconcile <request-id> --cost-micros <amount>`, on the same
  ledger path as the gateway.

## Record or replay MCP calls

Wrap the exact command and arguments the client already uses for its local stdio
server. For example:

```sh
relayorb record --name fs -- npx -y @modelcontextprotocol/server-filesystem /path/to/project
```

For [Codex](https://relayorb.com/guides/codex-mcp), set
`command = "relayorb"` and `args = ["record", "--name", "fs", "--", ...]`
under the existing `[mcp_servers.NAME]` table. Replace the ellipsis with the
original command and arguments as separate strings. For
[Claude Code](https://relayorb.com/guides/claude-code-mcp), use the same wrapper
after `claude mcp add --transport stdio NAME --`, or update the existing server
entry. Preserve the server's scope and environment. For Claude Desktop, use the
same command and array in its [MCP config](https://relayorb.com/guides/claude-desktop-mcp).

After the user makes a tool call, inspect with `relayorb show fs`. To replay the
recorded responses, configure the client to launch `relayorb replay fs`. A
recording can contain private tool arguments and results. Ask for a sanitized
excerpt when troubleshooting in chat.

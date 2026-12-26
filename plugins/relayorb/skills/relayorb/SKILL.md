---
name: relayorb
description: Set up the RelayOrb LLM gateway for Claude Code, Codex or an app, manage keys, budgets, providers and fallbacks, diagnose refused requests, and record or replay a local stdio MCP server.
---

# RelayOrb

Use the [gateway docs](https://relayorb.com/docs#gateway) and
[example configuration](https://relayorb.com/gateway.example.json) for RelayOrb 0.6.0.
Give the user their specific config or a command to run locally. Ask for the CLI
version when it matters. Keep credentials in environment variables and use
sanitized excerpts of logs, configuration, and usage output.

When the RelayOrb MCP tools are available, use `build_gateway_config` for a
single-app configuration and `estimate_gateway_reservation` to calculate a
hold. Send only the selected fields the tool accepts. Keep model prompts,
credentials, complete configurations from existing installs, and raw MCP
recordings out of hosted tool inputs.

## Start a gateway

1. Install with `npm install -g @khalidsaidi/relayorb`, or use the Docker image
   `ghcr.io/khalidsaidi/relayorb`.
2. With `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` or both set in the user's shell, run
   `relayorb gateway quickstart`. It writes `relayorb.json`, prints a key with a $20
   daily budget once, and serves on `127.0.0.1:8787`.
3. To serve an existing config instead, run `relayorb gateway serve --config relayorb.json`.
   For Azure OpenAI, Bedrock, Vertex or another compatible server, add a route as the
   [provider table](https://relayorb.com/docs#providers) shows. Leave out
   prices and limits when the [price list](https://relayorb.com/prices) covers the model. On
   `azure`, set `price_as` to the model the deployment runs. For other models, take them from
   the provider's own pages. `relayorb gateway prices` shows what each route uses.

With the key in `RELAYORB_KEY`, connect clients like this. Sending a request can incur
provider charges; `GET /v1/models` does not.

- **Claude Code:** set `ANTHROPIC_BASE_URL=http://127.0.0.1:8787` and
  `ANTHROPIC_AUTH_TOKEN` to the key. The gateway needs routes for the models it asks for.
- **Codex:** in `~/.codex/config.toml`, set `model_provider = "relayorb"` and add
  `[model_providers.relayorb]` with `name`, `base_url = "http://127.0.0.1:8787/v1"`,
  `env_key = "RELAYORB_KEY"`, `wire_api = "responses"` and
  `supports_standalone_web_search = true`.
- **SDKs:** OpenAI SDKs use `http://127.0.0.1:8787/v1`. Anthropic SDKs use
  `http://127.0.0.1:8787`.

## Manage keys and budgets

`relayorb gateway key create NAME --daily-usd 10 --monthly-usd 100 --route ROUTE` prints a
new key once. `key update`, `key revoke` and `key list` take effect without a restart.
Apps in the config file work too and need a restart to change. Budgets can be daily,
monthly (both UTC) and lifetime, and a request must fit every one that is set.

The gateway answers only its own machine unless started with `--listen` and
`--allow-remote`. Recommend those only when the user wants to share it, with TLS in
front. The dashboard at `/admin` needs its own admin key.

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
- 400 with `unpriced_request` means the route has no known price. Run
  `relayorb gateway prices update`, or set `context_tokens`, `max_output_tokens` and
  `prices` on the route.
- If the dashboard or `relayorb gateway prices` warns about a large price change, the
  higher price counts until someone accepts it. Have the user check the provider's page before `prices update --accept`.
- 400 with `unsupported_request` means the request asks for something the gateway can't
  price, such as a hosted tool other than web search.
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

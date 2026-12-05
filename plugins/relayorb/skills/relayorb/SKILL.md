---
name: relayorb
description: Set up RelayOrb model routes, configure app rates and spending limits, diagnose held reservations, and record or replay a local stdio MCP server.
---

# RelayOrb

Use the [gateway docs](https://relayorb.com/docs#gateway) and
[example configuration](https://relayorb.com/gateway.example.json) for RelayOrb 0.4.0.
Give the user their specific config or command. In a chat-only session the user runs it
locally. On a local coding surface, check the installed version and work in the
user's project when asked. Keep credentials in environment variables and use
sanitized excerpts of logs, configuration, and usage output.

When the RelayOrb MCP tools are available, use `build_gateway_config` for a
single-app configuration and `estimate_gateway_reservation` to calculate a
hold. Send only the selected fields the tool accepts. Keep model prompts,
credentials, complete configurations from existing installs, and raw MCP
recordings out of hosted tool inputs.

## Connect an app

1. Install with `npm install -g @khalidsaidi/relayorb`. Save the example configuration
   as `relayorb.json` and adapt the app name, allowed routes, rate, and budget.
   Check the exact model IDs, context limits, and prices against the provider accounts
   before changing a route. Preserve the provider prices in USD micros per million tokens.
2. Set `OPENAI_API_KEY` and `ANTHROPIC_API_KEY` locally for the configured providers.
   Generate a different key for the app with `openssl rand -hex 32` and set
   `RELAYORB_APP_KEY`, which the example names in the app's `key_env`.
3. Start `relayorb gateway serve --config relayorb.json`. Point the app's
   OpenAI-compatible client at `http://127.0.0.1:8787/v1`, set its API key to
   the app key, and request the configured alias such as `openai` or `claude`.
   With the app key, `GET /v1/models` checks the routes without sending a model call.
   Use a small `max_completion_tokens` for a sample text request. Sending a request
   can incur provider charges. Use `stream: true` for incremental output.

## Diagnose policy and accounting

- Use `relayorb gateway usage --config relayorb.json --app <name> --json` to see
  recent request outcomes and the app's spent, reserved, and remaining budget.
  One dollar equals 1,000,000 USD micros. The app budget is a total, and the
  request rate uses a rolling 60-second window.
- For RelayOrb's own policy errors, a 401 means the key did not match an app.
  Check the bearer header and the configured `key_env`. A 403 means the model is
  outside the app's allowed routes. A 429 with `rate_limited` means the local rate
  limit was reached. Distinguish a provider error from a gateway denial before
  suggesting an app policy change.
- A 402 with `over_budget` means the new reservation does not fit. The estimate
  uses the configured model context limit, its highest configured input rate,
  and the capped output. A short prompt can still require a substantial
  reservation. Check current prices, output cap, and in-flight or unresolved
  reservations. Use the provider's documented context limit.
- An unresolved usage row still holds its reservation across restarts. After
  the owner verifies the provider charge and requests the change, settle the
  request with `relayorb gateway reconcile <request-id> --cost-micros <amount>`.
  Use the same ledger path as the gateway when it was overridden. The amounts
  shown are estimates, and the provider bills the account directly.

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

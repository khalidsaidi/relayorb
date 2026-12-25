# RelayOrb

**A local LLM gateway for OpenAI and Claude.** Give each app one endpoint, its own key, allowed model routes, a request rate limit, and a spending budget.

## Gateway

The gateway uses your OpenAI and Anthropic API keys. Your providers bill you directly. RelayOrb stores usage and cost estimates in local SQLite and leaves keys, prompts, and responses out of the gateway ledger.

1. Install `npm install -g @khalidsaidi/relayorb`.
2. Save [gateway.example.json](https://relayorb.com/gateway.example.json) as `relayorb.json`. Check the configured [OpenAI model limits and prices](https://developers.openai.com/api/docs/models/gpt-5.4-mini) and [Claude model limits and prices](https://platform.claude.com/docs/en/models/sonnet-5-5/overview) against your accounts.
3. Set `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, and an app key in `RELAYORB_APP_KEY`. Generate the app key with `openssl rand -hex 32`.
4. Run `relayorb gateway serve --config relayorb.json`.

```bash
curl -sS http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $RELAYORB_APP_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"openai","messages":[{"role":"user","content":"Say hello in one sentence."}],"max_completion_tokens":64}'
```

Use `"model":"claude"` to switch providers. Use `"stream":true` and `curl -N` for streaming. The API accepts text, user images, client-side function tools, JSON schema output, and reasoning effort. `GET /v1/models` lists allowed aliases and model names for the supplied app key.

```bash
relayorb gateway usage --config relayorb.json --app my-app
relayorb gateway usage --config relayorb.json --json
```

Budgets are total USD micros per app. Requests count toward a rolling 60-second rate limit after admission. RelayOrb reserves funds for each call from the size of its prompt plus the requested output cap, at the highest input rate that could apply. The estimate runs high, because it counts each byte as a token. It never exceeds `context_tokens`, which should be the provider's documented context limit. Documents, and images outside the Claude API, reserve that whole limit. Reported usage releases the unused portion. Unresolved reservations remain held across restarts. Once you know the provider charge, settle an unresolved request with `relayorb gateway reconcile <request-id> --cost-micros <amount>`.

### Use Claude Code or an Anthropic SDK

The gateway also serves Anthropic's `/v1/messages`, including streaming and token counting, on routes with the `anthropic` provider.

```bash
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
export ANTHROPIC_AUTH_TOKEN="$RELAYORB_APP_KEY"
export ANTHROPIC_MODEL=claude-sonnet-5-5
export ANTHROPIC_DEFAULT_HAIKU_MODEL=claude-sonnet-5-5
claude
```

Use the full model IDs from your routes, because Claude Code gives names such as `sonnet` its own meaning. Give the route a `max_output_tokens` that suits an agent, such as `32000`, and the app a higher `requests_per_minute`. Larger output requests are lowered to the route's cap.

RelayOrb refuses options its token prices don't cover: web search and other server tools, fast mode, regional inference, and server-side compaction. If you cancel a Claude response, it charges the reported input and a high estimate of the output received. If you cancel while Claude is thinking, the reservation is held until you reconcile it.

### Use Codex, the Responses API or embeddings

Routes with the `openai` provider also serve `/v1/responses` and `/v1/embeddings`. For Codex, add this to `~/.codex/config.toml`:

```toml
model = "gpt-5.4-mini-2026-03-17"
model_provider = "relayorb"
web_search = "disabled"

[model_providers.relayorb]
name = "RelayOrb"
base_url = "http://127.0.0.1:8787/v1"
env_key = "RELAYORB_APP_KEY"
wire_api = "responses"
```

Hosted tools such as web search, background responses and server-side compaction are refused because token prices don't cover them. A cancelled OpenAI stream reports no usage, so its reservation is held until you reconcile it. An embeddings route still needs a positive `output_micros_per_million`, which is never charged.

### Use other providers

Set `base_url` on a route to use any server with an OpenAI-compatible or Anthropic-compatible API, such as OpenRouter, Groq, vLLM or Ollama. OpenAI-style URLs include `/v1`. A local server can omit `key_env` and use prices of `0`.

```json
"local": {
  "provider": "openai",
  "base_url": "http://127.0.0.1:11434/v1",
  "model": "your-local-model",
  "context_tokens": 32768,
  "max_output_tokens": 4096,
  "prices": { "input_micros_per_million": 0, "output_micros_per_million": 0 }
}
```

### Retries and fallbacks

```json
"openai": { "retries": 2, "fallbacks": ["claude", "local"], ... }
```

After a connection failure, a timeout, a rate limit or a provider outage, RelayOrb retries the route (once by default), then tries each fallback in order. The app must be allowed to use every fallback. Errors such as a bad key or an invalid request are returned immediately. Each attempt reserves its own funds, so retries can't exceed the budget, and the whole request counts once toward the rate limit. The `x-relayorb-route` response header names the route that answered. A stream that fails partway isn't retried.

### Replay a blocked request

The gateway records the budget, spend, holds, and request count when it denies a call for budget or rate. With this source build running, export the latest denial for your app:

```sh
cargo run --quiet --bin relayorb -- gateway export-denial --app my-app
```

To select a specific denial, pass `--request-id` with the value from the request's `x-relayorb-request-id` response header. The exported JSON contains only the decision, limits, counts, and money amounts. Hand it to the RelayOrb MCP tool `replay_gateway_denial` to check whether a proposed app budget or rate limit would have changed that decision. The replay keeps the recorded conditions and makes no model calls.

## MCP recording

RelayOrb also records the messages between an AI agent and an MCP server. Use `relayorb show` to inspect them, `relayorb replay` to serve recorded replies, and `relayorb check` to compare a live server against a recording.

[Gateway setup](https://relayorb.com/docs#gateway) · [MCP for Codex](https://relayorb.com/guides/codex-mcp) · [MCP for Claude Code](https://relayorb.com/guides/claude-code-mcp) · [MCP for Claude Desktop](https://relayorb.com/guides/claude-desktop-mcp)

## Plugin

The [RelayOrb plugin](plugins/relayorb) helps you configure the local gateway, diagnose spending limits, and set up MCP recording. From a checkout of this repository, load the plugin in Claude Code with `claude --plugin-dir ./plugins/relayorb`.

Connect a client that supports Streamable HTTP MCP to `https://mcp.relayorb.com` to replay a recorded denial, generate a configuration, or estimate a reservation. The gateway and recorder run through the separately installed RelayOrb CLI.

The OpenAI directory ZIP packages `plugin.json`, `mcp.json`, and `assets/icon.svg` from `plugins/relayorb` with the repository license at the ZIP root.

The [GitHub Copilot plugin](plugins/relayorb-copilot) works in your own repository, in VS Code agent mode and the Copilot CLI, and uses no hosted service. One skill routes a repository's OpenAI and Anthropic chat completion calls through the local gateway, sizes each app budget against the code's real concurrency, and verifies the key, route and request rules without spending. The other records the stdio MCP server you develop and adds a `relayorb check` regression step to CI. From a checkout, try it with `copilot --plugin-dir ./plugins/relayorb-copilot`.

<!-- tested:start -->
## Tested

RelayOrb 0.4.0 was verified with live requests to both providers. The [0.4.0 compatibility run](https://github.com/khalidsaidi/relayorb/actions/runs/47450459240) passed on five platforms.

### Historical MCP results

RelayOrb 0.3.3 is tested against 7 real MCP servers (filesystem, everything, memory, time, git, fetch, and GitHub's official server) and 10 stress tests: 5 MB payloads, 2,000-call sessions, parallel recordings, crashes and kills, batches, unicode, and notification floods. They run on Linux x64, Linux arm64, macOS arm64, macOS x64 (Rosetta), Windows x64:

| | Linux x64 | Linux arm64 | macOS arm64 | macOS x64 (Rosetta) | Windows x64 |
|---|---|---|---|---|---|
| Real MCP servers (binary) | 7/7 | 6/6 | 6/6 | 6/6 | 6/6 |
| Stress tests | 10/10 | 10/10 | 10/10 | 10/10 | 9/9 (1 skipped) |
| npm package (npx, 0.3.2) | 2/2 | 2/2 | 2/2 | - | 2/2 |

Tested as the MCP layer of real agents: Claude Code, Claude Desktop, Codex CLI, Cursor Agent CLI. A one-hour soak test (167,111 calls) recorded every call with flat memory (9.9 MB). Full results, including the bugs the tests found and what isn't tested yet: [TESTING.md](https://github.com/khalidsaidi/relayorb/blob/main/TESTING.md) · [relayorb.com/testing](https://relayorb.com/testing)
<!-- tested:end -->

## Install

```bash
curl -fsSL https://relayorb.com/install.sh | sh
```

Or with npm (bundles the prebuilt binary for macOS, Linux, and Windows):

```bash
npm install -g @khalidsaidi/relayorb    # or run it without installing: npx @khalidsaidi/relayorb --help
```

Prebuilt binaries are also attached to each [GitHub release](https://github.com/khalidsaidi/relayorb/releases), or build from source with `cargo install --git https://github.com/khalidsaidi/relayorb relayorb`.

## Record

Put `relayorb record --` in front of any stdio MCP server command. For example, in Claude Desktop's `claude_desktop_config.json` (Cursor and other MCP clients use the same shape):

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "relayorb",
      "args": ["record", "--name", "fs", "--", "npx", "-y", "@modelcontextprotocol/server-filesystem", "/Users/me/notes"]
    }
  }
}
```

Without installing anything, use `npx` as the command:

```json
"command": "npx",
"args": ["-y", "@khalidsaidi/relayorb", "record", "--name", "fs", "--", "npx", "-y", "@modelcontextprotocol/server-filesystem", "/Users/me/notes"]
```

With Claude Code:

```bash
claude mcp add fs -- relayorb record --name fs -- npx -y @modelcontextprotocol/server-filesystem ~/notes
```

The agent works exactly as before, because bytes are forwarded unchanged in both directions. Each time the agent starts the server, a new session is recorded.

## Inspect

```console
$ relayorb list
ID        NAME              STARTED (UTC)         MESSAGES  DURATION  COMMAND
a25198e1  fs                2026-10-05 08:07:09          9      6.0s  npx -y @modelcontextprotocol/server-filesystem /Users/me/notes

$ relayorb show a25198e1
session a25198e1 (fs)  started 2026-10-05 08:07:09 UTC  (6.0s, exit 0)
command: npx -y @modelcontextprotocol/server-filesystem /Users/me/notes

    0.035s  ->  initialize                                   49ms  ok
    0.035s  ->  notifications/initialized
    0.102s  ->  tools/list                                    4ms  ok
    1.310s  ->  tools/call list_directory                     6ms  ok
    2.004s  ->  tools/call read_text_file                     3ms  tool error: Access denied - path outside allowed directories
```

`relayorb show <id> --json` prints every call with its full params and response, ready for `jq`.

Anywhere a session is expected, you can use its `--name` (the newest session with that name), its id, or any unique id prefix.

## Replay

`relayorb replay` pretends to be the MCP server and answers from a recording:

```bash
relayorb replay a25198e1
```

Use it anywhere a server command goes, for example in an agent test harness, so the agent runs against recorded tool answers instead of live tools.

Matching rules for each incoming request:
1. Same method and same params (key order and `_meta` are ignored): the recorded answers come back in order.
2. Otherwise, same method and the same tool, prompt, or resource name: the recorded answers come back in order.
3. Once those run out, the last answer is repeated. Anything never recorded gets a JSON-RPC error, so the agent never hangs.

## Check (regression tests for MCP servers)

Save a session as a fixture and commit it:

```bash
relayorb export a25198e1 -o tests/fixtures/fs-session.json
```

Then, in CI, re-send the recorded calls to the current build of the server:

```console
$ relayorb check tests/fixtures/fs-session.json -- node dist/server.js
relayorb check: 3 recorded calls against `node dist/server.js`
  PASS  tools/list                                   11ms
  FAIL  tools/call list_directory                     4ms
        ~ result.content[0].text: "[FILE] a.md\n[FILE] b.md" -> "[FILE] a.md"
  PASS  tools/call read_text_file                     0ms
2 passed, 1 failed
```

The exit code is `0` when everything matches, `1` when an answer changed, and `2` when the server couldn't be started or initialized. Use `--ignore-key <name>` (repeatable) to skip fields that change on every run, such as timestamps or request ids.

## Diff (why did this run behave differently?)

Agents don't do the same thing twice. When one run fails and another passes, `relayorb diff` finds the first tool call where they went different ways: a different tool, different arguments, or the same call getting a different answer.

```console
$ relayorb diff notes~1 notes
relayorb diff: A = 1e9ae080 (notes)   B = e41ecc9a (notes)
  client    A: claude-code 2.1.292              B: claude-code 2.1.292
  server    A: secure-filesystem-server 0.2.0   B: secure-filesystem-server 0.2.0
  protocol  A: 2025-11-25                       B: 2025-11-25
  calls     A: 4                                B: 4

First divergence at call #3 (2 matching calls before it): same call, different answer
  A: tools/call list_directory   {"name":"list_directory",...}  [ok]
  B: tools/call list_directory   {"name":"list_directory",...}  [ok]
     ~ result.content[0].text: "[FILE] cal.txt\n[FILE] todo.txt" -> "[FILE] cal.txt\n[FILE] health.txt\n[FILE] todo.txt"
```

- `name~1` is the run before the newest one with that name, so `relayorb diff fs~1 fs` compares your last two runs. Exported JSON files work too.
- The header shows each run's agent build, server version, and protocol, which come from the recorded `initialize`. A host update is often the answer to "what changed?".
- `--all` lists every difference, `--ignore-key` skips noisy fields, and `--json` gives machine-readable output. That makes it easy to group many failed runs by their first divergence.
- Exit code: `0` when the runs match, `1` when they diverge.

## Reference

| Command | What it does |
|---|---|
| `relayorb record [--name N] -- <server...>` | Run a stdio MCP server and record all traffic |
| `relayorb list` | List sessions, newest first |
| `relayorb show <session> [--json]` | Timeline of calls, latencies, and outcomes |
| `relayorb export <session> [-o file]` | Save a session as a portable JSON file |
| `relayorb replay <session-or-file>` | Serve recorded answers as a fake MCP server |
| `relayorb check <session-or-file> -- <server...>` | Diff a live server against a recording |
| `relayorb diff <run-a> <run-b>` | Find the first tool call where two runs diverged |
| `relayorb delete <session>` | Delete a session |

Recordings are stored in `~/.relayorb/recordings.db`. Override this with `--db <path>` or `RELAYORB_DB`.

### Good to know

- **Recordings contain everything the tools saw and returned**, including file contents, API responses, and any secrets passed as arguments. Treat exported session files accordingly before committing them.
- RelayOrb supports the stdio transport, which is what local MCP servers use. Streamable HTTP servers aren't supported yet.
- `check` answers server-initiated requests (sampling, roots, elicitation) the way the agent did in the recording. A request the recording has no answer for gets a JSON-RPC error, so record a session in which the agent answered it.

## Development

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace   # integration tests need python3 for the mock MCP server
```

The website lives in [`site/`](site/) (Next.js, statically exported and deployed to Firebase Hosting on pushes to `main`).

## License

Apache-2.0

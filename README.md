# RelayOrb

**A self-hosted LLM gateway with hard spending limits.** Give each app or teammate one endpoint and their own key, allowed models, request rate and budget. It runs as one binary with a SQLite file, so there is no database or cache server to operate.

## Gateway

### Quickstart

With `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` or both set:

```bash
npx @khalidsaidi/relayorb gateway quickstart
```

Or with Docker:

```bash
docker run -p 127.0.0.1:8787:8787 -v relayorb:/data \
  -e OPENAI_API_KEY -e ANTHROPIC_API_KEY ghcr.io/khalidsaidi/relayorb
```

It writes `relayorb.json` with current models, then prints a key with a $20 daily budget, the commands for Claude Code and Codex, and the dashboard address. [Prices](#prices) come from a list that refreshes daily. Your providers bill you directly.

```bash
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $RELAYORB_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"claude-haiku-5-5","messages":[{"role":"user","content":"Say hello."}]}'
```

### What it serves

| Endpoint | For |
|---|---|
| `/v1/chat/completions` | OpenAI SDKs, on every provider |
| `/v1/responses` | Codex and OpenAI SDKs, on `openai` and `azure` routes |
| `/v1/messages`, `/v1/messages/count_tokens` | Claude Code and Anthropic SDKs, on routes to Claude |
| `/v1/embeddings` | Embedding models on OpenAI-style routes |
| `/v1/models` | The routes a key may use |

### Claude Code

```bash
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 ANTHROPIC_AUTH_TOKEN=$RELAYORB_KEY claude
```

Default settings work, including web search. The gateway needs routes for the models Claude Code asks for, which quickstart sets up.

### Codex

Add this to `~/.codex/config.toml` and set `RELAYORB_KEY`:

```toml
model_provider = "relayorb"

[model_providers.relayorb]
name = "RelayOrb"
base_url = "http://127.0.0.1:8787/v1"
env_key = "RELAYORB_KEY"
wire_api = "responses"
supports_standalone_web_search = true
```

### Keys and budgets

Create, change and revoke keys while the gateway runs:

```bash
relayorb gateway key create alice --daily-usd 10 --monthly-usd 100 --route claude-sonnet-5-6 --route gpt-6.1-terra
relayorb gateway key update alice --daily-usd 20
relayorb gateway key revoke alice
relayorb gateway key list
relayorb gateway usage
```

A key can have a daily, monthly and lifetime budget, and a request must fit all of them. Days and months follow UTC. Keys are stored as hashes. You can also define apps in the config file, with their keys in environment variables, as in [gateway.example.json](https://relayorb.com/gateway.example.json).

Before each call, RelayOrb reserves the most it could cost, from the size of the prompt, the output limit and the allowed web searches. If that doesn't fit the budget, the call is refused with status 402. When the provider reports usage, the actual cost replaces the reservation. This is why concurrent requests, retries and restarts can't push a key over its budget. It relies on the [prices](#prices) and limits being right.

A cancelled request settles by itself. Providers often report no usage for one, so RelayOrb charges a high estimate and marks it `interrupted_estimate`. If the provider's bill shows less, correct it with `relayorb gateway reconcile <request-id> --cost-micros <amount>`.

### Team mode

By default only your own machine can reach the gateway. To share it, choose an address and allow remote connections:

```bash
export RELAYORB_ADMIN_KEY="$(openssl rand -hex 32)"
relayorb gateway quickstart --listen 0.0.0.0:8787 --allow-remote
```

The dashboard at `/admin` shows spend, keys and requests, and can create, edit and revoke keys. It needs the admin key, which can't make model calls. With `gateway serve`, name the variable in the config as `"admin_key_env": "RELAYORB_ADMIN_KEY"`. RelayOrb speaks plain HTTP, so put it behind a TLS proxy or a private network.

Quickstart also creates a key named `default`, with a $20 daily budget and every model, and prints it. Once your own keys exist, remove it with `relayorb gateway key revoke default`.

### Providers

| `provider` | Route settings | Credentials |
|---|---|---|
| `openai` | | `key_env` |
| `anthropic` | | `key_env` |
| `azure` | `base_url` of the resource, deployment name as `model`, `price_as` to name the model it runs | `key_env` |
| `bedrock` | `region` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN`, or a Bedrock API key in `key_env` |
| `vertex` | `project`, optional `region` | Google Application Default Credentials |
| `openai` or `anthropic` with `base_url` | Any compatible server, such as OpenRouter, Groq, vLLM or Ollama | `key_env`, optional for local servers |

```json
"claude-on-bedrock": {
  "provider": "bedrock",
  "region": "us-east-1",
  "model": "global.anthropic.claude-sonnet-5-6",
  "max_output_tokens": 32000
}
```

### Prices

Routes take prices and token limits from the [RelayOrb price list](https://relayorb.com/prices). It covers text models from OpenAI, Anthropic, Azure OpenAI, Bedrock, Vertex, Groq and OpenRouter, with cache, long-context and web search rates. A daily job compares it with the providers' own pages, and a person reviews each change.

```bash
relayorb gateway prices --config relayorb.json          # each route's price, source and age
relayorb gateway prices update --config relayorb.json   # refresh now
```

The gateway refreshes the list every day without a restart. New prices apply to new requests only: a request already reserved settles at the price it was reserved at. If a refresh fails or the new list is damaged, the last good list stays. If a price moves more than threefold, the higher of the two counts until you accept the new one, so a budget can't be overspent either way. Limits work the same way, and the rest of the list is updated. A model that leaves the list keeps its last known price, with a warning. After checking a large change yourself, accept it with `prices update --accept`. Prices that haven't been checked for two weeks get a warning.

The refresh downloads one public file and sends nothing about you. Turn it off with `"price_updates": false` in the config or `--no-price-updates`.

What you set on a route wins: `context_tokens`, `max_output_tokens`, or `prices`, which replaces all of the listed ones:

```json
"prices": { "input_micros_per_million": 2000000, "output_micros_per_million": 10000000 }
```

Prices are USD micros per million tokens, so $2.00 is `2000000`. Optional ones cover cache reads, five-minute and one-hour cache writes, web searches and long-context rates.

- Set your own prices for embeddings, audio, other `base_url` servers and negotiated rates. A model with no known price is refused, and pools skip it.
- On `azure`, `price_as` names an entry such as `gpt-6-luna`, or `gpt-6-luna:data-zone-us` for a data zone deployment. Regional Azure deployments cost more than the listed global price, so set their prices by hand. For a Bedrock application inference profile, name the model it runs, such as `anthropic.claude-opus-5-6`, and add `:global` if the profile is global.
- Some models allow very long answers. A lower `max_output_tokens` makes each request reserve less.
- On OpenRouter, Groq and Gemini routes with listed prices, send images as data URLs. A link could be audio or video, which costs more, so it is refused. OpenRouter can charge extra to read PDFs, so they are refused there. Set the prices yourself to send either.
- On OpenRouter routes with listed prices, the gateway tells OpenRouter to skip hosts that charge more than the listed price. If none is left, OpenRouter refuses the request.
- When an Azure promotion ends, the list switches to OpenAI's own price for that model until Azure publishes a new one.

### Load balancing, retries and fallbacks

```json
"pools": {
  "fast": { "routes": { "openai-luna": 3, "azure-luna": 1 }, "fallbacks": ["claude-haiku-5-5"] }
}
```

Use a pool name as the model. A key allowed to use a pool can use every route in it, including its fallbacks. Requests are spread by weight. A route that fails is tried last for `cooldown_seconds`, 30 by default. After a connection failure, rate limit or outage, RelayOrb retries the route once by default (`retries`), then moves to the next route and the fallbacks. If a short budget rules out one route in a pool, it tries the others. Every attempt reserves its own funds. The `x-relayorb-route` response header names the route that answered. A stream that fails partway isn't retried.

### Response cache

Off by default. Turn it on for a key with `--cache-ttl 600`, or for an app with `"cache_ttl_seconds": 600`. A repeat of the identical request by the same key is then answered from memory at no cost, streaming included, and marked with `x-relayorb-cache: hit`. Cached answers are never written to disk.

### What it refuses

RelayOrb rejects what it can't price, so nothing runs outside the budget: hosted tools other than web search, stored prompts, fast mode, regional inference, background responses and server-side compaction. A route allows 3 web searches per request; change that with `max_web_searches`, or set it to `0`.

### Privacy

The ledger keeps times, routes, token counts and costs. It never holds prompts, responses or provider keys. The daily price refresh sends nothing about you.

## RelayOrb vs LiteLLM

[LiteLLM](https://docs.litellm.ai/docs/) is broader and more mature. RelayOrb is smaller to run and stricter about spending. Checked against LiteLLM v1.115 on December 25, 2026.

| | RelayOrb | LiteLLM Proxy |
|---|---|---|
| Providers | OpenAI, Anthropic, Azure OpenAI, Bedrock and Vertex, plus compatible servers | 100+ |
| Endpoints | Chat, Responses, Messages, embeddings | Those, plus images, audio, rerank, batches and more |
| To run it with keys and budgets | One binary or a 39 MB image, with a SQLite file | Python service or image, [with PostgreSQL](https://docs.litellm.ai/docs/proxy/virtual_keys) |
| More than one instance | No, one process per ledger | Yes, [with Redis](https://docs.litellm.ai/docs/proxy/prod) |
| Budgets | Per key: daily, monthly, lifetime | Per key, user, team, organization and more, with custom periods |
| Cost reserved before each call | Always. Calls it can't price are refused | [Yes](https://github.com/BerriAI/litellm/blob/main/litellm/proxy/spend_tracking/budget_reservation.py), except for models without a known price. If its counters are unavailable, calls go through unless you turn on `fail_closed_budget_enforcement` |
| Prices | [Maintained list](https://relayorb.com/prices) for 7 providers, refreshed daily without a restart. Your own prices win | Maintained list for its supported models |
| Load balancing, retries, fallbacks | Weighted, with cooldown | More strategies, including latency and usage based |
| Cache | Exact match, in memory | Exact and semantic, with Redis, S3 and others |
| Guardrails, MCP gateway | No | Yes |
| SSO, audit logs | No | [Enterprise license](https://docs.litellm.ai/docs/enterprise); SSO is free for up to 5 users |
| License | Apache-2.0 | MIT, except its enterprise directory |

Choose LiteLLM for many providers, several instances, SSO or guardrails. Choose RelayOrb when a small team wants Claude Code, Codex and its own apps under firm budgets without running a database.

### Replay a blocked request

When a call is denied for budget or rate, the gateway records the limits, spend, holds and request count. Export the latest denial for an app:

```sh
relayorb gateway export-denial --app my-app
```

To select a specific denial, pass `--request-id` with the value from the `x-relayorb-request-id` response header. The JSON contains only the decision, limits, counts and money amounts. Hand it to the RelayOrb MCP tool `replay_gateway_denial` to check whether another budget or rate limit would have changed the decision. The replay makes no model calls.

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

The gateway was tested with paid requests, and each recorded cost was compared with the usage the provider reported at its published prices.

| Live test | Result |
|---|---|
| OpenAI, Anthropic, Azure OpenAI, Groq, Gemini on Vertex | pass |
| Claude Code 2.1.358, default model | pass |
| Codex 0.179.0, default model | pass |
| Prices refreshed while 50 workers spent a $0.10 budget | pass |
| Killed with 29 requests in flight | pass |
| Pool with one broken route | pass |
| Docker image | pass |
| Upgrade from v0.5.0 | pass |
| Bedrock | **not live tested**: no working AWS account was available; signing is checked against AWS's published test vector, the rest against a mock server |
| Claude on Vertex | **not live tested**: the test project had no quota for Claude; checked against a mock server |
| OpenRouter | **not live tested**: no account was available; it uses the same code as Groq |

### MCP recorder

RelayOrb 0.6.0 is tested against 7 real MCP servers (filesystem, everything, memory, time, git, fetch, and GitHub's official server) and 10 stress tests: 5 MB payloads, 2,000-call sessions, parallel recordings, crashes and kills, batches, unicode, and notification floods. They run on Linux x64, Linux arm64, macOS arm64, macOS x64 (Rosetta), Windows x64:

| | Linux x64 | Linux arm64 | macOS arm64 | macOS x64 (Rosetta) | Windows x64 |
|---|---|---|---|---|---|
| Real MCP servers (binary) | 7/7 | 6/6 | 6/6 | 6/6 | 6/6 |
| Stress tests | 10/10 | 10/10 | 10/10 | 10/10 | 9/9 (1 skipped) |
| npm package (npx, 0.5.0) | 2/2 | 2/2 | 2/2 | - | 2/2 |

Tested as the MCP layer of real agents: Claude Code, Claude Desktop, Codex CLI, Cursor Agent CLI. A one-hour soak test (173,372 calls) recorded every call with flat memory (12.9 MB). Full results, including the bugs the tests found and what isn't tested yet: [TESTING.md](https://github.com/khalidsaidi/relayorb/blob/main/TESTING.md) · [relayorb.com/testing](https://relayorb.com/testing)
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

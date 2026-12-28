# RelayOrb

**One gateway for all your AI models, tools and agents.** Your apps use one address and one key. RelayOrb reaches models from 62 providers, your MCP tools and your A2A agents, and looks after provider keys, fallbacks, access, budgets, guardrails and logs. It works with Claude Code, Codex and the OpenAI and Anthropic SDKs. Free, open source, and one file to run.

```bash
npx @khalidsaidi/relayorb start
```

It finds the provider keys you already have, and prints a dashboard address and a first key that may spend $20 a day. Then, in another terminal:

```bash
npx @khalidsaidi/relayorb claude     # Claude Code through the gateway
npx @khalidsaidi/relayorb codex      # Codex through the gateway
```

![The RelayOrb dashboard with spending by model and what is left of the budget](https://relayorb.com/dashboard.webp)

[Get started](https://relayorb.com/docs) · [Providers](https://relayorb.com/docs/providers) · [Model prices](https://relayorb.com/prices) · [Test results](TESTING.md)

## Your own app

Change the address and the key, and nothing else:

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8787/v1", api_key="YOUR_RELAYORB_KEY")
answer = client.chat.completions.create(
    model="claude-haiku-5-5",
    messages=[{"role": "user", "content": "Say hello."}],
)
```

Any model works through Chat Completions, Responses and Anthropic's Messages. RelayOrb translates when the provider speaks another API. Images, speech, transcription, reranking, embeddings and batches are served too, under the same budgets. [Clients and APIs](https://relayorb.com/docs/clients)

## Tools

Put your MCP servers, and REST APIs with an OpenAPI file, behind the same address and keys. Each key, user and team gets the servers and tools it may use, people sign in with their own accounts, and every call is limited and logged.

```bash
claude mcp add --transport http tools http://127.0.0.1:8787/mcp --header "Authorization: Bearer $RELAYORB_KEY"
```

Models can use the same tools through the usual APIs, without an MCP client. [MCP gateway](https://relayorb.com/docs/tools)

## Agents

Put agents that speak the A2A protocol behind the same address and keys. When an agent calls other agents, models or tools for someone, it all counts toward that person's budget, a loop gets stopped, and one view shows the whole chain with the cost of each step.

```console
$ relayorb gateway chain 01a2b616-2ae0-75f4-b691-e40a189828f3
agent research  completed  $0.001  (with all below it $0.0212)
  agent writer  completed  $0.00  (with all below it $0.0202)
    fast  completed  $0.0101
    fast  completed  $0.0101
```

[Agents](https://relayorb.com/docs/agents)

## Guardrails

Hide personal data and secrets from models and put them back in the answer, block prompt attacks, control what tools are called with, and add checks of your own. All of it works while answers stream, and the built-in checks need no other service.

```console
$ relayorb gateway guardrail try "Refund ana@example.com to card 4111 1111 1111 1111."
Refund [EMAIL_KVVW] to card [CARD_NFSK].
privacy masked: 1 credit_card, 1 email
```

[Guardrails, and how much they find](https://relayorb.com/docs/guardrails)

## Keys, teams and budgets

```bash
relayorb gateway key create alice --daily-usd 10 --monthly-usd 100
relayorb gateway team set research --monthly-usd 500
relayorb gateway user set ana@example.com --team research:lead
relayorb gateway usage
```

A request must fit the limits of its key, user, team and the whole gateway. Changes work at once. The dashboard at `/admin` does all of this, on a desktop or a phone. Single sign-on with OpenID Connect or SAML and an audit log are included. [Budgets](https://relayorb.com/docs/budgets) · [Teams](https://relayorb.com/docs/teams)

## Why the budgets hold

Most gateways add up costs after each answer, so many requests at once can pass the check before the first cost is counted. RelayOrb reserves the most a request could cost before it is sent, and refuses it if that doesn't fit. The real cost replaces the reservation when the provider reports it. Reservations are on disk before a request leaves, so crashes and restarts don't lose them. A model without a known price is refused. [How it works](https://relayorb.com/docs/budgets)

## Docker

```bash
docker run -d --name relayorb -p 127.0.0.1:8787:8787 -v relayorb:/data \
  -e OPENAI_API_KEY -e ANTHROPIC_API_KEY ghcr.io/khalidsaidi/relayorb
docker logs relayorb
```

One gateway needs no database server. Several can share PostgreSQL and the same exact budgets. [Scale](https://relayorb.com/docs/scale)

## Small and fast

<!-- measured:start -->
On 4 virtual cores with a fake provider. [All the results](https://relayorb.com/testing#measured).

| | |
|---|---|
| Time to start | 0.7 s |
| Memory when idle | 3.6 MB |
| Added delay, one client | 0.8 ms |
| Most requests per second | 19,168 |
| Budgets with 500 parallel clients, hang-ups, kills and restarts | all held |
<!-- measured:end -->

## Logging

Usage and costs go to OpenTelemetry, Prometheus, Langfuse and webhooks, and in beta to Datadog and Slack. Prompts and answers are never logged or kept unless you turn that on. [Logging](https://relayorb.com/docs/logging)

## MCP recording

RelayOrb also records the messages between an AI agent and an MCP server. Use `relayorb show` to inspect them, `relayorb replay` to serve recorded replies, and `relayorb check` to compare a live server against a recording.

[Recorder docs](https://relayorb.com/docs/mcp) · [MCP for Codex](https://relayorb.com/guides/codex-mcp) · [MCP for Claude Code](https://relayorb.com/guides/claude-code-mcp) · [MCP for Claude Desktop](https://relayorb.com/guides/claude-desktop-mcp)

## Plugin

The [RelayOrb plugin](plugins/relayorb) helps you configure the local gateway, diagnose spending limits, and set up MCP recording. From a checkout of this repository, load the plugin in Claude Code with `claude --plugin-dir ./plugins/relayorb`.

Connect a client that supports Streamable HTTP MCP to `https://mcp.relayorb.com` to replay a recorded denial, generate a configuration, or estimate a reservation. The gateway and recorder run through the separately installed RelayOrb CLI.

The OpenAI directory ZIP packages `plugin.json`, `mcp.json`, and `assets/icon.svg` from `plugins/relayorb` with the repository license at the ZIP root.

The [GitHub Copilot plugin](plugins/relayorb-copilot) works in your own repository, in VS Code agent mode and the Copilot CLI, and uses no hosted service. One skill routes a repository's OpenAI and Anthropic chat completion calls through the local gateway, sizes each app budget against the code's real concurrency, and verifies the key, route and request rules without spending. The other records the stdio MCP server you develop and adds a `relayorb check` regression step to CI. From a checkout, try it with `copilot --plugin-dir ./plugins/relayorb-copilot`.

<!-- tested:start -->
## Tested

The gateway passed live tests with OpenAI, Anthropic, Azure OpenAI, Google Cloud Vertex AI, Cohere, DeepSeek, Google Gemini API, Groq, xAI, where each recorded cost was compared with the usage the provider reported. It also passed them with models that llama.cpp, Ollama and vLLM run locally. The other providers are only tested against stand-ins, because no working account was available. The automated tests run on Linux, macOS and Windows for every change.

### MCP recorder

RelayOrb 1.2.0 is tested against 7 real MCP servers (filesystem, everything, memory, time, git, fetch, and GitHub's official server) and 10 stress tests: 5 MB payloads, 2,000-call sessions, parallel recordings, crashes and kills, batches, unicode, and notification floods. They run on Linux x64, Linux arm64, macOS arm64, macOS x64 (Rosetta), Windows x64:

| | Linux x64 | Linux arm64 | macOS arm64 | macOS x64 (Rosetta) | Windows x64 |
|---|---|---|---|---|---|
| Real MCP servers (binary) | 7/7 | 6/6 | 6/6 | 6/6 | 6/6 |
| Stress tests | 10/10 | 10/10 | 10/10 | 10/10 | 9/9 (1 skipped) |
| npm package (npx, 1.2.0) | 2/2 | 2/2 | 2/2 | - | 2/2 |

Tested as the MCP layer of real agents: Claude Code, Claude Desktop, Codex CLI, Cursor Agent CLI. A one-hour soak test (173,100 calls) recorded every call with flat memory (19.1 MB). Full results, including the bugs the tests found and what isn't tested yet: [TESTING.md](https://github.com/khalidsaidi/relayorb/blob/main/TESTING.md) · [relayorb.com/testing](https://relayorb.com/testing)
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
- The recorder supports the stdio transport, which is what local MCP servers use. For servers over HTTP there is the [MCP gateway](https://relayorb.com/docs/tools).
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

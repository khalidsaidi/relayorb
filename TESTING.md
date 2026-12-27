# Test results

RelayOrb **1.2.0**, tested 2026-12-27 on Linux x64, Linux arm64, macOS arm64, macOS x64 (Rosetta), Windows x64. Full logs: [CI run](https://github.com/khalidsaidi/relayorb/actions/runs/52088602683).

## LLM gateway

RelayOrb **1.1.0**, tested with real providers on 2026-12-26, on Linux x64. The automated tests, which use
stand-ins for the providers, run on Linux, macOS and Windows for every change. Speed and budgets are at
[relayorb.com/testing](https://relayorb.com/testing#measured).

| Test | What was checked | Result |
|---|---|---|
| OpenAI, Anthropic, Azure OpenAI, Google Cloud Vertex AI, Cohere, DeepSeek, Google Gemini API, Groq, xAI | chat, streaming, tools and caching where the provider has them; the recorded cost compared with the reported usage | pass |
| llama.cpp, Ollama and vLLM | a small Qwen3 model on each: chat, streaming, tool calls, responses, messages and streamed messages | pass |
| MCP gateway: official SDKs | both generations of the Python and TypeScript SDKs, on MCP versions 2025-11-25 and 2026-07-28, with servers over stdio, HTTP and SSE: tools, resources, prompts, progress, cancelling, sampling, elicitation, roots and 30 calls at once | pass |
| MCP gateway: Claude Code 2.1.358 and Codex 0.179.0 | tools of four servers through one address, with every result right | pass |
| MCP gateway: sign-in to servers | Keycloak and a server built with the official SDK, in a browser: two people kept apart, tokens renewed by two gateways at once, a revoked token, signing out, and removing a person | pass |
| Guardrails with Claude Code | on Claude Haiku 4.5 and GPT-5.4 mini: it read and wrote files with card numbers, addresses and an API key. The files were right, and the gateway replaced these values in every request | pass |
| Images, speech, transcription, reranking, embeddings and batches | with OpenAI, Gemini, Groq and Cohere, each where it has the API | pass |
| Claude Code | tool calls and streaming on models from Anthropic, OpenAI, Gemini and DeepSeek, and web search on Claude | pass |
| Codex | tool calls, streaming and web search on OpenAI models, and tool calls on Claude and Gemini | pass |
| Official OpenAI and Anthropic SDKs | 10 checks on each of three imported configurations, with the clients' old keys | pass |
| Killed with requests in flight | the restarted gateway counted all of them against the budget | pass |
| Upgrade from v0.5 and v0.6 | opened their configurations and ledgers, and the old versions could open them again | pass |
| Single sign-on | a real Keycloak server in a browser: a verified user got the right role, team and budget, and leaving the group ended the team, and an unknown domain, an unverified address and a removed user were refused | pass |
| RelayOrb 1.0.1 | the 16 budget tests, sign-on with Keycloak, and requests to OpenAI, Anthropic and Groq, one of them from Claude Code, again after its fixes | pass |
| Importing to RelayOrb 1.0.1 | three configs of another proxy imported by the npm package, each used with the OpenAI and Anthropic SDKs, Claude Code and Codex against the real providers: 30 of 30 | pass |
| Images, speech, transcription, rerank and batches on 1.0.1 | real requests to OpenAI, Anthropic, Groq and Cohere, with every cost equal to the reported usage at the listed price. Chat batches were still waiting at OpenAI | pass |
| Budgets on 1.0.2 | all 16 budget tests again, on one gateway and on three that share PostgreSQL: 500 parallel requests, streaming, clients that hang up, kills and restarts. Nothing went over | pass |
| First-time users on 1.0.2 | three AI agents with a clean container and only this website: Claude Code, an SDK app with a team, and an imported config each had a first answer in 13 to 22 seconds. What confused them was fixed | pass |
| Budgets on 1.1.0 | the same 16 tests on the release candidate, with the same result: nothing went over | pass |
| First-time users on 1.1.0 | AI agents with only this website and the program: an existing setup of a company moved with its keys, teams and spending, where 40 of 40 checks with the Python and Node SDKs passed, tools for three teams, and Claude Code and Codex for a team. What they found missing was fixed | pass |
| Agents on 1.2.0: official A2A SDKs | agents and clients built with the Python and JavaScript SDKs, A2A 1.0 and 0.3 in every combination, over JSON-RPC and HTTP+JSON: messages, streaming, long tasks, questions back, cancelling, following a task again, webhooks and the lists of tasks | pass |
| Agents on 1.2.0: frameworks | an agent of Google's ADK on Claude Haiku that used an MCP server and asked a second agent on an OpenAI model, all on one budget and in one trace. An agent of LangGraph used Claude Haiku on its caller's budget | pass |
| Agents on 1.2.0: one budget for a chain | 100 chains of three agents at once on a budget of $1, also with half of the clients hanging up and with the gateway killed in the middle: the model provider billed less than the ledger had booked, and that stayed under $1. Loops ended at the limits | pass |
| First-time users on 1.2.0 | three AI agents, each with another job for agents: access and limits for a platform team, a chain of agents, and long tasks with guardrails. What they found missing was fixed, and they checked it again | pass |
| Upgrade from v1.1 to v1.2 | opened the configuration and the ledger, the old version could open it again, and no cost was lost | pass |
| Logging | real servers of Prometheus, OpenTelemetry Collector and Langfuse, and signed webhooks to a test receiver | pass |
| Datadog and Slack | no account was available. Automated tests use stand-ins built from their documentation | not live tested |
| Claude on Vertex | the test project had no quota for it | not live tested |
| Azure files and batches, Groq speech | the Azure test resource had no deployment for them, and Groq asks the account owner to accept terms first | not live tested |
| Amazon Bedrock | no working AWS account was available. Signing is checked against AWS’s own test vector | not live tested |
| AIHubMix, Alibaba Cloud Model Studio, Baseten, Cerebras, Chutes, Cloudflare Workers AI, Deepgram, DeepInfra, ElevenLabs, fal, Featherless, Fireworks AI, Friendli, Hugging Face Inference Providers, Inception, Inference.net, Jina AI, MiniMax, Moonshot AI (Kimi), Morph, NanoGPT, Nous Research, Novita AI, OVHcloud AI Endpoints, Perplexity, Poe, Public AI, Recraft, Requesty, SambaNova, StepFun, Synthetic, Together AI, Venice, Vercel AI Gateway, Voyage AI, Weights & Biases Inference, Z.ai | no account was available. Its server was reached and refused a wrong key, as expected | not live tested |
| LM Studio | no server with a model was running. Automated tests use a stand-in | not live tested |
| Mistral | the account needs a paid plan | not live tested |
| OpenRouter | no account was available | not live tested |

## MCP recorder

The rest of this page comes from the compatibility suite in [`tests/compat/`](tests/compat/), run by the
[Compatibility workflow](.github/workflows/compat.yml) on GitHub's Linux, macOS, and Windows machines.
Run it yourself with `python3 tests/compat/harness.py --relayorb target/release/relayorb`.

### Summary

| | Linux x64 | Linux arm64 | macOS arm64 | macOS x64 (Rosetta) | Windows x64 |
|---|---|---|---|---|---|
| Real MCP servers (binary) | 7/7 | 6/6 | 6/6 | 6/6 | 6/6 |
| Stress tests | 10/10 | 10/10 | 10/10 | 10/10 | 9/9 (1 skipped) |
| npm package (npx, 1.2.0) | 2/2 | 2/2 | 2/2 | - | 2/2 |

### Real MCP servers

Each server goes through every step:

- **record**: recorded through `relayorb record` with a real MCP client
- **transparent**: every response recorded equals what the client received
- **show**: `show --json` lists every call
- **export**: `export` writes a session file
- **replay**: `replay` returns the recorded answers for the same calls
- **check**: `check` re-runs the calls against the live server
- **diff**: `diff` compares two runs

| Server | Runtime | Exercises | Linux x64 | Linux arm64 | macOS arm64 | macOS x64 (Rosetta) | Windows x64 |
|---|---|---|---|---|---|---|---|
| `@modelcontextprotocol/server-filesystem` | Node | reads, directory listing, search, unicode filenames, a denied path | pass | pass | pass | pass | pass |
| `@modelcontextprotocol/server-everything` | Node | the MCP reference test server: progress notifications, LLM sampling requests from the server, images, resources, prompts, structured content | pass | pass | pass | pass | pass |
| `@modelcontextprotocol/server-memory` | Node | writes then reads a knowledge graph | pass | pass | pass | pass | pass |
| `mcp-server-time` | Python | deterministic conversion plus a clock that changes every run | pass | pass | pass | pass | pass |
| `mcp-server-git` | Python | status and log on a real repository | pass | pass | pass | pass | pass |
| `mcp-server-fetch` | Python | fetches a live web page | pass | pass | pass | pass | pass |
| `github/github-mcp-server` | Go (Docker) | GitHub's official server, read-only: repository search and file contents | pass | - | - | - | - |

`time` and `github` return live data (the clock, star counts), so `check` and `diff` are expected to report
differences there. They pass when relayorb runs cleanly and pinpoints the changed call.
The GitHub server runs in Docker, so it is tested on Linux only.

### Stress tests

| Test | What happened | Linux x64 | Linux arm64 | macOS arm64 | macOS x64 (Rosetta) | Windows x64 |
|---|---|---|---|---|---|---|
| large_payload | 5 MB response relayed, recorded, and replayed intact (0.07s through the proxy) | pass | pass | pass | pass | pass |
| long_session | 2,000 sequential calls, all recorded (0.20 ms per round trip incl. client) | pass | pass | pass | pass | pass |
| concurrent | 5 recordings started at the same instant on a new database, 200 calls each, nothing lost | pass | pass | pass | pass | pass |
| server_crash | server died mid-call: agent sees end-of-stream, relayorb exits with the server's code (3), session saved with the unanswered call | pass | pass | pass | pass | pass |
| sigterm | SIGTERM to relayorb: server stopped, session saved (relayorb exit 1) | pass | pass | pass | pass | skipped |
| sigkill | relayorb force-killed (how Cursor and Codex stop servers): every call up to the kill is kept, the server exits on its own, and the session shows as killed | pass | pass | pass | pass | pass |
| garbage | non-JSON line on stdout: forwarded untouched, recorded and shown as (not JSON-RPC), session continues | pass | pass | pass | pass | pass |
| batch | JSON-RPC batch: both calls recorded and paired; replay answers a batch with a batch | pass | pass | pass | pass | pass |
| unicode | unicode, emoji, line/paragraph separators, escapes: byte-exact through the proxy and in the recording | pass | pass | pass | pass | pass |
| flood | 2,000 progress notifications during one call: all forwarded in order and recorded | pass | pass | pass | pass | pass |

SIGTERM and SIGKILL do not exist on Windows, so those two tests are skipped there.

### Real agents (manual)

| Agent | Setup | Result | Date |
|---|---|---|---|
| Claude Code 2.1.292 (Linux) | relayorb binary as the MCP command, filesystem server | pass | 2026-10-05 |
| Claude Code 2.1.292 (Linux) | `npx -y @khalidsaidi/relayorb@latest` as the MCP command (no install) | pass | 2026-10-06 |
| Claude Code 2.1.292 (Linux) | two runs, file changed in between, `relayorb diff` pinpoints the changed call | pass | 2026-10-06 |
| Codex CLI 0.160.1 (Linux) | relayorb as an `mcp_servers` command; Codex listed and read files through it | pass | 2026-10-06 |
| Cursor Agent CLI 2026.09.02 (Linux) | relayorb in `.cursor/mcp.json`; Cursor listed and read files through it | pass | 2026-10-06 |
| Cursor Agent CLI 2026.09.02 (Windows) | `npx -y @khalidsaidi/relayorb` in `.cursor/mcp.json` on Windows | pass | 2026-10-06 |
| Claude Desktop 1.44121.2 (Windows) | `npx -y @khalidsaidi/relayorb` in `claude_desktop_config.json`, everything server: `echo` and `get-sum` recorded with their answers | pass | 2026-10-06 |

### Soak test

One recording (relayorb 1.2.0) kept busy for 60 minutes on Linux 7.0.0-1024-azure x86_64: 173,100 calls (3,462 with 200 KB responses, 87,450 notifications). Recorded: 173,100 of 173,100. Memory: 19.1 MB after warm-up, 19.1 MB at the end. Recordings database: 803.7 MB. Result: pass.

### Compatibility notes (not RelayOrb bugs)

- Claude Desktop 1.44121.2 rejects tools whose `outputSchema` declares JSON Schema draft-07, and the official Node servers (`server-filesystem`, `server-memory`, part of `server-everything`) currently declare draft-07. Those tools fail in Claude Desktop with or without RelayOrb: the recorded `tools/list` is byte-identical to the server's own output. `relayorb show --json` is how this was diagnosed.

### Bugs this suite found (all fixed)

- `list`/`show`: sessions stopped abruptly (Cursor and Codex force-kill their servers) stayed "running" forever. They now show as "killed" (0.3.3).
- `record`: if relayorb was killed (SIGKILL) right after a call, that call could be missing from the recording. Messages are now stored before they are forwarded.
- `check`: tools that ask the agent something mid-call (LLM sampling) failed, because check answered with an error. It now answers the way the agent did in the recording.
- Windows: `relayorb record -- npx ...` could not start the server (`npx` is a `.cmd` file). Commands are now resolved like `cmd.exe` does. This affected 0.3.0 on Windows.
- Windows: when several recordings started at the same instant on a new database, one could exit with "database is locked". Database setup now retries.

### Not tested yet

- VS Code. It uses the same stdio protocol as the agents above, but has not been run yet.
- Recording MCP servers over HTTP. The recorder only supports stdio.
- Alpine Linux (musl). The Linux binaries need glibc.
- Sessions much longer than the nightly one-hour soak test, and recordings databases larger than about 800 MB.

# Changelog

## v1.7.0

### Added

- RelayOrb starts without a provider key. The dashboard then asks for one, checks it and adds the provider's models, and **Models** can connect more providers the same way.
- `relayorb dashboard` opens the dashboard, signed in, and starts the gateway if it isn't running. Its link works once, within 15 minutes.
- Without a model, `relayorb claude` and `relayorb codex` open the dashboard to connect a provider, and go on by themselves after that.

### Changed

- When a coding agent such as Claude Code or Codex runs `relayorb start`, the output says where the new keys are instead of showing them.

### Fixed

- **Sign out** can be reached in the dashboard when the window isn't tall.

## v1.6.0

### Added

- Single sign-on with SAML 2.0, for Okta, Microsoft Entra, Google Workspace, Keycloak and others, with the same teams and roles by group as OpenID Connect. Requests can be signed and answers encrypted.
- Reranking on Amazon Bedrock, Google Cloud, OpenRouter, Jina and DeepInfra, with listed prices, in beta.

## v1.5.0

### Added

- `previous_response_id` of the Responses API works on Claude and every other text model, and `GET /v1/responses/ID`, its input items and `DELETE` work too. An admin turns it on with `stored_responses`.
- With the same setting, responses run in the background on every text model, and can be cancelled.
- `gateway import litellm` brings the models that were added in LiteLLM's dashboard, with their keys, and shared credentials.
- An admin can let a key work without a budget, with `--no-budget` or in the dashboard.
- `/team/info` and `/user/info` tell a key what its team and user have spent and may spend, `/spend/logs` lists requests, and `/global/spend` has the total for the admin key.
- Chat hears and speaks: `input_audio` and spoken answers with `gpt-audio` models, streamed or not, at OpenAI's prices for audio.
- `web_search_options` in chat completions uses the own search of Claude and OpenAI models, with the sources in `annotations`, streamed or not. Other models still use a search service.
- Claude's web fetch, and code that Claude and OpenAI models run on their provider's machines, with the files it makes. `max_web_fetches` and `run_code` turn them on for a route.
- The dashboard shows how often each model failed in the last 24 hours and how long its answers took, also at `/admin/api/performance`. **Requests** finds a request by its ID, here or at the provider.
- Models and groups of the config file can be changed in the dashboard, without a restart, and put back.
- A model server on your own network needs only its address: no price and no limits. One elsewhere needs only a price.
- Setup guides for OpenCode, Copilot, Zed, Cline, Open WebUI and Claude Desktop.
- `/v1/responses/input_tokens`, and `/model/info` with the admin key.
- `/v1/responses/compact`, and Claude's compaction in messages, both on request and at a threshold.
- Google's image models on Gemini and Vertex AI, through `/v1/images/generations` and `/v1/images/edits`, charged by the tokens that Google counts. They are in beta.
- `omni-moderation-latest` works as a route of its own, for free.
- A provider that hangs no longer uses up budgets. RelayOrb moves on after `timeout_seconds`, holds the money while the old request is open, and charges what it really cost, or nothing if no answer ever came.
- An answer that breaks off is asked for again, and so is a stream that fails before the client got any of it.
- `/key/generate`, `/team/new`, `/user/new` and 13 more calls that other proxies use for keys, teams and users work with the admin key.
- Those who run an organization see what happened to its teams and keys in the audit log.
- Usage by route, and by the name that clients use, which webhooks have as `pool`.
- A Grafana dashboard and alert rules for Prometheus, in `deploy/grafana`.
- Metrics for the requests and tokens of each key, retries, fallbacks, time per token, the time that RelayOrb adds, web searches, and models that are tried last after failures. Refusals say which key they were for.
- `fallbacks_need_access` on a pool keeps a key from falling back to models that it may not use by itself. An import sets it.
- `allowed_failures` on a route lets it fail a few times a minute before it is tried last.
- Webhooks can send headers of your own, with `headers_env`. An import takes over both from a LiteLLM config.

### Changed

- If a model or group in the dashboard has the name of one in the config file, the one from the dashboard counts. Before, it was left out with a warning.
- When a model in a pool fails, the next one takes over at once. The same one is tried again only when all have failed.
- A fallback that the budget can't cover is a 402 that says so, and not the provider's error. It waits first for what other requests hold.
- `"base_url": "https://api.openai.com/v1"` means the same as no `base_url`, so prices, tools and new models work as they do without it.
- An answer from a fallback names the model that people know it by, when several pools have it.
- Requests wait up to 10 seconds when PostgreSQL restarts or a standby takes over, instead of failing at once.

### Fixed

- A model without a fallback gets all its retries, also after `allowed_failures` is used up.
- A stream that breaks off is charged a much closer estimate, and models that don't reason are no longer charged for waiting.
- After an import, teams and users can still be named by the IDs that they had. `/team/new` and `/user/new` keep an ID that a script chooses.
- `/key/generate` refuses a `budget_duration` that there is no budget for, such as `12h`, instead of taking the nearest one.
- `/v1/models` begins with the names that you chose, before those that a pattern stands for.
- A very large `max_content_tokens` for Claude's web fetch can no longer make a request look cheap to its budget.
- A fallback that has only used up its requests of this minute no longer turns a provider's failure into a 402.
- Two conversations that begin with the same cached answer stay apart.
- `/spend/logs` takes `api_key`, and refuses filters that it doesn't know.
- Tools in Anthropic's and Gemini's formats work with OpenAI's reasoning models behind a server of your own, as they did with OpenAI directly.
- A provider that closes the connection without a word costs nothing, like one that never answers.
- `allowed_failures` counts each attempt, not only the last one of a request.
- The import takes several budgets of one key along, takes a budget of exactly $100 for what it is, and leaves a budget for everything that you set here alone when LiteLLM has none.
- Chat usage says how many tokens were written to the cache, as `prompt_tokens_details.cache_write_tokens`.
- `null` puts any field of a key back in the admin API.
- Claude's compaction on request, a new beta, is charged. Anthropic reports its tokens apart from the totals, so it was free before.
- Costs below a millionth of a dollar add up exactly for every key. Before, only keys with a limit on tokens per minute had that.

## v1.4.0

### Added

- User sync with SCIM 2.0. Okta, Microsoft Entra, authentik and other directories add people, turn them off and remove them, and their groups become teams and roles.
- Organizations above teams, with budgets, limits and access that their teams share, and admins who manage those teams. An import takes them as well.
- A playground in the dashboard: chat with up to four models side by side, and make images, speech, transcripts and videos, with the cost of each and the code for it.
- Traces go to LangSmith, Braintrust, Arize, Phoenix, PostHog, MLflow, Weave and Opik by name, with nothing but a project and a key. Phoenix and MLflow are tested with real servers, the others are in beta.
- `/v1/ocr` reads PDFs and scans with Mistral's OCR, priced by the page (beta).
- Databricks and AssemblyAI by name, with their prices. Both are in beta.
- IBM watsonx.ai, Amazon SageMaker, Replicate, Black Forest Labs, Nebius and NVIDIA by name, 62 providers in all. All six are in beta.
- PDFs in messages work on Claude, OpenAI and Gemini models, whichever API the client uses. The budget holds their pages.
- Claude's reasoning comes back in chat answers and streams, with its token count. `cache_control` in chat requests reaches Claude.
- Provider keys can be entered in the dashboard or with `relayorb gateway provider-key set`, without a restart. They are stored encrypted.
- `unlisted` on a route with `*` takes models that aren't on the price list yet, at a price you choose.
- `GET /v1/models/MODEL`.
- User sync can say who leads a team and who manages an organization.
- The users in the dashboard and the audit log can be searched, and the list of requests filters by groups of results.
- Alerts by email, and in Microsoft Teams and PagerDuty (beta). People can hear about their own budgets, leads about their team's, and a whole team when its budget is used up.
- `/v1/videos` makes videos with xAI, and with fal and Google in beta. The price is held from the budget until a video is done.
- Guardrails from Lakera Guard, Azure AI Content Safety and Google Model Armor, in beta. An import takes them as well.
- Names of users can have an apostrophe, as in some email addresses.

### Changed

- Someone who is in a team makes keys for their teams only, unless an admin allows them others. The owner of a key can't raise limits that a lead or admin set on it.
- A request to a route without its provider's key fails with `missing_provider_key` instead of `unpriced_request`.

### Fixed

- The cost of a request covers all rounds of tools and web searches, also in streams. Before, it had only the last round.
- Costs below a millionth of a dollar add up exactly.
- A realtime session no longer sends a false `ledger_error` to logging.
- `organization`, `team`, `user` and the other commands work with a config for a gateway that was started with `--allow-remote`.

## v1.3.0

### Added

- 15 more providers by name, 49 in all: AIHubMix, Chutes, Featherless, Inference.net, Jina AI, Morph, NanoGPT, Nous Research, OVHcloud AI Endpoints, Poe, Public AI, Requesty, Synthetic, Venice and Weights & Biases Inference. Their prices are compared with their own lists every day.
- Web search for every model, through Brave, Exa, Firecrawl, Linkup, Perplexity, SearXNG, Serper or Tavily. Claude Code, Codex and the SDKs search as they do with OpenAI and Anthropic, and each search counts toward budgets.
- `/v1/search` searches the web without a model.
- Speech from Deepgram and ElevenLabs, images from fal and Recraft, and embeddings and reranking from Voyage AI, 54 providers in all. Clients use OpenAI's endpoints for them, with transcripts as text, JSON, SRT or VTT.
- An import takes the models of ten of them, and those of Deepgram, ElevenLabs, fal, Recraft and Voyage AI. It takes search services as well.

### Fixed

- Requests to providers say that they come from RelayOrb. Some providers refuse a caller without a name.

## v1.2.2

### Fixed

- `--parallel` on a key, team, user or the whole gateway counts messages to agents. Before, only a limit on the agent did.
- An import takes files that have only agents, and brings the limits that a key, team or user has on single agents.

### Added

- The log has messages to agents that a key may not use, as `agent_denied`.
- `relayorb gateway chain --limit` lists up to 200 chains.

## v1.2.1

### Fixed

- Guardrails find personal data and secrets that an agent, or a message to one, splits over several parts.
- A text file without a name is checked too if another file follows it.
- PDFs and other files that arrive in pieces reach the client byte for byte.
- Each text in a stream keeps the metadata, name and type of its own part.
- Fields of a part that the protocol doesn't know are checked too, and so is data next to a text.
- An agent that is just starting can be used at once. Before, "connection refused" could be repeated for five seconds.
- Files in base64 with line breaks are checked. An answer with a file that isn't in base64 is refused.
- Separate files in a stream no longer become one, and there's no empty text before them.

## v1.2.0

### Added

- Agents that speak the A2A protocol, behind one address: `/a2a/NAME` for each agent, `/a2a` for the list. Versions 1.0 and 0.3, streaming, long tasks, cancelling, following a task again, and news by webhook. Clients and agents of different versions understand each other.
- What an agent does for a caller, with models, tools and other agents, counts toward that caller's budgets, however long the chain is. An agent gets a pass with each message and needs no key of its own.
- Limits on what one message may cost and how many calls it may lead to, and on how deep agents may call each other. They stop loops.
- One view of a whole chain with the cost of each step, in the dashboard and with `relayorb gateway chain`. A chain is one trace in OpenTelemetry.
- Access to agents for each key, user and team, prices, limits, guardrails also while agents stream, sign-in for each person, and a switch that stops an agent.
- `callers_access` keeps an agent within what its caller may use.
- Requests and chains say how long each step took (`took_ms`).
- `needs_pass` on a key refuses it outside of a call to an agent.
- Chat completions can use an agent as a model: `a2a/NAME`.
- The import brings agents along, with who may use them.

## v1.1.0

### Added

- An MCP gateway: all MCP servers behind one address, with access for each key, user and team, sign-in for each person, limits, prices and a log.
- Guardrails: hide personal data and secrets and put them back in answers, block prompt attacks, control tools, and ask Presidio, OpenAI's moderation, Bedrock (beta) or a service of your own. Also while answers stream.
- The Gemini API, for Gemini CLI and Google's SDKs, with every text model. Also `/v1/completions` and `/v1/moderations`.
- `/v1/realtime` for OpenAI and Azure (beta), and vector stores with file search (beta).
- Pools choose by speed, cost or load, keep conversations together, send hard prompts to other models, follow tags, and copy a share of requests to another model.
- Routes can add default settings and headers, forward headers of clients, and let through fields that only their provider knows.
- `n`, `service_tier`, `prediction`, `store` and `fallbacks` in requests. A provider's refusal for content moves on to the fallbacks.
- `pass_through` sends other paths to any HTTP API for a fixed price.
- `/v1/models` and `/v1/model/info` say what each model takes, writes and costs.
- Answers say what they cost in `x-relayorb-cost-micros`.
- Limits by model for keys, users, teams and the gateway, by member of a team, by customer, by tag and by provider.
- Usage by customer, tag and provider, also as CSV, and `x-ratelimit-*` headers on answers.
- Keys: choose the key yourself, block it for a while, add notes, tags and metadata, raise its budgets for some hours, set its spending back, and let it see its own limits at `/v1/key`.
- Lists of models that keys, users and teams can have in their routes.
- Tokens of an identity provider as keys, and a webhook that vouches for keys from elsewhere.
- Cache: gateways can share it through PostgreSQL or Redis, requests can control it, and questions that mean the same can share an answer.
- Discounts and margins on provider prices.
- Models use the gateway's MCP tools from chat completions, responses and messages, within the budget. REST APIs with an OpenAPI file become tools, people can enter tokens of their own, many tools can be searched, and `/mcp-rest` calls tools without MCP.
- Prompts with variables and versions that requests use by name.
- `/health/live`, `/health/ready`, and checks of whether each model works.
- Logs in S3 and compatible storage, other logging destinations for some teams or keys, and alerts within seconds when a provider keeps failing.
- Logging destinations can be added in the dashboard, the API and the command line while the gateway runs.
- `logging.keep_content_days` keeps prompts and answers for some days, to read them in the dashboard. It's off by default.
- Keys from AWS Secrets Manager, HashiCorp Vault, Google Secret Manager (beta), Azure Key Vault (beta) and files, with a refresh. AWS roles work without fixed keys.
- An API for everything in the dashboard, described at `/openapi.json` and `/admin/api-docs`.
- A Helm chart, and a Terraform module for Cloud Run.
- `except` on a guardrail leaves teams and users alone. `/admin/api/requests` filters by `guardrail`.
- Usage by two things at once, such as each user by model: `--split` and `split=`.
- Requests wait a moment for budget that others only hold. Those without an output limit get a shorter answer when the budget is short, instead of a refusal.
- `own_model_names` shows clients only the names in the config.
- A Docker image with Node.js, Python and `uv` for MCP servers that start as programs, with the tag `tools`.
- With PostgreSQL, a gateway that is told to stop goes on for `drain_seconds` while `/health/ready` says no.
- Customers and tags in every log. Certificate authorities of the machine and in `SSL_CERT_FILE` are trusted.
- `relayorb claude --gateway URL` and `relayorb codex --gateway URL` use a gateway on another machine.
- `role_groups` gives roles in the dashboard by groups at the identity provider.
- **Requests** in the dashboard filters by time, team, and models or tools, and saves the list as CSV.
- `num_retries`, `timeout`, `stream_timeout` and `caching` in requests, and keys in `api-key`.
- `RELAYORB_CONFIG` names the config for every command.
- The import brings all of these along.

### Changed

- Header values typed in the dashboard are encrypted and never shown again, in the dashboard, the API or the audit log.
- When a budget is too short for Codex's web search, Codex goes on without it instead of stopping.

### Fixed

- Codex works on Groq, and on routes without web search.
- A provider's 401, 403 or 404 moves on to the fallbacks. A route's lower output limit applies, instead of refusing the request.
- `json_object`, `reasoning_effort` and `thinking` work for Claude in chat completions.
- `relayorb gateway diagnose` no longer says that a request exceeded the app's budget when it was the team's or another one.

## v1.0.2

### Added

- Answers name the settings that the model doesn't take in an `x-relayorb-left-out` header, such as `temperature, seed`. Before, only the documentation said that they were left out.

### Changed

- When a model refuses `temperature` or `top_p` and RelayOrb sends the request again without it, the usage list and dashboard show `setting_refused` for the first attempt. It used to look like a failure.
- Renewed prices.

## v1.0.1

A second review of teams, sign-on and the shared ledger found these. Update gateways that use PostgreSQL, teams or single sign-on.

### Fixed

- PostgreSQL: a request with an unusual character in its model name could stop a gateway from saving anything until it was restarted.
- PostgreSQL: budgets hold whatever the database's default isolation level is, and a command no longer makes gateways wait while a backup runs.
- A key that moves to another team or user counts toward the one whose budget was checked. Before, requests in flight could overspend one of them.
- Requests that wait for the ledger across midnight UTC count toward the day whose budget was checked.
- Money that was held for a batch file comes back when the client hangs up at that moment.
- The cost of a running batch can't be corrected before the batch ends, which used to lose the real cost.
- A change in the dashboard is refused if the role or teams of whoever sent it changed meanwhile.
- A key's own budget counts only as far as an admin gave it once its team and user have none. Before, a member could go on with a budget they had chosen themselves.
- Single sign-on: a verified address counts only for itself, all of the provider's addresses need https, people who leave their last group leave its team, and people whom an admin removed stay out.
- Someone listed in `sso.admins` can't be demoted in the dashboard, because their next sign-in would undo it.
- A key's limits can be changed after one of its routes has left the config.
- The audit log records price changes.
- Saving a user in the dashboard no longer undoes a change that someone else made meanwhile.
- The session cookie is marked `Secure` behind an HTTPS proxy without single sign-on too.

### Changed

- Datadog and Slack are marked as beta, because they were only tested against stand-ins.

## v1.0.0

### Added

- `relayorb start` finds the provider keys on this machine, in the environment, `.env`, Claude Code, Codex, Ollama and LM Studio, or asks for one, then sets up a gateway and runs it. `relayorb stop` stops it.
- `relayorb claude` and `relayorb codex` run Claude Code and Codex through the gateway with a budget of their own, without changing their settings.
- `relayorb gateway import litellm config.yaml` converts a LiteLLM config, and with `--database` its keys, teams, users, budgets and spending. Clients keep their keys. It lists what it can't convert.
- 34 providers by name, up from 5. A route needs only a provider and a model, and `*` stands for all models of a provider.
- Prices for 30 providers, with images, audio, reranking and batches.
- Every text model works through Chat Completions, Responses and Messages, so Claude Code runs on OpenAI, Gemini, DeepSeek and others, and Codex on Claude.
- Images, speech, transcription, translation, reranking, files and batches, priced and held under budgets.
- Users and teams with roles, and limits for each key, user, team and everything together: dollars a day, week, month or in total, requests and tokens a minute, and parallel requests.
- Single sign-on with OpenID Connect, one-time sign-in links, and an audit log.
- PostgreSQL for several gateways that share exact budgets. SQLite stays the default.
- OpenTelemetry, Prometheus, Langfuse and webhooks, with alerts for budgets, failing providers and price changes. Datadog and Slack are in beta: they were tested against stand-ins, not the real services. Prompts are only sent if you turn that on.
- A new dashboard for all of this, on desktop and phone, light and dark.

### Changed

- Much faster: requests are written to the ledger in groups.
- Error messages say what to do.
- `gateway diagnose` explains the last request in words. Scripts that read its JSON need `--json` now.
- `gateway quickstart` still works, and does the same as `relayorb start` with the config in the current folder.
- The gateway reads the price list from `relayorb.com/prices/v2.json`. Older gateways keep using `v1.json`.

Configs and ledgers from v0.5 and v0.6 keep working without changes.

## v0.6.0

### Added

- A [price list](https://relayorb.com/prices) for text models from OpenAI, Anthropic, Azure OpenAI, Bedrock, Vertex, Groq and OpenRouter, with cache, long-context and web search rates, limits, sources and dates. It ships in the binary.
- Routes can leave out `prices`, `context_tokens` and `max_output_tokens`. Anything set by hand still wins. `price_as` names the list entry for an Azure deployment or a Bedrock application inference profile.
- The gateway refreshes the list daily without a restart. It keeps the last good list if a refresh fails or the list is damaged. When a price moves more than threefold, the higher of the two counts until you run `prices update --accept`. `"price_updates": false` or `--no-price-updates` turns it off.
- `relayorb gateway prices` shows each route's price, source and age. `prices update` refreshes now.
- The dashboard shows the same, and warns about old prices, models that left the list, failed refreshes and routes with no known price.
- The dashboard shows which routes a pool allows when you create or edit a key.

### Changed

- Quickstart writes routes without prices, so new models don't need a new release.
- A route whose model has no known price refuses its requests with `unpriced_request`. The gateway's other routes keep working.
- With listed prices, a request that could cost more than the list says is refused: audio and video, links to files on OpenRouter, Groq and Gemini, PDFs on OpenRouter, and nonstandard fields on `/v1/responses` and `/v1/messages`. Routes with prices set by hand still accept them. OpenRouter is told to skip hosts that charge more than the listed price.
- On OpenRouter, `/v1/responses` and `/v1/messages` take only standard fields and tools, and drop `service_tier`, also with prices set by hand. Fields such as `models`, `plugins` and `preset` could add charges that no budget saw.
- A request without an output limit gets a lower one when its prompt is long, so the two fit the context window.

Configs and ledgers from v0.5.0 keep working. Requests already reserved or settled keep their price.

## v0.5.0

### Added

- `relayorb gateway quickstart` writes a config from your OpenAI and Anthropic keys, creates a key and starts the gateway. There is also a Docker image, `ghcr.io/khalidsaidi/relayorb`.
- Native `azure`, `bedrock` and `vertex` providers, with streaming. `base_url` reaches any other OpenAI-compatible or Anthropic-compatible server.
- `/v1/messages` and `/v1/messages/count_tokens` for Claude Code and Anthropic SDKs, `/v1/responses` for Codex and OpenAI SDKs, and `/v1/embeddings`.
- Priced web search, so Claude Code and Codex work with their default settings.
- Pools spread requests across routes by weight. Failing routes cool down. `retries` and `fallbacks` recover from temporary failures.
- Daily and monthly budgets alongside lifetime ones.
- `relayorb gateway key` creates, changes and revokes keys without a restart.
- A dashboard at `/admin` for spend, keys and requests, with its own admin key.
- `--listen` with `--allow-remote` serves other machines. Loopback is still the default.
- An optional exact-match response cache, off by default. Cached answers cost nothing.
- Prices for one-hour cache writes, web searches and long-context rates.
- Chat completions accept user images, `response_format`, `reasoning_effort`, `user`, `seed` and penalties where the provider supports them.

### Changed

- Cancelled and interrupted requests settle themselves with a high estimate, also after a crash. `reconcile` can correct an estimate later.
- Reservations follow the size of the prompt instead of always covering the full context window, so small budgets no longer block concurrent requests.
- Replies that aren't streamed may take up to 10 minutes, instead of 2. A stream may be silent for 5.
- Routes retry once by default. Set `"retries": 0` for the v0.4.0 behavior.
- An app can use several routes to the same model. The first listed route answers to the model name.
- Linux binaries need glibc 2.35 or newer, instead of 2.39.

Configs and ledgers from v0.4.0 keep working. The ledger is upgraded the first time v0.5.0 opens it.

## v0.4.0

- `relayorb gateway serve` provides one local Chat Completions endpoint for OpenAI and Claude, with per-app keys, model routes, rate limits, and spending budgets.
- RelayOrb reserves funds before dispatch and settles from the provider's reported usage. `relayorb gateway usage` shows spend and outstanding reservations. Use `relayorb gateway reconcile` when a provider charge needs to be entered manually.

## v0.3.3

- `list` and `show` mark sessions as "killed" when the recorder was stopped abruptly and never finished (Cursor and Codex force-kill their MCP servers). Until now those stayed "running" forever. Recorders hold an OS file lock while they run, which the OS releases even on SIGKILL.
- Tested with Codex CLI and Cursor Agent CLI (Linux and Windows), on Linux arm64, and with the Intel macOS build via Rosetta. One-hour soak test on code changes.

## v0.3.2

- Docs only: test results (TESTING.md, relayorb.com/testing, and a summary in the README, which is what npm shows). The code is the same as 0.3.1.

## v0.3.1

- `record` stores each message before forwarding it, so everything the agent or server has seen is in the recording even if relayorb is killed. SQLite now uses `synchronous=NORMAL` (WAL), which keeps that fast.
- `check` answers server-initiated requests (sampling, roots, elicitation) the way the agent did in the recording, instead of returning an error. Tools that ask the agent mid-call can now be regression-checked.
- Windows: bare commands like `npx` and `uvx` are found via `PATHEXT` (`npx.cmd`), so MCP configs work unchanged.
- Compatibility suite (`tests/compat/`): 7 real MCP servers, 10 stress tests, run on Linux, macOS, and Windows in CI. See TESTING.md.

## v0.3.0

- `relayorb diff <run-a> <run-b>`: find the first tool call where two runs diverged (different tool, different arguments, or different answer), with each run's agent build, server version, and protocol. `--all`, `--ignore-key`, `--json`; exit 1 when runs differ.
- Session references accept `name~N` for the Nth run before the newest one with that name (`fs~1` = previous run).

## v0.2.1

- Published to npm as `@khalidsaidi/relayorb` (`npx @khalidsaidi/relayorb ...`), with prebuilt binaries for macOS, Linux, and Windows bundled in.

## v0.2.0

### Added

- `relayorb record`: transparent stdio proxy that records every MCP JSON-RPC message to SQLite.
- `relayorb list` / `show [--json]`: session timelines with per-call latency and outcome (including MCP tool errors).
- `relayorb export`: portable JSON session files for committing as test fixtures.
- `relayorb replay`: serve recorded answers as a fake MCP server.
- `relayorb check`: re-send recorded calls to a live server and diff the answers; non-zero exit on change, for CI.
- `relayorb delete`.
- Prebuilt binaries for Linux, macOS, and Windows.

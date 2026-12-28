---
title: MCP gateway
description: Put MCP servers and REST APIs behind one address, decide who may use which tool, and let any model use them through the usual APIs.
---
RelayOrb stands between MCP clients and MCP servers. Clients have one address and one key. Limits, prices, guardrails and the log work for tools as they do for models.

## Add a server {#add}

Open **MCP servers** in the dashboard and press **Add server**, or write it in the config file:

```json
"mcp_servers": {
  "github": {
    "url": "https://api.githubcopilot.com/mcp",
    "headers": { "Authorization": "Bearer ${GITHUB_TOKEN}" },
    "blocked_tools": ["delete_*"]
  },
  "files": {
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-filesystem", "/srv/files"]
  }
}
```

`${NAME}` stands for a variable where the gateway runs. Programs, such as `files`, can only be in the config file. In Docker they need the image `ghcr.io/khalidsaidi/relayorb:tools`, which has Node.js, Python and `uv`. The usual image has only RelayOrb. Tools get the name of their server in front, such as `github-search_issues`.

A key uses the servers in its `allowed_mcp`, which can also name single tools: `["files", "github/get_*"]`. `"everyone": true` on a server opens it to every key.

A token that you type under **Headers** in the dashboard, instead of `${NAME}`, is encrypted with the admin key. Nobody can read it again, in the dashboard, the API or the audit log. Enter it again if you change the server's address or the admin key.

## Decide who may use what {#access}

```sh
relayorb gateway team set support --mcp notes --mcp 'github/get_*' --tool-rpm 60 --monthly-usd 50
relayorb gateway key create bot --team support --mcp 'notes/search_*' --tool-rpm 10
```

- A call must be allowed for the key, its team and its user. `--mcp none` allows no server.
- `--tool-rpm`, or `tool_calls_per_minute` in the config, limits the calls in any 60 seconds. A call beyond it gets an error with `"reason": "rate_limited"` and `retry_after_seconds`.
- In the dashboard, **Choose from its tools** lists what a server has, and **Tick only those that read** picks the ones that say they change nothing.
- Every call is in **Requests**, also those that were refused. What went in and came out is only there if you [keep content](/docs/logging#keep).

## Connect a client {#connect}

```sh
claude mcp add --transport http relayorb http://127.0.0.1:8787/mcp --header "Authorization: Bearer $RELAYORB_KEY"
```

`/mcp/github` has only the tools of that server. Prompts and resources are there too, for keys that may use the whole server. If two servers have a resource with the same address, the second gets its server's name in front: `relayorb://files/…`. The dashboard has the lines for Codex, Cursor and others under **Connect a client**.

## Turn a REST API into tools {#openapi}

Any API with an OpenAPI or Swagger file works like an MCP server. Each operation becomes a tool:

```json
"mcp_servers": {
  "shop": {
    "url": "https://shop.example.com/v1",
    "openapi": "https://shop.example.com/openapi.json",
    "headers": { "X-API-Key": "${SHOP_KEY}" },
    "allowed_tools": ["list_*", "get_*"]
  }
}
```

`url` is where the API itself is. `openapi` is an address or, in the config file, a path. JSON and YAML both work, and RelayOrb looks for changes every 5 minutes. A tool has its operation's `operationId` as its name, or its method and path if there is none. If the API answers with an error, the model sees it as one. Large APIs have many operations, so choose the ones that models need.

## Search the web with any model {#web}

Claude and OpenAI models search by themselves, through every API. In chat completions, send `web_search_options`, and the sources come back in `annotations`. For other models, add a search service:

```json
"mcp_servers": {
  "web": { "search": "tavily", "everyone": true }
}
```

| `search` | Key | One search |
|---|---|---|
| `brave` | `BRAVE_API_KEY` | $0.005 |
| `exa` | `EXA_API_KEY` | $0.007 |
| `firecrawl` | `FIRECRAWL_API_KEY` | $0.004 |
| `linkup` | `LINKUP_API_KEY` | $0.005 |
| `perplexity` | `PERPLEXITY_API_KEY` | $0.005 |
| `searxng` | none | free, on your own server with its `url`, such as `http://127.0.0.1:8888/search` |
| `serper` | `SERPER_API_KEY` | $0.001 |
| `tavily` | `TAVILY_API_KEY` | $0.008 |

These are list prices from December 2026, and they count toward budgets. If your plan has another price, set `call_price_micros`. `key_env` names another variable for the key. SearXNG has to allow `json` under `search.formats` in its `settings.yml`.

Clients don't change. They ask for a web search the way they do with OpenAI or Anthropic:

- **Claude Code**'s WebSearch tool works on any model.
- **Codex** searches on any model. `relayorb codex` turns that on.
- **SDKs** use `{"type": "web_search"}` in responses, `{"type": "web_search_20250305", "name": "web_search"}` in messages, or `"web_search_options": {}` in chat completions. Allowed and blocked domains and `max_uses` are followed. So is the country, except with Linkup and SearXNG, which have no setting for it. Brave, SearXNG and Serper have room for about 20 allowed domains, and the answer says if some were left out.

OpenAI's and Anthropic's own models keep their provider's search in responses and messages. The gateway searches for all others, and for those whose route has `"max_web_searches": 0`. If a key can use several search services, the first by name is used.

Apps can search without a model, too. `/v1/search/web` names the service:

```sh
curl http://127.0.0.1:8787/v1/search \
  -H "Authorization: Bearer $RELAYORB_KEY" -H "Content-Type: application/json" \
  -d '{ "query": "Rust release notes", "max_results": 5, "search_domain_filter": ["rust-lang.org"] }'
```

MCP clients see it as the tool `web_search`, with the same access rules, guardrails and logs as other tools.

## Let everyone use their own account {#own}

Servers with OAuth take `"oauth": {"sign_in": "user"}`. People press **Sign in** next to the server in the dashboard, or open the link that the model gets. **Sign out** works for every gateway on the same database within seconds.

- If the sign-in server doesn't let clients register themselves, make an app there and set `client_id` and `client_secret_env`.
- If it refuses requests that name the MCP server, as Microsoft Entra can, set `"names_resource": false`.
- If its page says that it doesn't know RelayOrb, press **Register again** in the dashboard.

For a server that only knows personal tokens, ask each person for theirs:

```json
"notes": {
  "url": "https://notes.example.com/mcp",
  "user_token": { "header": "Authorization", "prefix": "Bearer ", "help": "Notes → Settings → API tokens" }
}
```

People press **Enter token** next to the server in the dashboard. RelayOrb encrypts the token in its database and sends it only to that server, for that person's keys. Until then the model gets a link to the page in place of an answer. **Forget token** deletes it. A new token replaces the old one only if the server accepts it.

## Let models use the tools {#models}

Clients without MCP can name the gateway's tools in a request. RelayOrb then calls them and goes on until the model has an answer. This works in chat completions, responses and messages, with any model that can call tools:

```sh
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $RELAYORB_KEY" -H "Content-Type: application/json" \
  -d '{
    "model": "fast",
    "messages": [{ "role": "user", "content": "Which of our issues are open?" }],
    "tools": [{ "type": "mcp", "server_url": "relayorb/github", "require_approval": "never" }]
  }'
```

- `server_url` is `relayorb` for all servers of the key, or `relayorb/github,files` for some. Another address is left to the provider.
- `allowed_tools` offers only some tools.
- Without `"require_approval": "never"`, your app gets the calls and nothing runs.
- Your app's own tools can be in the same list. When the model calls one, the round ends and your app gets that call. Tools of the gateway that it called in the same round don't run, and the model can call them again.
- Streaming works. The calls and their results are in the answer: as `mcp_call` items in responses, as `mcp_tool_use` and `mcp_tool_result` blocks in messages, and as `mcp_calls` on the message in chat completions.

Every round is a request of its own, with its own reservation, so a loop can't go over a budget. After 10 rounds the model has to answer. Change that with `"mcp": {"max_rounds": 5}` in the config. For one responses request, `max_tool_calls` limits the calls: what is over it doesn't run, and the model is told so.

## Guardrails {#guardrails}

[Guardrails](/docs/guardrails) check calls and results. They also check error messages, progress notes, resource addresses, what is typed to be completed, and servers' questions with their answers. If a guardrail stops a progress note, the call goes on without it.

Rules can use any name of a tool: `send_mail`, `mail-send_mail` or `mail/send_mail`. The first one means that tool on every server.

## Many tools {#search}

Hundreds of tools fill a model's context and confuse it. With a search, clients get two tools instead, `search_tools` and `call_tool`, once there are more than 40:

```json
"mcp": { "tool_search": { "above": 40, "results": 8 } }
```

The search compares words in names, descriptions and arguments. In [requests to models](#models) it adds the tools that it finds.

## Without MCP {#rest}

```sh
curl http://127.0.0.1:8787/mcp-rest/tools/list -H "Authorization: Bearer $RELAYORB_KEY"

curl http://127.0.0.1:8787/mcp-rest/tools/call \
  -H "Authorization: Bearer $RELAYORB_KEY" -H "Content-Type: application/json" \
  -d '{ "server_id": "github", "name": "search_issues", "arguments": { "query": "is:open" } }'
```

`server_id` is the server's name. If the tool failed, `isError` is `true`. If the call wasn't allowed, the status says so: 401 to sign in first, 403 for limits, budgets and guardrails, and 404 for a tool that the key can't use.

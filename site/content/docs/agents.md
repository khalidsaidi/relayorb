---
title: Agents (A2A)
description: Put agents that speak the A2A protocol behind one address, decide who may call them, and let everything a chain of agents does count toward the budget of whoever started it.
---
RelayOrb stands between A2A clients and agents. Clients have one address and one key for all agents. When one agent calls others, models or tools for its caller, the caller's budget pays for all of it, and the log shows it as one chain.

## Add an agent {#add}

Open **Agents** in the dashboard and press **Add agent**, or write it in the config file:

```json
"agents": {
  "research": {
    "url": "https://research.example.com",
    "headers": { "Authorization": "Bearer ${RESEARCH_TOKEN}" },
    "models": ["fast"],
    "agents": ["writer"]
  },
  "writer": { "url": "https://writer.example.com", "call_price_micros": 20000 }
}
```

RelayOrb reads the agent's card at the usual place under `url`. `${NAME}` stands for a variable where the gateway runs. Agents can speak A2A 1.0 or 0.3, over JSON-RPC, or plain HTTP for 1.0. Clients can use either version with any agent, because RelayOrb translates. gRPC isn't supported.

```sh
relayorb gateway agent
```

This lists the agents and says which ones answer.

## Call an agent {#call}

An agent's address is `/a2a/NAME`. Any A2A client works with it. This is the official Python SDK:

```python
import asyncio, httpx
from a2a.client import ClientConfig, create_client
from a2a.helpers import new_text_message
from a2a.types import SendMessageRequest

async def main():
    http = httpx.AsyncClient(headers={"Authorization": "Bearer YOUR_RELAYORB_KEY"}, timeout=600)
    client = await create_client("http://127.0.0.1:8787/a2a/research", ClientConfig(httpx_client=http))
    async for event in client.send_message(SendMessageRequest(message=new_text_message("Hello"))):
        print(event)

asyncio.run(main())
```

The same without an SDK:

```sh
curl http://127.0.0.1:8787/a2a/research \
  -H "Authorization: Bearer $RELAYORB_KEY" -H "A2A-Version: 1.0" -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":
       {"messageId":"1","role":"ROLE_USER","parts":[{"text":"Hello"}]}}}'
```

- Streaming, long tasks, `GetTask`, `ListTasks`, `CancelTask`, following a task again and news by webhook work as in the protocol. Webhooks go only to public addresses, unless `"a2a": {"allow_private_webhooks": true}`, and can have a token once the gateway has an [admin key](/docs/configuration).
- A refused message is an error in JSON-RPC with HTTP status 200, as the SDKs expect. Its `reason` says why, such as `OVER_BUDGET`, and a rate limit has a `retryDelay`. Over plain HTTP it has a status such as 402.
- `GET /a2a` lists the agents that a key may use, with their cards.
- A key sees only the tasks and conversations that it began.
- Chat apps and OpenAI SDKs can use an agent as a model: `"model": "a2a/research"` in chat completions.

## Decide who may call it {#access}

```sh
relayorb gateway team set support --agent research --monthly-usd 200
relayorb gateway key create bot --team support --agent 'research' --daily-usd 5
```

A key can use no agent until its own list, its team's or its user's names one. If several of them have a list, all have to allow it. A `*` stands for any text, and `--agent none` allows no agent. `"everyone": true` on an agent opens it to every key without a list.

To stop an agent, press **Block** in the dashboard, or run `relayorb gateway agent block research`. This also works for agents in the config file, on every gateway with the same database. It takes effect within about a second, and also ends the passes that the agent has.

## One budget for a whole chain {#chains}

Name what an agent may use for its callers in `models`, `mcp` and `agents`. It then gets a pass with every message, in the header `x-relayorb-pass`. The agent uses the pass as its key when it calls RelayOrb:

```python
from openai import AsyncOpenAI

# headers: those of the message that the agent is answering
client = AsyncOpenAI(base_url="http://127.0.0.1:8787/v1", api_key=headers["x-relayorb-pass"])
```

That's all an agent has to do. What it asks for with the pass:

- counts toward the budgets and limits of the key, user and team that sent the first message, however many agents are in between,
- is only what `models`, `mcp` and `agents` of that agent allow,
- stops working a minute after the call ends.

So an agent can use a model that its caller can't use directly. If that isn't what you want, set `"callers_access": true` on the agent, and it can use only what its caller may use too. `"a2a": {"callers_access": true}` in the config file does that for every agent. With it on just one agent, an agent that this one calls still goes by its own setting.

An agent that also has a key of its own could go around this. Give that key `--needs-pass`, and it's refused unless the pass comes along.

| Limit | Where |
|---|---|
| The most a message may cost with all it leads to | `max_cost_micros` of the agent, or the header `x-relayorb-max-usd: 0.50` from the client |
| The calls that a message may lead to | `max_calls` of the agent, or `a2a.max_calls`, which is 250 |
| Agents at work for each other at once | `a2a.max_depth`, which is 8 |

The last two stop agents that call each other without end. The one that would go too far gets an error, and nothing is sent. Set the first one too: 250 calls of an expensive model still cost a lot.

Several messages can share one budget too. Give them the same name in `x-relayorb-chain`, and `x-relayorb-max-usd` holds for all of them together.

## See what a chain did {#trace}

**Agents** in the dashboard lists the latest chains. **Show** opens one with each step, how long it took, what it cost, and what it cost with everything below it. The same in the terminal, with the ID of any request in the chain:

```sh
relayorb gateway chain REQUEST_ID
```

```txt
agent research  completed  $0.001  (with all below it $0.0212)  4.1 s
  agent writer  completed  $0.00  (with all below it $0.0202)  3.8 s
    fast  completed  $0.0101  1.9 s
    fast  completed  $0.0101  1.7 s
```

The answer to a message has its ID in `x-relayorb-request-id`. A chain is one trace, and agents get it in `traceparent`, so their own spans join it in [OpenTelemetry](/docs/logging#opentelemetry). If the client sends a `traceparent`, its trace goes on.

## With an agent framework {#frameworks}

Every framework that serves A2A works. The only thing to add is the pass. In [LangGraph](https://docs.langchain.com/langsmith/server-a2a), let the header in with `langgraph.json`, and read it in a node:

```json
"http": { "configurable_headers": { "includes": ["x-relayorb-pass"] } }
```

```python
async def talk(state: MessagesState, config: RunnableConfig):
    model = ChatOpenAI(model="fast", base_url="http://127.0.0.1:8787/v1",
                       api_key=config["configurable"]["x-relayorb-pass"])
    return {"messages": [await model.ainvoke(state["messages"])]}
```

The agent's `url` is then `https://HOST/a2a/ASSISTANT_ID`, and its `card_url` is `https://HOST/.well-known/agent-card.json?assistant_id=ASSISTANT_ID`.

In Google's ADK, keep the pass of the request that is being answered, and give it to the model and the tools:

```python
PASS = contextvars.ContextVar("pass", default="")

class KeepPass:
    def __init__(self, app):
        self.app = app

    async def __call__(self, scope, receive, send):
        if scope["type"] == "http":
            PASS.set(dict(scope["headers"]).get(b"x-relayorb-pass", b"").decode())
        await self.app(scope, receive, send)

def use_pass(callback_context, llm_request):
    llm_request.config.http_options = types.HttpOptions(headers={"x-goog-api-key": PASS.get()})

agent = LlmAgent(
    name="research",
    model=Gemini(model="fast", base_url="http://127.0.0.1:8787"),
    before_model_callback=use_pass,
    tools=[McpToolset(
        connection_params=StreamableHTTPConnectionParams(url="http://127.0.0.1:8787/mcp"),
        header_provider=lambda _: {"Authorization": f"Bearer {PASS.get()}"},
    )],
)
app = KeepPass(to_a2a(agent, port=9000))
```

`fast` can be any model in RelayOrb, also one from OpenAI or Anthropic.

## Prices and limits {#prices}

`call_price_micros` is the price of a message in millionths of a dollar. Agents don't report tokens. With `token_prices`, RelayOrb counts four characters as one token:

```json
"writer": {
  "url": "https://writer.example.com",
  "call_price_micros": 1000,
  "token_prices": {
    "input_micros_per_million": 1000000,
    "output_micros_per_million": 5000000,
    "max_output_tokens": 8192
  },
  "limits": { "daily_budget_micros": 50000000, "requests_per_minute": 60, "parallel_requests": 10 }
}
```

An answer is charged for `max_output_tokens` at most, and this much is [set aside](/docs/budgets#how) when a message is sent. `limits` hold for all keys together. For one key, team or user, use `--model-limit` with the name `a2a/writer`.

A task that goes on after the answer keeps its reservation until the agent is done. RelayOrb asks the agent itself from time to time, so nobody has to fetch the result. After `a2a.task_hours`, which is 24, it stops asking and the reservation is charged.

## Sign in to agents {#sign-in}

A token that everyone shares goes into `headers`. Agents that know people take `oauth` or `user_token`, which work [as for MCP servers](/docs/tools#own): people sign in from the dashboard, and each message goes out with the account of the person whose key it is.

For agents on Google Cloud or AWS, the gateway can sign in with its own account. Both are in beta:

```json
"on-google": { "url": "https://agent-abc.a.run.app", "cloud": "google" },
"on-aws": {
  "url": "https://bedrock-agentcore.us-east-1.amazonaws.com/runtimes/ARN/invocations",
  "cloud": { "aws": { "region": "us-east-1", "service": "bedrock-agentcore" } }
}
```

`forward_headers` names headers that clients may set themselves. They send them as they are, or as `x-a2a-research-HEADER`. `Authorization` and others that can have a key for RelayOrb only work the second way.

## Guardrails {#guardrails}

[Guardrails](/docs/guardrails) check messages, answers, tasks and text files, also while an agent streams and when a task is read later. While an agent is still writing, the end of its text waits if it could be the beginning of something to hide. Those that check every request check agents too. `"guardrails": ["privacy"]` on an agent adds optional ones.

Personal data in answers is only hidden if the guardrail's `check` has `answers`. Parts of a message or an artifact that follow each other are checked together, so a value that is split over them is found. A text file that arrives in pieces is held until it's complete. Each status message is checked by itself, and so is what an agent adds to an artifact after its `lastChunk`. The pieces of a value or a file have to follow each other, with nothing else between them. This finds what agents let through by mistake. It can't stop an agent that hides a value on purpose, such as by spelling it out. Files that aren't text in UTF-8, such as PDFs, can't be read: a message with one is refused while a guardrail that blocks or hides is on, unless that guardrail has `"if_unreadable": "allow"`. In answers they pass, but a file that isn't in valid base64 is refused.

## All settings {#settings}

| Field | Meaning |
|---|---|
| `url` | Where the agent is |
| `aliases` | Other names under which clients find it |
| `card_url` | Where its card is, if not at the usual place |
| `card` | Fields that replace those of its card, or a card for an agent without one |
| `protocol` | `1.0` or `0.3`, for an agent whose card doesn't say it |
| `headers`, `forward_headers`, `oauth`, `user_token`, `cloud` | [Signing in](#sign-in) |
| `everyone`, `blocked` | [Who may call it](#access) |
| `public_card` | `true` shows its card without a key |
| `models`, `mcp`, `agents`, `callers_access`, `max_cost_micros`, `max_calls` | [What it may do for callers](#chains) |
| `call_price_micros`, `token_prices`, `limits` | [Prices and limits](#prices) |
| `guardrails` | Optional guardrails that check it |
| `timeout_seconds` | How long it may be silent. 600 if left out |

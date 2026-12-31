---
title: Get started
description: Install RelayOrb, start it with the provider keys you already have, and run Claude Code, Codex or your own app through it.
---
RelayOrb is one address for all your AI: models from 62 providers, MCP tools and A2A agents. Your apps use one key. RelayOrb holds the provider keys, and handles fallbacks, access, budgets and logs.

## Start it {#gateway}

You need one API key from a provider such as OpenAI or Anthropic. A Claude or ChatGPT plan doesn't include one. Then run:

```sh title="Any system with Node.js"
npm install -g @khalidsaidi/relayorb
relayorb start
```

To try it without installing, or if npm says `EACCES`, write `npx @khalidsaidi/relayorb` wherever these docs say `relayorb`.

Without Node.js, use the installer. The program is a single file.

```sh title="macOS and Linux"
curl -fsSL https://relayorb.com/install.sh | sh
relayorb start
```

On Windows without Node.js, download the zip from [GitHub releases](https://github.com/khalidsaidi/relayorb/releases). There is also a [Docker image](#docker).

RelayOrb looks for provider keys in your environment, in `.env` and `.env.local`, in Claude Code's and Codex's settings, and for a running Ollama or LM Studio. Then it prints a dashboard address and a first key, which may spend $20 a day.

If it finds no provider key, connect a provider in the dashboard: `relayorb dashboard` opens it, signed in. Paste the key there, and the provider's models work at once.

It runs until you press Ctrl-C. `relayorb start --background` gives you the terminal back, and `relayorb stop` stops it.

Your providers bill you directly. RelayOrb is free and adds no fee.

## Claude Code {#claude-code}

Use this instead of `claude`. It starts the gateway in the background if it isn't running:

```sh
relayorb claude --daily-usd 10
```

Claude Code gets a key of its own with that budget, or $20 a day if you don't say. Say it again to change it. Your own Claude Code settings aren't changed. Without an Anthropic key, it asks which of your models Claude Code should use.

Pass Claude Code's own options as usual, for example `relayorb claude -p "What does this repo do?"`. At the end it says what was spent.

Two things to know about its costs:

- Claude Code sends some 17,000 tokens of instructions with its first request, so even a short question costs a few cents on Claude Opus.
- It allows long answers, so RelayOrb [holds](/docs/budgets#how) up to about $1.50 for each request on Claude Opus until the real cost is known. Give it a few dollars a day, choose a cheaper model with `--model claude-haiku-5-5`, or set `CLAUDE_CODE_MAX_OUTPUT_TOKENS=8000`.

## Codex {#codex}

```sh
relayorb codex --daily-usd 10
```

This works in the same way. If you start Codex yourself, add this to `~/.codex/config.toml` and set `RELAYORB_KEY` to a RelayOrb key:

```toml title="~/.codex/config.toml"
model_provider = "relayorb"

[model_providers.relayorb]
name = "RelayOrb"
base_url = "http://127.0.0.1:8787/v1"
env_key = "RELAYORB_KEY"
wire_api = "responses"
supports_standalone_web_search = true
```

## Your own app {#sdk}

Change the address and the key. Nothing else in your code has to change. Some models don't take settings such as `temperature`. RelayOrb leaves them out for those, and [names them in a header](/docs/clients#left-out) of the answer. Make a key for it first:

```sh
relayorb gateway key create my-app --daily-usd 5
```

```python title="Python, OpenAI SDK"
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8787/v1", api_key="YOUR_RELAYORB_KEY")
answer = client.chat.completions.create(
    model="gpt-6-luna",  # or a Claude model, such as claude-haiku-5-5
    max_tokens=500,
    messages=[{"role": "user", "content": "Say hello."}],
)
print(answer.choices[0].message.content)
```

```python title="Python, Anthropic SDK"
from anthropic import Anthropic

client = Anthropic(base_url="http://127.0.0.1:8787", api_key="YOUR_RELAYORB_KEY")
answer = client.messages.create(
    model="claude-haiku-5-5",
    max_tokens=100,
    messages=[{"role": "user", "content": "Say hello."}],
)
print(answer.content[0].text)
```

```sh title="curl"
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer YOUR_RELAYORB_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"gpt-6-luna","messages":[{"role":"user","content":"Say hello."}]}'
```

`GET /v1/models` lists the models a key may use. Either SDK can use [any model](/docs/clients), whoever makes it.

## See the budget work {#budgets}

```sh
relayorb gateway key create alice --daily-usd 5
relayorb gateway usage
```

The first command prints a key for Alice. The second shows what each key has spent and has left. Once a request could cost more than what is left, it is refused with status 402 before it reaches the provider. Read [how budgets hold](/docs/budgets).

The dashboard at [127.0.0.1:8787/admin](http://127.0.0.1:8787/admin) does all of this too. `relayorb dashboard` opens it, signed in. On another machine, sign in with the admin key, which is in `~/.relayorb/relayorb.env`.

Its **Playground** tries your models without code: chat with up to four side by side, or make images, speech, transcripts and videos. Each answer says what it took and cost, and **Code** shows the same request for curl, Python and JavaScript. It has a key of its own with $5 a day, so budgets and guardrails count there too.

## Docker {#docker}

```sh
docker run -d --name relayorb -p 127.0.0.1:8787:8787 -v relayorb:/data \
  -e OPENAI_API_KEY -e ANTHROPIC_API_KEY ghcr.io/khalidsaidi/relayorb
docker logs relayorb
```

The logs show the dashboard address, the admin key and the first key. Name the provider keys that you have, with the variables from the [provider list](/docs/providers). Everything is kept in the `relayorb` volume. Run commands with `docker exec relayorb relayorb gateway usage`. For [MCP servers](/docs/tools) that start with `npx` or `uvx`, use the image with the tag `tools`.

## Where things are {#files}

| File | What it holds |
|---|---|
| `~/.relayorb/relayorb.json` | The configuration: providers, models, prices of your own |
| `~/.relayorb/relayorb.env` | Provider keys you typed in, the admin key and the first key. Only you can read it |
| `~/.relayorb/gateway.db` | Keys as hashes, budgets, users, and the cost of each request. Never prompts or answers |

`relayorb start --background` returns as soon as the gateway answers, and `relayorb stop` stops it. Running `relayorb start` again uses the same files. To add a provider, use the dashboard or see [providers](/docs/providers).

## Next

- [Import an existing setup](/docs/import)
- [Share it with a team](/docs/teams)
- [Run several gateways with PostgreSQL](/docs/scale)
- [Fix a problem](/docs/troubleshooting)

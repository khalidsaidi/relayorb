---
title: Get started
description: Install RelayOrb, start it with the provider keys you already have, and run Claude Code, Codex or your own app under a budget.
---
RelayOrb is a gateway between your tools and the companies that serve AI models. Every person, app or team gets a key with a budget that can't be exceeded.

## Start it {#gateway}

You need one key from a provider such as OpenAI or Anthropic. Then run:

```sh title="Any system with Node.js"
npx @khalidsaidi/relayorb start
```

Without Node.js, install the program first. It is a single file.

```sh title="macOS and Linux"
curl -fsSL https://relayorb.com/install.sh | sh
relayorb start
```

On Windows without Node.js, download the zip from [GitHub releases](https://github.com/khalidsaidi/relayorb/releases). There is also a [Docker image](#docker).

RelayOrb looks for provider keys in your environment, in `.env` and `.env.local`, in Claude Code's and Codex's settings, and for a running Ollama or LM Studio. It asks for one if it finds none. Then it prints a dashboard address and a first key, which may spend $20 a day.

Your providers bill you directly. RelayOrb is free and adds no fee.

If a command below says that `relayorb` isn't found, put `npx @khalidsaidi/` in front of it, or run `npm install -g @khalidsaidi/relayorb` once.

## Claude Code {#claude-code}

With the gateway running, open another terminal and use this instead of `claude`:

```sh
relayorb claude
```

It gets a key of its own with $20 a day. Use `--daily-usd 5` the first time to choose another amount. Your own Claude Code settings aren't changed. Without an Anthropic key, it asks which of your models Claude Code should use.

Pass Claude Code's own options as usual, for example `relayorb claude -p "What does this repo do?"`.

## Codex {#codex}

```sh
relayorb codex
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

Change the address and the key. Nothing else in your code has to change. `relayorb start` prints both values.

```python title="Python, OpenAI SDK"
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8787/v1", api_key="YOUR_RELAYORB_KEY")
answer = client.chat.completions.create(
    model="gpt-6-luna",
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

The dashboard at [127.0.0.1:8787/admin](http://127.0.0.1:8787/admin) does all of this too. Sign in with the admin key that `relayorb start` printed.

## Docker {#docker}

```sh
docker run -d --name relayorb -p 127.0.0.1:8787:8787 -v relayorb:/data \
  -e OPENAI_API_KEY -e ANTHROPIC_API_KEY ghcr.io/khalidsaidi/relayorb
docker logs relayorb
```

The logs show the dashboard address, the admin key and the first key. Name the provider keys that you have, with the variables from the [provider list](/docs/providers). Everything is kept in the `relayorb` volume. Run commands with `docker exec relayorb relayorb gateway usage`.

## Where things are {#files}

| File | What it holds |
|---|---|
| `~/.relayorb/relayorb.json` | The configuration: providers, models, prices of your own |
| `~/.relayorb/relayorb.env` | Provider keys you typed in, the admin key and the first key. Only you can read it |
| `~/.relayorb/gateway.db` | Keys as hashes, budgets, users, and the cost of each request. Never prompts or answers |

`relayorb start --background` returns as soon as the gateway answers, and `relayorb stop` stops it. Running `relayorb start` again uses the same files. To add a provider, use the dashboard or see [providers](/docs/providers).

## Next

- [Switch from LiteLLM](/docs/switch-from-litellm)
- [Share it with a team](/docs/teams)
- [Run several gateways with PostgreSQL](/docs/scale)
- [Fix a problem](/docs/troubleshooting)

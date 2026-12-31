---
name: setup
description: >-
  Get RelayOrb running on this machine, from nothing to a first working session. Use
  when someone says "set up RelayOrb", "install RelayOrb" or "get started with RelayOrb", has just
  added this plugin, or wants what the gateway does (a spending limit for Claude Code, Codex or an
  app, one key for several providers) and has no gateway yet.
---

# Set up RelayOrb

The user does two things: install RelayOrb with the line in this plugin's README, and paste a
provider key into the dashboard in their browser. Do the other steps yourself and check each one.

## Keys stay out of the chat

- Never ask for a provider key here, and never read `~/.relayorb/relayorb.env` or `.env` files.
- If the user pastes a key anyway, don't use or repeat it. Suggest replacing it at the provider, and
  point to the dashboard.

## 1. Check the machine

This needs a shell on the user's own computer. In a cloud session or a chat without a shell, point
the user to the [setup guide](https://relayorb.com/docs/start) for their own computer, and stop
there.

Run `relayorb --version`.

- 1.7.0 or newer: say that you will start the gateway in the background on this computer and open
  its dashboard, and ask if that's fine.
- Missing or older: the user installs it, not you. Point them to **Install** in the
  [plugin's README](https://github.com/khalidsaidi/relayorb/tree/main/plugins/relayorb#install),
  which has the line to run. In Claude Code they can run it here by typing `!` in front of it. Say
  that afterwards you will start the gateway in the background and open its dashboard, and ask them
  to tell you when to go on. Then check the version again.

Wait for the user's yes before step 2.

## 2. Start

```sh
relayorb start --background
```

It finds provider keys that are already on the machine, starts the gateway on `127.0.0.1:8787` and
makes a first key with $20 a day. Add `--daily-usd` if the user named an amount. When it says
"another program uses" the address, run it again with the `--listen` that it suggests.

If the output says that there are no models yet, go to step 3. Otherwise go to step 4.

## 3. Connect a provider

```sh
relayorb dashboard
```

This opens the dashboard in the user's browser, signed in. Tell them:

> The RelayOrb dashboard is open. Choose your provider, paste an API key there and press Connect.
> Tell me when it says connected.

If no browser opened, give them the link that the command printed. It works once, so run the command
again for another.

The key is an API key from the provider's console, such as console.anthropic.com or
platform.openai.com. A Claude or ChatGPT plan doesn't include one, and API use is billed on its own.
Someone with only a plan can use RelayOrb with another provider, or with models on their own machine
through Ollama or LM Studio, which `relayorb start` finds by itself.

When they are done, run `relayorb gateway prices --config ~/.relayorb/relayorb.json`. It lists the
models that work now.

## 4. Use it

Give the user the one that fits what they asked for:

- Claude Code or Codex under a budget: `relayorb claude --daily-usd 10` or
  `relayorb codex --daily-usd 10`, in a new terminal. This session isn't limited, and the tools' own
  settings aren't changed.
- Their own app: they press **New key** in the dashboard, which shows the key once with an example.
  Use the address that `relayorb start` printed, usually `http://127.0.0.1:8787`: Anthropic SDKs
  take it as it is, OpenAI SDKs with `/v1` after it. You can change the address in their code and
  read the key from a variable such as `RELAYORB_KEY`.
- Sharing with a team, MCP tools, agents or guardrails: use the `relayorb` skill.

End with what runs, the budget, the one command to use next, and that `relayorb stop` stops it.

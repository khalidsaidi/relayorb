---
title: Commands
description: Every relayorb command for the gateway, with what it does.
---
Add `--help` to any command for all of its options.

| Command | What it does |
|---|---|
| `relayorb start [--background] [--listen ADDRESS] [--daily-usd 20]` | Set up a gateway from the keys on this machine, and run it |
| `relayorb dashboard [--no-open]` | Open the dashboard, signed in. Starts the gateway if it isn't running |
| `relayorb stop` | Stop the gateway on this machine |
| `relayorb claude [--daily-usd 20] [--model NAME] [ARGUMENTS]` | Run Claude Code through the gateway, with a budget of its own |
| `relayorb codex [--daily-usd 20] [--model NAME] [ARGUMENTS]` | Run Codex through the gateway, with a budget of its own |
| `relayorb claude --gateway URL`, `relayorb codex --gateway URL` | The same with a [gateway elsewhere](/docs/clients#elsewhere) and your key in `RELAYORB_KEY` |

These manage a gateway while it runs. They use `relayorb.json` in this folder, or else the one in `~/.relayorb`. Name another with `--config` or the variable `RELAYORB_CONFIG`, and another database with `--db`.

| Command | What it does |
|---|---|
| `relayorb gateway serve --config FILE [--listen ADDRESS] [--allow-remote]` | Run a gateway from a configuration file |
| `relayorb gateway key create NAME` | Make a key. `update`, `rotate`, `block`, `allow`, `reset`, `revoke` and `list` go with it |
| `relayorb gateway provider-key set NAME` | [Save a provider's key](/docs/providers#keys) while the gateway runs. Also `list` and `remove` |
| `relayorb gateway team set NAME` | Add or change a team. Also `reset`, `remove` and `list` |
| `relayorb gateway organization set NAME` | Add or change an organization, which holds teams. Also `reset`, `remove` and `list` |
| `relayorb gateway user set EMAIL` | Add or change a user. Also `link`, `reset`, `remove` and `list` |
| `relayorb gateway customer set NAME` | Limits for one [customer](/docs/budgets#customers). Also `block`, `allow`, `reset`, `remove` and `list` |
| `relayorb gateway tag set NAME` | Limits for one [tag](/docs/budgets#tags). Also `reset`, `remove` and `list` |
| `relayorb gateway limits` | Show or change the limits on everything together, on models, on providers and for each customer |
| `relayorb gateway usage [--app NAME] [--json]` | Spending, what is left, and recent requests |
| `relayorb gateway usage --by WHAT [--split WHAT] [--days 30] [--csv]` | Totals for each day by key, team, user, customer, tag, provider or model |
| `relayorb gateway guardrail [try TEXT]` | List the [guardrails](/docs/guardrails), or see what they do to a text |
| `relayorb gateway agent` | Ask each [agent](/docs/agents) whether it's ready. `set`, `block`, `allow` and `remove` go with it |
| `relayorb gateway chain [ID]` | What a call of an agent led to, with the cost of each step. Without an ID, the latest chains; `--limit 200` lists more |
| `relayorb gateway diagnose` | Explain the last request |
| `relayorb gateway audit` | Who changed what |
| `relayorb gateway prices [update [--accept]]` | What each route costs and where the price is from |
| `relayorb gateway check [ROUTE...]` | Send each model the smallest request, and say [which ones work](/docs/scale#health) |
| `relayorb gateway providers` | The providers by name, and which keys are set |
| `relayorb gateway import litellm config.yaml` | [Import an existing setup](/docs/import) |
| `relayorb gateway logging test` | Send a sample to each [logging](/docs/logging) destination |
| `relayorb gateway logging set NAME JSON` | Add or change a destination [while the gateway runs](/docs/logging#running). Also `list` and `remove` |
| `relayorb gateway reconcile ID --cost-micros AMOUNT` | Correct an estimated cost |
| `relayorb gateway export-denial [--app NAME]` | Save why a request was refused, without its prompt |

## A refused request, replayed {#denials}

`export-denial` writes the limits, amounts and counts of one refusal as JSON. The RelayOrb MCP server at `https://mcp.relayorb.com` can check whether another budget or rate limit would have let it through. It makes no model calls.

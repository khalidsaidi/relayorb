---
title: Keys and budgets
description: How RelayOrb keeps every key, user and team under its budget, also with hundreds of requests at once, crashes and restarts.
---
```sh
relayorb gateway key create alice --daily-usd 10 --monthly-usd 100 --route 'claude-*'
relayorb gateway key update alice --daily-usd 20
relayorb gateway key rotate alice
relayorb gateway key revoke alice
relayorb gateway key list
```

Changes work at once, without a restart. A key is shown when it is made and stored only as a hash. If it is lost, `rotate` gives a new one with the same limits and spending. The dashboard does the same things.

## Limits {#limits}

Every key, user and team, and the gateway as a whole, can have:

| Option | Limit |
|---|---|
| `--daily-usd`, `--weekly-usd`, `--monthly-usd` | Dollars in a UTC day, a week from Monday, or a calendar month |
| `--budget-usd` | Dollars in total |
| `--rpm` | Requests in any 60 seconds |
| `--tpm` | Tokens in any 60 seconds, counted as requests finish |
| `--parallel` | Requests at the same time |

A request must fit all limits that apply to it. `--route` names the models a key may use and can end in `*`. Without it, a key may use all of them. `--expires-days 30` ends a key by itself.

```sh title="Everything together"
relayorb gateway limits --monthly-usd 500
```

## How a budget holds {#how}

Most gateways add up costs after each answer. With many requests at once, all of them can pass the check before the first cost is counted. RelayOrb does it the other way round:

1. **Reserve.** Before a request is sent, RelayOrb works out the most it could cost, from the size of the prompt, the output limit and the price.
2. **Check.** That amount must fit in every budget together with what is spent and what other requests have reserved. Otherwise the answer is status 402 and nothing is sent.
3. **Settle.** When the provider reports what was used, the real cost replaces the reservation.

Reservations are written to disk before a request leaves, so a crash can't lose them. After a restart, requests that were cut off count as a high estimate.

The [published test](/litellm) runs 500 clients at once against one budget, with streams, hang-ups, kills and restarts.

A budget is as good as its prices. RelayOrb takes them from the providers' own pages every day, and refuses models whose price it doesn't know. See [prices](/docs/configuration#prices).

## A request was refused, but there is money left {#reserved}

The request could have cost more than what is left. Set a lower `max_tokens` in the request, or a lower `max_output_tokens` on the route, and RelayOrb reserves less. For Claude Code, set `CLAUDE_CODE_MAX_OUTPUT_TOKENS`. The message names the budget that was too small.

## Usage {#usage}

```sh
relayorb gateway usage
relayorb gateway usage --app alice --json
```

A cancelled request often has no reported usage, so RelayOrb charges a high estimate and marks it `interrupted_estimate`. If your provider's bill shows less, correct it:

```sh
relayorb gateway reconcile REQUEST_ID --cost-micros 1200
```

One dollar is 1,000,000 micros. The request ID is in the usage list and in the `x-relayorb-request-id` header of each answer.

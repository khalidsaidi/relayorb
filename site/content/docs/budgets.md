---
title: Keys and budgets
description: Budgets and rate limits for keys, users, teams, customers, tags, models and providers, which also hold with hundreds of requests at once, crashes and restarts.
---
```sh
relayorb gateway key create alice --daily-usd 10 --monthly-usd 100 --route 'claude-*'
relayorb gateway key update alice --daily-usd 20
relayorb gateway key rotate alice
relayorb gateway key block alice        # and `allow` to accept it again
relayorb gateway key revoke alice
relayorb gateway key list
```

Changes work at once, without a restart. A key is shown when it is made and stored only as a hash. If it is lost, `rotate` gives a new one with the same limits and spending. The dashboard does the same things.

- `--key-env VARIABLE` with `create` or `rotate` uses a key of your own from that variable. It needs 32 to 512 characters, and only admins can choose one.
- `--note` and `--metadata NAME=VALUE` keep what people or other programs should know about a key.
- `--tag shop` puts a [tag](#tags) on everything the key does.

## Limits {#limits}

Every key, user and team, and the gateway as a whole, can have:

| Option | Limit |
|---|---|
| `--daily-usd`, `--weekly-usd`, `--monthly-usd` | Dollars in a UTC day, a week from Monday, or a calendar month |
| `--budget-usd` | Dollars in total |
| `--rpm` | Requests in any 60 seconds |
| `--tpm` | Tokens in any 60 seconds, counted as requests finish |
| `--parallel` | Requests at the same time. A message to an agent is one until its task ends, and what the agent asks for on the way doesn't wait for it |
| `--model-limit a2a/NAME:rpm=10` | One [agent](/docs/agents). What it does for its caller counts toward the caller's budgets too |
| `--tool-rpm` | Calls of [MCP tools](/docs/tools#access) in any 60 seconds |

A key needs a budget of its own, or one of its team, its user or the gateway. That way nothing spends without an end by mistake. An admin can let a key work without any, with `--no-budget` or the box in the dashboard. RelayOrb still counts what it spends.

A request must fit all limits that apply to it. `--route` names the models a key may use and can end in `*`. Without it, a key may use all of them. `--expires-days 30` ends a key by itself.

The limits on requests and tokens also show in each answer, in the `x-ratelimit-limit-requests`, `x-ratelimit-remaining-requests` and `x-ratelimit-limit-tokens` headers that OpenAI's clients know. They are those of the limit with the least left.

```sh title="Everything together"
relayorb gateway limits --monthly-usd 500
```

### A limit on one model {#models}

```sh
relayorb gateway key update alice --model-limit claude-opus-5:rpm=10,daily=2.50
relayorb gateway team set research --model-limit cheap-ones:monthly=100
relayorb gateway limits --model-limit luna:daily=50 --provider-limit openai:monthly=1000
```

It can name a route, a pool or a [list of models](/docs/configuration#model-groups). It counts however a client gets to the model, also through a pool or a fallback. In a pool, the next model answers when one has reached its limit. `luna:none` removes a limit. A pool or a list can't be removed while a limit of a key, user, team or the gateway names it.

### Customers {#customers}

A customer is whoever your app makes a request for. RelayOrb takes the name from the `x-relayorb-customer` header, or from `user`, `safety_identifier` or Claude's `metadata.user_id` in the request.

```sh
relayorb gateway limits --each-customer daily=1,rpm=20
relayorb gateway customer set acme --daily-usd 25 --note "Pays for more"
relayorb gateway customer block mallory
```

Limits of a customer's own replace the ones for each customer. A name is only as good as the app that sends it: a request without one has no customer, and its key's limits still count.

### Tags {#tags}

A tag marks a project, a feature or a cost center. A key can have tags, and a request can add some in the `x-relayorb-tags: shop,beta` header or as `"metadata": {"tags": ["shop"]}`.

```sh
relayorb gateway tag set shop --monthly-usd 200
```

A request must fit the limits of all its tags. Up to 20 tags count for one request.

### More money for a while {#raise}

```sh
relayorb gateway key update alice --extra-usd 20 --extra-hours 48
```

This raises each of Alice's budgets, and ends by itself. `--extra-usd 0` ends it now. It works for users, teams, customers and tags too.

### Start again from zero {#reset}

```sh
relayorb gateway key reset alice
```

The budgets of the key start again. Its requests stay in the usage reports, and the audit log says who did it. `team`, `user`, `customer` and `tag` have the same command, and `limits --reset-spending` does it for the whole gateway.

## How a budget holds {#how}

Most gateways add up costs after each answer. With many requests at once, all of them can pass the check before the first cost is counted. RelayOrb does it the other way round:

1. **Reserve.** Before a request is sent, RelayOrb works out the most it could cost, from the size of the prompt, the output limit and the price.
2. **Check.** That amount must fit in every budget together with what is spent and what other requests have reserved. Otherwise the answer is status 402 and nothing is sent.
3. **Settle.** When the provider reports what was used, the real cost replaces the reservation.

Reservations are written to disk before a request leaves, so a crash can't lose them. After a restart, requests that were cut off count as a high estimate.

[Our test](/testing#measured) runs 500 clients at once against one budget, with streams, hang-ups, kills and restarts.

A budget is as good as its prices. RelayOrb takes them from the providers' own pages every day, and refuses models whose price it doesn't know. See [prices](/docs/configuration#prices).

## A request was refused, but there is money left {#reserved}

The request could have cost more than what is left. RelayOrb reserves for the prompt, for 2,048 tokens more that a provider may add to it, and for the whole output limit. When only other running requests hold the money, a request waits up to 20 seconds for it. When it sets no output limit, it gets a shorter one that the budget covers, but not below 4,096 tokens.

If it's still refused, set a lower `max_tokens` in the request, or a lower `max_output_tokens` on the route, and RelayOrb reserves less. For Claude Code, set `CLAUDE_CODE_MAX_OUTPUT_TOKENS`. The message names the budget that was too small.

## Usage {#usage}

```sh
relayorb gateway usage
relayorb gateway usage --app alice --json
relayorb gateway usage --by customer --days 30 --csv > customers.csv
relayorb gateway usage --by user --split model
```

`--by` gives totals for each day by key, team, user, customer, tag, provider, model, route or pool. `pool` counts under the name that clients use, so the routes of one pool add up. A request with two tags counts for both. `--split` divides each total by one more of these, except by customer and tag. With the admin key, the gateway has the same at `/admin/api/usage?by=user&split=model&days=30&format=csv`.

### What a key can see {#own}

A key can ask for its own limits and spending, and for nobody else's:

```sh
curl http://127.0.0.1:8787/v1/key -H "Authorization: Bearer $RELAYORB_KEY"
```

`remaining_micros` is what is left in the tightest budget of the key, its user and its team. `/key/info`, `/team/info` and `/user/info` give the same in the form that some other proxies use, for the key itself, its team and its user. `/spend/logs` lists its requests, or everyone's with the admin key, and `/global/spend` says what everything has cost.

### Correct a cost {#correct}

If a provider doesn't begin to answer in time, RelayOrb moves on, and holds the request's money until it knows more. An answer that still comes is charged at its exact cost. One that never comes, or a connection that closes without a word, costs nothing.

A request that is cancelled or cut off often has no reported usage, so RelayOrb charges a high estimate and marks it `interrupted_estimate`. If your provider's bill shows less, correct it:

```sh
relayorb gateway reconcile REQUEST_ID --cost-micros 1200
```

One dollar is 1,000,000 micros. The request ID is in the usage list and in the `x-relayorb-request-id` header of each answer.

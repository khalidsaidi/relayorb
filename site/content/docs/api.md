---
title: API
description: Manage RelayOrb from programs. The admin API makes keys, teams and users, sets budgets, adds models and reads usage, described in OpenAPI.
---
Everything the dashboard does, programs can do too. Your gateway describes its own API:

| Address | What it is |
|---|---|
| `/admin/api-docs` | Every address with its fields and an example, to read in a browser |
| `/openapi.json` | The same in OpenAPI 3.1, for Postman or to generate a client |

Both belong to the version you run, need no key and load nothing from elsewhere.

## Sign in {#sign-in}

Send the admin key, which is in the variable that `admin_key_env` names:

```sh
export URL=http://127.0.0.1:8787
curl "$URL/admin/api/overview" -H "Authorization: Bearer $RELAYORB_ADMIN_KEY"
```

Money is in millionths of a dollar, so `1000000` is $1. Times are in milliseconds since 1970. An error looks like `{"error":{"message":"..."}}`, and its message says what to do.

## Make a key {#keys}

```sh
curl -X POST "$URL/admin/api/keys" \
  -H "Authorization: Bearer $RELAYORB_ADMIN_KEY" -H "Content-Type: application/json" \
  -d '{"name":"alice","settings":{"allowed_routes":["*"],"daily_budget_micros":5000000}}'
```

```json
{ "name": "alice", "key": "rk-..." }
```

This is the only time the key is shown. Change it with `PATCH`, where fields that you leave out stay as they are and `null` clears one:

```sh
curl -X PATCH "$URL/admin/api/keys/alice" \
  -H "Authorization: Bearer $RELAYORB_ADMIN_KEY" -H "Content-Type: application/json" \
  -d '{"monthly_budget_micros":50000000,"daily_budget_micros":null}'
```

`POST /admin/api/keys/alice/rotate` gives it a new value, and `DELETE /admin/api/keys/alice` revokes it.

## Teams, users and models {#more}

```sh
curl -X PUT "$URL/admin/api/routes/fast" -H "Authorization: Bearer $RELAYORB_ADMIN_KEY" \
  -d '{"provider":"openai","model":"gpt-6-luna","fallbacks":["backup"]}'

curl -X PUT "$URL/admin/api/teams/research" -H "Authorization: Bearer $RELAYORB_ADMIN_KEY" \
  -d '{"limits":{"monthly_budget_micros":500000000},"allowed_routes":["fast"]}'
```

`PUT` replaces all settings of a team, user or model, so read them first if you want to change only one. Models from the config file can only be changed there.

## Usage {#usage}

```sh
curl "$URL/admin/api/usage?days=7&by=team" -H "Authorization: Bearer $RELAYORB_ADMIN_KEY"
curl "$URL/admin/api/requests?app=alice&outcome=failed" -H "Authorization: Bearer $RELAYORB_ADMIN_KEY"
```

Each change is in the [audit log](/docs/teams#audit), under the name `admin key`.

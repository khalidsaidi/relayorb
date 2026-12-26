---
title: Teams, sign-in and audit log
description: Share one RelayOrb gateway with users and teams, roles, budgets at each level, single sign-on with OpenID Connect and an audit log. All free.
---
## Let others connect {#share}

By default only your own machine can reach the gateway. On a server:

```sh
relayorb start --listen 0.0.0.0:8787 --allow-remote
```

RelayOrb speaks plain HTTP. Put it on a private network or behind a proxy that adds TLS. With [Caddy](https://caddyserver.com) that is two lines:

```txt title="Caddyfile"
ai.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

With a proxy on the same machine, leave out `--listen` and `--allow-remote`.

## Users and teams {#users}

```sh
relayorb gateway team set research --monthly-usd 500
relayorb gateway user set ana@example.com --team research:lead --daily-usd 20
relayorb gateway key create indexer --team research --daily-usd 5
relayorb gateway user link ana@example.com --url https://ai.example.com
```

The last command prints a link that signs Ana in to the dashboard once, within 24 hours. `--url` is the address where people reach the gateway. There Ana can make keys. A request with a key that belongs to a user and a team must fit the limits of the key, the user, the team and the whole gateway.

| Role | Can |
|---|---|
| `admin` | Manage everything |
| `viewer` | See everything and change nothing |
| `member` | Manage their own keys |
| Team lead | Also manage the team's members and keys, but not its limits |

Removing a user or a team revokes its keys.

## Single sign-on {#sso}

Any OpenID Connect provider works, such as Google, Microsoft Entra, Okta, Auth0 or Keycloak. There create a web application with the redirect address `https://ai.example.com/admin/callback`, then add this to `relayorb.json`:

```json
"sso": {
  "name": "Google",
  "issuer": "https://accounts.google.com",
  "client_id": "YOUR_CLIENT_ID",
  "client_secret_env": "SSO_CLIENT_SECRET",
  "public_url": "https://ai.example.com",
  "allowed_domains": ["example.com"],
  "admins": ["you@example.com"],
  "new_user_limits": { "daily_budget_micros": 10000000 }
}
```

- Without `allowed_domains`, only people an admin has added can sign in.
- `"team_groups": { "GROUP_AT_PROVIDER": "research" }` puts people in teams by their groups, and takes them out again at their next sign-in, which stops their keys in those teams. Set the provider up to send the groups first: if it sends none, people are in none. `groups_claim` names the claim if it isn't `groups`.
- Someone whom an admin removed can't sign in again until an admin adds them.
- The provider must say that the email address is verified. Microsoft Entra doesn't, so set `"trust_unverified_email": true` there, and only for a tenant that you manage.

## Audit log {#audit}

```sh
relayorb gateway audit --limit 50
```

Every change to keys, users, teams, limits, providers and prices is kept with who made it and when. The dashboard shows it too.

## Security {#security}

- Keys are stored as SHA-256 hashes. Provider keys stay in the gateway's environment and never reach a client.
- The admin key can't make model calls, and a client key can't open the dashboard.
- Prompts and answers are never written down unless you turn that on for [logging](/docs/logging).
- To report a vulnerability, see [SECURITY.md](https://github.com/khalidsaidi/relayorb/blob/main/SECURITY.md).

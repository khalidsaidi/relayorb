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

A team can also limit what each user takes from its money:

```sh
relayorb gateway team set research --each-member monthly=50 \
  --member-limit ana@example.com:monthly=200
```

| Role | Can |
|---|---|
| `admin` | Manage everything |
| `viewer` | See everything and change nothing |
| `member` | Manage their own keys |
| Team lead | Also manage the team's members and keys, but not its limits |

Removing a user or a team revokes its keys.

## Single sign-on {#sso}

If the provider's certificate is from an authority of your own, add that to the machine's trusted ones, or name its file in `SSL_CERT_FILE`. This counts for every address that RelayOrb calls.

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
- `"role_groups": { "GROUP_AT_PROVIDER": "admin", "ANOTHER_GROUP": "viewer" }` gives roles by group. Everyone else becomes a member at their next sign-in, apart from those in `admins`.
- Someone whom an admin removed can't sign in again until an admin adds them.
- The provider must say that the email address is verified. Microsoft Entra doesn't, so set `"trust_unverified_email": true` there, and only for a tenant that you manage.

## Tokens as keys {#jwt}

Apps can also send a token of your identity provider in place of a key. Add this to `relayorb.json`:

```json
"jwt": {
  "issuer": "https://login.example.com",
  "audience": "relayorb",
  "team_claim": "groups",
  "team_groups": { "GROUP_AT_PROVIDER": "research" }
}
```

RelayOrb checks the signature with the provider's public keys, and the issuer, the audience and the time. The token then has the limits of its user and team. Budgets hold as for every other key.

| Field | Meaning |
|---|---|
| `issuer` | The provider's address. Without it, the one in `sso` |
| `audience` | The `aud` that tokens must have |
| `user_claim` | The claim with the user's name here. `email` by default, which the provider must have verified |
| `team_claim`, `team_groups` | The claim with groups, and the team for each. Without `team_groups`, both have the same names. The first team that exists counts |
| `create_users`, `new_user_limits` | Add people who aren't users yet, with these limits. Otherwise their tokens are refused |
| `allowed_routes` | What tokens may use. Everything by default |
| `jwks_url` | Where the public keys are, if the provider doesn't say |
| `trust_unverified_email` | As in [single sign-on](#sso) |

Tokens signed with RS, PS, ES256, ES384 or Ed25519 work. ES512 doesn't.

## Ask another service about keys {#webhook}

If your keys are somewhere else, RelayOrb can ask there about every key it doesn't know:

```json
"key_webhook": { "url": "https://keys.example.com/check", "secret_env": "KEYS_SECRET" }
```

It sends `{"key": "..."}` with the secret as a bearer token. The service answers with 401, 403 or 404 to refuse, or with a name and [settings](/docs/configuration#apps):

```json
{
  "name": "shop",
  "settings": { "allowed_routes": ["luna"], "daily_budget_micros": 5000000, "requests_per_minute": 60 }
}
```

Spending counts for the name, so two keys with one name share what was spent. Each has the limits from its own settings. An answer counts for `cache_seconds`, 60 by default, or until its `expires_ms`. An answer whose `expires_ms` has passed is a refusal. If the service doesn't answer within `timeout_seconds`, 5 by default, the request is refused.

## Audit log {#audit}

```sh
relayorb gateway audit --limit 50
```

Every change to keys, users, teams, limits, providers and prices is kept with who made it and when. The dashboard shows it too.

## Security {#security}

- Keys are stored as SHA-256 hashes. Provider keys stay in the gateway's environment and never reach a client.
- The admin key can't make model calls, and a client key can't open the dashboard.
- Prompts and answers are never written down unless you turn that on for [logging](/docs/logging#content).
- To report a vulnerability, see [SECURITY.md](https://github.com/khalidsaidi/relayorb/blob/main/SECURITY.md).

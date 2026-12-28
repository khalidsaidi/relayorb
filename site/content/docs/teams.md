---
title: Teams, sign-in and audit log
description: Share one RelayOrb gateway with users, teams and organizations, roles, budgets at each level, single sign-on, user sync with SCIM and an audit log. All free.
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
| Team lead | Also manage the team's members and keys, but not its limits. Limits that a lead sets on someone's key can't be raised by its owner |
| Organization admin | Also manage the [organization's](#organizations) teams, with their limits, members and keys |

Someone who is in a team can only make keys for their teams, so that its budget counts. `"personal_keys": true` on a user, or the box in the dashboard, also lets them have keys outside their teams.

Removing a user or a team revokes its keys.

## Organizations {#organizations}

An organization holds several teams, such as those of a department or a client, to limits that they share:

```sh
relayorb gateway organization set acme --monthly-usd 5000
relayorb gateway team set research --organization acme --monthly-usd 500
relayorb gateway user set ana@example.com --runs acme
```

- A request must fit the limits of the organization as well. Its teams can have budgets that add up to more, and still stay within its own together.
- Its models, tools, agents and guardrails count for every team in it. A team can narrow them, but not add to them.
- `--runs` makes Ana an admin of the organization. She can add, change and remove its teams and add new people to them. She can't change the organization itself, and doesn't see other teams. The audit log shows her what happened to the organization, its teams and their keys.
- What a team spent stays with the organization that it was in at the time.
- An organization can be removed when no team is in it. Turned off, it stops the keys of all its teams.

`GET /admin/api/usage?by=organization` and the dashboard show what each one spent.

## Single sign-on {#sso}

If the provider's certificate is from an authority of your own, add that to the machine's trusted ones, or name its file in `SSL_CERT_FILE`. This counts for every address that RelayOrb calls.

Any OpenID Connect provider works, such as Google, Microsoft Entra, Okta, Auth0 or Keycloak, and so does any [SAML 2.0](#saml) provider. For OpenID Connect, create a web application with the redirect address `https://ai.example.com/admin/callback`, then add this to `relayorb.json`:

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

- `issuer` and `public_url` need `https`, except on the gateway's own machine.
- Without `allowed_domains`, only people an admin has added can sign in.
- `"team_groups": { "GROUP_AT_PROVIDER": "research" }` puts people in teams by their groups, and takes them out again at their next sign-in, which stops their keys in those teams. Set the provider up to send the groups first: if it sends none, people are in none. `groups_claim` names the claim if it isn't `groups`.
- `"role_groups": { "GROUP_AT_PROVIDER": "admin", "ANOTHER_GROUP": "viewer" }` gives roles by group. Everyone else becomes a member at their next sign-in, apart from those in `admins`.
- Someone whom an admin removed can't sign in again until an admin adds them.
- The provider must say that the email address is verified. Microsoft Entra doesn't, so set `"trust_unverified_email": true` there, and only for a tenant that you manage. This is about OpenID Connect only.

### SAML {#saml}

Some companies only allow SAML 2.0. In your provider, create a SAML application with these values:

| Setting | Value |
|---|---|
| Answer address, also called ACS URL, reply URL or single sign-on URL | `https://ai.example.com/admin/saml` |
| Name of this gateway, also called entity ID, audience or identifier | `https://ai.example.com/admin/saml` |
| Attribute `email` | The person's email address |
| Attribute `groups` | Their groups, if they decide about teams or roles |

A provider that imports a description finds one at the same address, once the gateway runs with this in `relayorb.json`:

```json
"sso": {
  "name": "Okta",
  "saml": { "metadata_url": "https://example.okta.com/app/YOUR_APP/sso/saml/metadata" },
  "public_url": "https://ai.example.com",
  "allowed_domains": ["example.com"],
  "admins": ["you@example.com"]
}
```

`issuer`, `client_id` and `client_secret_env` belong to OpenID Connect, so leave them out. Everything else in `sso` works as above.

- **Okta:** the address is under *Sign On* of the application, as *Metadata URL*. Add `email` and `groups` as attribute statements.
- **Microsoft Entra:** make an enterprise application and copy *App Federation Metadata Url* from its single sign-on page. The names that Entra gives to the address and groups are known. It sends the IDs of groups, so use those in `team_groups`.
- **Google Workspace:** it offers the metadata as a download only. Save it next to the config, and name it in `metadata_file`. Map *Primary email* to `email`.
- **Keycloak:** the address is `https://KEYCLOAK/realms/REALM/protocol/saml/descriptor`. Add mappers for `email` and `groups`, and turn off *Full group path*.

| Field in `saml` | Meaning |
|---|---|
| `metadata_url` | Where the provider describes itself, with `https`. It is read at every sign-in, so new certificates count at once |
| `metadata_file` | A file with the same, in place of `metadata_url` |
| `entity_id` | Another name for this gateway, if the provider demands one |
| `email_attribute` | The attribute with the email address, if it has an unusual name |
| `certificate_file`, `key_file` | A certificate and its RSA key as PEM. With them, requests are signed and the provider may encrypt its answers |

- The provider has to sign its answer. It counts only in the browser that started the sign-in, and for ten minutes at most. Someone who starts from the provider's own page is sent through a sign-in from here.
- Without an attribute for it, the name of the person counts as the address, if it is one.
- RelayOrb takes the provider's word for the address. Set `allowed_domains`, and don't let people change their own address there.
- If answers are encrypted, let the provider sign the whole response too.
- `public_url` needs `https`. Signing out here doesn't sign anyone out at the provider.

## Users from your directory {#scim}

Okta, Microsoft Entra, authentik and other directories can add people, put them in teams and turn them off, all with SCIM 2.0. Add this to `relayorb.json`, and restart:

```json
"scim": {
  "key_env": "SCIM_TOKEN",
  "new_user_limits": { "daily_budget_micros": 10000000 }
}
```

`SCIM_TOKEN` holds a token that you make up, at least 32 characters long. `openssl rand -hex 32` prints one. In your directory, enter:

| Setting | Value |
|---|---|
| Address, also called tenant URL or base URL | `https://ai.example.com/scim/v2` |
| Token, also called secret token or bearer token | The value of `SCIM_TOKEN` |
| Unique field for users | `userName` |

- **Okta:** in an app with SCIM provisioning, turn on creating, updating and deactivating users. Push the groups that should be teams under *Push Groups*.
- **Microsoft Entra:** make an enterprise application of your own, enter address and token under *Provisioning*, and assign the users and groups.
- **authentik:** add a SCIM provider to an application as its backchannel provider.

What happens here:

| In the directory | In RelayOrb |
|---|---|
| Someone is added | They become a user with `new_user_limits`. Someone who is a user already keeps their settings |
| Someone is turned off | Their keys and sessions stop at once. They work again when the person is turned on again |
| Someone is deleted | The user is removed, and their keys are revoked |
| A group is added | It becomes a team of the same name, with `-` for spaces and signs. Give the team its budget here |
| Someone leaves a group | They leave the team, and their keys in it are revoked |
| A group gets another name | The team keeps its name, because budgets, keys and past spending go by it |
| A group is deleted | Its members leave the team. The team stays, with its budget and the keys that belong to no one |

People are known by their main email address, so it has to be the one they sign in with. If it changes, they keep their name, keys and budgets here.

| Field | Meaning |
|---|---|
| `key_env` | The variable with the token |
| `create_teams` | `false` makes no teams for groups that none of these lists names |
| `team_groups` | The team for a group, by the group's name or its ID in the directory: `{ "GROUP": "research" }` |
| `role_groups` | The role of a group's members: `{ "GROUP": "admin" }`. Everyone else is a member |
| `lead_groups` | The team that a group's members lead: `{ "GROUP": "research" }` |
| `organization_groups` | The [organization](#organizations) that a group's members manage: `{ "GROUP": "science" }` |
| `new_user_limits` | Limits for people it adds |

Teams and organizations in these lists have to exist here first. Once a team or an organization is in `lead_groups` or `organization_groups`, only the directory decides who leads or manages it. Without `team_groups`, `role_groups` or `new_user_limits`, those of `sso` count. For people from the directory, its groups decide about teams and roles, and not the groups in a sign-in. An admin can still turn someone off here, and the directory doesn't undo that.

RelayOrb keeps names, email addresses and IDs. It ignores everything else that a directory sends, such as phone numbers.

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

Every change to keys, users, teams, limits, providers and prices is kept with who made it and when. The dashboard shows it too, and can search it.

## Security {#security}

- Keys are stored as SHA-256 hashes. Provider keys stay in the gateway's environment, or encrypted in its database if you [enter them in the dashboard](/docs/providers#keys). They never reach a client or the dashboard.
- The admin key can't make model calls, and a client key can't open the dashboard.
- Prompts and answers are never written down unless you turn that on for [logging](/docs/logging#content).
- To report a vulnerability, see [SECURITY.md](https://github.com/khalidsaidi/relayorb/blob/main/SECURITY.md).

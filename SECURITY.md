# Security Policy

The gateway listens on loopback unless you allow remote connections. It serves plain HTTP, so put TLS in front of it on any network you don't trust. Requests go to providers over TLS; only a local `base_url`, or one that needs no key, may use plain HTTP. The ledger (`~/.relayorb/gateway.db` by default, or PostgreSQL) stores request metadata, usage, costs, users and teams. It omits provider keys, prompts and responses, and stores virtual keys only as hashes. `relayorb start` keeps keys that you type in, or that it finds in other files, in `~/.relayorb/relayorb.env`, which only your user can read. If you turn on the response cache, prompts and responses stay in memory until they expire.

Once a day, a gateway that uses the price list downloads it from relayorb.com over TLS. The request carries no key or identifier. The gateway keeps its last good list if the new one is damaged or older, or if it moves many prices more than threefold. When a single price moves that far, the higher of the two counts until you accept the new one. A smaller wrong change would be accepted, so set `prices` by hand or `"price_updates": false` if you'd rather not trust the list.

The MCP recorder forwards bytes between a client and the server it launches, and stores the messages in a local SQLite file (`~/.relayorb/recordings.db` by default). The server can make its own network requests.

Things to keep in mind:

- Logging destinations get who used which model, when, and the cost. They get prompts and answers only with `"content": true`.
- With single sign-on, set `allowed_domains` or add users yourself, so that not everyone with an account at the identity provider can sign in.
- A connection to PostgreSQL is encrypted if the server offers it. Add `?sslmode=require` to insist.
- The admin key can read all spend and create or change keys. It can't make model calls.
- Recordings contain everything the tools received and returned, including file contents and secrets passed as arguments. Protect the database file and review exported session files before sharing or committing them.
- `relayorb record` and `relayorb check` run the server command you give them, with your permissions.

## Reporting a Vulnerability

- Do not open public issues for suspected vulnerabilities.
- Use GitHub Security Advisories (private report) for this repository.
- Include reproduction steps and an impact assessment.

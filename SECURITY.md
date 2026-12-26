# Security Policy

The gateway listens on loopback unless you allow remote connections. It serves plain HTTP, so put TLS in front of it on any network you don't trust. Requests go to providers over TLS; only a local `base_url`, or one that needs no key, may use plain HTTP. The local SQLite ledger (`~/.relayorb/gateway.db` by default) stores request metadata, usage and cost estimates. It omits provider keys, prompts and responses, and stores virtual keys only as hashes. If you turn on the response cache, prompts and responses stay in memory until they expire.

Once a day, a gateway that uses the price list downloads it from relayorb.com over TLS. The request carries no key or identifier. The gateway keeps its last good list if the new one is damaged or older, or if it moves many prices more than threefold. When a single price moves that far, the higher of the two counts until you accept the new one. A smaller wrong change would be accepted, so set `prices` by hand or `"price_updates": false` if you'd rather not trust the list.

The MCP recorder forwards bytes between a client and the server it launches, and stores the messages in a local SQLite file (`~/.relayorb/recordings.db` by default). The server can make its own network requests.

Things to keep in mind:

- The admin key can read all spend and create or change keys. It can't make model calls.
- Recordings contain everything the tools received and returned, including file contents and secrets passed as arguments. Protect the database file and review exported session files before sharing or committing them.
- `relayorb record` and `relayorb check` run the server command you give them, with your permissions.

## Reporting a Vulnerability

- Do not open public issues for suspected vulnerabilities.
- Use GitHub Security Advisories (private report) for this repository.
- Include reproduction steps and an impact assessment.

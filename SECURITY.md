# Security Policy

The gateway listens on loopback unless you allow remote connections. It serves plain HTTP, so put TLS in front of it on any network you don't trust. Requests go to providers over TLS; only a local `base_url`, or one that needs no key, may use plain HTTP. The local SQLite ledger (`~/.relayorb/gateway.db` by default) stores request metadata, usage and cost estimates. It omits provider keys, prompts and responses, and stores virtual keys only as hashes. If you turn on the response cache, prompts and responses stay in memory until they expire.

The MCP recorder forwards bytes between a client and the server it launches, and stores the messages in a local SQLite file (`~/.relayorb/recordings.db` by default). The server can make its own network requests.

Things to keep in mind:

- The admin key can read all spend and create or change keys. It can't make model calls.
- Recordings contain everything the tools received and returned, including file contents and secrets passed as arguments. Protect the database file and review exported session files before sharing or committing them.
- `relayorb record` and `relayorb check` run the server command you give them, with your permissions.

## Reporting a Vulnerability

- Do not open public issues for suspected vulnerabilities.
- Use GitHub Security Advisories (private report) for this repository.
- Include reproduction steps and an impact assessment.

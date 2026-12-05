# Security Policy

The gateway listens on loopback and sends each admitted request over TLS to its selected provider. The local SQLite ledger (`~/.relayorb/gateway.db` by default) stores request metadata, usage and cost estimates. It omits provider keys, prompts and responses.

The MCP recorder forwards bytes between a client and the server it launches, and stores the messages in a local SQLite file (`~/.relayorb/recordings.db` by default). The server can make its own network requests.

Things to keep in mind:

- Recordings contain everything the tools received and returned, including file contents and secrets passed as arguments. Protect the database file and review exported session files before sharing or committing them.
- `relayorb record` and `relayorb check` run the server command you give them, with your permissions.

## Reporting a Vulnerability

- Do not open public issues for suspected vulnerabilities.
- Use GitHub Security Advisories (private report) for this repository.
- Include reproduction steps and an impact assessment.

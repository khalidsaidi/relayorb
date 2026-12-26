---
name: relayorb-diagnostics
description: Explain a failed or blocked RelayOrb gateway request from its local ledger. Use for RelayOrb upstream errors, rate or route denials, budget rejections, and unresolved reservations.
---

# Diagnose a RelayOrb request

Run `relayorb gateway diagnose --json`. In the RelayOrb source checkout, use
`cargo run --quiet --bin relayorb -- gateway diagnose --json` if the installed release
lacks the command. Pass `--app NAME` if the user identifies an app and
`--db PATH` if they configured a separate gateway ledger. The default
ledger is `~/.relayorb/gateway.db`.

Answer from `latest_request` and `explanation`. Report the request ID and route
when recorded, and include the provider HTTP status if available. A gateway
denial happens before forwarding. Use `current_app_holds` to name any requests
that still hold funds. A pending hold can settle on its own. Cancelled
and interrupted requests settle with a high estimate, which the owner can
correct with `relayorb gateway reconcile`. Only ledgers from v0.4.0 can hold an
unresolved request, which needs the same command.

The hold list reflects diagnosis time, so it cannot establish exactly which
holds existed when an earlier request was denied. A missing or invalid app key
is rejected before a request is recorded. If the observed error and the latest
record differ, ask for the app, ledger path, or client error. Do not retry,
send credentials, or change any settings or reservations during diagnosis.

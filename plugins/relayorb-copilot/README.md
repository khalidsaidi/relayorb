# RelayOrb for GitHub Copilot

Two skills for GitHub Copilot in VS Code agent mode and the Copilot CLI. Both work in
your own repository with the [RelayOrb](https://relayorb.com) command-line tool, and
neither uses a hosted service.

| Skill | What Copilot does with it |
|---|---|
| `budget-llm-calls` | Finds the model calls in your code, checks that they fit RelayOrb's local gateway, writes `relayorb.json` with one key and budget per service, sizes each budget against the code's real concurrency, edits the clients, and verifies the result without spending |
| `mcp-regression-fixture` | Records a session of the stdio MCP server you develop, exports it as a fixture, proves that `relayorb check` passes on the current build and fails on a changed answer, and adds the check to your CI |

Try: "Put this repository's OpenAI calls behind a RelayOrb gateway with a $20 budget for
the worker." Or: "Record my MCP server and make CI fail when a tool's answer changes."

## Requirements

- The RelayOrb CLI, version 0.6.0: `npm install -g @khalidsaidi/relayorb@0.6.0`. It
  bundles a prebuilt binary for macOS, Linux (glibc) and Windows, and needs Node.js 18
  or newer to install. Check with `relayorb --version`.
- For `budget-llm-calls`: Python 3 (standard library only), a POSIX `sh` and `curl`. On
  Windows, use Git Bash or WSL for the two scripts.
- For `mcp-regression-fixture`: an MCP server that runs as a local command over standard
  input and output. HTTP MCP servers are not supported by RelayOrb.

## What is in the plugin

- `skills/budget-llm-calls/scripts/size_budget.py` reads `relayorb.json` and computes,
  with the gateway's formula, what each route holds per in-flight request and the
  smallest budget that admits a given concurrency. No network access; it writes nothing.
- `skills/budget-llm-calls/scripts/verify_gateway.sh` starts a throwaway gateway from a
  copy of your config with 1-micro budgets, unreachable custom servers, placeholder keys
  and a temporary ledger, and
  checks the key, route and request-field rules against it with `curl` on loopback.
- `skills/budget-llm-calls/assets/relayorb.example.json` is the example config from
  RelayOrb 0.6.0.

## What it never does

- It does not write key values into files, read your key variables, or put a key on a
  command line.
- It does not open the gateway to other machines unless you ask.
- It does not send a request to a provider unless you say yes to one test request.
- It does not run `relayorb gateway reconcile` for you.
- It does not commit an MCP fixture that has not been read for secrets, and it does not
  edit a fixture by hand.

## What leaves your machine

Nothing is sent by the plugin. It has no MCP server, no telemetry and no network calls
of its own; the verification script talks only to a gateway it starts on `127.0.0.1`.

The `relayorb gateway prices` command reads prices from your machine. `prices update`, and
the gateway once a day, download the public price list from relayorb.com and send nothing
about you.

The RelayOrb gateway, once you run it, forwards your application's own requests to
the provider each route names, with your provider credentials, as your application did before. Its ledger
(`~/.relayorb/gateway.db`) and MCP recordings (`~/.relayorb/recordings.db`) stay on
disk. A recording holds everything the tools received and returned, so read an exported
fixture before you commit it.

## Tests

From the repository root:

```sh
python3 -m unittest discover -s plugins/relayorb-copilot/tests -v
```

The budget arithmetic tests need only Python 3. The tests that start a gateway and
record an MCP server need `relayorb` on `PATH`, or `RELAYORB_BIN` set to the binary, and
`curl`; they are skipped otherwise. They use placeholder keys, temporary databases and a
free loopback port, and send nothing to a provider.

## License

Apache-2.0

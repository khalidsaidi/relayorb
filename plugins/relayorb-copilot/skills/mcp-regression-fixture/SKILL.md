---
name: mcp-regression-fixture
description: Records a session of the stdio MCP server developed in this repository and turns it into a regression check that fails CI when a tool's answer changes. Use when a developer maintains their own MCP server and wants to catch changed tool output, removed tools or schema drift before release, or when a relayorb check step fails. Not for HTTP MCP servers.
---

# Turn a recording of your MCP server into a CI regression check

`relayorb record` sits between an MCP client and a stdio MCP server and stores every
message. `relayorb export` saves one session as a JSON file. `relayorb check` starts the
server again, re-sends the recorded requests and compares the answers. This skill takes
the MCP server developed in the current repository from "no fixture" to "CI fails when an
answer changes". Everything here matches RelayOrb 1.0.0, the release
`npm install -g @khalidsaidi/relayorb` installs.

## When to use

- The repository contains an MCP server that starts as a local command and speaks over
  standard input and output.
- A `relayorb check` step fails and the developer needs to know whether the server or the
  fixture is wrong.

## When not to use

- The server is reached over HTTP. RelayOrb records the stdio transport only. Stop and
  say so.
- The server is someone else's package and the repository only consumes it. A fixture
  belongs in the repository that owns the server.
- Every answer depends on live outside data and cannot be made repeatable (step 1).

## Inputs

- The command that starts the server from a clean checkout, including its build step.
- `relayorb` 1.0.0 (`relayorb --version`) on the developer's machine and in CI.
- Where the repository keeps test fixtures. Default: `tests/fixtures/`.

## Procedure

1. **Decide whether the server can be checked.** Read the tool handlers. `check`
   compares each answer with the recorded one, field by field, so sort every tool into:
   - same input, same answer: checkable as is;
   - an answer with fields that change every run, such as timestamps or generated IDs:
     checkable, with one `--ignore-key <name>` per field name;
   - an answer that depends on outside state, such as a database, a remote API or the
     file system: checkable only if the test can start the server against fixed data.
     Find or propose that setup (a seed file, a temporary directory, an environment
     variable that selects a stub) before recording.
   If no tool is in the first two groups and the third has no fixed setup, stop and
   explain that. A fixture that fails at random is worse than none. `check` really calls
   each recorded tool again, so leave out of the session any tool that sends, deletes or
   pays for something, unless the fixed setup makes that harmless.

2. **Wrap the server entry** so a Copilot session records it. Put `relayorb`, `record`,
   `--name <name>` and `--` in front of the existing command, in the MCP configuration
   the developer already uses. The exact file formats for the Copilot CLI and VS Code
   are in [Copilot MCP configuration](references/copilot-mcp-config.md). Change only the
   `command` and `args` of that one entry, and keep the original so step 6 can restore it.

3. **Record a session that covers the tools.** Ask the developer to start a new Copilot
   session and use each checkable tool at least once, with the arguments that matter:
   a normal call, an empty result, and an input the tool rejects. A tool error is an
   answer too, and is checked like any other. Without a Copilot session, any MCP client
   that starts the wrapped command records the same way.

4. **Export the session and read it before it is committed.**

   ```sh
   relayorb show <name>
   relayorb export <name> -o tests/fixtures/<name>-session.json
   ```

   `<name>` selects the newest session with that name. The file contains everything the
   tools received and returned, and the command line that started the server, with its
   absolute paths. Search it for secrets, tokens, personal data and private file
   contents. If you find any, do not commit it: record again against clean data.

5. **Prove the fixture passes and can fail.** From a clean build, run:

   ```sh
   relayorb check tests/fixtures/<name>-session.json -- <server command>
   ```

   It must print `PASS` for every call and exit 0. Run it a second time: a call that
   passes once and fails once has a changing field, so add `--ignore-key` for it or
   remove the cause. Then change one tool's output on purpose, confirm that `check`
   prints `FAIL` for that call with the changed path and exits 1, and revert the change.
   Do not report the check as working until you have seen it both pass and fail.

6. **Add the check to CI and restore the configuration.** Add a step after the server's
   build, using the repository's existing workflow file and conventions:

   ```yaml
   - run: npm install -g @khalidsaidi/relayorb@1.0.0
   - run: relayorb check tests/fixtures/<name>-session.json -- <server command>
   ```

   Pin the version. Then put the MCP configuration entry back to its original command,
   unless the developer wants to keep recording.

7. **When the server changes on purpose,** record and export again (steps 3 and 4) in the
   same pull request as the change, and say in the description which answers changed.
   Never edit the fixture by hand to make a failing check pass.

## Failures

| Seen | Cause | Fix |
|---|---|---|
| `FAIL` with `~ result...: "old" -> "new"`, exit 1 | An answer differs from the recording | Intended change: step 7. Otherwise it is a regression: fix the server |
| A call fails on some runs only | A field changes every run, or the answer depends on outside state | `--ignore-key <name>`, or fix the data as in step 1 |
| `no answer: timed out after 30s` | The server did not answer in time | Find out why it is slow in CI; `--timeout <seconds>` raises the limit |
| `relayorb: server did not answer initialize: server closed its output`, exit 2 | The server command failed to start | Run the command alone; fix the build step or the path |
| ``relayorb: starting MCP server `<program>`: No such file or directory``, exit 2 | The program is not installed or not on `PATH` in CI | Install it in an earlier step |
| `the recording has no answered requests to check`, exit 2 | The session has only `initialize` | Record a session that calls tools |
| ``no recorded session matches '<name>' (see `relayorb list`)`` | Nothing was recorded under that name | Check the wrapped entry is the one Copilot started; `relayorb list` |
| A tool that asks the client a question mid-call fails | `check` answers such requests from the recording, and with an error when none was recorded | Record a session in which the client answered that request |

## Hard limits

- Never commit a fixture you have not read for secrets and personal data.
- Never edit a fixture by hand, and never add `--ignore-key` for a field whose value is
  the thing under test.
- Never record against production data or a production account. `check` runs every
  recorded tool call again, with its side effects.
- Do not leave the server wrapped in `record` in a shared configuration file without the
  developer's agreement: every session is stored in `~/.relayorb/recordings.db`.
- Do not claim support for HTTP MCP servers.

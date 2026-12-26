---
title: MCP recorder
description: Record what passes between an AI agent and an MCP server, then inspect it, replay it offline or compare it with a new version of the server.
---
The same program can also record local MCP servers. It doesn't need the gateway.

## Record {#record}

Put `relayorb record --` in front of the server's command, wherever your agent starts it:

```sh
relayorb record --name fs -- npx -y @modelcontextprotocol/server-filesystem ~/notes
```

Every message is passed on unchanged and saved with its time. Each start of the server is a new session. There are guides for [Claude Code](/guides/claude-code-mcp), [Codex](/guides/codex-mcp), [Cursor](/guides/cursor-mcp) and [Claude Desktop](/guides/claude-desktop-mcp).

## Inspect {#inspect}

```sh
relayorb list
relayorb show fs
relayorb show fs --json
```

A session can be named by its `--name`, which means the newest one, or by its ID. `fs~1` is the one before the newest.

## Replay {#replay}

```sh
relayorb export fs -o fixtures/fs.json
relayorb replay fixtures/fs.json
```

`replay` acts as the server and answers from the recording, so tests need no network and get the same answers every time. A request that was never recorded gets an error.

## Check {#check}

```sh
relayorb check fixtures/fs.json -- npx -y @modelcontextprotocol/server-filesystem ./testdata
```

This sends the recorded calls to the real server and compares the answers. It exits with 0 if all match, 1 if one changed, and 2 if the server didn't start. `--ignore-key timestamp` skips fields that change every time.

## Compare two runs {#diff}

```sh
relayorb diff notes~1 notes
```

This shows the first call where two runs went different ways: another tool, other arguments or another answer.

## Storage {#storage}

Recordings are in `~/.relayorb/recordings.db`. They hold everything the tools received and returned, secrets included, so look through a file before you share it. Local servers over stdio are supported, and Streamable HTTP servers aren't.

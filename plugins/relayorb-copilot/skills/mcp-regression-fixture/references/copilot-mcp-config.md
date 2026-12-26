# Copilot MCP configuration for a recorded server

The change is the same in every file: `relayorb record --name <name> --` goes in front
of the command that starts the server. `relayorb` becomes the `command`; `record`,
`--name`, the name, `--` and the original command and arguments become `args`.
Everything else in the entry stays as it is.

Without a global install, use `npx` as the command and start `args` with
`"-y", "@khalidsaidi/relayorb@1.0.2"`.

## Copilot CLI

Source: <https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers>

The CLI reads `~/.copilot/mcp-config.json` for the user, and `.mcp.json` or
`.github/mcp.json` in the repository for the workspace. Both use the key `mcpServers`.

A repository entry in `.mcp.json`, before:

```json
{
  "mcpServers": {
    "notes": {
      "type": "stdio",
      "command": "node",
      "args": ["dist/server.js"]
    }
  }
}
```

After:

```json
{
  "mcpServers": {
    "notes": {
      "type": "stdio",
      "command": "relayorb",
      "args": ["record", "--name", "notes", "--", "node", "dist/server.js"]
    }
  }
}
```

The CLI's own documentation writes local servers as `"type": "local"`; it lists an entry
with `"type": "stdio"` as a local server too. Keep whichever value the file already has.

To add a user-level entry from the terminal instead:

```sh
copilot mcp add notes -- relayorb record --name notes -- node dist/server.js
copilot mcp get notes
```

`copilot mcp get notes` should show
`Command: relayorb record --name notes -- node dist/server.js`. The CLI loads a
repository's `.mcp.json` only when the folder is trusted; until then `copilot mcp list`
prints a warning that the workspace servers were skipped. Remove the entry afterwards
with `copilot mcp remove notes`.

## VS Code

Source: <https://code.visualstudio.com/docs/agents/reference/mcp-configuration> and
<https://code.visualstudio.com/docs/agents/run/manage-mcp-servers>

VS Code documents two places for a workspace's servers. Edit the one the repository
already has:

- `.mcp.json` at the workspace root, with the key `mcpServers`: the same file and
  format as the Copilot CLI example above.
- `.vscode/mcp.json`, with the key `servers`. The documentation describes this as the
  older, editor-managed format and says to prefer the files above for new
  configurations.

A `.vscode/mcp.json` entry, after wrapping:

```json
{
  "servers": {
    "notes": {
      "type": "stdio",
      "command": "relayorb",
      "args": ["record", "--name", "notes", "--", "node", "dist/server.js"]
    }
  }
}
```

After saving, restart the server so the new command is used: run **MCP: List Servers**
from the Command Palette, select the server and choose **Restart Server**. **Show
Output** in the same menu shows the server's output channel, where the line
`relayorb: recording session <id> (<name>)` confirms the recorder started.

## What has been run

With RelayOrb 0.4.0 and Copilot CLI 1.0.127:

- `copilot mcp add notes -- relayorb record --name notes -- node server.js` wrote the
  entry shown above to `~/.copilot/mcp-config.json`, and `copilot mcp get notes`
  reported the full command.
- A trusted repository's `.mcp.json` with the wrapped `"type": "stdio"` entry was listed
  by `copilot mcp list` as a workspace server.
- `relayorb record`, `show`, `export` and `check` were run against a small stdio MCP
  server driven directly over standard input, including a deliberate regression that
  `check` reported with exit status 1. The plugin's tests repeat this.

Not run: a recording made from inside a signed-in Copilot CLI session, and anything in
VS Code. The VS Code file formats above are taken from its documentation. The recorder
forwards bytes unchanged in both directions, so the server should behave as it does
unwrapped; if it does not start, check the output channel for a line starting
`relayorb:`.

## Confirming a session was recorded

```sh
relayorb list
relayorb show notes
```

`relayorb list` shows each session's name, start time and message count. No session
means the client did not start the wrapped command: confirm the client was restarted and
that the edited file is the one it reads.

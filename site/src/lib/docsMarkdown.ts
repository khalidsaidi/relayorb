import {
  cargoInstallCommand,
  ciExample,
  commands,
  gatewayCommands,
  gatewayRequest,
  gatewayStartCommand,
  gatewayUsageCommand,
  installCommand,
  links,
  mcpConfigExample,
  npmInstallCommand,
  audiences,
} from "@/lib/site";

const commandList = [...gatewayCommands, ...commands]
  .map(command => `- \`${command.usage}\` — ${command.summary}`)
  .join("\n");

const useCaseList = audiences
  .map((a, index) => `${index + 1}. **${a.who}.** ${a.problem} ${a.answer} \`${a.command}\``)
  .join("\n");

export const docsMarkdown = `# RelayOrb

RelayOrb is an open-source local LLM gateway for OpenAI and Claude. It routes
model calls, streams replies, and enforces per-app request rates and spending
budgets. The same CLI can record and replay MCP tool calls.

- Website: https://relayorb.com
- Source: ${links.github}
- Releases (prebuilt binaries): ${links.releases}
- Install script: https://relayorb.com/install.sh
- License: Apache-2.0 (${links.license})

## Install

\`\`\`sh
${npmInstallCommand}
\`\`\`

On macOS and Linux, you can also use the install script.

\`\`\`sh
${installCommand}
\`\`\`

The script downloads the prebuilt binary for your platform from GitHub Releases
into \`~/.local/bin\`. Set \`RELAYORB_INSTALL_DIR\` to change it or
\`RELAYORB_VERSION\` to pin a release such as \`v0.4.0\`.

Alternatives:

- Windows: download the zip from ${links.releases}
- From source:

  \`\`\`sh
  ${cargoInstallCommand}
  \`\`\`

## Connect an app to the gateway

Save the [example configuration](https://relayorb.com/gateway.example.json) as
\`relayorb.json\`. Set \`OPENAI_API_KEY\`, \`ANTHROPIC_API_KEY\`, and a separate
\`RELAYORB_APP_KEY\` in your shell. Generate the app key with \`openssl rand -hex 32\`.

\`\`\`sh
${gatewayStartCommand}
\`\`\`

Set the same app key in a second terminal and send a request.

\`\`\`sh
${gatewayRequest}
\`\`\`

Use \`claude\` as the model to route to Anthropic. Add \`"stream": true\` and use
\`curl -N\` to stream the reply. \`GET /v1/models\` lists routes available to the app key.

\`\`\`sh
${gatewayUsageCommand}
\`\`\`

Check the configured model limits and prices against your provider accounts.
RelayOrb reserves part of each app's budget before forwarding the request and
settles using provider-reported usage. An unresolved request retains its
reservation across restarts until reconciled. Providers bill you directly. The
gateway ledger stores usage and cost metadata in \`~/.relayorb/gateway.db\`.

## How MCP recording works

\`\`\`
agent (MCP client) <--stdio--> relayorb record <--stdio--> MCP server
                                    |
                                    v
                       ~/.relayorb/recordings.db (SQLite)
\`\`\`

Point your agent's MCP config at \`relayorb\` instead of the server. RelayOrb
starts the real server, relays every request and response unchanged, and
records each message with its timing.

## Who it is for

${useCaseList}

## Commands

${commandList}

Recordings are stored in \`~/.relayorb/recordings.db\` by default. Set
\`RELAYORB_DB\` to use a different file.

## MCP client config example

Claude Desktop (\`claude_desktop_config.json\`) or any MCP client:

\`\`\`json
${mcpConfigExample}
\`\`\`

Then use the agent as usual and inspect the session:

\`\`\`sh
relayorb list
relayorb show fs
relayorb show fs --json
\`\`\`

## Replay

\`\`\`sh
relayorb export fs -o fixtures/fs-session.json
relayorb replay fixtures/fs-session.json
\`\`\`

\`relayorb replay\` acts as a fake MCP server that answers from the recording, so
agents and tests run deterministically without the real tools: no API keys, no
network, same answers every time. Use it as the \`command\` in an MCP client
config the same way as \`relayorb record\`.

## CI regression check

\`\`\`sh
${ciExample}
\`\`\`

\`relayorb check\` re-sends the recorded tool calls to the live server and diffs
the answers. It exits non-zero on a mismatch, so a CI job fails when an MCP
server's behavior changes.
`;

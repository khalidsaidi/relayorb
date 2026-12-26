import {
  audiences,
  cargoInstallCommand,
  ciExample,
  claudeCodeSetup,
  codexSetup,
  commands,
  comparison,
  comparisonDate,
  dockerCommand,
  gatewayCommands,
  gatewayProviders,
  gatewayRequest,
  gatewayUsageCommand,
  installCommand,
  keyCommands,
  links,
  mcpConfigExample,
  npmInstallCommand,
  poolExample,
  priceCommands,
  priceListUrl,
  quickstartCommand,
  routeExample,
  teamCommands,
} from "@/lib/site";

const commandList = [...gatewayCommands, ...commands]
  .map(command => `- \`${command.usage}\` — ${command.summary}`)
  .join("\n");

const providerList = gatewayProviders
  .map(provider => `- \`${provider.name}\`: ${provider.settings}`)
  .join("\n");

const comparisonTable = [
  "| | RelayOrb | LiteLLM Proxy |",
  "|---|---|---|",
  ...comparison.map(row => `| ${row.join(" | ")} |`),
].join("\n");

const useCaseList = audiences
  .map((a, index) => `${index + 1}. **${a.who}.** ${a.problem} ${a.answer} \`${a.command}\``)
  .join("\n");

export const docsMarkdown = `# RelayOrb

RelayOrb is an open-source, self-hosted LLM gateway with hard spending limits.
Each person or app gets a key, allowed models, a request rate and a budget. The
same CLI can record and replay MCP tool calls.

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
\`RELAYORB_VERSION\` to pin a release such as \`v0.6.0\`.

Alternatives:

- Windows: download the zip from ${links.releases}
- From source:

  \`\`\`sh
  ${cargoInstallCommand}
  \`\`\`

## Start the gateway

Set \`OPENAI_API_KEY\`, \`ANTHROPIC_API_KEY\` or both, then run one of these.

\`\`\`sh
${quickstartCommand}
\`\`\`

\`\`\`sh
${dockerCommand}
\`\`\`

Quickstart writes \`relayorb.json\` with current models, then prints a key with a
$20 daily budget and the dashboard address. Set \`RELAYORB_KEY\` to that key.
Prices come from the price list below. Your providers bill you directly.

\`\`\`sh
${gatewayRequest}
\`\`\`

Claude Code:

\`\`\`sh
${claudeCodeSetup}
\`\`\`

Codex, in \`~/.codex/config.toml\`:

\`\`\`toml
${codexSetup}
\`\`\`

The gateway serves \`/v1/chat/completions\`, \`/v1/responses\`, \`/v1/messages\`,
\`/v1/embeddings\` and \`/v1/models\`. Hosted web search is priced and limited to 3
searches a request. Hosted tools it can't price are refused.

### Keys and budgets

\`\`\`sh
${keyCommands}
\`\`\`

Budgets can be daily, monthly and lifetime, in UTC. Before each call the gateway
reserves the most it could cost and refuses it with status 402 if that doesn't
fit. Reported usage then replaces the reservation. A cancelled request settles
itself with a high estimate, which \`relayorb gateway reconcile\` can correct.

\`\`\`sh
${gatewayUsageCommand}
\`\`\`

### Share it with a team

\`\`\`sh
${teamCommands}
\`\`\`

Without \`--allow-remote\`, only your own machine can connect. The dashboard at
\`/admin\` needs the admin key. RelayOrb speaks plain HTTP, so put it behind a TLS
proxy or on a private network.

Quickstart also creates a key named \`default\`, with a $20 daily budget and every
model, and prints it. Once your own keys exist, remove it with
\`relayorb gateway key revoke default\`.

### Providers

Routes in \`relayorb.json\` name a provider and a model. See the
[example configuration](https://relayorb.com/gateway.example.json).

${providerList}

### Prices

\`\`\`json
${routeExample}
\`\`\`

Prices and token limits come from the [RelayOrb price list](https://relayorb.com/prices),
which covers text models from OpenAI, Anthropic, Azure OpenAI, Bedrock, Vertex, Groq
and OpenRouter. The gateway refreshes it every day from ${priceListUrl}
without a restart. A new price applies to new requests only.

Anything you set on a route wins: \`prices\` in USD micros per million tokens
(replacing all of the listed ones), \`context_tokens\` or \`max_output_tokens\`. Set
your own for embeddings, audio, other servers and negotiated rates. A model with no
known price is refused. On OpenRouter, Groq and Gemini routes with listed prices, send
images as data URLs, not links. OpenRouter is told to skip hosts that charge more than the
listed price. A lower \`max_output_tokens\` makes each request reserve less.

\`\`\`sh
${priceCommands}
\`\`\`

If a refresh fails or the list is damaged, the last good list stays in use. When a price
moves more than threefold, the higher of the two counts and you get a warning. After checking a large change yourself, accept
it with \`relayorb gateway prices update --accept\`. A model that leaves the list keeps its last known price, with a warning.
Prices not checked for two weeks get a warning too. The refresh sends nothing about you. Turn it off with
\`"price_updates": false\` in the config or \`--no-price-updates\`.

### Load balancing and fallbacks

\`\`\`json
${poolExample}
\`\`\`

Use the pool name as the model. A key allowed to use a pool can use every route in it,
including its fallbacks. Temporary failures are retried once by default,
then the next route and the fallbacks are tried. \`--cache-ttl 600\` on a key
answers repeated identical requests from memory at no cost.

The ledger in \`~/.relayorb/gateway.db\` stores usage and cost metadata, never
prompts or responses.

## RelayOrb vs LiteLLM

LiteLLM is broader and more mature. RelayOrb is smaller to run and stricter
about spending. Checked against LiteLLM 1.115 on ${comparisonDate}.

${comparisonTable}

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

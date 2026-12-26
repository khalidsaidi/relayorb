export const links = {
  github: "https://github.com/khalidsaidi/relayorb",
  releases: "https://github.com/khalidsaidi/relayorb/releases",
  license: "https://github.com/khalidsaidi/relayorb/blob/main/LICENSE",
  securityDoc: "https://github.com/khalidsaidi/relayorb/blob/main/SECURITY.md",
};

export const installCommand = "curl -fsSL https://relayorb.com/install.sh | sh";

export const npmInstallCommand = "npm install -g @khalidsaidi/relayorb";
export const quickstartCommand = "npx @khalidsaidi/relayorb gateway quickstart";
export const dockerCommand = String.raw`docker run -p 127.0.0.1:8787:8787 -v relayorb:/data \
  -e OPENAI_API_KEY -e ANTHROPIC_API_KEY ghcr.io/khalidsaidi/relayorb`;
export const gatewayUsageCommand = "relayorb gateway usage";
export const gatewayRequest = String.raw`curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $RELAYORB_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"claude-haiku-5-5","messages":[{"role":"user","content":"Say hello."}]}'`;
export const claudeCodeSetup =
  "ANTHROPIC_BASE_URL=http://127.0.0.1:8787 ANTHROPIC_AUTH_TOKEN=$RELAYORB_KEY claude";
export const codexSetup = `model_provider = "relayorb"

[model_providers.relayorb]
name = "RelayOrb"
base_url = "http://127.0.0.1:8787/v1"
env_key = "RELAYORB_KEY"
wire_api = "responses"
supports_standalone_web_search = true`;
export const keyCommands = `relayorb gateway key create alice --daily-usd 10 --monthly-usd 100
relayorb gateway key update alice --daily-usd 20
relayorb gateway key revoke alice`;
export const teamCommands = `export RELAYORB_ADMIN_KEY="$(openssl rand -hex 32)"
relayorb gateway quickstart --listen 0.0.0.0:8787 --allow-remote`;
export const priceListUrl = "https://relayorb.com/prices/v1.json";
export const priceCommands = `relayorb gateway prices --config relayorb.json
relayorb gateway prices update --config relayorb.json`;
export const routeExample = `"routes": {
  "gpt": { "provider": "openai", "model": "gpt-6-luna", "key_env": "OPENAI_API_KEY" },
  "gpt-on-azure": {
    "provider": "azure",
    "base_url": "https://YOUR-RESOURCE.openai.azure.com",
    "model": "YOUR-DEPLOYMENT",
    "price_as": "gpt-6-luna",
    "key_env": "AZURE_OPENAI_API_KEY"
  }
}`;
export const poolExample = `"pools": {
  "fast": { "routes": { "openai-luna": 3, "azure-luna": 1 }, "fallbacks": ["claude-haiku-5-5"] }
}`;

export const gatewayProviders = [
  { name: "openai, anthropic", settings: "key_env" },
  { name: "azure", settings: "key_env, base_url of the resource, the deployment name as model, and price_as to name the model it runs" },
  { name: "bedrock", settings: "region, with AWS access keys in the environment or a Bedrock API key in key_env" },
  { name: "vertex", settings: "project and optional region, with Google Application Default Credentials" },
  { name: "openai or anthropic with base_url", settings: "any compatible server, such as OpenRouter, Groq, vLLM or Ollama" },
];

export const gatewayCommands = [
  { usage: "relayorb gateway quickstart", summary: "Write a config from OPENAI_API_KEY and ANTHROPIC_API_KEY, create a first key and serve." },
  { usage: "relayorb gateway serve --config relayorb.json [--listen ADDRESS] [--allow-remote]", summary: "Serve an existing config." },
  { usage: "relayorb gateway key create|update|revoke|list", summary: "Manage keys, budgets, allowed routes and expiry while the gateway runs." },
  { usage: "relayorb gateway usage [--app NAME] [--json]", summary: "Show spend, reservations, remaining budgets and recent requests." },
  { usage: "relayorb gateway prices [--json]", summary: "Show each route’s price, where it came from and how old it is." },
  { usage: "relayorb gateway prices update [--accept]", summary: "Refresh the price list now. --accept takes the large changes that were shown before." },
  { usage: "relayorb gateway export-denial [--app NAME]", summary: "Export a budget or rate denial as JSON, without prompts." },
  { usage: "relayorb gateway reconcile <request-id> --cost-micros <amount>", summary: "Correct an estimated cost to the provider’s charge, in USD micros." },
];

/** Checked against LiteLLM's docs and source on the date shown. */
export const comparisonDate = "December 25, 2026";
export const comparison: [topic: string, relayorb: string, litellm: string][] = [
  ["Providers", "OpenAI, Anthropic, Azure OpenAI, Bedrock and Vertex, plus compatible servers", "100+"],
  ["Endpoints", "Chat, Responses, Messages, embeddings", "Those, plus images, audio, rerank, batches and more"],
  ["To run it with keys and budgets", "One binary or a 39 MB image, with a SQLite file", "Python service or image, with PostgreSQL"],
  ["More than one instance", "No, one process per ledger", "Yes, with Redis"],
  ["Budgets", "Per key: daily, monthly, lifetime", "Per key, user, team, organization and more, with custom periods"],
  ["Cost reserved before each call", "Always. Calls it can’t price are refused", "Yes, except for models without a known price. If its counters are unavailable, calls go through unless you turn on fail_closed_budget_enforcement"],
  ["Prices", "Maintained list for 7 providers, refreshed daily without a restart. Your own prices win", "Maintained list for its supported models"],
  ["Load balancing, retries, fallbacks", "Weighted, with cooldown", "More strategies, including latency and usage based"],
  ["Cache", "Exact match, in memory", "Exact and semantic, with Redis, S3 and others"],
  ["Guardrails, MCP gateway", "No", "Yes"],
  ["SSO, audit logs", "No", "Enterprise license; SSO is free for up to 5 users"],
  ["License", "Apache-2.0", "MIT, except its enterprise directory"],
];

export const cargoInstallCommand =
  "cargo install --git https://github.com/khalidsaidi/relayorb relayorb";

export const recordCommand =
  "relayorb record --name fs -- npx -y @modelcontextprotocol/server-filesystem /tmp";

export const mcpConfigExample = `{
  "mcpServers": {
    "filesystem": {
      "command": "relayorb",
      "args": ["record", "--name", "fs", "--", "npx", "-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
    }
  }
}`;

export const ciExample = `relayorb check fixtures/fs-session.json -- npx -y @modelcontextprotocol/server-filesystem ./testdata`;

export const ciWorkflowExample = `# 1. Record a session once, then save it as a fixture
relayorb export fs -o fixtures/fs-session.json

# 2. In CI: replay the recorded tool calls against the live server
#    and fail the build if any answer changed
relayorb check fixtures/fs-session.json -- npx -y @modelcontextprotocol/server-filesystem ./testdata`;

export type Command = {
  usage: string;
  summary: string;
};

export const commands: Command[] = [
  {
    usage: "relayorb record [--name NAME] -- <mcp server command...>",
    summary:
      "Wrap any stdio MCP server. Point your agent config at relayorb instead of the server; every request and response is recorded.",
  },
  {
    usage: "relayorb list",
    summary: "List recorded sessions.",
  },
  {
    usage: "relayorb show <session> [--json]",
    summary:
      "Show a session timeline: method, tool name, latency, and errors for each message.",
  },
  {
    usage: "relayorb export <session> -o session.json",
    summary: "Save a session as a JSON fixture you can commit to your repo.",
  },
  {
    usage: "relayorb replay <session-or-file>",
    summary:
      "Act as a fake MCP server that answers from the recording: no API keys, no network, same answers every time.",
  },
  {
    usage: "relayorb check <session-or-file> -- <mcp server command...>",
    summary:
      "Re-send the recorded tool calls to the live server and diff the answers. Exits non-zero on a mismatch.",
  },
  {
    usage: "relayorb diff <run-a> <run-b>",
    summary:
      "Compare two runs and show the first tool call where they diverged: a different tool, different arguments, or a different answer, plus each run's agent and server versions.",
  },
];

export type Audience = {
  who: string;
  problem: string;
  answer: string;
  command: string;
};

// Ordered by how much RelayOrb helps: MCP server authors get the most out of it.
export const audiences: Audience[] = [
  {
    who: "You build an MCP server",
    problem:
      "A refactor quietly changes a tool's output or schema, and agents that relied on it start failing. Unit tests don't catch it because they don't speak the protocol.",
    answer:
      "Record one real session with an agent, commit it, and run relayorb check in CI. Every build is compared against the recording, and the job fails if any answer changed.",
    command: "relayorb check fixtures/session.json -- node dist/server.js",
  },
  {
    who: "You build an agent or app that uses MCP tools",
    problem:
      "Your tests hit real tools: they need API keys, cost money, are slow, and return different answers each run.",
    answer:
      "Replay a recorded session instead of the real server. Your agent gets the same answers every time, offline, with no keys.",
    command: "relayorb replay fixtures/session.json",
  },
  {
    who: "A tool call went wrong and you need the raw messages",
    problem:
      "The server hung, returned something malformed, or the agent sent bad arguments, and your agent app only shows a summary.",
    answer:
      "Record the session and read the exact JSON-RPC traffic: every request, response, error, and how long each took. Compare it with a run that worked to see the first call where they went different ways.",
    command: "relayorb diff my-server~1 my-server",
  },
];

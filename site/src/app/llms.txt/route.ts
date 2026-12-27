import { docs } from "@/lib/docs";
import { guides } from "@/lib/guides";
import { modelCount } from "@/lib/prices";
import { providers } from "@/lib/providers";
import { siteUrl } from "@/lib/seo";
import { dockerCommand, installCommand, links, startCommand } from "@/lib/site";

export const dynamic = "force-static";

const pages = docs.map(({ slug, title, description }) => `- [${title}](${siteUrl}${slug ? `/docs/md/${slug}.md` : "/docs.md"}): ${description}`);
const text = `# RelayOrb

> RelayOrb is a free, open-source, self-hosted AI gateway: one address and one key for models from ${providers.length} providers, MCP tools and A2A agents. It serves Claude Code, Codex, and the OpenAI, Anthropic and Gemini APIs, translates between them, and handles fallbacks, load balancing, access, costs and logs. It gives each person, app and team a budget that can't be exceeded, counts everything that a chain of agents does toward the budget of whoever started it, and its guardrails hide personal data and secrets and block prompt attacks. It is one program with SQLite, or several sharing PostgreSQL. It also records and replays MCP tool calls.

## Start

- Any system with Node.js: \`${startCommand}\`. It finds provider keys such as OPENAI_API_KEY and ANTHROPIC_API_KEY, prints a dashboard address and a key with $20 a day, and listens on http://127.0.0.1:8787.
- macOS and Linux without Node.js: \`${installCommand}\`, then \`relayorb start\`
- Docker: \`${dockerCommand.replace(/ \\\n\s*/g, " ").replace("\n", " && ")}\`
- Claude Code through the gateway: \`relayorb claude\`. Codex: \`relayorb codex\`.
- OpenAI SDKs use base URL http://127.0.0.1:8787/v1, and Anthropic SDKs http://127.0.0.1:8787, with a RelayOrb key.
- A key with a budget: \`relayorb gateway key create NAME --daily-usd 5\`

## Docs

${pages.join("\n")}
- [All docs in one file](${siteUrl}/llms-full.txt)

## Facts

- [Prices of ${modelCount} models as JSON](${siteUrl}/prices/v2.json), compared with the providers' pages daily
- [Test results](${siteUrl}/testing), with what isn't tested
- [Source code](${links.github}), Apache-2.0
- [Releases](${links.releases})

## Guides

${guides.map(({ slug, title }) => `- [${title}](${siteUrl}/guides/${slug})`).join("\n")}

## Optional

- [Privacy](${siteUrl}/privacy)
`;

export function GET() {
  return new Response(text, { headers: { "Content-Type": "text/plain; charset=utf-8" } });
}

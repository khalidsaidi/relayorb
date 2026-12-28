import { readFileSync } from "node:fs";
import { join } from "node:path";
import { guardrailResults } from "@/lib/guardrail-results";
import { exampleRoute, providers, type Provider } from "@/lib/providers";
import { siteUrl } from "@/lib/seo";

export type Doc = { slug: string; title: string; description: string; body: string };

/** The pages of the docs, in the order of the menu. The first is /docs itself. */
const files = [
  "start",
  "clients",
  "providers",
  "budgets",
  "teams",
  "cache",
  "configuration",
  "prompts",
  "tools",
  "agents",
  "guardrails",
  "logging",
  "scale",
  "deploy",
  "troubleshooting",
  "import",
  "commands",
  "api",
  "mcp",
];

function read(file: string): Doc {
  const text = readFileSync(join(process.cwd(), "content/docs", `${file}.md`), "utf8");
  const [, head, body] = text.match(/^---\n([\s\S]*?)\n---\n([\s\S]*)$/) ?? [];
  const field = (name: string) => head.match(new RegExp(`^${name}: (.*)$`, "m"))?.[1] ?? "";
  const list = providers
    .map(provider => {
      const key = provider.local ? "none" : provider.key ? `\`${provider.key}\`` : "`key_env` of your choice";
      return `| [${provider.title}](/docs/providers/${provider.name}) | \`${provider.name}\` | ${key} |`;
    })
    .join("\n");
  return {
    slug: file === "start" ? "" : file,
    title: field("title"),
    description: field("description"),
    body: body
      .replace("{{providers}}", `| Provider | Name in a route | Key |\n|---|---|---|\n${list}`)
      .replace("{{guardrails}}", guardrailResults),
  };
}

export const docs = files.map(read);

export const docPath = (slug: string) => (slug ? `/docs/${slug}` : "/docs");

const MANUAL = ["azure", "bedrock", "cloudflare", "databricks", "nebius", "nvidia_nim", "sagemaker", "vertex", "watsonx"];
const wholeConfig = (alias: string, route: object) =>
  JSON.stringify({ admin_key_env: "RELAYORB_ADMIN_KEY", routes: { [alias]: route } }, null, 2);

export function providerSteps(provider: Provider) {
  const { route, needsKey } = exampleRoute(provider);
  const alias = provider.name === "azure" ? "luna-azure" : "my-model";
  const keys =
    provider.name === "azure"
      ? ["AZURE_OPENAI_API_KEY"]
      : provider.name === "bedrock" || provider.name === "sagemaker"
        ? ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"]
        : [provider.key];
  return {
    key: needsKey || ["azure", "sagemaker"].includes(provider.name) ? keys.map(name => `export ${name}=...`).join("\n") : null,
    config: `"routes": {\n  "${alias}": ${JSON.stringify(route, null, 2).replaceAll("\n", "\n  ")}\n}`,
    alias,
    // `relayorb start` finds one key for the others. These also need a region, project or address.
    byHand: provider.local ? null : MANUAL.includes(provider.name) ? wholeConfig(alias, route) : null,
  };
}

const plain = (body: string) =>
  body.replace(/ \{#[\w-]+\}$/gm, "").replaceAll("](/", `](${siteUrl}/`).replace(/^```(\w+) title=.*$/gm, "```$1");

export const docMarkdown = (doc: Doc) => `# ${doc.title}\n\n${doc.description}\n\n${plain(doc.body).trim()}\n`;

/** All of the docs as one text, for language models. */
export const allDocs = docs.map(docMarkdown).join("\n---\n\n");

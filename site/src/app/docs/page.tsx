import type { Metadata } from "next";
import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";
import { JsonLd } from "@/components/JsonLd";
import { guides } from "@/lib/guides";
import { breadcrumbs, siteName, siteUrl } from "@/lib/seo";
import { ComparisonTable } from "@/components/ComparisonTable";
import {
  cargoInstallCommand, claudeCodeSetup, codexSetup, commands, dockerCommand, gatewayCommands, gatewayProviders,
  gatewayRequest, gatewayUsageCommand, installCommand, keyCommands, links, npmInstallCommand, poolExample,
  priceCommands, quickstartCommand, routeExample, teamCommands,
} from "@/lib/site";

const title = "RelayOrb docs | LLM gateway and MCP recorder";
const description =
  "Run an LLM gateway for Claude Code, Codex and your apps, with keys, budgets and fallbacks. Record or replay MCP tool calls.";

export const metadata: Metadata = {
  title: { absolute: title },
  description,
  alternates: { canonical: "/docs" },
  openGraph: { url: "/docs", title, description, type: "article", images: ["/og-image.png"] },
  twitter: { card: "summary_large_image", title, description, images: ["/og-image.png"] },
};

const agentGuides = ["claude-code-mcp", "cursor-mcp", "codex-mcp", "claude-desktop-mcp", "github-mcp-server"];

const sections = [
  {
    id: "record",
    heading: "Record",
    body: "Put relayorb record -- in front of any stdio MCP server command, wherever your agent's config starts the server. RelayOrb launches the real server, forwards every byte unchanged in both directions, and saves each JSON-RPC message with its timestamp. Each time the agent starts the server, a new session is recorded.",
    code: "relayorb record --name fs -- npx -y @modelcontextprotocol/server-filesystem ~/notes",
  },
  {
    id: "inspect",
    heading: "Inspect",
    body: "relayorb list shows sessions, newest first. relayorb show <session> prints every request with its latency and outcome: ok, error (JSON-RPC error), tool error (isError: true), or no answer. Add --json for the full params and responses. Anywhere a session is expected you can use its --name (the newest session with that name), its id, or a unique id prefix.",
    code: "relayorb list\nrelayorb show fs\nrelayorb show fs --json | jq '.calls[] | {label, status, latency_ms}'",
  },
  {
    id: "replay",
    heading: "Replay",
    body: "relayorb replay <session-or-file> acts as the MCP server and answers from the recording, so agents and tests run offline with the same answers every time. Requests are matched by method and params (key order and _meta ignored), then by method and tool name, in recorded order. Anything never recorded gets a JSON-RPC error instead of a hang.",
    code: "relayorb export fs -o fixtures/fs.json\nrelayorb replay fixtures/fs.json",
  },
  {
    id: "check",
    heading: "Check (CI)",
    body: "relayorb check <session-or-file> -- <server command> starts the server, repeats the handshake, re-sends each recorded request, and diffs the answers. Exit code 0 means everything matched, 1 means an answer changed, and 2 means the server couldn't start or initialize. Use --ignore-key <name> (repeatable) for fields that change every run, and --timeout <seconds> for slow servers.",
    code: "relayorb check fixtures/fs.json --ignore-key timestamp -- npx -y @modelcontextprotocol/server-filesystem ./testdata",
  },
  {
    id: "diff",
    heading: "Diff",
    body: "relayorb diff <run-a> <run-b> compares two runs call by call and reports the first point where they diverged: a different tool or method, the same tool with different arguments, or the same call getting a different answer. The header shows each run's agent build, server version, and protocol version, taken from the recorded initialize. Use name~1 for the run before the newest one with that name. --all lists every difference, --ignore-key skips noisy fields, and --json gives machine-readable output for grouping many runs. Exit code 0 means the runs match and 1 means they diverge.",
    code: "relayorb diff notes~1 notes\nrelayorb diff run-a.json run-b.json --json | jq '.first_divergence'",
  },
];

export default function DocsPage() {
  return (
    <div className="relative min-h-screen text-slate-100">
      <JsonLd
        data={{
          "@context": "https://schema.org",
          "@type": "TechArticle",
          headline: title,
          description,
          url: `${siteUrl}/docs`,
          publisher: { "@type": "Organization", name: siteName, url: siteUrl },
        }}
      />
      <JsonLd data={breadcrumbs([{ name: "Home", path: "/" }, { name: "Docs", path: "/docs" }])} />
      <main className="mx-auto w-full max-w-3xl px-4 pt-10 pb-16 sm:px-8 sm:pt-16">
        <h1 className="text-3xl font-semibold sm:text-5xl">RelayOrb docs</h1>
        <p className="mt-4 text-lg text-slate-300">
          RelayOrb is a self-hosted gateway for model requests, with a key and a budget for each person or app.
          The same CLI can record, inspect, and replay MCP tool calls.
        </p>

        <section id="install" className="mt-10 scroll-mt-20">
          <h2 className="text-2xl font-semibold">Install</h2>
          <div className="mt-4 min-w-0">
            <CodeBlock title="npm" code={npmInstallCommand} snippetId="docs_npm_install" />
          </div>
          <div className="mt-4 min-w-0">
            <CodeBlock title="macOS / Linux" code={installCommand} snippetId="docs_install" />
          </div>
          <ul className="mt-3 list-disc space-y-1.5 pl-6 text-sm text-slate-300">
            <li>Installs to <code>~/.local/bin</code>. Set <code>RELAYORB_INSTALL_DIR</code> to change it, or <code>RELAYORB_VERSION</code> to pin a release.</li>
            <li>Use <code>npx @khalidsaidi/relayorb</code> to run without a global install.</li>
            <li>Windows: download the zip from <a className="text-cyan-200" href={links.releases}>GitHub Releases</a>.</li>
            <li className="break-words">From source: <code>{cargoInstallCommand}</code></li>
          </ul>
        </section>

        <section id="gateway" className="mt-10 scroll-mt-20">
          <h2 className="text-2xl font-semibold">LLM gateway</h2>
          <div className="mt-3 space-y-4 text-slate-300">
            <p>Set <code>OPENAI_API_KEY</code>, <code>ANTHROPIC_API_KEY</code> or both, then run one of these.</p>
            <CodeBlock title="Quickstart" code={quickstartCommand} snippetId="docs_gateway_quickstart" />
            <CodeBlock title="Docker" code={dockerCommand} snippetId="docs_gateway_docker" />
            <p>
              Quickstart writes <code>relayorb.json</code> with current models, then prints a key with a $20 daily budget and
              the dashboard address. Set <code>RELAYORB_KEY</code> to that key for the examples below. Prices come from the{" "}
              <a className="text-cyan-200" href="#prices">price list</a>.
            </p>
            <CodeBlock title="Send a request" code={gatewayRequest} snippetId="docs_gateway_request" />
            <CodeBlock title="Claude Code" code={claudeCodeSetup} snippetId="docs_gateway_claude_code" />
            <CodeBlock title="Codex: ~/.codex/config.toml" code={codexSetup} snippetId="docs_gateway_codex" />
            <p>
              The gateway serves <code>/v1/chat/completions</code>, <code>/v1/responses</code>, <code>/v1/messages</code>,{" "}
              <code>/v1/embeddings</code> and <code>/v1/models</code>. Hosted web search is priced and limited to 3 searches a
              request. Hosted tools it can&apos;t price are refused.
            </p>

            <h3 id="budgets" className="scroll-mt-20 pt-4 text-lg font-semibold text-white">Keys and budgets</h3>
            <CodeBlock title="Manage keys while the gateway runs" code={keyCommands} snippetId="docs_gateway_keys" />
            <p>
              A key can have a daily, monthly and lifetime budget, and a request must fit all of them. Days and months follow
              UTC. Before each call, the gateway reserves the most it could cost, and refuses it with status 402 if that
              doesn&apos;t fit. The reported usage then replaces the reservation. A cancelled request settles itself with a high
              estimate, which you can correct with <code>relayorb gateway reconcile</code>.
            </p>
            <CodeBlock title="See spend and remaining budgets" code={gatewayUsageCommand} snippetId="docs_gateway_usage" />

            <h3 id="team" className="scroll-mt-20 pt-4 text-lg font-semibold text-white">Share it with a team</h3>
            <CodeBlock title="Listen for other machines" code={teamCommands} snippetId="docs_gateway_team" />
            <p>
              Without <code>--allow-remote</code>, only your own machine can connect. The dashboard at <code>/admin</code> needs
              the admin key and shows spend, keys and requests. RelayOrb speaks plain HTTP, so put it behind a TLS proxy or
              on a private network.
            </p>
            <p>
              Quickstart also creates a key named <code>default</code>, with a $20 daily budget and every model, and prints
              it. Once your own keys exist, remove it with <code>relayorb gateway key revoke default</code>.
            </p>

            <h3 id="providers" className="scroll-mt-20 pt-4 text-lg font-semibold text-white">Providers</h3>
            <p>
              Add routes to <code>relayorb.json</code>. Each names a <code>provider</code> and a <code>model</code>. The{" "}
              <a className="text-cyan-200" href="/gateway.example.json" download="relayorb.json">example configuration</a> shows
              the format.
            </p>
            <dl className="divide-y divide-slate-800 text-sm">
              {gatewayProviders.map(provider => (
                <div key={provider.name} className="grid gap-1 py-2 sm:grid-cols-[14rem_1fr]">
                  <dt className="text-white"><code>{provider.name}</code></dt>
                  <dd>{provider.settings}</dd>
                </div>
              ))}
            </dl>

            <h3 id="prices" className="scroll-mt-20 pt-4 text-lg font-semibold text-white">Prices</h3>
            <CodeBlock title="Routes without prices" code={routeExample} snippetId="docs_gateway_routes" />
            <p>
              Prices and token limits come from the <Link className="text-cyan-200" href="/prices">RelayOrb price list</Link>,
              which covers text models from OpenAI, Anthropic, Azure OpenAI, Bedrock, Vertex, Groq and OpenRouter. The gateway
              refreshes it every day without a restart. A new price applies to new requests only.
            </p>
            <p>
              Anything you set on a route wins: <code>prices</code> in USD micros per million tokens (replacing all of the
              listed ones), <code>context_tokens</code> or <code>max_output_tokens</code>. Set your own for embeddings, audio,
              other servers and negotiated rates. A model with no known price is refused. On OpenRouter, Groq
              and Gemini routes with listed prices, send images as data URLs, not links. OpenRouter is told to skip
              hosts that charge more than the listed price. A lower{" "}
              <code>max_output_tokens</code> makes each request reserve less.
            </p>
            <CodeBlock title="See or refresh prices" code={priceCommands} snippetId="docs_gateway_prices" />
            <p>
              If a refresh fails or the list is damaged, the last good list stays in use. When a price moves more
              than threefold, the higher of the two counts and you get a warning. After checking a large change yourself, accept it with <code>prices update --accept</code>.
              A model that leaves the list keeps its last known price, with a warning. Prices not checked for two weeks get a warning too. The refresh downloads one public file and sends nothing about
              you. Turn it off with <code>&quot;price_updates&quot;: false</code> or <code>--no-price-updates</code>.
            </p>

            <h3 id="routing" className="scroll-mt-20 pt-4 text-lg font-semibold text-white">Load balancing and fallbacks</h3>
            <CodeBlock title="Spread requests by weight" code={poolExample} snippetId="docs_gateway_pool" />
            <p>
              Use the pool name as the model. A key allowed to use a pool can use every route in it, including its fallbacks. Temporary failures are retried once by default, then the next route and the
              fallbacks are tried. A failing route is tried last for 30 seconds. Set <code>retries</code>,{" "}
              <code>fallbacks</code> and <code>cooldown_seconds</code> on a route to change this.
            </p>
            <p>
              To answer repeated identical requests from memory at no cost, create a key with <code>--cache-ttl 600</code>.
              The cache is off by default.
            </p>

            <h3 id="litellm" className="scroll-mt-20 pt-4 text-lg font-semibold text-white">RelayOrb vs LiteLLM</h3>
            <ComparisonTable />

            <h3 id="denials" className="scroll-mt-20 pt-4 text-lg font-semibold text-white">Blocked requests</h3>
            <p>
              To diagnose a blocked request, export its denial receipt with <code>relayorb gateway export-denial</code>.
              Connect your Streamable HTTP MCP client to <code className="break-all">https://mcp.relayorb.com</code> and share the receipt.
              The companion can check whether a different budget or rate limit would have admitted that request.
              See the <a className="text-cyan-200" href="https://github.com/khalidsaidi/relayorb#replay-a-blocked-request">export command</a> and <a className="text-cyan-200" href="https://mcp.relayorb.com/review-0.4.3.mp4">watch the replay</a>.
            </p>
          </div>
        </section>

        <section id="mcp" className="mt-10 scroll-mt-20">
          <h2 className="text-2xl font-semibold">Set up MCP recording</h2>
          <ul className="mt-3 list-disc space-y-1.5 pl-6 text-slate-300">
            {guides
              .filter(g => agentGuides.includes(g.slug))
              .map(g => (
                <li key={g.slug}><Link className="text-cyan-200 hover:text-cyan-100" href={`/guides/${g.slug}`}>{g.h1}</Link></li>
              ))}
          </ul>
        </section>

        {sections.map(section => (
          <section key={section.id} id={section.id} className="mt-10 scroll-mt-20">
            <h2 className="text-2xl font-semibold">{section.heading}</h2>
            <p className="mt-3 text-slate-300">{section.body}</p>
            <div className="mt-4 min-w-0">
              <CodeBlock title={section.heading} code={section.code} snippetId={`docs_${section.id}`} />
            </div>
          </section>
        ))}

        <section id="reference" className="mt-10 scroll-mt-20">
          <h2 className="text-2xl font-semibold">Command reference</h2>
          <ul className="mt-4 divide-y divide-slate-800 rounded-2xl border border-slate-700/70 bg-slate-950/70">
            {[...gatewayCommands, ...commands].map(command => (
              <li key={command.usage} className="p-4">
                <code className="text-sm break-words text-cyan-100">{command.usage}</code>
                <p className="mt-1 text-sm text-slate-300">{command.summary}</p>
              </li>
            ))}
            <li className="p-4">
              <code className="text-sm text-cyan-100">relayorb delete &lt;session&gt;</code>
              <p className="mt-1 text-sm text-slate-300">Delete a recorded session.</p>
            </li>
          </ul>
        </section>

        <section id="storage" className="mt-10 scroll-mt-20">
          <h2 className="text-2xl font-semibold">Storage and privacy</h2>
          <p className="mt-3 text-slate-300">
            The gateway sends each admitted request to its selected provider and keeps accounting metadata
            in <code>~/.relayorb/gateway.db</code>. MCP recordings are stored in <code>~/.relayorb/recordings.db</code>.
            Override either path with <code>--db &lt;path&gt;</code> or <code>RELAYORB_DB</code>.
            Recordings contain everything the tools received and returned,
            including file contents and secrets passed as arguments, so review exported session
            files before sharing or committing them. The gateway also downloads the{" "}
            <a className="text-cyan-200" href="#prices">price list</a> once a day, unless you turn that off.
          </p>
          <p className="mt-3 text-slate-300">
            RelayOrb supports the stdio transport used by local MCP servers. Streamable HTTP servers
            aren&apos;t supported yet. See the{" "}
            <Link className="text-cyan-200" href="/testing">
              test results
            </Link>{" "}
            for which servers, agents, and platforms have been verified.
          </p>
        </section>
      </main>
    </div>
  );
}

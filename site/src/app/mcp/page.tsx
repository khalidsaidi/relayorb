import {
  ArrowRight,
  Bug,
  Database,
  FlaskConical,
  ShieldCheck,
} from "lucide-react";
import type { Metadata } from "next";
import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";
import { JsonLd } from "@/components/JsonLd";
import { TrackedLink } from "@/components/TrackedLink";
import {
  ciWorkflowExample,
  commands,
  cargoInstallCommand,
  installCommand,
  links,
  mcpConfigExample,
  audiences,
} from "@/lib/site";
import { guides } from "@/lib/guides";
import { faqPage } from "@/lib/seo";

export const metadata: Metadata = {
  title: "Record and replay MCP tool calls",
  description: "Record, inspect, replay, and compare real MCP tool calls.",
  alternates: { canonical: "/mcp" },
  openGraph: {
    url: "/mcp",
    title: "Record and replay MCP tool calls | RelayOrb",
    description: "Record, inspect, replay, and compare real MCP tool calls.",
    images: ["/og-image.png"],
  },
  twitter: {
    card: "summary_large_image",
    title: "Record and replay MCP tool calls | RelayOrb",
    description: "Record, inspect, replay, and compare real MCP tool calls.",
    images: ["/og-image.png"],
  },
};

const homeFaq = [
  {
    q: "What does RelayOrb’s MCP recorder do?",
    a: "It records the messages between an agent (Claude Code, Cursor, Codex, Claude Desktop) and an MCP server. You can check new server builds against the recording, replay it so agent tests run offline, or read the raw messages.",
  },
  {
    q: "Do I need RelayOrb just to see what my agent did?",
    a: "Usually not. Claude Code, Cursor, and other agent apps already show tool calls. RelayOrb is for when you need the raw protocol messages, a repeatable test, or an offline replay.",
  },
  {
    q: "How do I see the raw MCP messages my agent sent?",
    a: "Wrap the MCP server command with relayorb record -- in your agent's config, use the agent, then run relayorb show <name>. You get every tool call with its arguments, result, latency, and errors.",
  },
  {
    q: "How do I test an MCP server?",
    a: "Record a real session, export it as a JSON fixture, and run relayorb check <fixture> -- <server command> in CI. It re-sends the recorded calls and fails if any answer changed.",
  },
  {
    q: "Which MCP clients does RelayOrb work with?",
    a: "Any client that starts MCP servers over stdio, including Claude Code, Claude Desktop, Cursor, OpenAI Codex, and VS Code.",
  },
  {
    q: "Where are MCP recordings stored?",
    a: "Recordings stay in a local SQLite file at ~/.relayorb/recordings.db. The MCP server you launch can still make its own network requests.",
  },
  {
    q: "Is RelayOrb free?",
    a: "Yes. It is open source under the Apache-2.0 license, with prebuilt binaries for macOS, Linux, and Windows.",
  },
];

const audienceIcons = [ShieldCheck, FlaskConical, Bug];

function FlowArrow({ label }: { label: string }) {
  return (
    <div className="flex flex-col items-center justify-center gap-1 py-1 text-faint lg:pt-10 lg:pb-0">
      <ArrowRight className="h-5 w-5 rotate-90 text-brand lg:rotate-0" aria-hidden />
      <span className="text-xs">{label}</span>
    </div>
  );
}

function FlowDiagram() {
  return (
    <figure className="rounded-lg border border-line bg-panel p-4 sm:p-6">
      <figcaption className="sr-only">
        An AI agent talks to relayorb over stdio, relayorb forwards each message
        to the MCP server, and every request and response is recorded to a local
        SQLite file.
      </figcaption>
      <div className="grid grid-cols-1 items-start gap-2 lg:grid-cols-[1fr_auto_1fr_auto_1fr] lg:gap-4">
        <div className="rounded-lg border border-line bg-panel p-4">
          <p className="text-xs text-faint">Agent</p>
          <p className="mt-1 font-medium text-ink">Your MCP client</p>
          <p className="mt-1 text-sm text-faint">
            Claude Desktop, Claude Code, Cursor, or any MCP client
          </p>
        </div>

        <FlowArrow label="stdio" />

        <div className="flex flex-col items-stretch">
          <div className="rounded-xl border border-edge bg-tint p-4">
            <p className="text-xs text-brand">Recorder</p>
            <p className="mt-1 font-mono font-medium text-brand">relayorb record</p>
            <p className="mt-1 text-sm text-soft">
              Relays every JSON-RPC message unchanged and keeps a copy
            </p>
          </div>
          <div className="mx-auto h-6 w-px bg-gradient-to-b from-aqua to-indigo-300/60" aria-hidden />
          <div className="flex items-start gap-3 rounded-xl border border-edge bg-tint p-4">
            <Database className="mt-0.5 h-5 w-5 shrink-0 text-ink" aria-hidden />
            <div className="min-w-0">
              <p className="font-medium text-ink">Local SQLite file</p>
              <p className="mt-1 text-sm break-words text-soft">
                <code>~/.relayorb/recordings.db</code>
              </p>
            </div>
          </div>
        </div>

        <FlowArrow label="stdio" />

        <div className="rounded-lg border border-line bg-panel p-4">
          <p className="text-xs text-faint">Tools</p>
          <p className="mt-1 font-medium text-ink">MCP server</p>
          <p className="mt-1 text-sm text-faint">
            Any MCP server that runs over stdio, unmodified
          </p>
        </div>
      </div>
    </figure>
  );
}

export default function HomePage() {
  return (
    <div className="relative min-h-screen text-ink">
      <JsonLd data={faqPage(homeFaq)} />
      <main className="mx-auto w-full max-w-6xl px-4 pb-16 sm:px-8">
        <section className="pt-16 pb-10 sm:pt-24" data-analytics-section="home_hero">
          <div>
            <h1 className="max-w-3xl text-4xl leading-tight font-semibold text-balance text-ink sm:text-5xl">
              Turn real agent sessions into tests for MCP servers
            </h1>
            <p className="mt-6 max-w-3xl text-base text-soft sm:text-lg">
              RelayOrb records the messages between an AI agent (Claude Code,
              Cursor, Codex, Claude Desktop) and an MCP server. Save a
              recording, and RelayOrb can check every new build of the server
              against it, or replay it so agent tests run without the real
              server.
            </p>

            <div className="mt-8 max-w-3xl min-w-0">
              <CodeBlock title="Install" code={installCommand} snippetId="copy_install" />
              <ul className="mt-3 space-y-1.5 text-sm text-faint">
                <li>
                  macOS and Linux: the script above downloads the prebuilt
                  binary to <code className="text-ink">~/.local/bin</code>.
                </li>
                <li className="break-words">
                  npm (any OS):{" "}
                  <code className="text-ink">npm install -g @khalidsaidi/relayorb</code>, or
                  run it without installing via{" "}
                  <code className="text-ink">npx @khalidsaidi/relayorb</code>.
                </li>
                <li>
                  Windows: download the zip from{" "}
                  <TrackedLink
                    href={links.releases}
                    variant="link"
                    className="underline underline-offset-4"
                    eventName="outbound_click"
                    eventParams={{ destination: "github.com/khalidsaidi/relayorb/releases", location: "hero" }}
                  >
                    GitHub Releases
                  </TrackedLink>
                  .
                </li>
                <li className="break-words">
                  From source:{" "}
                  <code className="text-ink">{cargoInstallCommand}</code>
                </li>
              </ul>
            </div>

            <div className="mt-6 flex flex-wrap gap-3">
              <TrackedLink
                href={links.github}
                variant="primary"
                eventName="cta_click"
                eventParams={{ cta: "view_github", location: "hero" }}
              >
                View on GitHub
              </TrackedLink>
              <TrackedLink
                href="#quickstart"
                variant="ghost"
                eventName="cta_click"
                eventParams={{ cta: "quickstart", location: "hero" }}
              >
                Quickstart
              </TrackedLink>
            </div>
            <p className="mt-4 text-sm text-faint">
              <Link className="text-brand underline underline-offset-4" href="/docs/mcp">Read the docs</Link>. Tested on Linux, macOS, and Windows against 7 real MCP servers and 10 stress tests.{" "}
              <TrackedLink
                href="/testing"
                variant="link"
                className="underline underline-offset-4"
                eventName="cta_click"
                eventParams={{ cta: "test_results", location: "hero" }}
              >
                See the results
              </TrackedLink>
            </p>
          </div>
        </section>

        <section id="who" className="scroll-mt-20 py-8" data-analytics-section="home_audiences">
          <div>
            <h2 className="text-2xl font-semibold sm:text-3xl">Who it&apos;s for</h2>
          </div>
          <div className="mt-6 grid gap-4 lg:grid-cols-3">
            {audiences.map(({ who, problem, answer, command }, index) => {
              const Icon = audienceIcons[index] ?? Bug;
              return (
                <div key={who}>
                  <article className="flex h-full flex-col rounded-lg border border-line bg-panel p-5">
                    <Icon className="mb-3 h-5 w-5 text-brand" aria-hidden />
                    <h3 className="text-lg font-medium">{who}</h3>
                    <p className="mt-3 text-sm text-faint">
                      <span className="font-medium text-soft">The problem: </span>
                      {problem}
                    </p>
                    <p className="mt-3 text-sm text-soft">
                      <span className="font-medium text-brand">RelayOrb: </span>
                      {answer}
                    </p>
                    <code className="mt-4 block rounded-lg bg-panel px-3 py-2 text-xs break-words text-brand">
                      {command}
                    </code>
                  </article>
                </div>
              );
            })}
          </div>
          <div>
            <div className="mt-6 rounded-lg border border-line bg-panel p-5 text-sm text-soft">
              <p className="font-medium text-ink">When you don&apos;t need it</p>
              <ul className="mt-2 list-disc space-y-1.5 pl-5">
                <li>
                  You just want to see what your agent did once. Claude Code, Cursor,
                  and other agent apps already show tool calls and results.
                </li>
                <li>
                  Your MCP server is remote (HTTP). RelayOrb works with local servers
                  that run over stdio, which is how most MCP servers run today.
                </li>
              </ul>
            </div>
          </div>
        </section>

        <section className="py-8" data-analytics-section="home_how">
          <div>
            <h2 className="text-2xl font-semibold sm:text-3xl">How it works</h2>
            <ol className="mt-4 max-w-3xl list-decimal space-y-1.5 pl-6 text-soft">
              <li><span className="text-ink">Record:</span> put <code className="text-brand">relayorb record --</code> in front of the server command in your agent&apos;s config, and use the agent normally.</li>
              <li><span className="text-ink">Save:</span> <code className="text-brand">relayorb export</code> writes the session to a JSON file you can commit.</li>
              <li><span className="text-ink">Use it:</span> <code className="text-brand">relayorb check</code> tests a server build against it, <code className="text-brand">relayorb replay</code> stands in for the server, and <code className="text-brand">relayorb show</code> lets you read it.</li>
            </ol>
            <p className="mt-4 max-w-3xl text-soft">
              Point your agent config at <code className="text-brand">relayorb</code>{" "}
              instead of the MCP server. RelayOrb starts the real server, relays
              traffic both ways, and records each request and response with
              its timing.
            </p>
          </div>
          <div className="mt-6">
            <div>
              <FlowDiagram />
            </div>
          </div>
        </section>



        <section id="quickstart" className="scroll-mt-20 py-8" data-analytics-section="home_quickstart">
          <div>
            <h2 className="text-2xl font-semibold sm:text-3xl">Record your agent</h2>
            <p className="mt-3 max-w-3xl text-soft">
              Wrap any stdio MCP server by putting{" "}
              <code className="text-brand">relayorb record --</code> in front of
              its command. This works in Claude Desktop, Claude Code, Cursor, and
              any other MCP client config.
            </p>
          </div>
          <div className="mt-5 min-w-0">
            <div>
              <CodeBlock
                title="MCP client config (e.g. claude_desktop_config.json)"
                code={mcpConfigExample}
                snippetId="copy_mcp_config"
              />
            </div>
          </div>
          <div>
            <p className="mt-3 text-sm text-faint">
              Then use the agent as usual and run{" "}
              <code className="text-ink">relayorb list</code> and{" "}
              <code className="text-ink">relayorb show fs</code> to see what
              happened.
            </p>
          </div>
        </section>

        <section id="commands" className="scroll-mt-20 py-8" data-analytics-section="home_commands">
          <div>
            <h2 className="text-2xl font-semibold sm:text-3xl">Commands</h2>
          </div>
          <div className="mt-6 overflow-hidden rounded-lg border border-line bg-panel">
            <ul className="divide-y divide-line">
              {commands.map(command => (
                <li key={command.usage} className="grid gap-2 p-4 sm:p-5 lg:grid-cols-[minmax(0,26rem)_1fr] lg:gap-6">
                  <code className="min-w-0 text-sm break-words text-brand">
                    {command.usage}
                  </code>
                  <p className="text-sm text-soft">{command.summary}</p>
                </li>
              ))}
            </ul>
          </div>
          <div>
            <p className="mt-3 text-sm text-faint">
              Recordings live in <code className="text-ink">~/.relayorb/recordings.db</code>.
              Set <code className="text-ink">RELAYORB_DB</code> to use a different file.
            </p>
          </div>
        </section>

        <section id="ci" className="scroll-mt-20 py-8" data-analytics-section="home_ci">
          <div>
            <h2 className="text-2xl font-semibold sm:text-3xl">Regression-test MCP servers in CI</h2>
            <p className="mt-3 max-w-3xl text-soft">
              Export a known-good session as a fixture and commit it. In CI,{" "}
              <code className="text-brand">relayorb check</code> re-sends the
              recorded tool calls to the live server, diffs the answers, and
              exits non-zero on a mismatch.
            </p>
          </div>
          <div className="mt-5 min-w-0">
            <div>
              <CodeBlock title="CI step" code={ciWorkflowExample} snippetId="copy_ci_example" />
            </div>
          </div>
          <div>
            <p className="mt-3 max-w-3xl text-sm text-faint">
              Need the opposite? <code className="text-ink">relayorb replay fixtures/fs-session.json</code>{" "}
              stands in for the real server so agent tests run offline with the
              same answers every time.
            </p>
          </div>
        </section>
        <section id="guides" className="scroll-mt-20 py-8" data-analytics-section="home_guides">
          <div>
            <h2 className="text-2xl font-semibold sm:text-3xl">Guides</h2>
            <p className="mt-3 max-w-3xl text-soft">
              Set up MCP servers in your agent and see exactly what they do.
            </p>
          </div>
          <ul className="mt-6 grid gap-3 sm:grid-cols-2">
            {guides.filter(guide => guide.topic !== "gateway").map(guide => (
              <li key={guide.slug}>
                <Link
                  href={`/guides/${guide.slug}`}
                  className="block h-full rounded-lg border border-line bg-panel p-4 transition hover:border-edge"
                >
                  <span className="font-medium text-ink">{guide.h1}</span>
                </Link>
              </li>
            ))}
          </ul>
        </section>

        <section id="faq" className="scroll-mt-20 py-8" data-analytics-section="home_faq">
          <div>
            <h2 className="text-2xl font-semibold sm:text-3xl">FAQ</h2>
          </div>
          <dl className="mt-6 grid gap-5 sm:grid-cols-2">
            {homeFaq.map(({ q, a }) => (
              <div key={q} className="rounded-lg border border-line bg-panel p-5">
                <dt className="font-medium text-ink">{q}</dt>
                <dd className="mt-2 text-sm text-soft">{a}</dd>
              </div>
            ))}
          </dl>
        </section>
      </main>
    </div>
  );
}

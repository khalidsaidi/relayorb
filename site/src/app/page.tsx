import { ArrowDown, ArrowRight } from "lucide-react";
import type { Metadata } from "next";
import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";
import { ComparisonTable } from "@/components/ComparisonTable";
import { claudeCodeSetup, dockerCommand, keyCommands, quickstartCommand } from "@/lib/site";
import { GatewayComparison } from "./gateway-comparison";

export const metadata: Metadata = {
  alternates: { canonical: "/" },
};

export default function HomePage() {
  return (
    <main className="mx-auto w-full max-w-5xl px-4 pb-20 pt-14 sm:px-8 sm:pt-20">
      <section>
        <div className="max-w-3xl">
          <h1 className="text-balance text-4xl font-semibold tracking-tight text-white sm:text-6xl">
            One LLM gateway, with budgets that hold
          </h1>
          <p className="mt-5 max-w-xl text-lg leading-relaxed text-slate-300">
            Give each person and app a key, allowed models and a spending limit. Works with Claude Code, Codex and any OpenAI or Anthropic SDK. One binary, no database server. Free and open source.
          </p>
          <a href="#setup" className="mt-7 inline-flex items-center gap-2 rounded-md bg-cyan-200 px-4 py-2.5 font-semibold !text-slate-950">
            Start in one command <ArrowDown className="h-4 w-4" aria-hidden />
          </a>
        </div>
      </section>

      <GatewayComparison />

      <section id="setup" className="mt-16 scroll-mt-24 border-t border-slate-800 pt-7" aria-labelledby="setup-title">
        <h2 id="setup-title" className="text-2xl font-semibold text-white">Start the gateway</h2>
        <div className="mt-5 grid gap-4">
          <p className="text-slate-300">
            Set <code>OPENAI_API_KEY</code>, <code>ANTHROPIC_API_KEY</code> or both, then run:
          </p>
          <CodeBlock title="Quickstart" code={quickstartCommand} snippetId="gateway_quickstart" />
          <CodeBlock title="Or with Docker" code={dockerCommand} snippetId="gateway_docker" />
          <p className="text-slate-300">
            It prints a key with a $20 daily budget and the address of the dashboard. Point Claude Code at it:
          </p>
          <CodeBlock title="Claude Code" code={claudeCodeSetup} snippetId="gateway_claude_code" />
          <CodeBlock title="Give teammates their own keys" code={keyCommands} snippetId="gateway_keys" />
          <p className="text-sm leading-relaxed text-slate-300">
            Each call reserves its highest possible cost before it is sent, then settles at the usage the provider reports.
            Your providers bill you directly. <Link className="text-cyan-200" href="/prices">Model prices</Link> come from their
            own pages and refresh every day, or you can set your own.
          </p>
          <div className="flex flex-wrap gap-5 text-sm text-cyan-200">
            <a className="inline-flex items-center gap-1" href="/docs#gateway">
              Codex, teams, Azure, Bedrock and Vertex <ArrowRight className="h-4 w-4" aria-hidden />
            </a>
            <Link href="/mcp" className="inline-flex items-center gap-1">
              MCP recording and replay <ArrowRight className="h-4 w-4" aria-hidden />
            </Link>
          </div>
        </div>
      </section>

      <section id="litellm" className="mt-16 scroll-mt-24 border-t border-slate-800 pt-7" aria-labelledby="litellm-title">
        <h2 id="litellm-title" className="text-2xl font-semibold text-white">RelayOrb vs LiteLLM</h2>
        <ComparisonTable />
      </section>
    </main>
  );
}

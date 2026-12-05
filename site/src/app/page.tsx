import { ArrowDown, ArrowRight, CircuitBoard } from "lucide-react";
import type { Metadata } from "next";
import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";

export const metadata: Metadata = {
  alternates: { canonical: "/" },
};

const request = String.raw`curl -sS http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $RELAYORB_APP_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"openai","messages":[{"role":"user","content":"Say hello in one sentence."}],"max_completion_tokens":64}'`;

const flow = [
  ["Identify the app", "Check its RelayOrb key, allowed routes, and request rate."],
  ["Resolve the model", "The Object Request Broker resolves the requested model or alias and applies the app’s limits."],
  ["Reserve the cost", "Set funds aside before forwarding, including requests already in flight."],
  ["Relay the response", "The relay calls the selected model with your provider key and streams its reply."],
  ["Settle the request", "Use reported tokens to update spend. Keep a hold when usage is missing."],
];

export default function HomePage() {
  return (
    <main className="mx-auto w-full max-w-5xl px-4 pb-20 pt-14 sm:px-8 sm:pt-20">
      <section className="grid items-center gap-8 lg:grid-cols-[1.25fr_1fr]">
        <div>
          <h1 className="text-balance text-4xl font-semibold tracking-tight text-white sm:text-6xl">
            One local gateway for OpenAI and Claude
          </h1>
          <p className="mt-5 max-w-xl text-lg leading-relaxed text-slate-300">
            Route model requests from your apps, set a spending budget for each one, and see what every call used. Free and open source.
          </p>
          <a href="#setup" className="mt-7 inline-flex items-center gap-2 rounded-md bg-cyan-200 px-4 py-2.5 font-semibold text-slate-950">
            Install RelayOrb <ArrowDown className="h-4 w-4" aria-hidden />
          </a>
        </div>
        <div className="grid gap-4 rounded-xl border border-slate-700/80 bg-slate-950/80 p-6 text-sm text-slate-200">
          <span className="font-medium">Your apps</span>
          <ArrowDown aria-hidden className="h-4 w-4 text-cyan-200" />
          <div className="flex items-center gap-3 border-l-2 border-cyan-200 bg-slate-800/80 p-4">
            <CircuitBoard aria-hidden className="h-5 w-5 text-cyan-200" />
            <span className="font-semibold">RelayOrb</span>
            <span className="ml-auto text-xs text-slate-300">127.0.0.1:8787</span>
          </div>
          <div className="grid grid-cols-2 gap-3 font-mono">
            <span className="border-t border-cyan-200/50 pt-3">openai → OpenAI</span>
            <span className="border-t border-cyan-200/50 pt-3">claude → Anthropic</span>
          </div>
        </div>
      </section>

      <section className="mt-16 border-t border-slate-800 pt-7" aria-labelledby="flow">
        <h2 id="flow" className="text-2xl font-semibold text-white">How a request moves</h2>
        <ol className="mt-6 grid gap-5 sm:grid-cols-2 lg:grid-cols-5">
          {flow.map(([heading, description]) => (
            <li key={heading} className="border-l border-cyan-200/55 pl-3">
              <h3 className="font-semibold text-cyan-100">{heading}</h3>
              <p className="mt-1 text-sm leading-relaxed text-slate-300">{description}</p>
            </li>
          ))}
        </ol>
      </section>

      <section id="setup" className="mt-16 scroll-mt-24 border-t border-slate-800 pt-7" aria-labelledby="setup-title">
        <h2 id="setup-title" className="text-2xl font-semibold text-white">Connect an app</h2>
        <div className="mt-5 grid gap-4">
          <CodeBlock title="Install" code="npm install -g @khalidsaidi/relayorb" snippetId="gateway_install" />
          <p className="text-slate-300">
            Save the <a className="text-cyan-200 underline underline-offset-4" href="/gateway.example.json" download="relayorb.json">example configuration</a> as <code>relayorb.json</code>.
            Set <code>OPENAI_API_KEY</code>, <code>ANTHROPIC_API_KEY</code>, and a key you generate for <code>RELAYORB_APP_KEY</code> in your shell.
            Check the model limits and prices for your provider accounts.
          </p>
          <CodeBlock title="Start the gateway" code="relayorb gateway serve --config relayorb.json" snippetId="gateway_start" />
          <CodeBlock title="Send a request" code={request} snippetId="gateway_request" />
          <p className="text-slate-300">Use <code>claude</code> as the model to route to Anthropic. Add <code>&quot;stream&quot;: true</code> and use <code>curl -N</code> to see the reply arrive.</p>
          <CodeBlock title="Inspect spend and reservations" code="relayorb gateway usage --config relayorb.json" snippetId="gateway_usage" />
          <p className="text-sm leading-relaxed text-slate-300">
            Your providers bill you directly. RelayOrb estimates costs from the rates you configure and stores usage locally.
            The example uses a $5 total budget for one app. Before forwarding, the gateway reserves against the model&apos;s context limit and the request&apos;s output cap.
          </p>
          <div className="flex flex-wrap gap-5 text-sm text-cyan-200">
            <a className="inline-flex items-center gap-1" href="https://github.com/khalidsaidi/relayorb#gateway">
              Gateway reference <ArrowRight className="h-4 w-4" aria-hidden />
            </a>
            <Link href="/mcp" className="inline-flex items-center gap-1">
              MCP recording and replay <ArrowRight className="h-4 w-4" aria-hidden />
            </Link>
          </div>
        </div>
      </section>
    </main>
  );
}

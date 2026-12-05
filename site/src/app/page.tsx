import { ArrowDown, ArrowRight } from "lucide-react";
import type { Metadata } from "next";
import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";
import { gatewayRequest, gatewayStartCommand, gatewayUsageCommand, npmInstallCommand } from "@/lib/site";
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
            One local gateway for OpenAI and Claude
          </h1>
          <p className="mt-5 max-w-xl text-lg leading-relaxed text-slate-300">
            Route model requests from your apps, set a spending budget for each one, and see what every call used. Free and open source.
          </p>
          <a href="#setup" className="mt-7 inline-flex items-center gap-2 rounded-md bg-cyan-200 px-4 py-2.5 font-semibold text-slate-950">
            Install RelayOrb <ArrowDown className="h-4 w-4" aria-hidden />
          </a>
        </div>
      </section>

      <GatewayComparison />

      <section id="setup" className="mt-16 scroll-mt-24 border-t border-slate-800 pt-7" aria-labelledby="setup-title">
        <h2 id="setup-title" className="text-2xl font-semibold text-white">Connect an app</h2>
        <div className="mt-5 grid gap-4">
          <CodeBlock title="Install" code={npmInstallCommand} snippetId="gateway_install" />
          <p className="text-slate-300">
            Save the <a className="text-cyan-200 underline underline-offset-4" href="/gateway.example.json" download="relayorb.json">example configuration</a> as <code>relayorb.json</code>.
            Set <code>OPENAI_API_KEY</code>, <code>ANTHROPIC_API_KEY</code>, and a key you generate for <code>RELAYORB_APP_KEY</code> in your shell.
            Check the model limits and prices for your provider accounts.
          </p>
          <CodeBlock title="Start the gateway" code={gatewayStartCommand} snippetId="gateway_start" />
          <CodeBlock title="Send a request" code={gatewayRequest} snippetId="gateway_request" />
          <p className="text-slate-300">Use <code>claude</code> as the model to route to Anthropic. Add <code>&quot;stream&quot;: true</code> and use <code>curl -N</code> to see the reply arrive.</p>
          <CodeBlock title="Inspect spend and reservations" code={gatewayUsageCommand} snippetId="gateway_usage" />
          <p className="text-sm leading-relaxed text-slate-300">
            Your providers bill you directly. RelayOrb estimates costs from the rates you configure and stores usage locally.
            The example uses a $5 total budget for one app. Before forwarding, the gateway reserves against the model&apos;s context limit and the request&apos;s output cap.
          </p>
          <div className="flex flex-wrap gap-5 text-sm text-cyan-200">
            <a className="inline-flex items-center gap-1" href="/docs#gateway">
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

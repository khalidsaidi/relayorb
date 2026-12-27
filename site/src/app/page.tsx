import type { Metadata } from "next";
import Image from "next/image";
import Link from "next/link";
import type { ReactNode } from "react";
import { CodeBlock } from "@/components/CodeBlock";
import { JsonLd } from "@/components/JsonLd";
import { Measures } from "@/components/Measures";
import { TrackedLink } from "@/components/TrackedLink";
import dashboard from "@/images/dashboard-dark.webp";
import dashboardPhone from "@/images/dashboard-phone.webp";
import keys from "@/images/keys-light.webp";
import { modelCount } from "@/lib/prices";
import { providers } from "@/lib/providers";
import { softwareApplication, website } from "@/lib/seo";
import { links, tryCommands } from "@/lib/site";
import { measured } from "@/lib/measured";
import { LlmGateway } from "./gateway-comparison";

export const metadata: Metadata = {
  alternates: { canonical: "/" },
};

const toolCommands = `claude mcp add --transport http tools http://127.0.0.1:8787/mcp \\
  --header "Authorization: Bearer $RELAYORB_KEY"`;

/** What the guardrails do with a prompt, as `relayorb gateway guardrail try` prints it. */
const guarded: [who: string, text: string][] = [
  ["Your app sends", "Refund ana@example.com to card 4111 1111 1111 1111."],
  ["The model gets", "Refund [EMAIL_KVVW] to card [CARD_NFSK]."],
  ["The model answers", "I'll refund the card and write to [EMAIL_KVVW]."],
  ["Your app gets", "I'll refund the card and write to ana@example.com."],
];

/** Sets the stand-ins and what they stand for apart from the rest of a text. */
function Marked({ text }: { text: string }) {
  return text.split(/(\[[A-Z_]+\]|ana@example\.com|4111 1111 1111 1111)/).map((part, i) =>
    i % 2 ? <mark key={i} className="rounded bg-cyan-400/15 px-1 text-cyan-100">{part}</mark> : part,
  );
}

const tools: [title: string, text: string, href: string][] = [
  ["Access for each key, user and team", "A whole server, or only some of its tools.", "/docs/tools#add"],
  ["Sign-in for each person", "People use their own accounts, through OAuth or a token that RelayOrb encrypts.", "/docs/tools#own"],
  ["REST APIs become tools", "Any API with an OpenAPI file works like an MCP server.", "/docs/tools#openapi"],
  ["Any model can use them", "RelayOrb runs the tools itself for clients without MCP.", "/docs/tools#models"],
];

/** A chain as the dashboard shows it. */
const chain: [depth: number, name: string, kind: string, cost: string, total: string][] = [
  [0, "research", "agent", "$0.02", "$0.071"],
  [1, "claude-haiku-5-5", "model", "$0.011", ""],
  [1, "writer", "agent", "$0.01", "$0.04"],
  [2, "gpt-6-luna", "model", "$0.03", ""],
];

const link = "text-cyan-200 underline underline-offset-4";

function Section({ id, title, children }: { id: string; title: string; children: ReactNode }) {
  return (
    <section id={id} className="mt-20 scroll-mt-24 sm:mt-28" aria-labelledby={`${id}-title`}>
      <h2 id={`${id}-title`} className="max-w-2xl text-2xl font-semibold tracking-tight text-balance text-white sm:text-4xl">
        {title}
      </h2>
      {children}
    </section>
  );
}

const team: [title: string, text: string, href: string][] = [
  ["Users, teams and roles", "Budgets at each level. A request has to fit all of them.", "/docs/teams"],
  ["Single sign-on and audit log", "Any OpenID Connect provider. Free for any number of people.", "/docs/teams#sso"],
  ["Several gateways", "Share one PostgreSQL database and the same exact budgets. No Redis.", "/docs/scale"],
  ["Fallbacks and load balancing", "When a provider fails, the next one answers.", "/docs/configuration#routing"],
  ["Logging and alerts", "OpenTelemetry, Prometheus, Langfuse and webhooks. Datadog and Slack in beta. Prompts only if you turn them on.", "/docs/logging"],
  ["More than chat", "Images, speech, transcription, reranking, embeddings and batches, under the same budgets.", "/docs/clients"],
];

export default function HomePage() {
  return (
    <main className="mx-auto w-full max-w-6xl px-4 pt-12 pb-20 sm:px-8 sm:pt-20">
      <JsonLd data={softwareApplication} />
      <JsonLd data={website} />
      <section>
        <h1 className="max-w-4xl text-4xl leading-[1.08] font-semibold tracking-tight text-balance text-white sm:text-6xl">
          One gateway for your AI models, tools and agents, with budgets that hold
        </h1>
        <p className="mt-6 max-w-2xl text-lg leading-relaxed text-slate-300">
          Give each person, app and team a key with a spending limit. It works with Claude Code, Codex and the OpenAI and
          Anthropic SDKs, on models from {providers.length} providers. Free, open source, and one file to run.
        </p>
        <div className="mt-8 max-w-2xl">
          <CodeBlock title="Try it" code={tryCommands} snippetId="gateway_install" />
        </div>
        <p className="mt-4 flex flex-wrap gap-x-6 gap-y-2 text-sm">
          <Link className={link} href="/docs">Get started</Link>
          <Link className={link} href="/docs/clients">Connect your tools</Link>
          <TrackedLink href={links.github} eventName="cta_click" eventParams={{ cta: "hero_github", location: "hero" }} className="!text-cyan-200 underline underline-offset-4">
            Source code
          </TrackedLink>
        </p>
        <figure className="relative mt-12 sm:mt-16 sm:pr-16 sm:pb-10">
          <Image
            src={dashboard}
            alt="The RelayOrb dashboard with this month's spending by model, what is left of the budget, and the busiest keys"
            priority
            sizes="(min-width: 1152px) 1024px, 100vw"
            className="hidden h-auto w-full rounded-lg border border-slate-700 sm:block"
          />
          <Image
            src={dashboardPhone}
            alt="The dashboard on a phone"
            sizes="220px"
            className="mx-auto h-auto w-[17rem] rounded-2xl border border-slate-600 sm:absolute sm:right-0 sm:bottom-0 sm:w-[13rem] sm:shadow-2xl sm:shadow-black"
          />
          <figcaption className="mt-3 text-sm text-slate-400">The dashboard, with made-up data.</figcaption>
        </figure>
      </section>

      <Section id="budgets" title="Why a budget can’t be exceeded">
        <p className="mt-4 mb-8 max-w-2xl text-slate-300">
          Before a request leaves, RelayOrb sets aside the most it could cost. If that doesn&apos;t fit the budget, nothing is
          sent. So hundreds of requests at once, crashes and restarts can&apos;t overspend.{" "}
          <Link className={link} href="/docs/budgets">How it works</Link>.
        </p>
        <LlmGateway />
      </Section>

      <Section id="tools" title="One address for all your tools">
        <p className="mt-4 max-w-2xl text-slate-300">
          Put your MCP servers behind the same key as your models, with the same limits and log.{" "}
          <Link className={link} href="/docs/tools">Set up the MCP gateway</Link>.
        </p>
        <div className="mt-8 grid gap-x-12 gap-y-8 lg:grid-cols-[minmax(0,1.15fr)_minmax(0,1fr)]">
          <div className="min-w-0">
            <CodeBlock title="Give Claude Code every tool" code={toolCommands} snippetId="mcp_gateway" />
          </div>
          <dl className="grid gap-5">
            {tools.map(([title, text, href]) => (
              <div key={title}>
                <dt className="font-semibold text-white"><Link className="hover:text-cyan-200" href={href}>{title}</Link></dt>
                <dd className="mt-0.5 text-slate-300">{text}</dd>
              </div>
            ))}
          </dl>
        </div>
      </Section>

      <Section id="agents" title="One budget for a whole chain of agents">
        <p className="mt-4 max-w-2xl text-slate-300">
          Put your A2A agents behind the same address too. When one agent calls others, models or tools for you, it all counts
          toward your budget. Loops are stopped, and one view shows what each step cost.{" "}
          <Link className={link} href="/docs/agents">Set up agents</Link>.
        </p>
        <div className="mt-8 max-w-3xl overflow-x-auto">
          <table className="w-full min-w-[30rem] border-y border-slate-800 text-left">
            <caption className="sr-only">A chain of calls with the cost of each step</caption>
            <thead className="text-sm text-slate-400">
              <tr>
                <th className="py-3 font-normal">Step</th>
                <th className="py-3 text-right font-normal">Cost</th>
                <th className="py-3 text-right font-normal">With all below</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-slate-800 border-t border-slate-800">
              {chain.map(([depth, name, kind, cost, total], i) => (
                <tr key={i}>
                  <td className="py-3 text-slate-100" style={{ paddingLeft: `${depth * 1.5}rem` }}>
                    {name} <span className="text-sm text-slate-400">{kind}</span>
                  </td>
                  <td className="py-3 text-right text-slate-200 tabular-nums">{cost}</td>
                  <td className="py-3 text-right text-slate-200 tabular-nums">{total}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </Section>

      <Section id="guardrails" title="Hide personal data and secrets from models">
        <p className="mt-4 max-w-2xl text-slate-300">
          Guardrails replace personal data and secrets before a request leaves, and put them back in the answer, also while it
          streams. They stop prompt attacks too. These checks run inside RelayOrb, so no other service sees the text.{" "}
          <Link className={link} href="/docs/guardrails#measured">How much they find</Link>.
        </p>
        <dl className="mt-8 max-w-3xl divide-y divide-slate-800 border-y border-slate-800">
          {guarded.map(([who, text]) => (
            <div key={who} className="grid gap-1 py-3 sm:grid-cols-[11rem_minmax(0,1fr)]">
              <dt className="text-slate-400">{who}</dt>
              <dd className="break-words text-slate-100"><Marked text={text} /></dd>
            </div>
          ))}
        </dl>
      </Section>

      <Section id="measured" title="Small and fast">
        <p className="mt-4 mb-8 max-w-2xl text-slate-300">
          Measured on 4 virtual cores with a fake provider, on{" "}
          {new Date(measured.date).toLocaleDateString("en-US", { dateStyle: "long", timeZone: "UTC" })}.{" "}
          <Link className={link} href="/testing#measured">All the results</Link>.
        </p>
        <Measures />
      </Section>

      <Section id="providers" title={`${providers.length} providers, ${modelCount.toLocaleString("en-US")} prices`}>
        <p className="mt-4 max-w-2xl text-slate-300">
          Prices come from the providers&apos; own pages and are compared with them every day. A model without a known price is
          refused, not counted as free. <Link className={link} href="/prices">Look up a price</Link>.
        </p>
        <ul className="mt-6 columns-2 gap-x-8 sm:columns-3 lg:columns-4">
          {providers.map(({ name, title }) => (
            <li key={name} className="break-inside-avoid">
              <Link href={`/docs/providers/${name}`} className="block py-1 text-slate-200 hover:text-cyan-200">{title}</Link>
            </li>
          ))}
        </ul>
      </Section>

      <Section id="team" title="Ready for a team">
        <div className="mt-8 grid gap-x-12 gap-y-10 lg:grid-cols-[minmax(0,1fr)_minmax(0,1.15fr)]">
          <dl className="grid gap-5">
            {team.map(([title, text, href]) => (
              <div key={title}>
                <dt className="font-semibold text-white"><Link className="hover:text-cyan-200" href={href}>{title}</Link></dt>
                <dd className="mt-0.5 text-slate-300">{text}</dd>
              </div>
            ))}
          </dl>
          <figure>
            <Image src={keys} alt="Keys with their budgets and models in the dashboard's light theme" sizes="(min-width: 1024px) 560px, 100vw" className="h-auto w-full rounded-lg border border-slate-700" />
            <figcaption className="mt-3 text-sm text-slate-400">Light or dark, on a desktop or a phone.</figcaption>
          </figure>
        </div>
      </Section>

      <section className="mt-20 border-t border-slate-800 pt-8 text-slate-300 sm:mt-28">
        <p className="max-w-2xl">
          RelayOrb can also <Link className={link} href="/mcp">record and replay MCP tool calls</Link>, for testing agents and
          the servers they use.
        </p>
      </section>
    </main>
  );
}

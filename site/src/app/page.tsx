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
import { importCommand, links, startCommand } from "@/lib/site";
import { measured } from "@/lib/versus";
import { LlmGateway } from "./gateway-comparison";

export const metadata: Metadata = {
  alternates: { canonical: "/" },
};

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
  ["Logging and alerts", "OpenTelemetry, Prometheus, Langfuse, Datadog, webhooks and Slack. Prompts only if you turn them on.", "/docs/logging"],
  ["More than chat", "Images, speech, transcription, reranking, embeddings and batches, under the same budgets.", "/docs/clients"],
];

export default function HomePage() {
  return (
    <main className="mx-auto w-full max-w-6xl px-4 pt-12 pb-20 sm:px-8 sm:pt-20">
      <JsonLd data={softwareApplication} />
      <JsonLd data={website} />
      <section>
        <h1 className="max-w-4xl text-4xl leading-[1.08] font-semibold tracking-tight text-balance text-white sm:text-6xl">
          One gateway for all your AI models, with budgets that hold
        </h1>
        <p className="mt-6 max-w-2xl text-lg leading-relaxed text-slate-300">
          Give each person, app and team a key with a spending limit. It works with Claude Code, Codex and the OpenAI and
          Anthropic SDKs, on models from {providers.length} providers. Free, open source, and one file to run.
        </p>
        <div className="mt-8 max-w-xl">
          <CodeBlock title="Finds the provider keys you already have" code={startCommand} snippetId="gateway_install" />
        </div>
        <p className="mt-4 flex flex-wrap gap-x-6 gap-y-2 text-sm">
          <Link className={link} href="/docs">Get started</Link>
          <Link className={link} href="/docs/switch-from-litellm">Switch from LiteLLM</Link>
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

      <Section id="measured" title="Smaller and faster than LiteLLM">
        <p className="mt-4 mb-8 max-w-2xl text-slate-300">
          Both ran on the same machine with the same fake provider, LiteLLM with its recommended settings, on{" "}
          {new Date(measured.date).toLocaleDateString("en-US", { dateStyle: "long", timeZone: "UTC" })}.{" "}
          <Link className={link} href="/litellm">See all the results</Link>, where LiteLLM is better, and how to run it yourself.
        </p>
        <Measures />
      </Section>

      <Section id="budgets" title="Why a budget can’t be exceeded">
        <p className="mt-4 mb-8 max-w-2xl text-slate-300">
          Before a request leaves, RelayOrb sets aside the most it could cost. If that doesn&apos;t fit the budget, nothing is
          sent. So hundreds of requests at once, crashes and restarts can&apos;t overspend.{" "}
          <Link className={link} href="/docs/budgets">How it works</Link>.
        </p>
        <LlmGateway />
      </Section>

      <Section id="switch" title="Switch from LiteLLM in minutes">
        <div className="mt-6 grid gap-x-12 gap-y-6 lg:grid-cols-2">
          <div className="space-y-4 text-slate-300">
            <p>
              One command converts your <code>config.yaml</code>, and brings keys, teams, users, budgets and spending from
              LiteLLM&apos;s database. Your apps keep their keys, their model names and the port.
            </p>
            <p>
              It lists everything that will be different. LiteLLM isn&apos;t touched, so you can run both and go back.{" "}
              <Link className={link} href="/docs/switch-from-litellm">The guide</Link>.
            </p>
          </div>
          <div className="min-w-0">
            <CodeBlock title="Convert a LiteLLM setup" code={importCommand} snippetId="litellm_import" />
          </div>
        </div>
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

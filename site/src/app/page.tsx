import type { Metadata } from "next";
import Image from "next/image";
import Link from "next/link";
import type { ReactNode } from "react";
import { clsx } from "clsx";
import { Check, X } from "lucide-react";
import { BudgetDemo } from "@/components/BudgetDemo";
import { Command } from "@/components/Command";
import { GatewayDemo, type Target } from "@/components/GatewayDemo";
import { JsonLd } from "@/components/JsonLd";
import { Measures } from "@/components/Measures";
import { TrackedLink } from "@/components/TrackedLink";
import dashboard from "@/images/dashboard-dark.webp";
import dashboardPhone from "@/images/dashboard-phone.webp";
import { measured } from "@/lib/measured";
import { modelCount, priceList } from "@/lib/prices";
import { providers } from "@/lib/providers";
import { latestRelease } from "@/lib/release";
import { softwareApplication, website } from "@/lib/seo";
import { links, startCommand } from "@/lib/site";

export const metadata: Metadata = {
  alternates: { canonical: "/" },
};

const link = "text-brand underline underline-offset-4 hover:text-ink";
const wrap = "mx-auto w-full max-w-6xl px-4 sm:px-8";

function Title({ id, children }: { id: string; children: ReactNode }) {
  return <h2 id={id} className="wide max-w-3xl text-3xl text-balance sm:text-5xl">{children}</h2>;
}

/** A feature: what it does, and a piece of the product that shows it. */
function Feature({ title, text, href, more, className, children }: {
  title: string;
  text: string;
  href: string;
  more: string;
  className: string;
  children: ReactNode;
}) {
  return (
    <article className={clsx("flex min-w-0 flex-col rounded-2xl p-6 sm:p-9", className)}>
      <h3 className="wide text-2xl text-balance sm:text-[1.75rem]">{title}</h3>
      <p className="mt-4 max-w-lg opacity-85">{text}</p>
      <div className="mt-8 mb-8 flex grow flex-col justify-center">{children}</div>
      <Link href={href} className="w-fit font-semibold underline underline-offset-4 hover:no-underline">{more}</Link>
    </article>
  );
}

const attempts: [model: string, answer: string, works: boolean][] = [
  ["claude-opus-5-6", "No answer from the provider", false],
  ["gpt-6.1-sol", "Answers instead", true],
];

const TOKENS_IN = 2_000;
const TOKENS_OUT = 500;

function costOf(provider: string, model: string) {
  const prices = priceList.providers[provider]?.models[model]?.prices;
  if (!prices?.input_micros_per_million || !prices.output_micros_per_million) throw new Error(`no price for ${provider} ${model}`);
  const micros = (TOKENS_IN * prices.input_micros_per_million + TOKENS_OUT * prices.output_micros_per_million) / 1e6;
  return `$${(micros / 1e6).toFixed(4)}`;
}

const targets: Target[] = [
  { model: "claude-opus-5-6", label: "Claude", who: "Anthropic", how: "Translated to Anthropic's Messages API", cost: costOf("anthropic", "claude-opus-5-6") },
  { model: "gpt-6.1-sol", label: "GPT", who: "OpenAI", how: "Sent with your OpenAI key, which your app never sees", cost: costOf("openai", "gpt-6.1-sol") },
  { model: "gemini/gemini-4-neon", label: "Gemini", who: "Google", how: "Sent with your Gemini key, which your app never sees", cost: costOf("gemini", "gemini-4-neon") },
  { model: "groq/openai/gpt-oss-120b", label: "gpt-oss on Groq", who: "Groq", how: "Sent with your Groq key, which your app never sees", cost: costOf("groq", "openai/gpt-oss-120b") },
  { model: "ollama/llama3.3:70b", label: "Your own model", who: "Ollama, on your machine", how: "Never leaves your network", cost: "Nothing to pay a provider" },
  { model: "a2a/research", label: "An agent", who: "Your research agent", how: "Sent as an A2A message", cost: "What the agent and its models charge" },
];

const access: [tool: string, allowed: boolean][] = [
  ["github.create_issue", true],
  ["github.search_code", true],
  ["github.delete_repository", false],
  ["billing.refund", false],
];

/** A chain as the dashboard shows it. */
const chain: [depth: number, name: string, kind: string, cost: string][] = [
  [0, "research", "agent", "$0.020"],
  [1, "claude-haiku-5-5", "model", "$0.011"],
  [1, "writer", "agent", "$0.010"],
  [2, "gpt-6-luna", "model", "$0.030"],
];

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
    i % 2 ? (
      <mark key={i} className={clsx("rounded px-1", part.startsWith("[") ? "bg-aqua text-deep" : "bg-coral text-deep")}>{part}</mark>
    ) : part,
  );
}

const team: [title: string, text: string, href: string][] = [
  ["Users, teams and roles", "Budgets at each level. A request has to fit all of them.", "/docs/teams"],
  ["Single sign-on and audit log", "Any OpenID Connect or SAML provider. Free for any number of people.", "/docs/teams#sso"],
  ["Several gateways", "Share one PostgreSQL database and the same exact budgets. No Redis.", "/docs/scale"],
  ["Load balancing", "Spread requests over providers, regions and keys.", "/docs/configuration#routing"],
  ["Logging and alerts", "OpenTelemetry, Prometheus, Langfuse, Phoenix, MLflow, webhooks and email. Datadog, Slack, Microsoft Teams and PagerDuty in beta.", "/docs/logging"],
  ["More than chat", "Images, speech, transcription, reranking, embeddings and batches, under the same budgets.", "/docs/clients"],
];

export default async function HomePage() {
  const { version, day } = await latestRelease();
  return (
    <main>
      <JsonLd data={softwareApplication} />
      <JsonLd data={website} />

      <section className="bg-[linear-gradient(var(--color-aqua)_calc(100%-14rem),transparent_0)] pt-12 sm:pt-16">
        <div className={wrap}>
          <h1 className="wide text-[clamp(2.9rem,8.1vw,6rem)] text-balance text-deep">
            One gateway for all your AI
          </h1>
          <div className="mt-7 grid gap-8 text-deep sm:mt-9 lg:grid-cols-2 lg:gap-16">
            <div>
              <p className="max-w-xl text-lg leading-relaxed sm:text-xl">
                Reach every model, tool and agent through one address, with one key. RelayOrb looks after the provider keys,
                fallbacks, access, costs and logs.
              </p>
              <p className="mt-4">Works with Claude Code, Codex, and the OpenAI and Anthropic SDKs.</p>
            </div>
            <div className="lg:pt-1">
              <Command code={startCommand} snippetId="gateway_install" />
              <div className="mt-4 flex flex-wrap gap-3">
                <TrackedLink href="/docs" variant="primary" eventName="cta_click" eventParams={{ cta: "hero_docs", location: "hero" }}>
                  Set it up
                </TrackedLink>
                <TrackedLink href={links.github} variant="secondary" eventName="cta_click" eventParams={{ cta: "hero_github", location: "hero" }}>
                  See the code
                </TrackedLink>
              </div>
              <p className="mt-4 text-sm">
                Free and open source.{" "}
                <a href={links.releases} className="underline underline-offset-4">{version}</a>
                {day && ` came out on ${day}.`}
              </p>
            </div>
          </div>
          <div className="mt-10"><GatewayDemo targets={targets} tokens="2,000 tokens in and 500 out" /></div>
          <p className="mt-3 text-sm text-faint">
            Works in any language with an OpenAI or Anthropic SDK. <Link className={link} href="/docs/clients">Clients and APIs</Link>
          </p>
        </div>
      </section>

      <section className={clsx(wrap, "mt-20 sm:mt-28")} aria-labelledby="measured">
        <Title id="measured">Small, fast, and tested in the open</Title>
        <div className="mt-10"><Measures /></div>
        <p className="mt-8 max-w-2xl text-soft">
          Measured on 4 virtual cores with a fake provider, on{" "}
          {new Date(measured.date).toLocaleDateString("en-US", { dateStyle: "long", timeZone: "UTC" })}.{" "}
          <Link className={link} href="/testing#measured">See every result</Link>
        </p>
      </section>

      <section className={clsx(wrap, "mt-24 sm:mt-36")} aria-labelledby="features">
        <Title id="features">Models, tools and agents in one place</Title>
        <div className="mt-10 grid gap-4 sm:gap-5 lg:grid-cols-12">
          <Feature
            className="bg-tint lg:col-span-7"
            title="Models"
            text={`${providers.length} providers behind one address. When one fails, the next one answers.`}
            href="/docs/configuration#routing"
            more="Set up models"
          >
            <ul className="grid gap-2">
              {attempts.map(([model, answer, works]) => (
                <li key={model} className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-lg bg-paper px-4 py-3">
                  {works ? <Check className="size-5 text-brand" aria-hidden="true" /> : <X className="size-5 text-stop" aria-hidden="true" />}
                  <span className="font-semibold">{model}</span>
                  <span className="text-soft sm:ml-auto">{answer}</span>
                </li>
              ))}
            </ul>
          </Feature>

          <Feature
            className="bg-panel lg:col-span-5"
            title="Tools"
            text="Put your MCP servers and REST APIs behind the same key, and choose which tools it may use."
            href="/docs/tools"
            more="Set up tools"
          >
            <ul className="grid gap-3">
              {access.map(([tool, allowed]) => (
                <li key={tool} className="flex items-center justify-between gap-4">
                  <span className={clsx("min-w-0 truncate", !allowed && "text-faint")}>{tool}</span>
                  <span className={clsx("flex h-6 w-11 shrink-0 items-center rounded-full p-1", allowed ? "justify-end bg-brand" : "bg-edge")}>
                    <span className="size-4 rounded-full bg-paper" />
                    <span className="sr-only">{allowed ? "allowed" : "not allowed"}</span>
                  </span>
                </li>
              ))}
            </ul>
          </Feature>

          <Feature
            className="bg-deep text-white lg:col-span-5"
            title="Agents"
            text="Reach agents with any A2A client or OpenAI SDK. See every step of a chain and what it cost. Loops are stopped."
            href="/docs/agents"
            more="Set up agents"
          >
            <ul className="grid gap-2.5 tabular-nums">
              {chain.map(([depth, name, kind, cost]) => (
                <li key={name} className="flex items-baseline gap-2" style={{ paddingLeft: `${depth * 1.4}rem` }}>
                  <span className={clsx("size-2.5 shrink-0 rounded-full", kind === "agent" ? "bg-aqua" : "ring-2 ring-aqua ring-inset")} />
                  <span className="min-w-0 truncate">{name}</span>
                  <span className="text-sm text-white/65">{kind}</span>
                  <span className="ml-auto">{cost}</span>
                </li>
              ))}
              <li className="mt-1 flex justify-between border-t border-white/25 pt-3 font-semibold">
                <span>The whole chain</span>
                <span>$0.071</span>
              </li>
            </ul>
          </Feature>

          <Feature
            className="bg-panel lg:col-span-7"
            title="Guardrails"
            text="Personal data and secrets are replaced before a request leaves, and put back in the answer. No other service sees the text."
            href="/docs/guardrails"
            more="Set up guardrails"
          >
            <dl className="grid gap-4">
              {guarded.map(([who, text]) => (
                <div key={who} className="grid gap-x-4 gap-y-1 sm:grid-cols-[9.5rem_minmax(0,1fr)]">
                  <dt className="text-faint">{who}</dt>
                  <dd className="break-words"><Marked text={text} /></dd>
                </div>
              ))}
            </dl>
          </Feature>
        </div>
      </section>

      <section className={clsx(wrap, "mt-24 sm:mt-36")} aria-labelledby="budgets">
        <Title id="budgets">Budgets that hold</Title>
        <p className="mt-5 max-w-2xl text-lg text-soft">
          Give a person, app or team a spending limit. A request that doesn&apos;t fit is never sent, even with many at once.
        </p>
        <div className="mt-10"><BudgetDemo /></div>
        <p className="mt-3 text-sm text-faint">
          A simulation of the rule that RelayOrb follows. <Link className={link} href="/docs/budgets">How budgets work</Link>
        </p>
      </section>

      <section className="mt-24 bg-deep py-16 text-white sm:mt-36 sm:py-24" aria-labelledby="dashboard">
        <div className={wrap}>
          <Title id="dashboard">See every request</Title>
          <p className="mt-5 max-w-xl text-lg text-white/80">
            The dashboard comes with it. Who sent it, which model answered and what it cost, on a desktop or a phone.
          </p>
          <figure className="relative mt-10 sm:mt-14 sm:pr-16 sm:pb-10">
            <Image
              src={dashboard}
              alt="The RelayOrb dashboard with this month's spending by model, what is left of the budget, and the busiest keys"
              sizes="(min-width: 1152px) 1024px, 100vw"
              className="hidden h-auto w-full rounded-xl sm:block"
            />
            <Image
              src={dashboardPhone}
              alt="The dashboard on a phone"
              sizes="220px"
              className="mx-auto h-auto w-[17rem] rounded-2xl ring-1 ring-white/25 sm:absolute sm:right-0 sm:bottom-0 sm:w-[13rem]"
            />
          </figure>
          <p className="mt-3 text-sm text-white/65">With made-up data.</p>
        </div>
      </section>

      <section className={clsx(wrap, "mt-24 sm:mt-36")} aria-labelledby="team">
        <Title id="team">Ready for a team</Title>
        <dl className="mt-10 grid gap-x-12 gap-y-9 sm:grid-cols-2 lg:grid-cols-3">
          {team.map(([title, text, href]) => (
            <div key={title}>
              <dt className="text-lg font-semibold"><Link className="underline decoration-aqua decoration-2 underline-offset-[6px] hover:text-brand" href={href}>{title}</Link></dt>
              <dd className="mt-2 text-soft">{text}</dd>
            </div>
          ))}
        </dl>
      </section>

      <section className={clsx(wrap, "mt-24 sm:mt-36")} aria-labelledby="providers">
        <Title id="providers">{`${providers.length} providers, ${modelCount.toLocaleString("en-US")} prices`}</Title>
        <p className="mt-5 max-w-2xl text-soft">
          Prices come from the providers&apos; own pages and are compared with them every day. A model without a known price is
          refused, not counted as free. <Link className={link} href="/prices">Look up a price</Link>
        </p>
        <ul className="mt-8 flex flex-wrap gap-2">
          {providers.map(({ name, title }) => (
            <li key={name}>
              <Link href={`/docs/providers/${name}`} className="block rounded-lg bg-panel px-3.5 py-2 hover:bg-tint">{title}</Link>
            </li>
          ))}
        </ul>
      </section>

      <section className="mt-24 bg-aqua py-16 text-deep sm:mt-36 sm:py-24" aria-labelledby="start">
        <div className={clsx(wrap, "grid items-end gap-10 lg:grid-cols-2 lg:gap-16")}>
          <div>
            <Title id="start">Try it with the keys you have</Title>
            <p className="mt-5 max-w-lg text-lg">
              It finds your provider keys, then gives you a dashboard and a first key for your apps.
            </p>
          </div>
          <div>
            <Command code={startCommand} snippetId="gateway_install_end" />
            <div className="mt-4">
              <TrackedLink href="/docs" variant="primary" eventName="cta_click" eventParams={{ cta: "end_docs", location: "end" }}>
                Set it up
              </TrackedLink>
            </div>
          </div>
        </div>
      </section>
    </main>
  );
}

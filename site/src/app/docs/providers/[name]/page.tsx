import Link from "next/link";
import { notFound } from "next/navigation";
import { marked } from "marked";
import { CodeBlock } from "@/components/CodeBlock";
import { Article, pageMetadata } from "@/components/DocPage";
import { PriceTable } from "@/components/PriceTable";
import { providerSteps } from "@/lib/docs";
import { day, priceList } from "@/lib/prices";
import { exampleRequest, getProvider, providers, type Provider } from "@/lib/providers";

export const dynamicParams = false;

type Props = { params: Promise<{ name: string }> };

export function generateStaticParams() {
  return providers.map(({ name }) => ({ name }));
}

const describe = ({ title, name, local, only }: Provider) => {
  const models = Object.keys(priceList.providers[name]?.models ?? {}).length;
  if (only) {
    const [first, ...others] = only;
    return `${[first, ...others.map(what => what.toLowerCase())].join(" and ")} from ${title} through the OpenAI SDK and one key for all your AI, with a budget for each app. Prices of ${models} models.`;
  }
  return local
    ? `Use models on your own ${title} server with Claude Code, Codex and any OpenAI or Anthropic SDK through RelayOrb.`
    : `Use ${title} with Claude Code, Codex and any OpenAI or Anthropic SDK, with a budget for each key.${models ? ` Prices of ${models} models.` : ""}`;
};

export async function generateMetadata({ params }: Props) {
  const provider = getProvider((await params).name);
  return provider
    ? pageMetadata(`/docs/providers/${provider.name}`, `${provider.title} with a spending limit`, describe(provider))
    : {};
}

const Inline = ({ text }: { text: string }) => <p dangerouslySetInnerHTML={{ __html: marked.parseInline(text) as string }} />;

export default async function ProviderPage({ params }: Props) {
  const provider = getProvider((await params).name);
  if (!provider) notFound();
  const { name, title, local, live, live_note, not_live, notes, responses, embeddings, docs, only, ask } = provider;
  const { key, config, alias, byHand } = providerSteps(provider);
  const prices = priceList.providers[name];
  const path = `/docs/providers/${name}`;
  const isClaude = name === "anthropic" || name === "bedrock";
  return (
    <Article path={path} title={title} description={describe(provider)} trail={[{ name: "Providers", path: "/docs/providers" }, { name: title, path }]}>
      <p className="text-sm text-faint">
        <Link className="underline underline-offset-4" href="/docs/providers">Providers</Link>
      </p>
      <h1 className="mt-2 text-3xl font-semibold text-ink sm:text-4xl">{title}</h1>
      <div className="prose">
        <p>{describe(provider)}</p>

        <h2 id="setup">Set it up</h2>
        {local ? (
          <p>
            <code>relayorb start</code> finds {name === "ollama" || name === "lm_studio" ? "a running server and its models by itself" : "hosted keys, and this server is added by hand"}.
            It listens at <code>{provider.base_url}</code> by default, needs no key and costs nothing.
          </p>
        ) : byHand ? (
          <>
            <p>Save this as <code>relayorb.json</code>, with your own values:</p>
            <CodeBlock title="relayorb.json" code={byHand} snippetId={`provider_${name}_config`} />
            <p>Then set the key and start RelayOrb. It prints a dashboard address and a first key.</p>
            <CodeBlock title="Terminal" code={`${key}\nnpx @khalidsaidi/relayorb start --config relayorb.json`} snippetId={`provider_${name}`} />
          </>
        ) : (
          <>
            <p>Set the key and start RelayOrb. It adds the models for you.</p>
            <CodeBlock title="Terminal" code={`${key}\nnpx @khalidsaidi/relayorb start`} snippetId={`provider_${name}`} />
          </>
        )}
        {!byHand && (
          <>
            <p>
              If the gateway is set up already, add the provider in the dashboard, or a route in <code>relayorb.json</code>:
            </p>
            <CodeBlock title="relayorb.json" code={config} snippetId={`provider_${name}_route`} />
          </>
        )}
        <p>
          Clients then use <code>{alias}</code> as the model. See <Link href="/docs/configuration">configuration</Link> for load
          balancing and fallbacks, and <Link href="/docs/budgets">budgets</Link> for keys.
        </p>
        {only && (
          <>
            <p>Requests and answers have OpenAI&apos;s format, so its SDKs work unchanged:</p>
            <CodeBlock title="Terminal" code={exampleRequest(ask, alias)} snippetId={`provider_${name}_request`} />
          </>
        )}
        {notes.map(note => <Inline key={note} text={note} />)}

        <h2 id="apis">What works</h2>
        {only && <ul>{only.map(what => <li key={what}>{what}.</li>)}</ul>}
        {!only && <ul>
          <li>
            Chat Completions, Responses and Messages, so OpenAI SDKs, Codex, Anthropic SDKs and Claude Code.{" "}
            {responses
              ? "The Responses API is the provider’s own, and Messages are translated."
              : isClaude
                ? "Messages are the provider’s own, and the other two are translated."
                : "RelayOrb translates what the provider doesn’t have itself."}{" "}
            <Link href="/docs/clients#any-model">What can’t be translated</Link>.
          </li>
          <li>{embeddings ? "Embeddings." : "No embeddings."}</li>
        </ul>}

        <h2 id="tested">Tested</h2>
        <p>
          {live
            ? `Tested on ${day(live)} with a real account. The recorded costs matched the usage that ${title} reported. ${live_note ? `${live_note}.` : ""}`
            : `Not live tested: ${not_live}. It runs the same code as the providers that are, and automated tests cover it.`}{" "}
          <Link href="/testing">All test results</Link>.
        </p>
        <p>
          <a href={docs}>{title}&apos;s own documentation</a>
        </p>
        {prices && <h2 id="prices">Prices</h2>}
      </div>
      {prices && (
        <>
          <p className="mt-3 text-sm text-soft">
            In US dollars per million tokens, unless it says otherwise. Checked on {day(prices.checked)} against the{" "}
            <a className="underline underline-offset-4" href={prices.source}>official source</a>. A model that isn&apos;t listed
            needs a <Link className="underline underline-offset-4" href="/docs/configuration#prices">price of your own</Link>.
          </p>
          <PriceTable provider={prices} name={title} />
        </>
      )}
    </Article>
  );
}

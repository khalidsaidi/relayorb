import { readFileSync } from "node:fs";
import { join } from "node:path";
import type { Metadata } from "next";
import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";
import { JsonLd } from "@/components/JsonLd";
import { breadcrumbs } from "@/lib/seo";
import { priceCommands, priceListUrl } from "@/lib/site";

type Rates = {
  input_micros_per_million: number;
  output_micros_per_million: number;
  cache_read_micros_per_million?: number;
  cache_write_micros_per_million?: number;
  cache_write_1h_micros_per_million?: number;
};
type Prices = Rates & {
  web_search_micros_per_call?: number;
  long_context?: Rates & { above_input_tokens: number };
};
type Model = {
  context_tokens: number;
  max_output_tokens: number;
  prices: Prices;
  changes?: { from: string; prices: Prices }[];
  checked?: string;
};
type Provider = { source: string; checked: string; models: Record<string, Model> };

const list: { published: string; providers: Record<string, Provider> } = JSON.parse(
  readFileSync(join(process.cwd(), "public/prices/v1.json"), "utf8"),
);

// An announced price becomes the price on its day.
const published = list.published.slice(0, 10);
for (const { models } of Object.values(list.providers)) {
  for (const model of Object.values(models)) {
    const started = model.changes?.filter(change => change.from <= published) ?? [];
    model.prices = started.at(-1)?.prices ?? model.prices;
    model.changes = model.changes?.filter(change => change.from > published);
  }
}

const providers: [id: string, name: string, note?: string][] = [
  ["openai", "OpenAI"],
  ["anthropic", "Anthropic"],
  ["azure", "Azure OpenAI", "Plain names are global deployments. Data zone deployments have their own entries. Name the entry in price_as. Regional deployments cost more and aren't listed, so set their prices by hand."],
  ["bedrock", "Claude on Bedrock", "Plain names are for global inference profiles, and :regional for every other region or profile. GovCloud isn't covered."],
  ["vertex", "Vertex", "Plain names are for the global endpoint, and :regional for every other location."],
  ["groq", "Groq"],
  ["openrouter", "OpenRouter", "The gateway tells OpenRouter to skip hosts that charge more than the listed price."],
];

const title = "LLM API prices for 7 providers, checked daily";
const description =
  "Token, cache, long-context and web search prices and limits for text models from OpenAI, Anthropic, Azure OpenAI, Bedrock, Vertex, Groq and OpenRouter. Free JSON.";

export const metadata: Metadata = {
  title: { absolute: `${title} | RelayOrb` },
  description,
  alternates: { canonical: "/prices" },
  openGraph: { url: "/prices", title, description, type: "article", images: ["/og-image.png"] },
  twitter: { card: "summary_large_image", title, description, images: ["/og-image.png"] },
};

const count = (value: number) => value.toLocaleString("en-US");
function usd(micros?: number) {
  if (micros === undefined) return "–";
  const text = (micros / 1e6).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 });
  return `$${text}`;
}
const day = (date: string) =>
  new Date(date).toLocaleDateString("en-US", { year: "numeric", month: "long", day: "numeric", timeZone: "UTC" });

function Price({ prices, rate }: { prices: Prices; rate: keyof Rates }) {
  const long = prices.long_context;
  return (
    <td className="px-3 py-2 text-right align-top tabular-nums">
      {usd(prices[rate])}
      {long && long[rate] !== undefined && (
        <span className="block text-xs text-slate-400">
          {usd(long[rate])} above {count(long.above_input_tokens)}
        </span>
      )}
    </td>
  );
}

function Models({ provider, name }: { provider: Provider; name: string }) {
  return (
    <div className="mt-4 overflow-x-auto rounded-2xl border border-slate-700/70 bg-slate-950/70" tabIndex={0} role="region" aria-label={`${name} prices`}>
      <table className="w-full text-left whitespace-nowrap text-sm text-slate-300">
        <thead className="border-b border-slate-800 text-xs text-slate-400">
          <tr>
            <th scope="col" className="px-3 py-2 font-medium">Model</th>
            {["Input", "Output", "Cached input", "Cache write", "1-hour cache write", "Web search, each", "Context", "Max output"].map(head => (
              <th key={head} scope="col" className="px-3 py-2 text-right font-medium">{head}</th>
            ))}
          </tr>
        </thead>
        <tbody className="divide-y divide-slate-800">
          {Object.entries(provider.models).map(([id, model]) => (
            <tr key={id}>
              <th scope="row" className="px-3 py-2 align-top font-normal text-slate-100">
                <code>{id}</code>
                {model.changes?.map(change => (
                  <span key={change.from} className="block text-xs text-amber-200">
                    From {day(change.from)}: {usd(change.prices.input_micros_per_million)} input,{" "}
                    {usd(change.prices.output_micros_per_million)} output
                    {change.prices.cache_write_micros_per_million !== undefined &&
                      `, ${usd(change.prices.cache_write_micros_per_million)} cache write`}
                  </span>
                ))}
                {model.checked && <span className="block text-xs text-amber-200">Last matched its source on {day(model.checked)}</span>}
              </th>
              <Price prices={model.prices} rate="input_micros_per_million" />
              <Price prices={model.prices} rate="output_micros_per_million" />
              <Price prices={model.prices} rate="cache_read_micros_per_million" />
              <Price prices={model.prices} rate="cache_write_micros_per_million" />
              <Price prices={model.prices} rate="cache_write_1h_micros_per_million" />
              <td className="px-3 py-2 text-right align-top tabular-nums">{usd(model.prices.web_search_micros_per_call)}</td>
              <td className="px-3 py-2 text-right align-top tabular-nums">{count(model.context_tokens)}</td>
              <td className="px-3 py-2 text-right align-top tabular-nums">{count(model.max_output_tokens)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export default function PricesPage() {
  return (
    <main className="mx-auto w-full max-w-6xl px-4 pb-16 pt-10 sm:px-8 sm:pt-16">
      <JsonLd data={breadcrumbs([{ name: "Home", path: "/" }, { name: "Model prices", path: "/prices" }])} />
      <h1 className="text-3xl font-semibold text-white sm:text-5xl">Model prices</h1>
      <p className="mt-4 max-w-3xl text-lg text-slate-300">
        Prices and limits for text models from 7 providers, read from each provider&apos;s own pages and compared with
        them every day. The RelayOrb gateway uses this list, so you don&apos;t have to type prices into your config.
      </p>
      <p className="mt-3 max-w-3xl text-slate-300">
        Prices are in USD per million tokens. A second price applies to the whole request once its input passes the size
        shown. Discounts, taxes, batch and priority prices aren&apos;t included. Published {day(list.published)}.{" "}
        <a className="underline underline-offset-4" href="/prices/v1.json">Download the JSON</a>.
      </p>
      <nav className="mt-6 flex flex-wrap gap-x-5 gap-y-2 text-sm" aria-label="Providers">
        {providers.map(([id, name]) => (
          <a key={id} className="underline underline-offset-4" href={`#${id}`}>{name}</a>
        ))}
      </nav>

      {providers.map(([id, name, note]) => {
        const provider = list.providers[id];
        return (
          <section key={id} id={id} className="mt-12 scroll-mt-20">
            <h2 className="text-2xl font-semibold text-white">{name}</h2>
            <p className="mt-2 max-w-3xl text-sm text-slate-400">
              Checked {day(provider.checked)} against the{" "}
              <a className="underline underline-offset-4" href={provider.source}>official source</a>. {note}
            </p>
            <Models provider={provider} name={name} />
          </section>
        );
      })}

      <section id="use" className="mt-14 scroll-mt-20">
        <h2 className="text-2xl font-semibold text-white">Use it with RelayOrb</h2>
        <p className="mt-3 max-w-3xl text-slate-300">
          Leave <code>prices</code> out of a route and the gateway takes them from this list, which it refreshes every day
          from <code className="break-all">{priceListUrl}</code>. See the{" "}
          <Link className="underline underline-offset-4" href="/docs#prices">docs</Link>.
        </p>
        <div className="mt-4 max-w-3xl">
          <CodeBlock title="Check your routes" code={priceCommands} snippetId="prices_commands" />
        </div>
      </section>
    </main>
  );
}

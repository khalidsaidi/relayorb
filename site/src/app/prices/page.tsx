import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";
import { pageMetadata } from "@/components/DocPage";
import { JsonLd } from "@/components/JsonLd";
import { PriceSearch } from "@/components/PriceSearch";
import { day, modelCount, priceList } from "@/lib/prices";
import { getProvider } from "@/lib/providers";
import { breadcrumbs } from "@/lib/seo";
import { priceCommands, priceListUrl } from "@/lib/site";

const sources = Object.entries(priceList.providers);
const models = modelCount.toLocaleString("en-US");
const title = `LLM API prices: ${models} models from ${sources.length} providers`;
const description =
  "Token, cache, batch, image, audio and reranking prices, with limits, read from the providers' own pages and compared with them every day. Search them, or take the free JSON.";

export const metadata = pageMetadata("/prices", title, description);

const link = "text-cyan-200 underline underline-offset-4";
const names = Object.fromEntries(sources.map(([name]) => [name, getProvider(name)?.title ?? name]));

export default function PricesPage() {
  return (
    <main className="mx-auto w-full max-w-5xl px-4 pt-10 pb-16 text-slate-300 sm:px-8 sm:pt-16">
      <JsonLd data={breadcrumbs([{ name: "Home", path: "/" }, { name: "Model prices", path: "/prices" }])} />
      <h1 className="text-3xl font-semibold text-white sm:text-5xl">Model prices</h1>
      <p className="mt-4 max-w-2xl text-lg">
        {models} models from {sources.length} providers, read from the providers&apos; own pages and compared with them every
        day. Published {day(priceList.published)}.
      </p>
      <PriceSearch names={names} />

      <h2 id="providers" className="mt-14 scroll-mt-20 text-2xl font-semibold text-white">All prices by provider</h2>
      <div className="mt-4 overflow-x-auto" tabIndex={0} role="region" aria-label="Providers">
        <table className="w-full text-left text-sm">
          <thead className="border-b border-slate-700 text-white">
            <tr>
              <th scope="col" className="py-2 pr-4 font-semibold">Provider</th>
              <th scope="col" className="py-2 pr-4 text-right font-semibold">Models</th>
              <th scope="col" className="py-2 pr-4 font-semibold">Checked</th>
              <th scope="col" className="py-2 font-semibold">Source</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-slate-800">
            {sources.map(([name, { checked, source, models }]) => (
              <tr key={name} id={name} className="scroll-mt-20">
                <th scope="row" className="py-2 pr-4 font-normal">
                  <Link className={link} href={`/docs/providers/${name}#prices`}>{names[name]}</Link>
                </th>
                <td className="py-2 pr-4 text-right tabular-nums">{Object.keys(models).length}</td>
                <td className="py-2 pr-4 whitespace-nowrap">{day(checked)}</td>
                <td className="py-2">
                  <a className="underline underline-offset-4" href={source}>{new URL(source).hostname}</a>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="mt-4 max-w-2xl text-sm text-slate-400">
        Taxes, discounts you negotiated and priority service aren&apos;t included. Where a provider charges more at some hours,
        the higher price is listed.
      </p>

      <h2 id="use" className="mt-14 scroll-mt-20 text-2xl font-semibold text-white">Use them</h2>
      <p className="mt-3 max-w-2xl">
        RelayOrb fetches the list every day, so you don&apos;t type prices into a configuration.{" "}
        <Link className={link} href="/docs/configuration#prices">How prices work</Link>. Anything else can use it too:{" "}
        <a className={`${link} break-all`} href="/prices/v2.json">{priceListUrl}</a>. Amounts are in millionths of a dollar.
      </p>
      <div className="mt-4 max-w-2xl">
        <CodeBlock title="What each of your models costs" code={priceCommands} snippetId="prices_commands" />
      </div>
    </main>
  );
}

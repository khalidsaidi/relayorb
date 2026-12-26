"use client";

import Link from "next/link";
import { useState } from "react";
import { pricesOn } from "@/lib/pricesOn";

type Prices = { input_micros_per_million?: number; output_micros_per_million?: number; media?: object };
type Model = { prices: Prices; changes?: { from: string; prices: Prices }[] };
type List = { published: string; providers: Record<string, { models: Record<string, Model> }> };
type Row = { provider: string; model: string; prices: Prices };

const shown = 40;

const usd = (micros?: number) =>
  micros === undefined
    ? ""
    : `$${(micros / 1e6).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 })}`;

/** Finds models in the whole list, which is loaded when someone starts to search. */
export function PriceSearch({ names }: { names: Record<string, string> }) {
  const [rows, setRows] = useState<Row[]>();
  const [failed, setFailed] = useState(false);
  const [query, setQuery] = useState("");

  async function load() {
    if (rows) return;
    try {
      const response = await fetch("/prices/v2.json");
      const list: List = await response.json();
      setRows(
        Object.entries(list.providers).flatMap(([provider, { models }]) =>
          Object.entries(models).map(([model, entry]) => ({ provider, model, prices: pricesOn(entry, list.published) })),
        ),
      );
      setFailed(false);
    } catch {
      setFailed(true);
    }
  }

  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const found = words.length
    ? (rows ?? [])
        .filter(({ provider, model }) => {
          const text = `${names[provider]} ${provider} ${model}`.toLowerCase();
          return words.every(word => text.includes(word));
        })
        .sort((a, b) => (a.prices.output_micros_per_million ?? 0) - (b.prices.output_micros_per_million ?? 0))
    : [];

  return (
    <div className="mt-8">
      <label htmlFor="model" className="font-semibold text-white">Find a model</label>
      <input
        id="model"
        type="search"
        value={query}
        onFocus={load}
        onChange={event => {
          setQuery(event.target.value);
          load();
        }}
        placeholder="kimi k3"
        autoComplete="off"
        spellCheck={false}
        className="mt-2 block w-full max-w-md rounded-lg border border-slate-600 bg-[#0a1120] px-3.5 py-2.5 text-white placeholder:text-slate-500"
      />
      <p className="mt-2 text-sm text-slate-400" role="status">
        {failed
          ? "The price list didn’t load. Type again to retry."
          : words.length > 0 && rows
            ? found.length === 0
              ? "No model has all of these words in its name."
              : `${found.length} found${found.length > shown ? `, the ${shown} cheapest shown` : ", cheapest first"}`
            : "Dollars per million tokens"}
      </p>
      {found.length > 0 && (
        <div className="mt-4 overflow-x-auto" tabIndex={0} role="region" aria-label="Models found">
          <table className="w-full text-left text-sm text-slate-300">
            <thead className="border-b border-slate-700 text-white">
              <tr>
                <th scope="col" className="py-2 pr-4 font-semibold">Model</th>
                <th scope="col" className="py-2 pr-4 font-semibold">Provider</th>
                <th scope="col" className="py-2 pr-4 text-right font-semibold">Input</th>
                <th scope="col" className="py-2 text-right font-semibold">Output</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-slate-800">
              {found.slice(0, shown).map(({ provider, model, prices }) => (
                <tr key={`${provider} ${model}`}>
                  <td className="py-2 pr-4 text-slate-100"><code className="break-all">{model}</code></td>
                  <td className="py-2 pr-4">
                    <Link className="underline underline-offset-4" href={`/docs/providers/${provider}#prices`}>{names[provider]}</Link>
                  </td>
                  <td className="py-2 pr-4 text-right tabular-nums">{usd(prices.input_micros_per_million)}</td>
                  <td className="py-2 text-right tabular-nums">
                    {prices.output_micros_per_million === undefined && prices.media ? "see provider" : usd(prices.output_micros_per_million)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

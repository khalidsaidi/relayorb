import { day, otherPrices, usd, type PriceSource, type Prices, type Rates } from "@/lib/prices";

const count = (value?: number) => value?.toLocaleString("en-US") ?? "";

function Price({ prices, rate }: { prices: Prices; rate: keyof Rates }) {
  const long = prices.long_context;
  const batch = prices.batch?.[rate];
  return (
    <td className="px-3 py-2 text-right align-top tabular-nums">
      {usd(prices[rate])}
      {long?.[rate] !== undefined && (
        <span className="block text-xs text-slate-400">
          {usd(long[rate])} above {count(long.above_input_tokens)}
        </span>
      )}
      {batch !== undefined && batch !== prices[rate] && (
        <span className="block text-xs text-slate-400">{usd(batch)} in a batch</span>
      )}
    </td>
  );
}

const rates: [title: string, rate: keyof Rates][] = [
  ["Input", "input_micros_per_million"],
  ["Output", "output_micros_per_million"],
  ["Cached input", "cache_read_micros_per_million"],
  ["Cache write", "cache_write_micros_per_million"],
  ["1-hour cache write", "cache_write_1h_micros_per_million"],
];

/** Prices of one provider's models, in dollars per million tokens. Empty columns are left out. */
export function PriceTable({ provider, name }: { provider: PriceSource; name: string }) {
  const models = Object.entries(provider.models);
  const used = rates.filter(([, rate]) => models.some(([, model]) => model.prices[rate] !== undefined));
  const hasOther = models.some(([, model]) => otherPrices(model.prices).length > 0);
  const head = "px-3 py-2 text-right font-medium";
  return (
    <div className="mt-4 max-h-[40rem] overflow-auto rounded-lg border border-slate-800" tabIndex={0} role="region" aria-label={`${name} prices`}>
      <table className="w-full text-left text-sm whitespace-nowrap text-slate-300">
        <thead className="sticky top-0 bg-slate-900 text-xs text-slate-300">
          <tr>
            <th scope="col" className="px-3 py-2 font-medium">Model</th>
            {used.map(([title]) => <th key={title} scope="col" className={head}>{title}</th>)}
            {hasOther && <th scope="col" className="px-3 py-2 font-medium">Other prices</th>}
            <th scope="col" className={head}>Context</th>
            <th scope="col" className={head}>Max output</th>
          </tr>
        </thead>
        <tbody className="divide-y divide-slate-800">
          {models.map(([id, model]) => (
            <tr key={id}>
              <th scope="row" className="px-3 py-2 align-top font-normal text-slate-100">
                <code>{id}</code>
                {model.changes?.map(change => (
                  <span key={change.from} className="block text-xs text-amber-200">
                    From {day(change.from)}: {usd(change.prices.input_micros_per_million)} input,{" "}
                    {usd(change.prices.output_micros_per_million)} output
                  </span>
                ))}
                {model.checked && (
                  <span className="block text-xs text-amber-200">Last matched its source on {day(model.checked)}</span>
                )}
              </th>
              {used.map(([title, rate]) => <Price key={title} prices={model.prices} rate={rate} />)}
              {hasOther && (
                <td className="px-3 py-2 align-top text-xs">
                  {otherPrices(model.prices).map(text => <span key={text} className="block">{text}</span>)}
                </td>
              )}
              <td className="px-3 py-2 text-right align-top tabular-nums">{count(model.context_tokens)}</td>
              <td className="px-3 py-2 text-right align-top tabular-nums">{count(model.max_output_tokens)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

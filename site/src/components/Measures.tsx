import { measures } from "@/lib/measured";

export function Measures() {
  return (
    <dl className="grid gap-x-12 gap-y-8 sm:grid-cols-2 lg:grid-cols-4">
      {measures.map(({ title, note, value, format }) => (
        <div key={title} className="flex flex-col">
          <dt className="font-semibold text-white">{title}</dt>
          <dd className="order-first text-3xl font-semibold text-cyan-200 tabular-nums">{format(value)}</dd>
          <dd className="mt-1 text-sm text-slate-400">{note}</dd>
        </div>
      ))}
    </dl>
  );
}

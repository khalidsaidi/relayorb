import { measures } from "@/lib/measured";

export function Measures() {
  return (
    <dl className="grid gap-x-12 gap-y-10 sm:grid-cols-2 lg:grid-cols-4">
      {measures.map(({ title, note, value, format }) => (
        <div key={title} className="flex flex-col">
          <dt className="mt-2 font-semibold">{title}</dt>
          <dd className="wide order-first text-4xl tabular-nums sm:text-5xl">{format(value)}</dd>
          <dd className="mt-1 text-sm text-soft">{note}</dd>
        </div>
      ))}
    </dl>
  );
}

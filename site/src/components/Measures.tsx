import { measures } from "@/lib/versus";

/** Pairs of bars. Each pair has its own scale, because the units differ. */
export function Measures() {
  return (
    <div className="grid gap-x-12 gap-y-9 sm:grid-cols-2">
      {measures.map(({ title, note, ours, theirs, format }) => {
        const most = Math.max(ours, theirs);
        const bar = (name: string, value: number, color: string) => (
          <div className="grid grid-cols-[5.5rem_minmax(0,1fr)] items-center gap-x-3">
            <dt className="text-sm text-slate-300">{name}</dt>
            <dd className="flex items-center gap-2.5">
              <span className={`h-3.5 min-w-1 rounded-r ${color}`} style={{ width: `${(value / most) * 72}%` }} />
              <span className="shrink-0 text-sm font-medium text-white tabular-nums">{format(value)}</span>
            </dd>
          </div>
        );
        return (
          <section key={title}>
            <h3 className="font-semibold text-white">{title}</h3>
            <p className="text-sm text-slate-400">{note}</p>
            <dl className="mt-3 grid gap-2">
              {bar("RelayOrb", ours, "bg-cyan-300")}
              {bar("LiteLLM", theirs, "bg-slate-500")}
            </dl>
          </section>
        );
      })}
    </div>
  );
}

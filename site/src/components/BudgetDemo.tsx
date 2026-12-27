"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { clsx } from "clsx";

/* Money is in hundredths of a cent. */
const BUDGET = 10_000;
/** The most one request could cost, which is what gets set aside. */
const MOST = 400;
const COUNT = 100;
/** The bar goes this far, so that spending without a gateway fits too. */
const SCALE = 26_000;

/** What each request really costs: always the same numbers, from 1.2 to 3.6 cents. */
const costs = Array.from({ length: COUNT }, (_, at) => 120 + ((at * 7_919 + 131) % 241));

type Orb = "waiting" | "held" | "paid" | "refused";
type State = { orbs: Orb[]; spent: number };
const nothing: State = { orbs: Array(COUNT).fill("waiting"), spent: 0 };

const heldBy = (orbs: Orb[]) => orbs.filter(orb => orb === "held").length * MOST;
const dollars = (amount: number) => `$${(amount / 10_000).toFixed(2)}`;

/** The rule that RelayOrb has: a request goes out only if the most it could cost still fits. */
function send({ orbs, spent }: State, at: number, guarded: boolean): State {
  const fits = !guarded || spent + heldBy(orbs) + MOST <= BUDGET;
  return { spent, orbs: orbs.with(at, fits ? "held" : "refused") };
}

function settle({ orbs, spent }: State, at: number): State {
  return orbs[at] === "held" ? { spent: spent + costs[at], orbs: orbs.with(at, "paid") } : { orbs, spent };
}

const looks: Record<Orb, string> = {
  waiting: "scale-50 bg-white/25",
  held: "bg-aqua/25 ring-2 ring-aqua ring-inset",
  paid: "bg-aqua",
  refused: "scale-[.6] ring-2 ring-coral ring-inset",
};

export function BudgetDemo() {
  const [guarded, setGuarded] = useState(true);
  const [state, setState] = useState(nothing);
  const [busy, setBusy] = useState(false);
  const timer = useRef<ReturnType<typeof setInterval>>(undefined);

  const run = useCallback((from: number, guarded: boolean) => {
    clearInterval(timer.current);
    let now: State = { orbs: nothing.orbs, spent: from };
    let step = 0;
    const next = () => {
      now = step < COUNT ? send(now, step, guarded) : settle(now, step - COUNT);
      step += 1;
    };
    if (matchMedia("(prefers-reduced-motion: reduce)").matches) {
      while (step < 2 * COUNT) next();
      setState(now);
      return;
    }
    setBusy(true);
    let pause = 0;
    timer.current = setInterval(() => {
      // A moment to see what is set aside, before the real costs are known.
      if (step === COUNT && pause++ < 22) return;
      for (let i = 0; i < 3 && step < 2 * COUNT; i++) next();
      setState(now);
      if (step === 2 * COUNT) {
        clearInterval(timer.current);
        setBusy(false);
      }
    }, 33);
  }, []);

  useEffect(() => {
    const first = setTimeout(() => run(0, true), 700);
    return () => {
      clearTimeout(first);
      clearInterval(timer.current);
    };
  }, [run]);

  const { orbs, spent } = state;
  const held = heldBy(orbs);
  const refused = orbs.filter(orb => orb === "refused").length;
  const sent = orbs.filter(orb => orb === "held" || orb === "paid").length;
  const over = Math.max(0, spent - BUDGET);
  const part = (amount: number) => `${(amount / SCALE) * 100}%`;

  const choose = (guarded: boolean) => {
    setGuarded(guarded);
    run(0, guarded);
  };

  return (
    <figure className="rounded-2xl bg-deep p-5 text-white sm:p-9">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <figcaption className="text-lg font-semibold sm:text-xl">100 requests at once, on a $1 budget</figcaption>
        <div className="flex rounded-lg bg-white/10 p-1 text-sm font-medium" role="group" aria-label="What is in front of the models">
          {[true, false].map(choice => (
            <button
              key={String(choice)}
              type="button"
              aria-pressed={guarded === choice}
              onClick={() => choose(choice)}
              className={clsx("rounded-md px-3 py-1.5", guarded === choice ? "bg-white text-deep" : "text-white/80 hover:text-white")}
            >
              {choice ? "With RelayOrb" : "Without"}
            </button>
          ))}
        </div>
      </div>

      <div className="mt-7 grid grid-cols-[repeat(20,minmax(0,1fr))] gap-1 sm:grid-cols-[repeat(25,minmax(0,1fr))] sm:gap-2" aria-hidden="true">
        {orbs.map((orb, at) => (
          <span key={at} className={clsx("mx-auto aspect-square w-full max-w-6 rounded-full transition duration-300", looks[orb])} />
        ))}
      </div>

      <div className="relative mt-12" aria-hidden="true">
        <div className="flex h-9 overflow-hidden rounded-md bg-white/10 sm:h-11">
          <div className="bg-aqua" style={{ width: part(spent - over) }} />
          <div className="bg-coral" style={{ width: part(over) }} />
          <div
            className="bg-[repeating-linear-gradient(135deg,#19d3c0_0_2px,transparent_2px_7px)]"
            style={{ width: part(Math.min(held, SCALE - spent)) }}
          />
        </div>
        <div className="absolute -top-7 -bottom-2 border-l-2 border-white" style={{ left: part(BUDGET) }}>
          <span className="-mt-1 block pl-2 text-sm font-semibold whitespace-nowrap">$1.00 limit</span>
        </div>
      </div>

      <div className="mt-6 flex flex-wrap items-end justify-between gap-x-8 gap-y-5">
        <dl className="flex flex-wrap gap-x-8 gap-y-3 tabular-nums">
          {[
            ["Spent", dollars(spent), over > 0 && "text-coral"],
            ["Set aside", dollars(held), false],
            ["Sent", sent, false],
            ["Refused", refused, false],
          ].map(([name, value, colour]) => (
            <div key={String(name)} className="min-w-16">
              <dt className="text-sm text-white/70">{name}</dt>
              <dd className={clsx("text-2xl font-semibold", colour)}>{value}</dd>
            </div>
          ))}
        </dl>
        <button
          type="button"
          disabled={busy}
          onClick={() => run(spent, guarded)}
          className="rounded-lg bg-aqua px-4 py-2.5 font-semibold text-deep hover:bg-white disabled:opacity-50"
        >
          Send 100 more
        </button>
      </div>
      <p className="mt-6 max-w-2xl text-white/75" role="status">
        {busy
          ? "Sending."
          : over > 0
            ? `Every request went out, and the budget is ${dollars(over)} over.`
            : refused > 0
              ? "The most each request could cost is set aside before it leaves. What doesn’t fit is never sent, and what wasn’t used is free again."
              : "Ready."}
      </p>
    </figure>
  );
}

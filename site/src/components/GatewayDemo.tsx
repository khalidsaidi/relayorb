"use client";

import { useState } from "react";
import { clsx } from "clsx";

export type Target = {
  /** The name a client sends. */
  model: string;
  /** What to call it on the button. */
  label: string;
  /** Who answers. */
  who: string;
  /** How it gets there. */
  how: string;
  cost: string;
};

/** The same call to different models: only the name changes. */
export function GatewayDemo({ targets, tokens }: { targets: Target[]; tokens: string }) {
  const [chosen, setChosen] = useState(targets[0]);
  return (
    <figure className="rounded-2xl bg-deep p-5 text-white sm:p-9">
      <figcaption className="text-lg font-semibold sm:text-xl">Change the name, keep the code</figcaption>
      <div className="mt-5 flex flex-wrap gap-2" role="group" aria-label="What to call">
        {targets.map(target => (
          <button
            key={target.model}
            type="button"
            aria-pressed={target === chosen}
            onClick={() => setChosen(target)}
            className={clsx("rounded-lg px-3.5 py-2 font-medium", target === chosen ? "bg-aqua text-deep" : "bg-white/10 hover:bg-white/20")}
          >
            {target.label}
          </button>
        ))}
      </div>

      <div className="mt-6 grid gap-7 lg:grid-cols-[minmax(0,7fr)_minmax(0,5fr)] lg:gap-12">
        <pre className="overflow-x-auto rounded-xl bg-black/30 p-4 text-[.8rem] leading-7 sm:p-6 sm:text-[.95rem]" tabIndex={0}>
          <code>
            {`client = OpenAI(\n    base_url="http://127.0.0.1:8787/v1",\n    api_key="YOUR_RELAYORB_KEY",\n)\nclient.chat.completions.create(\n    model=`}
            <mark key={chosen.model} className="rounded bg-aqua px-1 py-0.5 text-deep">{`"${chosen.model}"`}</mark>
            {`,\n    messages=messages,\n)`}
          </code>
        </pre>
        <dl className="grid content-center gap-5" aria-live="polite">
          {[
            ["Who answers", chosen.who],
            ["How it gets there", chosen.how],
            [`Cost of ${tokens}`, chosen.cost],
          ].map(([name, value]) => (
            <div key={name}>
              <dt className="text-sm text-white/70">{name}</dt>
              <dd className="mt-0.5 text-lg font-semibold">{value}</dd>
            </div>
          ))}
        </dl>
      </div>
    </figure>
  );
}

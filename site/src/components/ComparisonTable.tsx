import { comparison, comparisonDate } from "@/lib/site";

export function ComparisonTable() {
  return (
    <>
      <p className="mt-3 max-w-2xl text-slate-300">
        LiteLLM is broader and more mature. RelayOrb is smaller to run and stricter about spending. Choose LiteLLM for
        many providers, several instances, SSO or guardrails. Choose RelayOrb when a small team wants firm budgets
        without running a database.
      </p>
      <div className="mt-5 overflow-x-auto" tabIndex={0} role="region" aria-label="RelayOrb and LiteLLM compared">
        <table className="w-full min-w-[40rem] text-left text-sm">
          <thead className="border-b border-slate-700 text-white">
            <tr>
              <td className="w-1/4 py-2 pr-4" />
              <th scope="col" className="w-3/8 py-2 pr-4 font-semibold">RelayOrb</th>
              <th scope="col" className="w-3/8 py-2 font-semibold">LiteLLM Proxy</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-slate-800 align-top text-slate-300">
            {comparison.map(([topic, relayorb, litellm]) => (
              <tr key={topic}>
                <th scope="row" className="py-2.5 pr-4 font-medium text-white">{topic}</th>
                <td className="py-2.5 pr-4">{relayorb}</td>
                <td className="py-2.5">{litellm}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="mt-3 text-sm text-slate-400">
        Checked against{" "}
        <a className="underline underline-offset-4" href="https://docs.litellm.ai/docs/">LiteLLM&apos;s docs</a> and source,
        version 1.115, on {comparisonDate}.
      </p>
    </>
  );
}

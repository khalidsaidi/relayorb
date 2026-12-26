import Link from "next/link";
import { CodeBlock } from "@/components/CodeBlock";
import { ComparisonTable } from "@/components/ComparisonTable";
import { pageMetadata } from "@/components/DocPage";
import { JsonLd } from "@/components/JsonLd";
import { Measures } from "@/components/Measures";
import { breadcrumbs } from "@/lib/seo";
import { importCommand, links } from "@/lib/site";
import { budgetRows, measured, speedRows, startRows } from "@/lib/versus";

const title = "RelayOrb vs LiteLLM Proxy, measured";
const description =
  "Start time, memory, latency, throughput and budget overspend of RelayOrb and LiteLLM Proxy in the same test, what each can do, and where LiteLLM is better.";

export const metadata = pageMetadata("/litellm", title, description);

const link = "text-cyan-200 underline underline-offset-4";
const heading = "mt-14 scroll-mt-20 text-2xl font-semibold text-white";

function Results({ name, rows }: { name: string; rows: { name: string; values: string[] }[] }) {
  return (
    <div className="mt-4 overflow-x-auto" tabIndex={0} role="region" aria-label={name}>
      <table className="w-full min-w-[44rem] text-left text-sm">
        <thead className="border-b border-slate-700 text-white">
          <tr>
            <td className="w-1/4 py-2 pr-4" />
            {["RelayOrb, SQLite", "RelayOrb, 3 gateways", "LiteLLM"].map(column => (
              <th key={column} scope="col" className="w-1/4 py-2 pr-4 font-semibold">{column}</th>
            ))}
          </tr>
        </thead>
        <tbody className="divide-y divide-slate-800 align-top text-slate-300">
          {rows.map(row => (
            <tr key={row.name}>
              <th scope="row" className="py-2.5 pr-4 font-medium text-white first-letter:uppercase">{row.name}</th>
              {row.values.map((value, index) => <td key={index} className="py-2.5 pr-4 whitespace-pre-line tabular-nums">{value}</td>)}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export default function LitellmPage() {
  return (
    <main className="mx-auto w-full max-w-5xl px-4 pt-10 pb-16 text-slate-300 sm:px-8 sm:pt-16">
      <JsonLd data={breadcrumbs([{ name: "Home", path: "/" }, { name: "RelayOrb vs LiteLLM", path: "/litellm" }])} />
      <h1 className="text-3xl font-semibold text-white sm:text-5xl">RelayOrb vs LiteLLM</h1>
      <p className="mt-4 max-w-2xl text-lg">
        LiteLLM does more and has been around longer. RelayOrb is easier to run, much lighter, and stricter about budgets.
      </p>

      <h2 id="choose" className={heading}>Which one to choose</h2>
      <div className="mt-4 grid gap-8 sm:grid-cols-2">
        <div>
          <h3 className="font-semibold text-white">Choose LiteLLM for</h3>
          <ul className="mt-2 list-disc space-y-1.5 pl-5">
            <li>providers that RelayOrb doesn&apos;t have</li>
            <li>guardrails, an MCP gateway, agents, video or realtime audio</li>
            <li>routing by latency or cost, or a semantic cache</li>
            <li>budgets for organizations, tags or your own customers</li>
            <li>a project with a long record and a large community</li>
          </ul>
        </div>
        <div>
          <h3 className="font-semibold text-white">Choose RelayOrb for</h3>
          <ul className="mt-2 list-disc space-y-1.5 pl-5">
            <li>one file to run, with no database server</li>
            <li>budgets that hold when clients hang up and gateways crash</li>
            <li>Claude Code and Codex under a budget in one command</li>
            <li>single sign-on and an audit log without a license</li>
            <li>more requests on smaller machines</li>
          </ul>
        </div>
      </div>

      <h2 id="measured" className={heading}>Measured</h2>
      <p className="mt-3 mb-8 max-w-2xl">
        Tested on {new Date(measured.date).toLocaleDateString("en-US", { dateStyle: "long", timeZone: "UTC" })} with LiteLLM{" "}
        {measured.litellm}. Every gateway got the same 4 virtual cores of a {measured.cpu}, and the same fake provider on 4 others.
      </p>
      <Measures />

      <h3 className="mt-12 text-lg font-semibold text-white">Starting</h3>
      <Results name="Starting" rows={startRows} />
      <p className="mt-3 max-w-2xl text-sm text-slate-400">
        Images are counted uncompressed, with the databases that each setup needs.
      </p>

      <h3 className="mt-12 text-lg font-semibold text-white">Speed</h3>
      <Results name="Speed" rows={speedRows} />
      <p className="mt-3 max-w-2xl text-sm text-slate-400">
        Requests finished, then the delay that the gateway added at the median and for the slowest 5%. Each request has a key
        with a budget. Answers from the fake provider take the time shown.
      </p>

      <h3 className="mt-12 text-lg font-semibold text-white">Budgets</h3>
      <Results name="Budgets" rows={budgetRows} />
      <p className="mt-3 max-w-2xl text-sm text-slate-400">
        Clients send requests until a budget of $0.60 or $2 refuses them. The fake provider keeps its own bill, so this is what
        a real one would have charged, whatever the gateway recorded. It charges for what it generated before a client hung up.
        Money left is what no longer covered the most that one more request could cost. RelayOrb counts a high estimate for a
        request that a client drops, so that case leaves the most unused. After a kill, it counts what was running in full.
      </p>
      <p className="mt-3 max-w-2xl text-sm text-slate-400">
        Correction, December 26, 2026: this page said that LiteLLM spent 12 times the budget when clients hang up. Our fake
        provider was wrong. It billed for more text than it sent, so LiteLLM couldn&apos;t see the cost. We fixed it and ran all
        budget tests again.
      </p>

      <h3 className="mt-12 text-lg font-semibold text-white">How each was set up</h3>
      <ul className="mt-3 max-w-2xl list-disc space-y-1.5 pl-5">
        <li>
          LiteLLM ran as its <a className={link} href="https://docs.litellm.ai/docs/proxy/prod">production guide</a> says for one
          machine: its official image, PostgreSQL, Redis and one worker for each core.
        </li>
        <li>RelayOrb ran once with SQLite, and once as three gateways that share a PostgreSQL database and the same cores.</li>
        <li>A fake provider shows the gateways&apos; own cost. With a real model, answers take seconds, and a delay of some milliseconds doesn&apos;t matter to most people.</li>
      </ul>
      <p className="mt-4 mb-3 max-w-2xl">
        You can repeat it on any Linux machine with Docker and 8 cores. It takes about an hour.
      </p>
      <CodeBlock
        title="Run the test"
        code={"git clone https://github.com/khalidsaidi/relayorb && cd relayorb\npython3 tests/vs-litellm/run.py"}
        snippetId="vs_litellm"
      />
      <p className="mt-3 text-sm">
        <a className={link} href={`${links.github}/tree/main/tests/vs-litellm`}>Source of the test</a>
      </p>

      <h2 id="features" className={heading}>What each can do</h2>
      <ComparisonTable />

      <h2 id="switch" className={heading}>Try your own setup</h2>
      <p className="mt-3 mb-4 max-w-2xl">
        The import reads LiteLLM and changes nothing there.{" "}
        <Link className={link} href="/docs/switch-from-litellm">The switching guide</Link> has the details.
      </p>
      <CodeBlock title="Convert a LiteLLM setup" code={importCommand} snippetId="litellm_import" />
    </main>
  );
}

import { Measures } from "@/components/Measures";
import { budgetRows, measured, speedRows, startRows } from "@/lib/measured";
import type { Metadata } from "next";
import Link from "next/link";
import { JsonLd } from "@/components/JsonLd";
import results from "@/data/test-results.json";
import { breadcrumbs } from "@/lib/seo";

type Row = Record<string, string>;

const title = "RelayOrb test results: live providers, agents and MCP servers";
const description = `RelayOrb ${results.version} tested with live model providers, Claude Code and Codex, 7 real MCP servers and 10 stress tests. Includes bugs found and what is not tested yet.`;

export const metadata: Metadata = {
  title: { absolute: title },
  description,
  alternates: { canonical: "/testing" },
  openGraph: { url: "/testing", title, description, type: "article", images: ["/og-image.png"] },
  twitter: { card: "summary_large_image", title, description, images: ["/og-image.png"] },
};

/** Render `code` spans in plain strings from the results file. */
function Ticks({ text }: { text: string }) {
  return (
    <>
      {text.split("`").map((part, i) =>
        i % 2 === 1 ? (
          <code key={i} className="text-cyan-100">
            {part}
          </code>
        ) : (
          part
        ),
      )}
    </>
  );
}

function Cell({ value }: { value: string }) {
  const tone =
    value === "pass" || /^\d+\/\d+/.test(value) && value.split(" ")[0].split("/")[0] === value.split(" ")[0].split("/")[1]
      ? "text-emerald-300"
      : value === "skipped" || value === "-" || value === "not live tested"
        ? "text-slate-400"
        : "text-rose-300";
  return <td className={`px-3 py-2 text-sm whitespace-nowrap ${tone}`}>{value}</td>;
}

function Table({ head, rows, keys, status = 0 }: { head: string[]; rows: Row[]; keys: string[]; status?: number }) {
  return (
    <div className="mt-4 overflow-x-auto rounded-lg border border-slate-700" tabIndex={0} role="region" aria-label={head.join(", ")}>
      <table className="w-full min-w-[36rem] text-left">
        <thead className="border-b border-slate-800 text-sm text-white">
          <tr>
            {head.map(h => (
              h ? <th key={h} className="px-3 py-2 font-medium">{h}</th> : <td key={h} />
            ))}
          </tr>
        </thead>
        <tbody className="divide-y divide-slate-800">
          {rows.map((row, i) => (
            <tr key={i}>
              {keys.map((k, j) =>
                j < keys.length - status ? (
                  <td key={k} className="px-3 py-2 align-top text-sm whitespace-pre-line text-slate-300">
                    <Ticks text={row[k] ?? ""} />
                  </td>
                ) : (
                  <Cell key={k} value={row[k] ?? "-"} />
                ),
              )}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

const wide = ({ name, values: [one, three] }: { name: string; values: string[] }) => ({ name, one, three });

export default function TestingPage() {
  const p = results.platforms;
  const summaryRows = Object.entries(results.summary).map(([name, row]) => ({ name, ...(row as Row) }));
  return (
    <div className="relative min-h-screen text-slate-100">
      <JsonLd data={breadcrumbs([{ name: "Home", path: "/" }, { name: "Test results", path: "/testing" }])} />
      <main className="mx-auto w-full max-w-5xl px-4 pt-10 pb-16 sm:px-8 sm:pt-16">
        <h1 className="text-3xl font-semibold sm:text-5xl">Test results</h1>
        <p className="mt-4 max-w-3xl text-lg text-slate-300">
          What was tested, on which systems, and what wasn&apos;t.
        </p>

        <section className="mt-10">
          <h2 className="text-2xl font-semibold">LLM gateway</h2>
          <p className="mt-3 max-w-3xl text-slate-300">
            RelayOrb {results.gateway.version}, tested with real providers on {results.gateway.date}, on Linux x64. The
            automated tests, which use stand-ins for the providers, run on Linux, macOS and Windows for every change.
          </p>
          <Table
            head={["Test", "What was checked", "Result"]}
            rows={results.gateway.tests}
            keys={["test", "detail", "result"]}
            status={1}
          />
        </section>

        <section id="measured" className="mt-14 scroll-mt-20">
          <h2 className="text-2xl font-semibold">Speed and budgets</h2>
          <p className="mt-3 mb-8 max-w-3xl text-slate-300">
            Measured on {new Date(measured.date).toLocaleDateString("en-US", { dateStyle: "long", timeZone: "UTC" })}, on 4
            virtual cores of a {measured.cpu}. A fake provider ran on 4 others.
          </p>
          <Measures />
          <h3 className="mt-10 text-lg font-semibold">Start and speed</h3>
          <p className="mt-2 max-w-3xl text-sm text-slate-400">
            Speed is requests finished, then the delay that the gateway added at the median and for the slowest 5%. Every
            request has a key with a budget.
          </p>
          <Table head={["", "One gateway, SQLite", "Three gateways, PostgreSQL"]} rows={[...startRows, ...speedRows].map(wide)} keys={["name", "one", "three"]} status={0} />
          <h3 className="mt-10 text-lg font-semibold">Budgets</h3>
          <p className="mt-2 max-w-3xl text-sm text-slate-400">
            Clients send requests until a budget of $0.60 or $2 refuses them. The fake provider keeps its own bill, so this is
            what a real one would have charged. RelayOrb counts a high estimate for a request that a client drops, so that case
            leaves the most unused.
          </p>
          <Table head={["", "One gateway, SQLite", "Three gateways, PostgreSQL"]} rows={budgetRows.map(wide)} keys={["name", "one", "three"]} status={0} />
        </section>

        <h2 className="mt-14 text-3xl font-semibold">MCP recorder</h2>
        <p className="mt-4 max-w-3xl text-slate-300">
          RelayOrb {results.version}, tested {results.date} on {p.join(", ")}. The numbers below come from the{" "}
          <a className="text-cyan-200 underline underline-offset-4" href="https://github.com/khalidsaidi/relayorb/tree/main/tests/compat">
            compatibility suite
          </a>{" "}
          running on GitHub&apos;s machines.{" "}
          <a className="text-cyan-200 underline underline-offset-4" href={results.run_url}>
            See the full CI logs
          </a>
          .
        </p>

        <section className="mt-10">
          <h3 className="text-2xl font-semibold">Summary</h3>
          <Table head={["", ...p]} rows={summaryRows} keys={["name", ...p]} status={p.length} />
        </section>

        <section className="mt-12">
          <h3 className="text-2xl font-semibold">Real MCP servers</h3>
          <p className="mt-3 max-w-3xl text-slate-300">Each server goes through every step:</p>
          <ul className="mt-3 list-disc space-y-1 pl-6 text-sm text-slate-300">
            {results.steps.map(s => (
              <li key={s.step}>
                <strong className="text-slate-100">{s.step}</strong>: <Ticks text={s.meaning} />
              </li>
            ))}
          </ul>
          <Table
            head={["Server", "Runtime", "Exercises", ...p]}
            rows={results.servers as Row[]}
            keys={["package", "runtime", "covers", ...p]}
            status={p.length}
          />
          <p className="mt-3 max-w-3xl text-sm text-slate-400">
            <code>time</code> and <code>github</code> return live data (the clock, star counts), so differences are
            expected there; they pass when RelayOrb runs cleanly and pinpoints the changed call. The GitHub server runs
            in Docker, so it is tested on Linux only.
          </p>
        </section>

        <section className="mt-12">
          <h3 className="text-2xl font-semibold">Stress tests</h3>
          <Table
            head={["Test", "What happened", ...p]}
            rows={results.stress as Row[]}
            keys={["test", "detail", ...p]}
            status={p.length}
          />
          <p className="mt-3 text-sm text-slate-400">SIGTERM and SIGKILL do not exist on Windows, so those two are skipped there.</p>
        </section>

        <section className="mt-12">
          <h3 className="text-2xl font-semibold">Real agents</h3>
          <Table
            head={["Agent", "Setup", "Result", "Date"]}
            rows={results.agents as Row[]}
            keys={["agent", "setup", "result", "date"]}
            status={0}
          />
        </section>

        {"findings" in results && results.findings.length > 0 && (
          <section className="mt-12">
            <h3 className="text-2xl font-semibold">Compatibility notes</h3>
            <p className="mt-1 text-sm text-slate-400">Found while testing agents. Not RelayOrb bugs.</p>
            <ul className="mt-3 list-disc space-y-2 pl-6 text-sm text-slate-300">
              {results.findings.map(x => (
                <li key={x}>
                  <Ticks text={x} />
                </li>
              ))}
            </ul>
          </section>
        )}

        {"soak" in results && results.soak && (
          <section className="mt-12">
            <h3 className="text-2xl font-semibold">Soak test</h3>
            <p className="mt-3 max-w-3xl text-slate-300">
              One recording ({results.soak.relayorb}) kept busy for {results.soak.minutes} minutes: {results.soak.calls.toLocaleString("en-US")} calls
              ({results.soak.large_responses.toLocaleString("en-US")} with 200 KB responses,{" "}
              {results.soak.notifications.toLocaleString("en-US")} notifications).{" "}
              {results.soak.recorded_calls.toLocaleString("en-US")} of {results.soak.calls.toLocaleString("en-US")} recorded.
              Memory: {results.soak.rss_mb_after_warmup} MB after warm-up, {results.soak.rss_mb_end} MB at the end.
              Recordings database: {results.soak.db_mb} MB.{" "}
              <span className={results.soak.passed ? "text-emerald-300" : "text-rose-300"}>
                {results.soak.passed ? "pass" : "FAIL"}
              </span>
            </p>
          </section>
        )}

        <section className="mt-12 grid gap-6 md:grid-cols-2">
          <div className="rounded-lg border border-slate-700 p-5">
            <h3 className="text-xl font-semibold">Bugs this suite found</h3>
            <p className="mt-1 text-sm text-slate-400">All fixed.</p>
            <ul className="mt-3 list-disc space-y-2 pl-5 text-sm text-slate-300">
              {results.fixed.map(x => (
                <li key={x}>
                  <Ticks text={x} />
                </li>
              ))}
            </ul>
          </div>
          <div className="rounded-lg border border-slate-700 p-5">
            <h3 className="text-xl font-semibold">Not tested yet</h3>
            <ul className="mt-3 list-disc space-y-2 pl-5 text-sm text-slate-300">
              {results.not_tested.map(x => (
                <li key={x}>
                  <Ticks text={x} />
                </li>
              ))}
            </ul>
          </div>
        </section>

        <p className="mt-12 text-sm text-slate-400">
          Run it yourself: <code>python3 tests/compat/harness.py --relayorb target/release/relayorb</code>. Back to{" "}
          <Link className="text-cyan-200 underline underline-offset-4" href="/docs">
            the docs
          </Link>
          .
        </p>
      </main>
    </div>
  );
}

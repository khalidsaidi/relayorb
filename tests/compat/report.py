#!/usr/bin/env python3
"""Turn compatibility-run artifacts into TESTING.md and the website's test-results data.

  gh run download <run-id> -D results/
  python3 tests/compat/report.py results/ --run-url https://github.com/.../actions/runs/<id>
"""
from __future__ import annotations

import argparse
import glob
import json
import os

OS_ORDER = [
    ("ubuntu-latest", "Linux x64"),
    ("linux-arm64", "Linux arm64"),
    ("macos-latest", "macOS arm64"),
    ("macos-x64-rosetta", "macOS x64 (Rosetta)"),
    ("windows-latest", "Windows x64"),
]

SERVER_INFO = {
    "filesystem": ("@modelcontextprotocol/server-filesystem", "Node", "reads, directory listing, search, unicode filenames, a denied path"),
    "everything": ("@modelcontextprotocol/server-everything", "Node", "the MCP reference test server: progress notifications, LLM sampling requests from the server, images, resources, prompts, structured content"),
    "memory": ("@modelcontextprotocol/server-memory", "Node", "writes then reads a knowledge graph"),
    "time": ("mcp-server-time", "Python", "deterministic conversion plus a clock that changes every run"),
    "git": ("mcp-server-git", "Python", "status and log on a real repository"),
    "fetch": ("mcp-server-fetch", "Python", "fetches a live web page"),
    "github": ("github/github-mcp-server", "Go (Docker)", "GitHub's official server, read-only: repository search and file contents"),
}

STEP_INFO = [
    ("record", "recorded through `relayorb record` with a real MCP client"),
    ("transparent", "every response recorded equals what the client received"),
    ("show", "`show --json` lists every call"),
    ("export", "`export` writes a session file"),
    ("replay", "`replay` returns the recorded answers for the same calls"),
    ("check", "`check` re-runs the calls against the live server"),
    ("diff", "`diff` compares two runs"),
]

AGENT_TESTS = [
    ("Claude Code 2.1.292 (Linux)", "relayorb binary as the MCP command, filesystem server", "pass", "2026-10-05"),
    ("Claude Code 2.1.292 (Linux)", "`npx -y @khalidsaidi/relayorb@latest` as the MCP command (no install)", "pass", "2026-10-06"),
    ("Claude Code 2.1.292 (Linux)", "two runs, file changed in between, `relayorb diff` pinpoints the changed call", "pass", "2026-10-06"),
    ("Codex CLI 0.160.1 (Linux)", "relayorb as an `mcp_servers` command; Codex listed and read files through it", "pass", "2026-10-06"),
    ("Cursor Agent CLI 2026.09.02 (Linux)", "relayorb in `.cursor/mcp.json`; Cursor listed and read files through it", "pass", "2026-10-06"),
    ("Cursor Agent CLI 2026.09.02 (Windows)", "`npx -y @khalidsaidi/relayorb` in `.cursor/mcp.json` on Windows", "pass", "2026-10-06"),
    ("Claude Desktop 1.44121.2 (Windows)", "`npx -y @khalidsaidi/relayorb` in `claude_desktop_config.json`, everything server: `echo` and `get-sum` recorded with their answers", "pass", "2026-10-06"),
]

# Requests to real providers, compared with the usage they reported at their published prices.
GATEWAY_DATE = "2026-12-26"
GATEWAY_VERSION = "1.1.0"
PROVIDERS = json.load(open(os.path.join(os.path.dirname(__file__), "../../site/src/data/providers.json")))


def named(providers) -> str:
    return ", ".join(p["title"] for p in providers)


def not_live():
    """The providers that weren't tested live, by reason."""
    reasons: dict[str, list] = {}
    for provider in PROVIDERS:
        if provider.get("not_live"):
            reasons.setdefault(provider["not_live"], []).append(provider)
    return [(named(providers), reason) for reason, providers in reasons.items()]


GATEWAY_TESTS = [
    (named(p for p in PROVIDERS if p.get("live") and not p.get("local")), "chat, streaming, tools and caching where the provider has them; the recorded cost compared with the reported usage", "pass"),
    ("llama.cpp, Ollama and vLLM", "a small Qwen3 model on each: chat, streaming, tool calls, responses, messages and streamed messages", "pass"),
    ("MCP gateway: official SDKs", "both generations of the Python and TypeScript SDKs, on MCP versions 2025-11-25 and 2026-07-28, with servers over stdio, HTTP and SSE: tools, resources, prompts, progress, cancelling, sampling, elicitation, roots and 30 calls at once", "pass"),
    ("MCP gateway: Claude Code 2.1.358 and Codex 0.179.0", "tools of four servers through one address, with every result right", "pass"),
    ("MCP gateway: sign-in to servers", "Keycloak and a server built with the official SDK, in a browser: two people kept apart, tokens renewed by two gateways at once, a revoked token, signing out, and removing a person", "pass"),
    ("Guardrails with Claude Code", "on Claude Haiku 4.5 and GPT-5.4 mini: it read and wrote files with card numbers, addresses and an API key. The files were right, and the gateway replaced these values in every request", "pass"),
    ("Images, speech, transcription, reranking, embeddings and batches", "with OpenAI, Gemini, Groq and Cohere, each where it has the API", "pass"),
    ("Claude Code", "tool calls and streaming on models from Anthropic, OpenAI, Gemini and DeepSeek, and web search on Claude", "pass"),
    ("Codex", "tool calls, streaming and web search on OpenAI models, and tool calls on Claude and Gemini", "pass"),
    ("Official OpenAI and Anthropic SDKs", "10 checks on each of three imported configurations, with the clients' old keys", "pass"),
    ("Killed with requests in flight", "the restarted gateway counted all of them against the budget", "pass"),
    ("Upgrade from v0.5 and v0.6", "opened their configurations and ledgers, and the old versions could open them again", "pass"),
    ("Single sign-on", "a real Keycloak server in a browser: a verified user got the right role, team and budget, and leaving the group ended the team, and an unknown domain, an unverified address and a removed user were refused", "pass"),
    ("RelayOrb 1.0.1", "the 16 budget tests, sign-on with Keycloak, and requests to OpenAI, Anthropic and Groq, one of them from Claude Code, again after its fixes", "pass"),
    ("Importing to RelayOrb 1.0.1", "three configs of another proxy imported by the npm package, each used with the OpenAI and Anthropic SDKs, Claude Code and Codex against the real providers: 30 of 30", "pass"),
    ("Images, speech, transcription, rerank and batches on 1.0.1", "real requests to OpenAI, Anthropic, Groq and Cohere, with every cost equal to the reported usage at the listed price. Chat batches were still waiting at OpenAI", "pass"),
    ("Budgets on 1.0.2", "all 16 budget tests again, on one gateway and on three that share PostgreSQL: 500 parallel requests, streaming, clients that hang up, kills and restarts. Nothing went over", "pass"),
    ("First-time users on 1.0.2", "three AI agents with a clean container and only this website: Claude Code, an SDK app with a team, and an imported config each had a first answer in 13 to 22 seconds. What confused them was fixed", "pass"),
    ("Budgets on 1.1.0", "the same 16 tests on the release candidate, with the same result: nothing went over", "pass"),
    ("First-time users on 1.1.0", "AI agents with only this website and the program: an existing setup of a company moved with its keys, teams and spending, where 40 of 40 checks with the Python and Node SDKs passed, tools for three teams, and Claude Code and Codex for a team. What they found missing was fixed", "pass"),
    ("Agents on 1.2.0: official A2A SDKs", "agents and clients built with the Python and JavaScript SDKs, A2A 1.0 and 0.3 in every combination, over JSON-RPC and HTTP+JSON: messages, streaming, long tasks, questions back, cancelling, following a task again, webhooks and the lists of tasks", "pass"),
    ("Agents on 1.2.0: frameworks", "an agent of Google's ADK on Claude Haiku that used an MCP server and asked a second agent on an OpenAI model, all on one budget and in one trace. An agent of LangGraph used Claude Haiku on its caller's budget", "pass"),
    ("Agents on 1.2.0: one budget for a chain", "100 chains of three agents at once on a budget of $1, also with half of the clients hanging up and with the gateway killed in the middle: the model provider billed less than the ledger had booked, and that stayed under $1. Loops ended at the limits", "pass"),
    ("First-time users on 1.2.0", "three AI agents, each with another job for agents: access and limits for a platform team, a chain of agents, and long tasks with guardrails. What they found missing was fixed, and they checked it again", "pass"),
    ("Upgrade from v1.1 to v1.2", "opened the configuration and the ledger, the old version could open it again, and no cost was lost", "pass"),
    ("Logging", "real servers of Prometheus, OpenTelemetry Collector and Langfuse, and signed webhooks to a test receiver", "pass"),
    ("Datadog and Slack", "no account was available. Automated tests use stand-ins built from their documentation", "not live tested"),
    ("Claude on Vertex", "the test project had no quota for it", "not live tested"),
    ("Azure files and batches, Groq speech", "the Azure test resource had no deployment for them, and Groq asks the account owner to accept terms first", "not live tested"),
    *[(providers, reason, "not live tested") for providers, reason in not_live()],
]

# Things the agent tests surfaced that are not RelayOrb's to fix.
FINDINGS = [
    "Claude Desktop 1.44121.2 rejects tools whose `outputSchema` declares JSON Schema draft-07, and the official Node servers "
    "(`server-filesystem`, `server-memory`, part of `server-everything`) currently declare draft-07. Those tools fail in Claude "
    "Desktop with or without RelayOrb: the recorded `tools/list` is byte-identical to the server's own output. "
    "`relayorb show --json` is how this was diagnosed.",
]

FIXED = [
    "`list`/`show`: sessions stopped abruptly (Cursor and Codex force-kill their servers) stayed \"running\" forever. They now show as \"killed\" (0.3.3).",
    "`record`: if relayorb was killed (SIGKILL) right after a call, that call could be missing from the recording. Messages are now stored before they are forwarded.",
    "`check`: tools that ask the agent something mid-call (LLM sampling) failed, because check answered with an error. It now answers the way the agent did in the recording.",
    "Windows: `relayorb record -- npx ...` could not start the server (`npx` is a `.cmd` file). Commands are now resolved like `cmd.exe` does. This affected 0.3.0 on Windows.",
    "Windows: when several recordings started at the same instant on a new database, one could exit with \"database is locked\". Database setup now retries.",
]

NOT_TESTED = [
    "VS Code. It uses the same stdio protocol as the agents above, but has not been run yet.",
    "Recording MCP servers over HTTP. The recorder only supports stdio.",
    "Alpine Linux (musl). The Linux binaries need glibc.",
    "Sessions much longer than the nightly one-hour soak test, and recordings databases larger than about 800 MB.",
]


def load(dirpath: str):
    data = {}
    for f in glob.glob(os.path.join(dirpath, "**", "*.json"), recursive=True):
        base = os.path.basename(f)[:-5]
        kind, _, os_key = base.partition("-")
        data[(kind, os_key)] = json.load(open(f))
    return data


def mark(passed: bool, skipped: bool = False) -> str:
    return "skipped" if skipped else ("pass" if passed else "FAIL")


def gateway():
    return {
        "version": GATEWAY_VERSION,
        "date": GATEWAY_DATE,
        "tests": [{"test": t, "detail": d, "result": r} for t, d, r in GATEWAY_TESTS],
    }


def build(data, run_url: str):
    version = data[("compat", "ubuntu-latest")]["relayorb"].replace("relayorb ", "")
    date = max(d["date"] for d in data.values())
    oses = [(k, label) for k, label in OS_ORDER if ("compat", k) in data]

    def summary(kind):
        row = {}
        for k, label in oses:
            d = data.get((kind, k))
            if not d:
                row[label] = "-"
                continue
            rs = d["results"]
            skipped = [r for r in rs if r.get("skipped") or str(r.get("detail", "")).startswith("skipped")]
            passed = [r for r in rs if r.get("passed") and r not in skipped]
            row[label] = f"{len(passed)}/{len(rs) - len(skipped)}" + (f" ({len(skipped)} skipped)" if skipped else "")
        return row

    servers = []
    for name in SERVER_INFO:
        row = {"server": name, "package": SERVER_INFO[name][0], "runtime": SERVER_INFO[name][1], "covers": SERVER_INFO[name][2]}
        for k, label in oses:
            r = next((r for r in data[("compat", k)]["results"] if r["server"] == name), None)
            row[label] = "-" if r is None else mark(r.get("passed", False), bool(r.get("skipped")))
        servers.append(row)

    stress = []
    first = data[("stress", oses[0][0])]["results"]
    for t in first:
        row = {"test": t["test"], "detail": t["detail"]}
        for k, label in oses:
            r = next(r for r in data[("stress", k)]["results"] if r["test"] == t["test"])
            row[label] = mark(r["passed"], str(r["detail"]).startswith("skipped"))
        stress.append(row)

    npm_versions = sorted({d["relayorb"].replace("relayorb ", "") for (kind, _), d in data.items() if kind == "npm"})
    npm_label = f"npm package (npx, {', '.join(npm_versions)})" if npm_versions else "npm package (npx)"
    return {
        "gateway": gateway(),
        "version": version,
        "date": date,
        "run_url": run_url,
        "platforms": [label for _, label in oses],
        "summary": {
            "Real MCP servers (binary)": summary("compat"),
            "Stress tests": summary("stress"),
            npm_label: summary("npm"),
        },
        "steps": [{"step": s, "meaning": m} for s, m in STEP_INFO],
        "servers": servers,
        "stress": stress,
        "agents": [{"agent": a, "setup": s, "result": r, "date": d} for a, s, r, d in AGENT_TESTS],
        "soak": data.get(("soak", "ubuntu-latest")),
        "fixed": FIXED,
        "findings": FINDINGS,
        "not_tested": NOT_TESTED,
    }


def markdown(r) -> str:
    p = r["platforms"]
    lines = [
        "# Test results",
        "",
        f"RelayOrb **{r['version']}**, tested {r['date']} on {', '.join(p)}. Full logs: [CI run]({r['run_url']}).",
        "",
        "## LLM gateway",
        "",
        f"RelayOrb **{r['gateway']['version']}**, tested with real providers on {r['gateway']['date']}, on Linux x64. The automated tests, which use",
        "stand-ins for the providers, run on Linux, macOS and Windows for every change. Speed and budgets are at",
        "[relayorb.com/testing](https://relayorb.com/testing#measured).",
        "",
        "| Test | What was checked | Result |",
        "|---|---|---|",
        *[f"| {t['test']} | {t['detail']} | {t['result']} |" for t in r["gateway"]["tests"]],
        "",
        "## MCP recorder",
        "",
        "The rest of this page comes from the compatibility suite in [`tests/compat/`](tests/compat/), run by the",
        "[Compatibility workflow](.github/workflows/compat.yml) on GitHub's Linux, macOS, and Windows machines.",
        "Run it yourself with `python3 tests/compat/harness.py --relayorb target/release/relayorb`.",
        "",
        "### Summary",
        "",
        "| | " + " | ".join(p) + " |",
        "|---|" + "---|" * len(p),
    ]
    for name, row in r["summary"].items():
        lines.append(f"| {name} | " + " | ".join(row.get(x, "-") for x in p) + " |")
    lines += ["", "### Real MCP servers", "", "Each server goes through every step:", ""]
    lines += [f"- **{s['step']}**: {s['meaning']}" for s in r["steps"]]
    lines += ["", "| Server | Runtime | Exercises | " + " | ".join(p) + " |", "|---|---|---|" + "---|" * len(p)]
    for s in r["servers"]:
        lines.append(f"| `{s['package']}` | {s['runtime']} | {s['covers']} | " + " | ".join(s[x] for x in p) + " |")
    lines += [
        "",
        "`time` and `github` return live data (the clock, star counts), so `check` and `diff` are expected to report",
        "differences there. They pass when relayorb runs cleanly and pinpoints the changed call.",
        "The GitHub server runs in Docker, so it is tested on Linux only.",
        "",
        "### Stress tests",
        "",
        "| Test | What happened | " + " | ".join(p) + " |",
        "|---|---|" + "---|" * len(p),
    ]
    for s in r["stress"]:
        lines.append(f"| {s['test']} | {s['detail']} | " + " | ".join(s[x] for x in p) + " |")
    lines += ["", "SIGTERM and SIGKILL do not exist on Windows, so those two tests are skipped there.", "", "### Real agents (manual)", "", "| Agent | Setup | Result | Date |", "|---|---|---|---|"]
    for a in r["agents"]:
        lines.append(f"| {a['agent']} | {a['setup']} | {a['result']} | {a['date']} |")
    if r.get("soak"):
        k = r["soak"]
        lines += [
            "",
            "### Soak test",
            "",
            f"One recording ({k['relayorb']}) kept busy for {k['minutes']:g} minutes on {k['os']}: {k['calls']:,} calls "
            f"({k['large_responses']:,} with 200 KB responses, {k['notifications']:,} notifications). "
            f"Recorded: {k['recorded_calls']:,} of {k['calls']:,}. Memory: {k['rss_mb_after_warmup']} MB after warm-up, "
            f"{k['rss_mb_end']} MB at the end. Recordings database: {k['db_mb']:,} MB. Result: {'pass' if k['passed'] else 'FAIL'}.",
        ]
    lines += ["", "### Compatibility notes (not RelayOrb bugs)", ""]
    lines += [f"- {x}" for x in r.get("findings", [])]
    lines += ["", "### Bugs this suite found (all fixed)", ""]
    lines += [f"- {x}" for x in r["fixed"]]
    lines += ["", "### Not tested yet", ""]
    lines += [f"- {x}" for x in r["not_tested"]]
    return "\n".join(lines) + "\n"


README_START = "<!-- tested:start -->"
README_END = "<!-- tested:end -->"


def readme_section(r) -> str:
    p = r["platforms"]
    table = ["| | " + " | ".join(p) + " |", "|---|" + "---|" * len(p)]
    for name, row in r["summary"].items():
        table.append(f"| {name} | " + " | ".join(row.get(x, "-") for x in p) + " |")
    agents = sorted({a["agent"].split(" (")[0].rsplit(" ", 1)[0] for a in r["agents"]})
    soak = ""
    if r.get("soak"):
        k = r["soak"]
        soak = f" A one-hour soak test ({k['calls']:,} calls) recorded every call with flat memory ({k['rss_mb_end']} MB)."
    return "\n".join(
        [
            README_START,
            "## Tested",
            "",
            f"The gateway passed live tests with {named(p for p in PROVIDERS if p.get('live') and not p.get('local'))}, where each recorded cost was compared with "
            "the usage the provider reported. It also passed them with models that llama.cpp, Ollama and vLLM run locally. The other providers are only tested against stand-ins, because no working account was "
            "available. The automated tests run on Linux, macOS and Windows for every change.",
            "",
            "### MCP recorder",
            "",
            f"RelayOrb {r['version']} is tested against 7 real MCP servers (filesystem, everything, memory, time, git, fetch, "
            "and GitHub's official server) and 10 stress tests: 5 MB payloads, 2,000-call sessions, parallel recordings, "
            f"crashes and kills, batches, unicode, and notification floods. They run on {', '.join(p)}:",
            "",
            *table,
            "",
            f"Tested as the MCP layer of real agents: {', '.join(agents)}.{soak} Full results, including the bugs the tests "
            "found and what isn't tested yet: [TESTING.md](https://github.com/khalidsaidi/relayorb/blob/main/TESTING.md) · "
            "[relayorb.com/testing](https://relayorb.com/testing)",
            README_END,
        ]
    )


def measured_section() -> str:
    """The headline numbers, from the results the website shows."""
    r = json.load(open(os.path.join(os.path.dirname(__file__), "../../site/src/data/measured.json")))
    ours = r["relayorb"]
    held = all(b["billed"] <= b["budget"] for g in (r["relayorb"], r["cluster"]) for b in g["budget"].values())
    rows = [
        ("Time to start", f"{ours['start']['seconds']} s"),
        ("Memory when idle", f"{sum(ours['start']['idle_megabytes'].values()):.1f} MB"),
        ("Added delay, one client", f"{ours['speed']['one client']['added_ms']['p50']:.1f} ms"),
        ("Most requests per second", f"{ours['speed']['most requests']['requests_per_second']:,}"),
        ("Budgets with 500 parallel clients, hang-ups, kills and restarts", "all held" if held else "not all held"),
    ]
    return "\n".join(
        [
            MEASURED_START,
            "On 4 virtual cores with a fake provider. [All the results](https://relayorb.com/testing#measured).",
            "",
            "| | |",
            "|---|---|",
            *(f"| {name} | {value} |" for name, value in rows),
            MEASURED_END,
        ]
    )


MEASURED_START = "<!-- measured:start -->"
MEASURED_END = "<!-- measured:end -->"


def update_readme(path: str, r) -> None:
    text = open(path).read()
    if MEASURED_START in text:
        end = text.index(MEASURED_END) + len(MEASURED_END)
        text = text[: text.index(MEASURED_START)] + measured_section() + text[end:]
    section = readme_section(r)
    if README_START in text:
        start = text.index(README_START)
        end = text.index(README_END) + len(README_END)
        text = text[:start] + section + text[end:]
    else:
        # First run: replace the hand-written "## Tested" section, up to the next heading.
        start = text.index("## Tested")
        end = text.index("\n## ", start + 1) + 1
        text = text[:start] + section + "\n\n" + text[end:]
    with open(path, "w") as f:
        f.write(text)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("results_dir", nargs="?", help="leave out to only renew the gateway's part")
    ap.add_argument("--run-url")
    ap.add_argument("--md", default="TESTING.md")
    ap.add_argument("--json", default="site/src/data/test-results.json")
    ap.add_argument("--readme", default="README.md")
    args = ap.parse_args()
    if args.results_dir:
        report = build(load(args.results_dir), args.run_url)
    else:
        report = {**json.load(open(args.json)), "gateway": gateway()}
    with open(args.md, "w") as f:
        f.write(markdown(report))
    os.makedirs(os.path.dirname(args.json), exist_ok=True)
    with open(args.json, "w") as f:
        json.dump(report, f, indent=2)
        f.write("\n")
    if args.readme:
        update_readme(args.readme, report)
    print(f"wrote {args.md}, {args.json}, and the Tested section of {args.readme}")


if __name__ == "__main__":
    main()

// Prints who used the hosted tools. Run: vercel env run -e production -- node uses.js [days]
import { all, parse } from "./lib/uses.js";

const since = new Date(Date.now() - Number(process.argv[2] ?? 7) * 86_400_000).toISOString().slice(0, 10);
const visitors = new Map();
for await (const blobs of all()) {
  for (const blob of blobs) {
    const it = parse(blob.pathname);
    if (it.day < since) continue;
    const seen = visitors.get(it.visitor)
      ?? { visitor: it.visitor, country: it.country, network: it.network, apps: new Set(), days: new Set(), connects: 0, tools: 0 };
    // Some apps only name themselves when they connect, and send a general agent such as node.
    seen.apps.add(it.use === "connect" && !["none", "other"].includes(it.what) ? `${it.what} (${it.agent})` : it.agent);
    seen.days.add(it.day);
    if (it.use === "tool") seen.tools += 1; else seen.connects += 1;
    visitors.set(it.visitor, seen);
  }
}
console.table([...visitors.values()]
  .sort((a, b) => b.tools - a.tools || b.days.size - a.days.size || b.connects - a.connects)
  .map(it => ({ ...it, apps: [...it.apps].slice(0, 3).join(" "), days: it.days.size })));

// Who uses the hosted tools: one record for each connection and tool call, kept for 90 days.
// A record is an empty file whose name holds the fields, so counting uses only needs the list of names.
import { createHmac, randomBytes } from "node:crypto";
import { reverse } from "node:dns/promises";
import { isIPv4, isIPv6 } from "node:net";
import { del, list, put } from "@vercel/blob";
import { send } from "./analytics.js";

export const keepDays = 90;
const folder = "uses/";
const toolNames = new Set(["replay_gateway_denial", "build_gateway_config", "estimate_gateway_reservation"]);
const dataCenters = /(^|\.)(amazonaws\.com|googleusercontent\.com|1e100\.net|cloudapp\.(net|azure\.com)|azure\.com|digitalocean\.com|linodeusercontent\.com|linode\.com|members\.linode\.com|vultrusercontent\.com|vultr\.com|your-server\.de|hetzner\.(com|cloud)|clients\.your-server\.de|ovh\.(net|com|ca|us)|kimsufi\.com|scaleway\.com|poneytelecom\.eu|scw\.cloud|contaboserver\.net|oraclecloud\.com|oraclevcn\.com|leaseweb\.(com|net)|fly\.(io|dev)|hwclouds-dns\.com|datapacket\.com|colocrossing\.com|m247\.com|ip-ptr\.tech|hostwindsdns\.com|secureserver\.net)$/i;

// An app's name and version, such as claude-code_2.1. Anything after the first odd character is dropped.
export function label(value) {
  if (typeof value !== "string") return "none";
  return value.trim().replace(/[ /]/g, "_").match(/^[A-Za-z0-9._-]{1,60}/)?.[0] ?? "other";
}

// The app and tool of each message worth counting. Never what was sent to the tool.
export function usesIn(body, userAgent) {
  // Browsers and some apps put details of the device after the first space.
  const agent = label(userAgent?.split(" ")[0]);
  return (Array.isArray(body) ? body : [body]).slice(0, 10).flatMap(message => {
    if (message?.method === "initialize") return [{ use: "connect", what: label(message.params?.clientInfo?.name), agent }];
    if (message?.method !== "tools/call") return [];
    const tool = message.params?.name;
    return [{ use: "tool", what: toolNames.has(tool) ? tool : "unknown", agent }];
  });
}

// The same address gives the same code. Without the secret, the code can't be turned back into an address.
export function visitorCode(ip, secret) {
  if (!secret || !(isIPv4(ip) || isIPv6(ip))) return "none";
  return createHmac("sha256", secret).update(isIPv6(ip) ? network(ip) : ip).digest("hex").slice(0, 12);
}

// One home or machine moves around inside its IPv6 /64.
function network(ip) {
  const [head, tail] = ip.toLowerCase().split("::");
  const start = head ? head.split(":") : [];
  const end = tail ? tail.split(":") : [];
  const groups = tail === undefined ? start : [...start, ...Array(Math.max(0, 8 - start.length - end.length)).fill("0"), ...end];
  return groups.slice(0, 4).map(group => group.replace(/^0+(?=.)/, "")).join(":");
}

export async function networkKind(ip, lookup = reverse) {
  // Claude's apps connect from Anthropic's own addresses, 160.79.104.0/21.
  const parts = isIPv4(ip) ? ip.split(".").map(Number) : [];
  if (parts[0] === 160 && parts[1] === 79 && parts[2] >= 104 && parts[2] <= 111) return "anthropic";
  let timer;
  try {
    const names = await Promise.race([
      lookup(ip),
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("timeout")), 2000); }),
    ]);
    if (names.length === 0) return "unknown";
    return names.some(name => dataCenters.test(name)) ? "datacenter" : "other";
  } catch {
    return "unknown";
  } finally {
    clearTimeout(timer);
  }
}

export async function record(uses, headers) {
  if (uses.length === 0) return;
  try {
    const ip = (headers.get("x-forwarded-for") ?? "").split(",")[0].trim();
    const country = headers.get("x-vercel-ip-country")?.match(/^[A-Z0-9]{2}$/)?.[0] ?? "none";
    const kind = await networkKind(ip);
    const visitor = visitorCode(ip, process.env.VISITOR_SECRET);
    const now = new Date().toISOString();
    const saved = uses.map(({ use, what, agent }) => {
      const fields = [now.slice(11, 19).replaceAll(":", ""), use, what, agent, country, kind, visitor, randomBytes(3).toString("hex")];
      return put(`${folder}${now.slice(0, 10)}/${fields.join(",")}`, "1", { access: "private", contentType: "text/plain" });
    });
    const results = await Promise.allSettled([...saved, send(uses, { country, kind, visitor }, headers)]);
    const failed = results.find(({ status }) => status === "rejected");
    if (failed) throw failed.reason;
  } catch (error) {
    // Counting must never get in the way of an answer.
    console.error("The use was not recorded:", error?.name);
  }
}

export function parse(pathname) {
  const [, day, name] = pathname.split("/");
  const [time, use, what, agent, country, network, visitor] = name.split(",");
  return { day, time, use, what, agent, country, network, visitor };
}

export async function* all() {
  let cursor;
  do {
    const page = await list({ prefix: folder, cursor, limit: 1000 });
    yield page.blobs;
    cursor = page.hasMore ? page.cursor : undefined;
  } while (cursor);
}

export async function removeOld(now = Date.now()) {
  const oldest = new Date(now - keepDays * 86_400_000).toISOString().slice(0, 10);
  let removed = 0;
  for await (const blobs of all()) {
    // Names start with the day, so the oldest come first.
    const old = blobs.filter(blob => parse(blob.pathname).day < oldest);
    if (old.length > 0) await del(old.map(blob => blob.url));
    removed += old.length;
    if (old.length < blobs.length) break;
  }
  return removed;
}

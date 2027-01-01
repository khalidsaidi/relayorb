// Shows the hosted tools' use in Google Analytics. What counts as what:
//   user            one computer that connected, told apart by its visitor code. Claude's own cloud is one
//                   user and all data centers are another, because no one can tell who is behind them.
//   agent_connect   an app opened with the plugin. Apps do that by themselves.
//   agent_tool_use  an app used one of the tools.
import { createHmac } from "node:crypto";

const collect = "https://www.google-analytics.com/mp/collect";
const visitorTypes = { anthropic: "claude_cloud", datacenter: "server" };

// "claude-code_2.1.358" is claude-code, version 2.1.358.
export function appIn(agent) {
  const [, app, version] = agent.match(/^(.+?)_v?(\d[\w.-]*)$/) ?? [];
  return { app: app ?? agent, version: version ?? "unknown" };
}

// Google gets another code than the one we keep, so the two can't be matched. It has to be two numbers.
function userCode(type, visitor, secret) {
  const code = createHmac("sha256", secret).update(`analytics:${type === "computer" ? visitor : type}`).digest();
  return `${code.readUInt32BE(0)}.${code.readUInt32BE(4)}`;
}

export function report(uses, { country, kind, visitor }, secret, now = Date.now()) {
  const type = visitorTypes[kind] ?? "computer";
  return {
    client_id: userCode(type, visitor, secret),
    ...(/^[A-Z]{2}$/.test(country) ? { user_location: { country_id: country } } : {}),
    consent: { ad_user_data: "DENIED", ad_personalization: "DENIED" },
    events: uses.map(({ use, what, agent }) => {
      const { app, version } = appIn(agent);
      return {
        name: use === "tool" ? "agent_tool_use" : "agent_connect",
        params: {
          agent_app: use === "connect" && what !== "none" ? what : app,
          agent_version: version,
          ...(use === "tool" ? { agent_tool: what } : {}),
          visitor_type: type,
          // Uses in the same hour are one session.
          session_id: String(Math.floor(now / 3_600_000) * 3600),
          engagement_time_msec: 1,
        },
      };
    }),
  };
}

// People can say in their browser or app that they don't want this.
export function declined(headers) {
  return headers.get("sec-gpc") === "1" || headers.get("dnt") === "1";
}

export async function send(uses, details, headers, env = process.env) {
  const { GA_MEASUREMENT_ID: id, GA_API_SECRET: key, VISITOR_SECRET: secret, OWN_VISITORS: own = "" } = env;
  if (!id || !key || !secret || details.visitor === "none" || declined(headers)) return;
  // Our own computers and checks would hide everyone else.
  const others = uses.filter(({ agent }) => !agent.startsWith("relayorb-check"));
  if (others.length === 0 || own.split(",").includes(details.visitor)) return;
  const query = new URLSearchParams({ measurement_id: id, api_secret: key });
  await fetch(`${collect}?${query}`, {
    method: "POST",
    body: JSON.stringify(report(others, details, secret)),
    signal: AbortSignal.timeout(3000),
  });
}

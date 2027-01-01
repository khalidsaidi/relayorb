import assert from "node:assert/strict";
import { test } from "node:test";
import { appIn, declined, report, send } from "./analytics.js";

const connect = { use: "connect", what: "claude-code", agent: "claude-code_2.1.358" };
const tool = { use: "tool", what: "build_gateway_config", agent: "codex_mcp_1.2" };
const from = (visitor, kind = "other") => ({ country: "CA", kind, visitor });
const env = { GA_MEASUREMENT_ID: "G-TEST", GA_API_SECRET: "k", VISITOR_SECRET: "s", OWN_VISITORS: "ours" };

test("apps and versions", () => {
  assert.deepEqual(appIn("claude-code_2.1.358"), { app: "claude-code", version: "2.1.358" });
  assert.deepEqual(appIn("node"), { app: "node", version: "unknown" });
});

test("a computer is a user, and clouds are one user each", () => {
  const id = (...where) => report([connect], from(...where), "s").client_id;
  assert.equal(id("a"), id("a"));
  assert.notEqual(id("a"), id("b"));
  assert.equal(id("a", "anthropic"), id("b", "anthropic"));
  assert.notEqual(id("a", "anthropic"), id("a", "datacenter"));
  assert.match(id("a"), /^\d+\.\d+$/);
});

test("events", () => {
  const { events, user_location } = report([connect, tool], from("a"), "s");
  assert.deepEqual(events.map(event => event.name), ["agent_connect", "agent_tool_use"]);
  assert.equal(events[0].params.agent_app, "claude-code");
  assert.equal(events[1].params.agent_tool, "build_gateway_config");
  assert.equal(user_location.country_id, "CA");
});

test("what stays out", async t => {
  const sent = t.mock.method(globalThis, "fetch", async () => new Response());
  const none = new Headers();
  await send([connect], from("ours"), none, env);
  await send([{ ...connect, agent: "relayorb-check_1" }], from("a"), none, env);
  await send([connect], from("a"), new Headers({ "sec-gpc": "1" }), env);
  await send([connect], from("a"), none, { ...env, GA_API_SECRET: undefined });
  assert.equal(sent.mock.callCount(), 0);
  await send([connect], from("a"), none, env);
  assert.equal(sent.mock.callCount(), 1);
  assert.ok(declined(new Headers({ dnt: "1" })));
});

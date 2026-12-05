import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { WebStandardStreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/webStandardStreamableHttp.js";
import { z } from "zod";

const exampleUrl = "https://relayorb.com/gateway.example.json";
const readOnly = { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false };
const usdMicros = z.number().int().nonnegative();
const tokenCount = z.number().int().min(1).max(4_294_967_295);
const buildTitle = "Build a RelayOrb gateway configuration";
const estimateTitle = "Estimate a RelayOrb budget reservation";

function result(value) {
  return {
    content: [{ type: "text", text: JSON.stringify(value, null, 2) }],
    structuredContent: value,
  };
}

function toolError(text) {
  return { isError: true, content: [{ type: "text", text }] };
}

function createServer() {
  const server = new McpServer({ name: "relayorb", version: "0.1.0" });

  server.registerTool("build_gateway_config", {
    title: buildTitle,
    description: "Generate relayorb.json for one app using RelayOrb’s published example routes. Set a request rate and total spending budget. Returns configuration text with environment variable names so the developer can save and run it locally.",
    inputSchema: z.strictObject({
      app_name: z.string().regex(/^[a-z][a-z0-9-]{0,47}$/).default("my-app")
        .describe("An app label such as support-bot. Use lowercase letters, digits and hyphens."),
      routes: z.array(z.enum(["openai", "claude"])).min(1).max(2).default(["openai", "claude"])
        .describe("Which routes from the published two-provider example to enable."),
      requests_per_minute: z.number().int().min(1).max(4_294_967_295).default(30),
      budget_micros: usdMicros.positive().default(5_000_000)
        .describe("Total app budget in USD micros. One dollar equals 1,000,000 micros."),
    }),
    annotations: { ...readOnly, title: buildTitle, openWorldHint: true },
  }, async ({ app_name, routes, requests_per_minute, budget_micros }) => {
    if (new Set(routes).size !== routes.length) {
      return toolError("Choose each route once.");
    }
    try {
      const response = await fetch(exampleUrl, { signal: AbortSignal.timeout(4000) });
      if (!response.ok) {
        return toolError("The published RelayOrb example is unavailable. Retry or open " + exampleUrl);
      }
      const example = await response.json();
      const selectedRoutes = Object.fromEntries(routes.map((route) => [route, example.routes[route]]));
      return result({
        filename: "relayorb.json",
        config: {
          listen: example.listen,
          apps: { [app_name]: { key_env: "RELAYORB_APP_KEY", allowed_routes: routes, requests_per_minute, budget_micros } },
          routes: selectedRoutes,
        },
        next_step: "Save config locally and set the named environment variables in your shell. Check your provider model limits and prices, then run relayorb gateway serve --config relayorb.json.",
        source: exampleUrl,
      });
    } catch {
      return toolError("Could not read the published RelayOrb example. Retry or open " + exampleUrl);
    }
  });

  server.registerTool("estimate_gateway_reservation", {
    title: estimateTitle,
    description: "Calculate the preflight reserve for a single model request from the route’s configured context limit and rates. Compare it with an app’s remaining budget when supplied. The result estimates the admission hold, while the provider bills from actual usage.",
    inputSchema: z.strictObject({
      context_tokens: tokenCount.describe("The route’s configured context token limit."),
      max_output_tokens: tokenCount.describe("The route’s configured maximum output tokens."),
      requested_output_tokens: tokenCount.optional().describe("The output limit requested by the app. Omit to use the route’s cap."),
      input_micros_per_million: usdMicros.positive(),
      output_micros_per_million: usdMicros.positive(),
      cache_read_micros_per_million: usdMicros.optional(),
      cache_write_micros_per_million: usdMicros.optional(),
      remaining_micros: usdMicros.optional().describe("Budget remaining after existing spend and holds, from relayorb gateway usage."),
    }),
    annotations: { ...readOnly, title: estimateTitle },
  }, (input) => {
    if (input.max_output_tokens > input.context_tokens) {
      return toolError("The route’s maximum output tokens must fit its context limit.");
    }
    const outputTokens = input.requested_output_tokens ?? input.max_output_tokens;
    if (outputTokens > input.max_output_tokens) {
      return toolError("RelayOrb rejects requests above the route’s output cap. Lower the requested limit.");
    }
    const inputRate = Math.max(
      input.input_micros_per_million,
      input.cache_read_micros_per_million ?? 0,
      input.cache_write_micros_per_million ?? 0,
    );
    const weightedTotal = BigInt(input.context_tokens) * BigInt(inputRate)
      + BigInt(outputTokens) * BigInt(input.output_micros_per_million);
    const reservation = (weightedTotal + 999_999n) / 1_000_000n;
    if (reservation > BigInt(Number.MAX_SAFE_INTEGER)) {
      return toolError("The reservation exceeds the numeric range of this calculator. Check the configured units.");
    }
    const reservationMicros = Number(reservation);
    return result({
      reservation_micros: reservationMicros,
      applied_output_tokens: outputTokens,
      input_ceiling_micros_per_million: inputRate,
      ...(input.remaining_micros === undefined ? {} : {
        fits_remaining_budget: reservationMicros <= input.remaining_micros,
        additional_budget_micros: Math.max(0, reservationMicros - input.remaining_micros),
      }),
    });
  });

  return server;
}

export async function POST(request) {
  const server = createServer();
  const transport = new WebStandardStreamableHTTPServerTransport({ enableJsonResponse: true });
  try {
    await server.connect(transport);
    return await transport.handleRequest(request);
  } finally {
    await server.close();
  }
}

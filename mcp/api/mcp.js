import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { WebStandardStreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/webStandardStreamableHttp.js";
import { z } from "zod";

const exampleUrl = "https://relayorb.com/gateway.example.json";
const readOnly = { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false };
const usdMicros = z.number().int().nonnegative();
const tokenCount = z.number().int().min(1).max(4_294_967_295);
const buildTitle = "Build a RelayOrb gateway configuration";
const estimateTitle = "Estimate a RelayOrb budget reservation";
const replayTitle = "Replay a recorded RelayOrb denial";
const exactMicros = z.string().regex(/^(0|[1-9][0-9]{0,18})$/)
  .refine(value => value.length < 19 || value <= "9223372036854775807", "Use a valid RelayOrb USD micros amount.");
const positiveMicros = exactMicros.refine(value => value !== "0", "Use a positive amount.");
const budgetPeriod = z.enum(["lifetime", "daily", "weekly", "monthly"]);
const owner = z.string().max(200).describe("Whose limit this is, such as team:growth or all. Left out for the app itself.");
const requestRate = z.number().int().min(1).max(4_294_967_295);

function result(value) {
  return {
    content: [{ type: "text", text: JSON.stringify(value, null, 2) }],
    structuredContent: value,
  };
}

function toolError(text) {
  return { isError: true, content: [{ type: "text", text }] };
}

function replayDenial({ receipt, budget_micros, requests_per_minute }) {
  const spentAndHeld = BigInt(receipt.spent_micros) + BigInt(receipt.held_micros);
  const required = spentAndHeld + BigInt(receipt.required_micros);
  // A request has to fit every budget the app has. A free one always fits.
  const needs = other => BigInt(other.spent_micros) + BigInt(other.held_micros ?? receipt.held_micros)
    + BigInt(receipt.required_micros);
  const free = receipt.required_micros === "0";
  const blocking = (receipt.other_budgets ?? []).filter(other => !free && needs(other) > BigInt(other.budget_micros));
  const check = (budget, rate) => {
    // Tokens or tool calls per minute and parallel requests can't be replayed, so they stay as recorded.
    if (receipt.limit || (rate !== undefined && receipt.requests_in_window >= rate)) return "rate_limited";
    if (!free && (required > BigInt(budget) || blocking.length > 0)) return "over_budget";
    return "admitted";
  };
  const recorded = check(receipt.budget_micros, receipt.requests_per_minute);
  if (recorded !== receipt.outcome) {
    return toolError("The receipt contradicts its recorded decision. Export the original denial again.");
  }
  const budget = budget_micros ?? receipt.budget_micros;
  const rate = requests_per_minute ?? receipt.requests_per_minute;
  const remaining = BigInt(receipt.budget_micros) - spentAndHeld;
  return result({
    original: {
      outcome: recorded,
      ...(receipt.scope ? { budget_owner: receipt.scope } : {}),
      ...(receipt.rate_scope ? { rate_owner: receipt.rate_scope } : {}),
      ...(receipt.limit ? { limit: receipt.limit } : {}),
      ...(receipt.period ? { budget_period: receipt.period } : {}),
      remaining_micros: (remaining > 0n ? remaining : 0n).toString(),
      required_reservation_micros: receipt.required_micros,
      spent_micros: receipt.spent_micros,
      held_micros: receipt.held_micros,
      requests_in_window: receipt.requests_in_window,
    },
    replay: {
      outcome: check(budget, rate),
      budget_micros: budget,
      requests_per_minute: rate,
    },
    admission_requirements_at_recorded_state: {
      // A free request fits whatever is left.
      budget_micros: free ? receipt.budget_micros : required.toString(),
      requests_per_minute: receipt.requests_in_window + 1,
      ...(blocking.length === 0 ? {} : {
        other_budgets: blocking.map(other => ({ ...(other.scope ? { owner: other.scope } : {}), period: other.period, budget_micros: needs(other).toString() })),
      }),
    },
    scope: "The replay reuses the conditions recorded at denial time. It does not send a model request, predict the current balance, or change the gateway.",
  });
}

function createServer() {
  const server = new McpServer({ name: "relayorb", version: "1.6.0" });

  server.registerTool("replay_gateway_denial", {
    title: replayTitle,
    description: "Replay a real budget or rate-limit denial from the user's RelayOrb gateway export-denial receipt. Show why the recorded request was blocked and whether a proposed app budget or rate cap would have admitted that same request. Use a receipt supplied by the user.",
    inputSchema: z.strictObject({
      receipt: z.strictObject({
        schema: z.literal("relayorb.admission.v1"),
        outcome: z.enum(["over_budget", "rate_limited"]),
        scope: owner.optional(),
        rate_scope: owner.optional(),
        limit: z.enum(["tokens-per-minute", "parallel requests", "tool-calls-per-minute"]).optional(),
        requests_per_minute: requestRate.optional(),
        requests_in_window: z.number().int().nonnegative().max(4_294_967_295),
        budget_micros: positiveMicros,
        spent_micros: exactMicros,
        held_micros: exactMicros,
        required_micros: exactMicros,
        period: budgetPeriod.optional(),
        // Four periods for each owner: the app, its user and team, tags, a customer, a provider and more.
        other_budgets: z.array(z.strictObject({
          scope: owner.optional(),
          period: budgetPeriod,
          budget_micros: positiveMicros,
          spent_micros: exactMicros,
          held_micros: exactMicros.optional(),
        })).max(400).optional(),
      }),
      budget_micros: positiveMicros.optional().describe("Proposed amount for the budget the receipt reports, in USD micros, as a decimal string. Other budgets stay as recorded."),
      requests_per_minute: requestRate.optional().describe("Proposed requests-per-minute cap."),
    }),
    annotations: { ...readOnly, title: replayTitle },
  }, replayDenial);

  server.registerTool("build_gateway_config", {
    title: buildTitle,
    description: "Generate relayorb.json for one app using RelayOrb’s published example routes. Set a request rate and lifetime spending budget. Returns configuration text with environment variable names so the developer can save and run it locally.",
    inputSchema: z.strictObject({
      app_name: z.string().regex(/^[a-z][a-z0-9-]{0,47}$/).default("my-app")
        .describe("An app label such as support-bot. Use lowercase letters, digits and hyphens."),
      routes: z.array(z.enum(["openai", "claude"])).min(1).max(2).default(["openai", "claude"])
        .describe("Which routes from the published two-provider example to enable."),
      requests_per_minute: z.number().int().min(1).max(4_294_967_295).default(30),
      budget_micros: usdMicros.positive().default(5_000_000)
        .describe("Lifetime app budget in USD micros. One dollar equals 1,000,000 micros."),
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
        next_step: "Save config locally, for RelayOrb 1.6.0 or newer, and set the named environment variables in your shell. Prices and context limits come from the RelayOrb price list. Check them with relayorb gateway prices --config relayorb.json, then run relayorb gateway serve --config relayorb.json.",
        source: exampleUrl,
      });
    } catch {
      return toolError("Could not read the published RelayOrb example. Retry or open " + exampleUrl);
    }
  });

  server.registerTool("estimate_gateway_reservation", {
    title: estimateTitle,
    description: "Calculate the most RelayOrb could reserve for a single model request, using the route’s full context limit, output cap and rates. Include long_context rates when the route has them. Smaller prompts reserve less. Hosted web searches and one-hour cache writes can reserve more. Compare it with an app’s remaining budget when supplied. The provider bills from actual usage.",
    inputSchema: z.strictObject({
      context_tokens: tokenCount.describe("The route’s configured context token limit."),
      max_output_tokens: tokenCount.describe("The route’s configured maximum output tokens."),
      requested_output_tokens: tokenCount.optional().describe("The output limit requested by the app. Omit to use the route’s cap."),
      input_micros_per_million: usdMicros.positive(),
      output_micros_per_million: usdMicros.positive(),
      cache_read_micros_per_million: usdMicros.optional(),
      cache_write_micros_per_million: usdMicros.optional()
        .describe("The route’s cache write rate. For OpenAI models without one, RelayOrb uses 1.25 times the input rate, so supply that."),
      long_context: z.strictObject({
        above_input_tokens: tokenCount,
        input_micros_per_million: usdMicros.positive(),
        output_micros_per_million: usdMicros.positive(),
        cache_read_micros_per_million: usdMicros.optional(),
        cache_write_micros_per_million: usdMicros.optional()
          .describe("For OpenAI models without one, supply 1.25 times this input rate."),
      }).optional().describe("The route’s long_context rates, which apply to the whole request past the threshold."),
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
    const priced = rates => {
      const inputRate = Math.max(
        rates.input_micros_per_million,
        rates.cache_read_micros_per_million ?? 0,
        rates.cache_write_micros_per_million ?? 0,
      );
      const total = BigInt(input.context_tokens) * BigInt(inputRate)
        + BigInt(outputTokens) * BigInt(rates.output_micros_per_million);
      return { inputRate, total };
    };
    let { inputRate, total: weightedTotal } = priced(input);
    if (input.long_context && input.context_tokens > input.long_context.above_input_tokens) {
      const long = priced(input.long_context);
      if (long.total > weightedTotal) ({ inputRate, total: weightedTotal } = long);
    }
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

const toolNames = new Set(["replay_gateway_denial", "build_gateway_config", "estimate_gateway_reservation"]);

// An app's name and version, such as claude-code/2.1. Anything after the first space or odd character is dropped.
function label(value) {
  return typeof value === "string" ? (value.match(/^[A-Za-z0-9._/-]{1,60}/)?.[0] ?? "other") : "none";
}

// One line for each connection and tool call: which app and which tool. Never what was sent to the tool.
async function logUse(request) {
  try {
    const body = await request.json();
    const agent = label(request.headers.get("user-agent"));
    for (const message of (Array.isArray(body) ? body : [body]).slice(0, 10)) {
      if (message?.method === "initialize") {
        console.log(JSON.stringify({ use: "connect", app: label(message.params?.clientInfo?.name?.replaceAll?.(" ", "-")), agent }));
      } else if (message?.method === "tools/call") {
        const tool = message.params?.name;
        console.log(JSON.stringify({ use: "tool", tool: toolNames.has(tool) ? tool : "unknown", agent }));
      }
    }
  } catch {
    // The server answers a broken request itself.
  }
}

export async function POST(request) {
  await logUse(request.clone());
  const server = createServer();
  const transport = new WebStandardStreamableHTTPServerTransport({ enableJsonResponse: true });
  try {
    await server.connect(transport);
    return await transport.handleRequest(request);
  } finally {
    await server.close();
  }
}

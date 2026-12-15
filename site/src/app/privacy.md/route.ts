import { markdownResponse } from "@/lib/markdownMirror";

export const dynamic = "force-static";

const body = `# RelayOrb privacy mirror

Canonical source: https://relayorb.com/privacy

## RelayOrb CLI

- The gateway sends requests to the provider selected in your configuration. The local ledger stores request metadata, usage and cost estimates. It omits provider keys, prompts and responses.
- The MCP recorder saves full tool messages locally. Review recordings before sharing because tool messages can contain file contents or secrets.

## Hosted MCP companion

The companion uses the app label, selected routes, request limits, token prices and budget numbers to generate a configuration or calculate a reservation. Denial replay uses only the decision, limits, counts and money amounts from a receipt you choose to share. Receipts omit app and request identifiers. The companion discards tool inputs after responding. Use a generic label and keep API keys, prompts, responses and recordings on your machine. Your MCP client sends the inputs to the endpoint hosted on Vercel. Vercel processes routine connection metadata and exposes one hour of runtime logs on the Hobby plan. The companion has no account or database and does not write tool inputs to runtime logs. Use the local CLI to keep these checks on your machine.

## Website analytics

- relayorb.com uses Google Analytics 4 in consent mode: before you accept, only cookie-free pings are sent; accepting allows analytics cookies.
- Default consent is denied until accepted in-banner.
- Rejecting keeps analytics cookies denied; cookie-free pings still apply. Google Signals and ad features are off.
- Consent key: \`relayorb_analytics_consent\`.
`;

export async function GET() {
  return markdownResponse(body);
}

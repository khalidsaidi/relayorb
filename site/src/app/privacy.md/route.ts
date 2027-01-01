import { markdownResponse } from "@/lib/markdownMirror";

export const dynamic = "force-static";

const body = `# RelayOrb privacy mirror

Canonical source: https://relayorb.com/privacy

## RelayOrb CLI

- The gateway sends requests to the provider selected in your configuration. The gateway ledger on your machine stores key names, hashes of the keys you create, request metadata, usage and costs. It omits provider keys, prompts and responses.
- The response cache is off by default. If you turn it on, answers stay in the gateway's memory until they expire or it stops. On a shared gateway, whoever holds the admin key can see each key's spend and requests, without prompts or responses.
- Once a day, a gateway that uses the price list downloads it from relayorb.com. The request carries no key, version or identifier. Firebase Hosting, which serves the site, sees the IP address it came from. Turn this off with \`"price_updates": false\`.
- The MCP recorder saves full tool messages locally. Review recordings before sharing because tool messages can contain file contents or secrets.

## Hosted MCP companion

The companion uses the app label, selected routes, request limits, token prices and budget numbers to generate a configuration or calculate a reservation. Denial replay uses only the decision, limits, counts and money amounts from a receipt you choose to share. Receipts omit app and request identifiers. The companion discards tool inputs after responding. Use a generic label and keep API keys, prompts, responses and recordings on your machine. Your MCP client sends the inputs to the endpoint hosted on Vercel. Vercel processes routine connection metadata and keeps runtime logs for about a day. To see how the companion is used, we record each connection and tool call: the time, the name and version of the app, the name of the tool, the country, whether the address belongs to a data center, and a code for the visitor. The code is made from the IP address with a secret key, so we can tell that a visitor came back. We don't store the IP address itself, and we don't use the code to find out who someone is. Records are deleted after 90 days. We also send each connection and tool call to Google Analytics: the name and version of the app, the name of the tool, the country, the kind of network, and a different code for the visitor. Google doesn't get the IP address or anything you send to the tools, and ad features are off. We send nothing to Google when your app sends the Do Not Track or Global Privacy Control header. To stop all of this, disconnect the relayorb server in your app, for example with /mcp in Claude Code. The plugin's skills work without it. The companion does not store tool inputs or write them to runtime logs. Use the local CLI to keep these checks on your machine.

## Website analytics

- relayorb.com uses Google Analytics 4 in consent mode: before you accept, only cookie-free pings are sent; accepting allows analytics cookies.
- Default consent is denied until accepted in-banner.
- Rejecting keeps analytics cookies denied; cookie-free pings still apply. Google Signals and ad features are off.
- Google Analytics deletes user-level and event-level data according to the retention period configured for our GA4 property. Standard aggregated reports do not use that retention period.
- Consent key: \`relayorb_analytics_consent\`.
`;

export async function GET() {
  return markdownResponse(body);
}

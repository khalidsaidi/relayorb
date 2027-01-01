import type { Metadata } from "next";
import { TrackedLink } from "@/components/TrackedLink";
import { links } from "@/lib/site";

export const metadata: Metadata = {
  title: "Privacy",
  description: "RelayOrb privacy policy and data handling practices.",
  alternates: { canonical: "/privacy" },
  openGraph: {
    title: "Privacy | RelayOrb",
    description: "RelayOrb privacy policy and data handling practices.",
    images: [
      {
        url: "/og-image.png",
        width: 1200,
        height: 630,
        alt: "RelayOrb",
      },
    ],
  },
  twitter: {
    card: "summary_large_image",
    title: "Privacy | RelayOrb",
    description: "RelayOrb privacy policy and data handling practices.",
    images: ["/og-image.png"],
  },
};

export default function PrivacyPage() {
  return (
    <main className="mx-auto min-h-screen w-full max-w-3xl px-6 py-20 sm:px-8">
      <h1 className="text-4xl font-semibold">Privacy</h1>

      <section className="mt-6 space-y-4 text-soft">
        <h2 className="text-xl font-medium text-ink">RelayOrb CLI</h2>
        <p>
          The gateway sends admitted requests to the provider you configure. The provider processes
          those requests under your provider account. The gateway ledger on your machine stores
          key names, hashes of the keys you create, request metadata, usage and costs. It omits provider keys,
          prompts and responses.
        </p>
        <p>
          The response cache is off by default. If you turn it on, answers stay in the gateway&apos;s memory until
          they expire or it stops. If you share a gateway, whoever holds its admin key can see each key&apos;s
          spend and requests in the dashboard, without prompts or responses.
        </p>
        <p>
          Once a day, a gateway that uses the price list downloads it from relayorb.com. The request carries no
          key, version or identifier. Firebase Hosting, which serves the site, sees the IP address it came from.
          Turn this off with <code>&quot;price_updates&quot;: false</code>.
        </p>
        <p>
          The MCP recorder saves full tool messages locally. Recordings can include file contents
          and secrets supplied to tools. Review them before sharing.
        </p>
      </section>

      <section className="mt-8 space-y-4 text-soft">
        <h2 className="text-xl font-medium text-ink">Hosted MCP companion</h2>
        <p>
          The companion receives the app label, selected routes, request limits, token prices and budget numbers
          you submit. It uses those inputs to generate a configuration or calculate a reservation and discards
          them after returning the result. For denial replay, it uses only the decision, limits, counts and money
          amounts from a receipt you choose to share. Receipts omit app and request identifiers.
          Use a generic label and provide only the settings you want it to process.
          Keep API keys, prompts, responses and recordings on your machine.
        </p>
        <p>
          Your MCP client sends the settings to our endpoint on Vercel. Vercel processes routine connection
          metadata such as IP address, user agent and requested path to operate the service. The companion does
          not store tool inputs or write them to runtime logs, which Vercel keeps for about a day. Use the local
          CLI to keep configuration and budget checks on your machine.
        </p>
        <p>
          To see how the companion is used, we record each connection and tool call: the time, the name and
          version of the app, such as claude-code, the name of the tool, the country, whether the address
          belongs to a data center, and a code for the visitor. The code is made from the IP address with a
          secret key, so we can tell that a visitor came back. We don&apos;t store the IP address itself, and we
          don&apos;t use the code to find out who someone is. Records are deleted after 90 days.
        </p>
        <p>
          We also send each connection and tool call to Google Analytics: the name and version of the app, the
          name of the tool, the country, the kind of network, and a different code for the visitor. Google
          doesn&apos;t get the IP address or anything you send to the tools, and ad features are off. We send
          nothing to Google when your app sends the Do Not Track or Global Privacy Control header. To stop all of
          this, disconnect the relayorb server in your app, for example with <code>/mcp</code> in Claude Code.
          The plugin&apos;s skills work without it.
        </p>
      </section>

      <section className="mt-8 space-y-4 text-soft" data-analytics-section="privacy_intro">
        <h2 className="text-xl font-medium text-ink">Website analytics</h2>
        <p>
          relayorb.com uses Google Analytics 4 (GA4) to understand how the site is
          used: page views, non-identifying interaction events (for example link
          clicks, code copies, and scroll depth), and page performance (Core Web
          Vitals).
        </p>
        <p>
          We do not intentionally send personal data to GA4. Events carry coarse
          metadata such as the page type, the link or button label, and where on
          the page it was. Google Signals and ad features are off.
        </p>
        <p>
          GA4 runs in Google&apos;s consent mode. Until you click{" "}
          <strong>Accept analytics</strong>, analytics cookies are denied: GA4
          receives only cookie-free pings that do not identify your browser
          across visits. Accepting allows analytics cookies, so repeat visits can
          be counted.
        </p>
        <p>
          Rejecting keeps analytics cookies denied for good; the cookie-free pings
          described above still apply.
        </p>
        <p>
          Google Analytics deletes user-level and event-level data according to the retention period
          configured for our GA4 property. Standard aggregated reports do not use that retention period.
        </p>
        <p>
          You can revoke by clearing site data/local storage for this domain.
          Consent is stored locally using key
          <code className="ml-1 underline underline-offset-4">relayorb_analytics_consent</code>.
          If you choose light or dark, that choice is stored the same way, using key
          <code className="ml-1 underline underline-offset-4">theme</code>, and stays in your browser.
        </p>
        <p>
          Product security posture documentation is available in
          <TrackedLink
            href={links.securityDoc}
            variant="link"
            className="ml-1 underline underline-offset-4"
            eventName="cta_click"
            eventParams={{ cta: "open_security_doc", location: "privacy_page" }}
          >
            SECURITY.md
          </TrackedLink>
          .
        </p>
      </section>

      <section
        className="mt-8 rounded-lg border border-line bg-panel p-6 text-soft"
        data-analytics-section="privacy_events"
      >
        <h2 className="text-xl font-medium text-ink">Analytics events in use</h2>
        <ul className="mt-4 list-disc space-y-2 pl-5 text-sm">
          <li>
            <code>page_view</code> on every page load and in-site navigation.
          </li>
          <li>
            <code>cta_click / nav_click</code> for action links and other internal links.
          </li>
          <li>
            <code>outbound_click / github_click</code> for links to other sites (github_click for GitHub).
          </li>
          <li>
            <code>code_copy / install_copy</code> when code is copied (install_copy for install commands).
          </li>
          <li>
            <code>code_copy_failed</code> when clipboard copy is blocked.
          </li>
          <li>
            <code>section_view</code> once per section per page visit.
          </li>
          <li>
            <code>scroll_depth</code> at 25/50/75/100% milestones.
          </li>
          <li>
            <code>read_complete</code> after scrolling 75% of a page and staying 30 seconds.
          </li>
          <li>
            <code>page_exit</code> when you leave a page, with seconds on page and deepest scroll.
          </li>
          <li>
            <code>web_vital</code> page performance measurements (LCP, INP, CLS, FCP, TTFB).
          </li>
          <li>
            <code>page_not_found</code> when a page does not exist.
          </li>
          <li>
            <code>consent_choice</code> when you accept or reject analytics.
          </li>
        </ul>
      </section>

      <p className="mt-8 text-sm text-faint">
        This page is for transparency and is not legal advice.
      </p>
    </main>
  );
}

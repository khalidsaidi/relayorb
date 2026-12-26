import { links } from "@/lib/site";
import { TrackedLink } from "@/components/TrackedLink";

const footerLinks = [
  { label: "GitHub", href: links.github, cta: "footer_github" },
  { label: "Docs", href: "/docs", cta: "footer_docs" },
  { label: "Guides", href: "/guides", cta: "footer_guides" },
  { label: "RelayOrb vs LiteLLM", href: "/litellm", cta: "footer_litellm" },
  { label: "Model prices", href: "/prices", cta: "footer_prices" },
  { label: "MCP recorder", href: "/mcp", cta: "footer_mcp" },
  { label: "Test results", href: "/testing", cta: "footer_testing" },
  { label: "Privacy", href: "/privacy", cta: "footer_privacy" },
  { label: "Terms", href: "/terms.md", cta: "footer_terms" },
  { label: "RootFetch: domain stats", href: "https://rootfetch.com/", cta: "footer_rootfetch" },
];

export function Footer() {
  return (
    <footer className="mt-16 border-t border-slate-800">
      <div className="mx-auto flex w-full max-w-6xl flex-col items-center justify-between gap-3 px-4 py-6 text-sm text-slate-300 sm:flex-row sm:px-8">
        <span>RelayOrb is free under Apache-2.0</span>
        <nav className="flex flex-wrap items-center justify-center gap-x-5 gap-y-2">
          {footerLinks.map(link => (
            <TrackedLink
              key={link.label}
              href={link.href}
              variant="link"
              eventName="cta_click"
              eventParams={{ cta: link.cta, location: "footer" }}
            >
              {link.label}
            </TrackedLink>
          ))}
        </nav>
      </div>
    </footer>
  );
}

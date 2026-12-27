import type { Faq } from "@/lib/guides";
import { links } from "@/lib/site";

export const siteUrl = "https://relayorb.com";
export const siteName = "RelayOrb";
export const latestVersion = "1.2.1";

export const softwareApplication = {
  "@context": "https://schema.org",
  "@type": "SoftwareApplication",
  name: siteName,
  url: siteUrl,
  description:
    "Free, self-hosted LLM gateway for Claude Code, Codex and apps, with budgets for keys, users and teams, 34 providers, an MCP gateway, an A2A gateway for agents, guardrails and a dashboard.",
  applicationCategory: "DeveloperApplication",
  applicationSubCategory: "LLM gateway and MCP debugging",
  operatingSystem: "macOS, Linux, Windows",
  softwareVersion: latestVersion,
  license: "https://www.apache.org/licenses/LICENSE-2.0",
  downloadUrl: links.releases,
  installUrl: `${siteUrl}/install.sh`,
  codeRepository: links.github,
  isAccessibleForFree: true,
  offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
  keywords:
    "LLM gateway, AI gateway, OpenAI, Claude, Azure OpenAI, Bedrock, Vertex AI, model routing, LLM budgets, MCP gateway, A2A gateway, guardrails, MCP recording, MCP replay",
};

export const website = {
  "@context": "https://schema.org",
  "@type": "WebSite",
  name: siteName,
  url: siteUrl,
};

export function faqPage(faq: Faq[]) {
  return {
    "@context": "https://schema.org",
    "@type": "FAQPage",
    mainEntity: faq.map(({ q, a }) => ({
      "@type": "Question",
      name: q,
      acceptedAnswer: { "@type": "Answer", text: a },
    })),
  };
}

export function breadcrumbs(items: { name: string; path: string }[]) {
  return {
    "@context": "https://schema.org",
    "@type": "BreadcrumbList",
    itemListElement: items.map((item, i) => ({
      "@type": "ListItem",
      position: i + 1,
      name: item.name,
      item: `${siteUrl}${item.path}`,
    })),
  };
}

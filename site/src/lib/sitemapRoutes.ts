import { docPath, docs } from "@/lib/docs";
import { guides } from "@/lib/guides";
import { priceList } from "@/lib/prices";
import { providers } from "@/lib/providers";

const release = "2026-12-26";
const prices = priceList.published.slice(0, 10);

export const sitemapRoutes: { path: string; lastmod: string; priority: number }[] = [
  { path: "/", lastmod: release, priority: 1.0 },
  { path: "/litellm", lastmod: release, priority: 0.9 },
  { path: "/prices", lastmod: prices, priority: 0.8 },
  ...docs.map(({ slug }) => ({ path: docPath(slug), lastmod: release, priority: slug ? 0.8 : 0.9 })),
  ...providers.map(({ name }) => ({ path: `/docs/providers/${name}`, lastmod: priceList.providers[name] ? prices : release, priority: 0.7 })),
  { path: "/guides", lastmod: release, priority: 0.7 },
  ...guides.map(guide => ({ path: `/guides/${guide.slug}`, lastmod: guide.updated, priority: 0.7 })),
  { path: "/mcp", lastmod: release, priority: 0.6 },
  { path: "/testing", lastmod: release, priority: 0.6 },
  { path: "/privacy", lastmod: release, priority: 0.2 },
];

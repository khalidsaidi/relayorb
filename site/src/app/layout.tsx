import type { Metadata } from "next";
import Script from "next/script";
import { Archivo, JetBrains_Mono } from "next/font/google";
import { Suspense } from "react";
import { AnalyticsScripts } from "@/components/AnalyticsScripts";
import { ConsentBanner } from "@/components/ConsentBanner";
import { EngagementAnalytics } from "@/components/EngagementAnalytics";
import { Footer } from "@/components/Footer";
import { RouteAnalytics } from "@/components/RouteAnalytics";
import { Mark } from "@/components/Mark";
import { ThemeSwitch } from "@/components/ThemeSwitch";
import { TrackedLink } from "@/components/TrackedLink";
import { links } from "@/lib/site";
import "./globals.css";

const text = Archivo({
  variable: "--font-text",
  axes: ["wdth"],
  subsets: ["latin"],
  display: "swap",
});

const code = JetBrains_Mono({
  variable: "--font-code",
  subsets: ["latin"],
  display: "swap",
});

const defaultTitle = "RelayOrb | One gateway for all your AI models, tools and agents";
const defaultDescription =
  "Free, self-hosted AI gateway. Reach models from 62 providers, MCP tools and A2A agents through one address, with fallbacks, budgets, access control and logs.";

export const metadata: Metadata = {
  metadataBase: new URL("https://relayorb.com"),
  title: {
    default: defaultTitle,
    template: "%s | RelayOrb",
  },
  description: defaultDescription,
  applicationName: "RelayOrb",
  keywords: [
    "LLM gateway",
    "AI gateway",
    "model routing",
    "MCP gateway",
    "A2A gateway",
    "LLM spending limits",
    "OpenAI",
    "Claude",
  ],
  robots: { index: true, follow: true, "max-image-preview": "large", "max-snippet": -1 },
  openGraph: {
    title: defaultTitle,
    description: defaultDescription,
    url: "https://relayorb.com",
    siteName: "RelayOrb",
    locale: "en_US",
    type: "website",
    images: ["/og-image.png"],
  },
  twitter: {
    card: "summary_large_image",
    title: defaultTitle,
    description: defaultDescription,
    images: ["/og-image.png"],
  },
};

export default function RootLayout({
  children,
}: Readonly<{ children: React.ReactNode }>) {
  return (
    <html lang="en" suppressHydrationWarning>
      <head>
        <Script id="auth-action-url-scrub" strategy="beforeInteractive">
          {`if (location.pathname === "/auth/action" && location.search) history.replaceState(null, "", location.pathname);`}
        </Script>
        <Script id="theme" strategy="beforeInteractive">
          {`try { const theme = localStorage.getItem("theme"); if (theme) document.documentElement.dataset.theme = theme; } catch {}`}
        </Script>
      </head>
      <body className={`${text.variable} ${code.variable} antialiased`}>
        <AnalyticsScripts />
        <Suspense fallback={null}>
          <RouteAnalytics />
          <EngagementAnalytics />
        </Suspense>

        <header className="sticky top-0 z-40 border-b border-line bg-paper">
          <div className="mx-auto flex w-full max-w-6xl items-center justify-between px-4 py-4 sm:px-8">
            <TrackedLink
              href="/"
              variant="link"
              className="flex items-center gap-2.5 text-lg !text-ink"
              aria-label="RelayOrb home"
              eventName="cta_click"
              eventParams={{ cta: "nav_home", location: "header" }}
            >
              <Mark className="size-7" />
              <span className="wide">RelayOrb</span>
            </TrackedLink>
            <nav aria-label="Main" className="flex items-center gap-4 text-sm sm:gap-6">
              <TrackedLink
                href="/docs"
                variant="link"
                className="!text-ink hover:!text-brand"
                eventName="cta_click"
                eventParams={{ cta: "nav_docs", location: "header" }}
              >
                Docs
              </TrackedLink>
              <TrackedLink
                href="/docs/providers"
                variant="link"
                className="!text-ink hover:!text-brand hidden sm:inline"
                eventName="cta_click"
                eventParams={{ cta: "nav_providers", location: "header" }}
              >
                Providers
              </TrackedLink>
              <TrackedLink
                href="/prices"
                variant="link"
                className="!text-ink hover:!text-brand"
                eventName="cta_click"
                eventParams={{ cta: "nav_prices", location: "header" }}
              >
                Prices
              </TrackedLink>
              <TrackedLink
                href={links.github}
                variant="link"
                className="!text-ink hover:!text-brand"
                eventName="cta_click"
                eventParams={{ cta: "view_github", location: "header" }}
              >
                GitHub
              </TrackedLink>
              <ThemeSwitch />
            </nav>
          </div>
        </header>

        {children}

        <Footer />
        <ConsentBanner />
      </body>
    </html>
  );
}

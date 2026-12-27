"use client";

import type { AnchorHTMLAttributes, ReactNode } from "react";
import Link from "next/link";
import { clsx } from "clsx";
import { sanitizePath, track } from "@/lib/analytics";

type Props = AnchorHTMLAttributes<HTMLAnchorElement> & {
  children: ReactNode;
  eventName?: string;
  eventParams?: Record<string, unknown>;
  variant?: "primary" | "secondary" | "ghost" | "link";
};

const variantClass: Record<NonNullable<Props["variant"]>, string> = {
  primary:
    "inline-flex items-center rounded-lg bg-deep px-5 py-3 font-semibold text-white transition-colors hover:bg-[#0d3f3a]",
  secondary:
    "inline-flex items-center rounded-lg px-5 py-3 font-semibold text-deep underline-offset-4 ring-2 ring-deep/30 transition-shadow ring-inset hover:ring-deep",
  ghost: "inline-flex items-center rounded-lg border border-line bg-panel px-5 py-3 font-semibold text-ink hover:border-edge",
  link: "text-brand hover:text-ink",
};

export function TrackedLink({
  children,
  href = "#",
  className,
  eventName,
  eventParams,
  variant = "link",
  target,
  rel,
  ...rest
}: Props) {
  const isExternal = typeof href === "string" && href.startsWith("http");
  // Plain-file routes (markdown/text mirrors) are not React pages, so they
  // need a normal anchor instead of client-side navigation.
  const isFileRoute =
    typeof href === "string" && /\.(md|txt|json|xml)$/.test(href);
  const resolvedEventName =
    eventName === "outbound_github" ? "outbound_click" : eventName;
  const resolvedEventParams = eventParams;

  const anchorClass = clsx(variantClass[variant], className);
  const location =
    (resolvedEventParams?.location as string | undefined) ?? "site";

  const destination =
    isExternal && typeof href === "string"
      ? (() => {
          try {
            const parsed = new URL(href);
            return `${parsed.hostname}${parsed.pathname}`;
          } catch {
            return href;
          }
        })()
      : typeof href === "string"
        ? sanitizePath(href)
      : undefined;

  const handleClick = () => {
    const label =
      (resolvedEventParams?.cta as string | undefined) ??
      (typeof children === "string" ? children : undefined) ??
      destination ??
      "link";
    const linkParams = { cta: label, ui_location: location, link_url: destination ?? "" };

    if (resolvedEventName === "cta_click") {
      track("cta_click", linkParams);
    } else if (resolvedEventName && resolvedEventName !== "outbound_click") {
      track(resolvedEventName, linkParams);
    } else if (!isExternal) {
      track("nav_click", linkParams);
    }

    if (isExternal && typeof href === "string") {
      let domain = "external";
      try {
        domain = new URL(href).hostname;
      } catch {
        // keep "external"
      }
      track("outbound_click", { ...linkParams, link_domain: domain });
      if (domain === "github.com") {
        // Key event: someone went to the code or the releases.
        track("github_click", linkParams);
      }
    }
  };

  if (isExternal) {
    return (
      <a
        href={href}
        className={anchorClass}
        target={target ?? "_blank"}
        rel={rel ?? "noreferrer"}
        onClick={handleClick}
        data-tracked=""
        {...rest}
      >
        {children}
      </a>
    );
  }

  if (isFileRoute) {
    return (
      <a href={href} className={anchorClass} onClick={handleClick} data-tracked="" {...rest}>
        {children}
      </a>
    );
  }

  return (
    <Link href={href} className={anchorClass} onClick={handleClick} data-tracked="" {...rest}>
      {children}
    </Link>
  );
}

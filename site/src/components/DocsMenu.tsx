"use client";

import Link from "next/link";
import { usePathname } from "next/navigation";
import { clsx } from "clsx";

type Page = { href: string; title: string };

function Pages({ pages, now }: { pages: Page[]; now: string }) {
  return (
    <ul className="grid gap-0.5 text-sm">
      {pages.map(({ href, title }) => {
        const isOpen = href === now || (href !== "/docs" && now.startsWith(`${href}/`));
        return (
          <li key={href}>
            <Link
              href={href}
              aria-current={href === now ? "page" : undefined}
              className={clsx(
                "block rounded-md px-3 py-1.5",
                isOpen ? "bg-panel text-ink" : "text-soft hover:text-brand",
              )}
            >
              {title}
            </Link>
          </li>
        );
      })}
    </ul>
  );
}

export function DocsMenu({ pages }: { pages: Page[] }) {
  const now = usePathname().replace(/(.)\/$/, "$1");
  return (
    <>
      <nav aria-label="Docs" className="sticky top-20 hidden h-max pt-14 lg:block">
        <Pages pages={pages} now={now} />
      </nav>
      {/* The key closes it after a page is chosen. */}
      <details key={now} className="mt-6 rounded-lg border border-line lg:hidden">
        <summary className="cursor-pointer px-3 py-2.5 text-sm">All docs pages</summary>
        <nav aria-label="Docs" className="border-t border-line p-2">
          <Pages pages={pages} now={now} />
        </nav>
      </details>
    </>
  );
}

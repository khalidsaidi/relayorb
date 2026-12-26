import type { ReactNode } from "react";
import { DocsMenu } from "@/components/DocsMenu";
import { docPath, docs } from "@/lib/docs";

export default function DocsLayout({ children }: { children: ReactNode }) {
  const pages = docs.map(({ slug, title }) => ({ href: docPath(slug), title }));
  return (
    <div className="mx-auto grid w-full max-w-6xl gap-x-12 px-4 sm:px-8 lg:grid-cols-[13rem_minmax(0,1fr)]">
      <DocsMenu pages={pages} />
      {children}
    </div>
  );
}

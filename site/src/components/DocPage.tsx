import type { Metadata } from "next";
import Link from "next/link";
import type { ReactNode } from "react";
import { JsonLd } from "@/components/JsonLd";
import { Markdown } from "@/components/Markdown";
import { docPath, docs, type Doc } from "@/lib/docs";
import { breadcrumbs, siteName, siteUrl } from "@/lib/seo";

export function pageMetadata(path: string, title: string, description: string): Metadata {
  return {
    title,
    description,
    alternates: { canonical: path },
    openGraph: { url: path, title, description, siteName, type: "article", images: ["/og-image.png"] },
    twitter: { card: "summary_large_image", title, description, images: ["/og-image.png"] },
  };
}

type Props = { path: string; title: string; description: string; trail?: { name: string; path: string }[]; children: ReactNode };

export function Article({ path, title, description, trail = [], children }: Props) {
  return (
    <main className="min-w-0 max-w-3xl pt-8 pb-16 lg:pt-14">
      <JsonLd
        data={{
          "@context": "https://schema.org",
          "@type": "TechArticle",
          headline: title,
          description,
          url: `${siteUrl}${path}`,
          publisher: { "@type": "Organization", name: siteName, url: siteUrl },
        }}
      />
      <JsonLd data={breadcrumbs([{ name: "Home", path: "/" }, { name: "Docs", path: "/docs" }, ...trail])} />
      {children}
    </main>
  );
}

export function DocPage({ doc }: { doc: Doc }) {
  const path = docPath(doc.slug);
  const next = docs[docs.indexOf(doc) + 1];
  return (
    <Article path={path} title={doc.title} description={doc.description} trail={doc.slug ? [{ name: doc.title, path }] : []}>
      <h1 className="text-3xl font-semibold text-white sm:text-4xl">{doc.title}</h1>
      <Markdown source={doc.body} id={doc.slug || "start"} />
      <p className="mt-14 flex flex-wrap justify-between gap-4 border-t border-slate-800 pt-5 text-sm text-slate-400">
        <a className="underline underline-offset-4" href={doc.slug ? `/docs/md/${doc.slug}.md` : "/docs.md"}>
          {doc.slug ? "This page as Markdown" : "All docs as Markdown"}
        </a>
        {next && <Link className="text-cyan-200 underline underline-offset-4" href={docPath(next.slug)}>Next: {next.title}</Link>}
      </p>
    </Article>
  );
}

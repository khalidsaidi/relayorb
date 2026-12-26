import { docMarkdown, docs } from "@/lib/docs";
import { markdownResponse } from "@/lib/markdownMirror";

export const dynamic = "force-static";
export const dynamicParams = false;

export function generateStaticParams() {
  return docs.filter(doc => doc.slug).map(({ slug }) => ({ file: `${slug}.md` }));
}

export async function GET(_: Request, { params }: { params: Promise<{ file: string }> }) {
  const { file } = await params;
  const doc = docs.find(({ slug }) => `${slug}.md` === file);
  return doc ? markdownResponse(docMarkdown(doc)) : new Response("Not found", { status: 404 });
}

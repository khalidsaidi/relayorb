import { allDocs } from "@/lib/docs";

export const dynamic = "force-static";

export function GET() {
  return new Response(allDocs, {
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
      "Cache-Control": "public, max-age=300, s-maxage=300",
    },
  });
}

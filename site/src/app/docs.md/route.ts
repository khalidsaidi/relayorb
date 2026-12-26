import { allDocs } from "@/lib/docs";
import { markdownResponse } from "@/lib/markdownMirror";

export const dynamic = "force-static";

export function GET() {
  return markdownResponse(allDocs);
}

import { DocPage, pageMetadata } from "@/components/DocPage";
import { docs } from "@/lib/docs";

const [start] = docs;

export const metadata = pageMetadata("/docs", "Get started with RelayOrb", start.description);

export default function Page() {
  return <DocPage doc={start} />;
}

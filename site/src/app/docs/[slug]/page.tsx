import { notFound } from "next/navigation";
import { DocPage, pageMetadata } from "@/components/DocPage";
import { docs } from "@/lib/docs";

export const dynamicParams = false;

type Props = { params: Promise<{ slug: string }> };

export function generateStaticParams() {
  return docs.filter(doc => doc.slug).map(({ slug }) => ({ slug }));
}

export async function generateMetadata({ params }: Props) {
  const { slug } = await params;
  const found = docs.find(page => page.slug === slug);
  return found ? pageMetadata(`/docs/${slug}`, found.title, found.description) : {};
}

export default async function Page({ params }: Props) {
  const { slug } = await params;
  const doc = docs.find(page => page.slug === slug);
  if (!doc) notFound();
  return <DocPage doc={doc} />;
}

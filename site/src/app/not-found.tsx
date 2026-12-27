import Link from "next/link";
import { NotFoundTracker } from "@/components/NotFoundTracker";

export default function NotFound() {
  return (
    <main className="mx-auto w-full max-w-3xl px-4 pt-16 pb-24 text-ink sm:px-8">
      <NotFoundTracker />
      <h1 className="text-3xl font-semibold sm:text-5xl">Page not found</h1>
      <p className="mt-4 text-soft">
        That page doesn&apos;t exist. Try the <Link className="text-brand" href="/">home page</Link>,
        the <Link className="text-brand" href="/docs">docs</Link>, or the{" "}
        <Link className="text-brand" href="/guides">guides</Link>.
      </p>
    </main>
  );
}

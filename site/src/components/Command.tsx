"use client";

import { useState } from "react";
import { Check, Copy } from "lucide-react";
import { track } from "@/lib/analytics";

/** One command that a click copies. */
export function Command({ code, snippetId }: { code: string; snippetId: string }) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(code);
    } catch {
      track("code_copy_failed", { snippet: snippetId, copy_method: "button" });
      return;
    }
    setCopied(true);
    track("code_copy", { snippet: snippetId, copy_method: "button" });
    track("install_copy", { snippet: snippetId, copy_method: "button" });
    setTimeout(() => setCopied(false), 1400);
  };
  const Icon = copied ? Check : Copy;
  return (
    <div className="flex w-full max-w-md items-center rounded-lg bg-white text-deep">
      <code className="min-w-0 grow overflow-x-auto px-4 py-3.5 text-[.82rem] whitespace-nowrap sm:text-[.95rem]" tabIndex={0}>{code}</code>
      <button type="button" onClick={copy} aria-label={copied ? "Copied" : "Copy the command"} className="shrink-0 p-3.5 hover:text-[#006a61]">
        <Icon className="size-5" />
      </button>
    </div>
  );
}

import site from "../../package.json";

/** The latest release and its day, as they are when the site is built. */
export async function latestRelease() {
  try {
    const answer = await fetch("https://api.github.com/repos/khalidsaidi/relayorb/releases/latest", {
      signal: AbortSignal.timeout(5_000),
    });
    const { tag_name: version, published_at: date } = await answer.json();
    if (answer.ok && version && date) {
      const day = new Date(date).toLocaleDateString("en-US", { dateStyle: "long", timeZone: "UTC" });
      return { version: String(version), day };
    }
  } catch {
    // The page is fine without the day.
  }
  return { version: `v${site.version}`, day: null };
}

import results from "@/data/guardrails.json";

const { sets, attacks, personal, delay_ms } = results;
type Sets = Record<string, { attacks: number; stopped: number; others: number; false_alarms: number }>;
type Kinds = Record<string, { kinds: Record<string, { in_the_texts: number; hidden: number }>; other_words_lost_percent?: number }>;

const contents: Record<string, string> = {
  "safe-guard": "Attacks and ordinary requests",
  deepset: "Attacks and questions, partly in German",
  jackhhao: "Jailbreaks and long role prompts",
  gandalf: "Attempts to get at a password",
  wambosec: "Attacks and ordinary requests",
  "s-labs": "Attacks and ordinary requests",
  notinject: "Harmless texts with words that attacks use",
  "or-bench-hard": "Harmless questions that sound dangerous",
  oasst2: "What people asked an assistant",
};

const link = (name: string) => {
  const { repository } = sets[name as keyof typeof sets];
  return `[${repository.endsWith("/prompt-injections") ? repository : repository.split("/")[1]}](https://huggingface.co/datasets/${repository})`;
};
const share = (part: number, whole: number) => {
  if (!whole) return "";
  const percent = (100 * part) / whole;
  const rounded = percent > 0 && percent < 1 ? percent.toFixed(1) : String(Math.floor(percent));
  return `${rounded}% of ${whole.toLocaleString("en-US")}`;
};
const table = (head: string[], rows: string[][]) =>
  [head, head.map(() => "---"), ...rows].map(row => `| ${row.join(" | ")} |`).join("\n");

const normal = attacks.normal as Sets;
const attackRows = Object.entries(normal).map(([name, set]) => [
  link(name),
  contents[name],
  share(set.stopped, set.attacks),
  share(set.false_alarms, set.others),
]);

const found = (setup: Kinds, kind: string) => {
  const all = Object.values(setup).map(set => set.kinds[kind]);
  return share(
    all.reduce((sum, one) => sum + one.hidden, 0),
    all.reduce((sum, one) => sum + one.in_the_texts, 0),
  );
};
const builtIn = personal["built in"] as Kinds;
const withPresidio = personal["with Presidio"] as Kinds;
const kinds = Object.keys(builtIn.gretel.kinds);
const own = delay_ms["personal data, secrets and attacks"];
const presidio = delay_ms.Presidio;
const ms = (value: number) => (value < 1 ? `${value} ms` : value < 1_000 ? `${Math.round(value)} ms` : `${(value / 1_000).toFixed(1)} s`);

/** What tests/guardrails/run.py measured, as Markdown. */
export const guardrailResults = `Measured on public test sets, on ${results.date}. The model learned from other parts of some of them, never from these texts.

**Prompt attacks**, with \`"sensitivity": "normal"\`:

${table(["Test set", "What is in it", "Attacks stopped", "Harmless texts stopped"], attackRows)}

**Personal data and secrets** in ${link("gretel")} and ${link("nemotron")}:

${table(["", "Hidden by RelayOrb alone", "Together with Presidio"], kinds.map(kind => [kind, kind === "Names" ? "Needs Presidio" : found(builtIn, kind), found(withPresidio, kind)]))}

**Added delay**: ${ms(own["100 words"])} for 100 words and ${ms(own["10,000 words"])} for 10,000 words with personal data, secrets and attacks all on. Presidio takes ${ms(presidio["100 words"])} and ${ms(presidio["10,000 words"])}.`;

import results from "@/data/vs-litellm.json";

const { relayorb, cluster, litellm } = results;

const total = (sizes: Record<string, number>) => Object.values(sizes).reduce((sum, size) => sum + size, 0);
const size = (megabytes: number) =>
  megabytes >= 1_000 ? `${(megabytes / 1_000).toFixed(1)} GB` : `${megabytes < 10 ? megabytes.toFixed(1) : Math.round(megabytes)} MB`;
const ms = (value: number) => (value >= 1_000 ? `${(value / 1_000).toFixed(1)} s` : `${value.toFixed(value < 10 ? 1 : 0)} ms`);
const count = (value: number) => value.toLocaleString("en-US");

export type Measure = { title: string; note: string; ours: number; theirs: number; format: (value: number) => string; more?: boolean };

const one = "one client" as const;
const most = "most requests" as const;
type Busy = "500 clients, 500 ms answers";

/** The headline numbers, each with the unit a reader would use. */
export const measures: Measure[] = [
  {
    title: "Time to start",
    note: "From nothing running to the first answer for a new key with a budget",
    ours: relayorb.start.seconds,
    theirs: litellm.start.seconds,
    format: value => `${value} s`,
  },
  {
    title: "Memory when idle",
    note: "With everything each needs to run",
    ours: total(relayorb.start.idle_megabytes),
    theirs: total(litellm.start.idle_megabytes),
    format: size,
  },
  {
    title: "Added delay",
    note: "Median, one client",
    ours: relayorb.speed[one].added_ms.p50,
    theirs: litellm.speed[one].added_ms.p50,
    format: ms,
  },
  {
    title: "Requests per second",
    note: "The most that 4 virtual cores could do. More is better",
    ours: relayorb.speed[most].requests_per_second,
    theirs: litellm.speed[most].requests_per_second,
    format: count,
    more: true,
  },
];

type Speed = (typeof relayorb.speed)[Busy];
const latency = ({ added_ms }: Speed) => (added_ms.p50 === null ? "no answers" : `+${ms(added_ms.p50)}, slowest 5% +${ms(added_ms.p95)}`);

export const speedRows = (Object.keys(relayorb.speed) as (keyof typeof relayorb.speed)[]).map(name => ({
  name: String(name),
  values: [relayorb, cluster, litellm].map(gateway => {
    const speed = gateway.speed[name] as Speed;
    return `${count(speed.requests_per_second)} a second\n${latency(speed)}`;
  }),
}));

export const startRows = [
  { name: "Time to start", values: [relayorb, cluster, litellm].map(({ start }) => `${start.seconds} s`) },
  { name: "Memory when idle", values: [relayorb, cluster, litellm].map(({ start }) => size(total(start.idle_megabytes))) },
  { name: "Size of the images", values: [relayorb, cluster, litellm].map(({ start }) => size(start.image_megabytes)) },
];

type Budget = { budget: number; billed: number; over_percent: number; unused_percent: number };
export const budgetRows = (Object.keys(relayorb.budget) as (keyof typeof relayorb.budget)[]).map(name => ({
  name: String(name),
  values: [relayorb, cluster, litellm].map(gateway => {
    const { budget, billed, over_percent, unused_percent } = gateway.budget[name] as Budget;
    if (billed <= budget) return `Held. ${unused_percent}% left`;
    return over_percent >= 100 ? `${(billed / budget).toFixed(0)} times the budget` : `${over_percent || "<0.1"}% over`;
  }),
}));

export const measured = { date: results.date, cpu: results.cpu, litellm: results.litellm_image.split(":").at(-1) };

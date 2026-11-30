export const nodes = {
  "robot-a": { label: "Robot A", x: -4.35, z: -1.65 },
  "robot-b": { label: "Robot B", x: -4.35, z: 1.65 },
  broker: { label: "Broker", x: -2.85, z: 0 },
  junction: { label: "Junction", x: -1.05, z: 0 },
  upper: { label: "North relay", x: 1.05, z: -1.65 },
  lower: { label: "South relay", x: 1.05, z: 1.65 },
  bypass: { label: "Bypass", x: -0.65, z: 2.6 },
  "dock-a": { label: "Dock A", x: 3.4, z: -1.65 },
  "dock-b": { label: "Dock B", x: 3.4, z: 1.65 },
} as const;

export type NodeId = keyof typeof nodes;
export const relaySlots = ["junction", "upper", "lower", "bypass"] as const;
export type RelaySlot = (typeof relaySlots)[number];
export type DockId = "dock-a" | "dock-b";
export type RobotId = "robot-a" | "robot-b";
export type GateId = "Gate-7" | "Gate-9";

export const links: ReadonlyArray<readonly [NodeId, NodeId]> = [
  ["robot-a", "broker"],
  ["robot-b", "broker"],
  ["broker", "junction"],
  ["junction", "upper"],
  ["junction", "lower"],
  ["upper", "dock-a"],
  ["lower", "dock-b"],
  ["broker", "bypass"],
  ["bypass", "dock-b"],
];

export type Bindings = Partial<Record<GateId, DockId>>;

export type Puzzle = {
  id: string;
  title: string;
  objective: string;
  instruction: string;
  requests: ReadonlyArray<{ robot: RobotId; gate: GateId }>;
  gateLocations: Bindings;
  initialBindings: Bindings;
  initialRelays: readonly RelaySlot[];
  relayLimit: number;
  deadline: number;
};

export const puzzles: readonly Puzzle[] = [
  {
    id: "first-request",
    title: "First request",
    objective: "Open Gate-7 and return the reply to Robot A.",
    instruction: "The network is connected. Press Run to watch the broker deliver its first request.",
    requests: [{ robot: "robot-a", gate: "Gate-7" }],
    gateLocations: { "Gate-7": "dock-a" },
    initialBindings: { "Gate-7": "dock-a" },
    initialRelays: ["junction", "upper"],
    relayLimit: 2,
    deadline: 8,
  },
  {
    id: "gate-on-the-move",
    title: "Gate on the move",
    objective: "Deliver the same request after Gate-7 moves to Dock B.",
    instruction: "Update Gate-7’s dock in the broker. Take a relay off the old route and place it on the route to Dock B.",
    requests: [{ robot: "robot-a", gate: "Gate-7" }],
    gateLocations: { "Gate-7": "dock-b" },
    initialBindings: { "Gate-7": "dock-a" },
    initialRelays: ["junction", "upper"],
    relayLimit: 2,
    deadline: 8,
  },
  {
    id: "rush-hour",
    title: "Rush hour",
    objective: "Get both replies home in eight ticks with three relays.",
    instruction: "Run the starting network to see where it queues. Each relay sends one packet per tick. Look for a second route out of the broker.",
    requests: [
      { robot: "robot-a", gate: "Gate-7" },
      { robot: "robot-b", gate: "Gate-9" },
    ],
    gateLocations: { "Gate-7": "dock-a", "Gate-9": "dock-b" },
    initialBindings: { "Gate-7": "dock-a", "Gate-9": "dock-b" },
    initialRelays: ["junction", "upper", "lower"],
    relayLimit: 3,
    deadline: 8,
  },
];

export type PacketKind = "request" | "reply";
export type Motion = { id: RobotId; kind: PacketKind; from: NodeId; to: NodeId };
export type TraceEvent = {
  node: NodeId;
  tone: "route" | "reply" | "wait" | "error";
  message: string;
};
export type Frame = {
  tick: number;
  motions: Motion[];
  events: TraceEvent[];
  openDocks: DockId[];
  delivered: number;
};
export type Simulation = { frames: Frame[]; won: boolean };

type Packet = {
  id: RobotId;
  gate: GateId;
  kind: PacketKind;
  node: NodeId;
  route: NodeId[];
  trail: NodeId[];
};

function findRoute(destination: DockId, relays: ReadonlySet<RelaySlot>): NodeId[] | undefined {
  const traversable = new Set<NodeId>([destination, ...relays]);
  const visited = new Set<NodeId>(["broker"]);
  const paths: NodeId[][] = [["broker"]];
  for (const path of paths) {
    const current = path[path.length - 1];
    if (current === destination) return path.slice(1);
    for (const [a, b] of links) {
      const next = a === current ? b : b === current ? a : undefined;
      if (next && traversable.has(next) && !visited.has(next)) {
        visited.add(next);
        paths.push([...path, next]);
      }
    }
  }
}

export function withinRelayBudget(relays: ReadonlySet<RelaySlot>, puzzle: Puzzle) {
  return relays.size <= puzzle.relayLimit;
}

export function simulate(puzzle: Puzzle, relays: ReadonlySet<RelaySlot>, bindings: Bindings): Simulation {
  if (!withinRelayBudget(relays, puzzle)) throw new Error("Too many relays for this puzzle.");

  const frames: Frame[] = [{ tick: 0, motions: [], events: [], openDocks: [], delivered: 0 }];
  const openDocks = new Set<DockId>();
  let delivered = 0;
  let packets: Packet[] = puzzle.requests.map(({ robot, gate }) => ({
    id: robot,
    gate,
    kind: "request",
    node: robot,
    route: ["broker"],
    trail: [robot],
  }));

  for (let tick = 1; tick <= puzzle.deadline && packets.length; tick += 1) {
    const usedRelays = new Set<NodeId>();
    const motions: Motion[] = [];
    const events: TraceEvent[] = [];
    const pending: Packet[] = [];

    for (const packet of packets) {
      const from = packet.node;
      if (usedRelays.has(from)) {
        motions.push({ id: packet.id, kind: packet.kind, from, to: from });
        events.push({
          node: from,
          tone: "wait",
          message: `${nodes[from].label} is busy. ${packet.gate}’s ${packet.kind} queues here.`,
        });
        pending.push(packet);
        continue;
      }

      const to = packet.route.shift()!;
      if (relays.has(from as RelaySlot)) usedRelays.add(from);
      motions.push({ id: packet.id, kind: packet.kind, from, to });
      packet.node = to;
      packet.trail.push(to);

      if (packet.kind === "request" && to === "broker") {
        events.push({ node: from, tone: "route", message: `${nodes[from].label} calls ${packet.gate}.open().` });
        const dock = bindings[packet.gate];
        const route = dock && findRoute(dock, relays);
        if (!route) {
          events.push({
            node: "broker",
            tone: "error",
            message: dock
              ? `Broker has no connected route to ${nodes[dock].label}.`
              : `Broker has no dock assigned to ${packet.gate}.`,
          });
          continue;
        }
        packet.route = route;
        events.push({ node: "broker", tone: "route", message: `Broker resolves ${packet.gate} to ${nodes[dock].label}.` });
      } else if (packet.kind === "request" && packet.route.length === 0) {
        if (puzzle.gateLocations[packet.gate] !== to) {
          events.push({ node: to, tone: "error", message: `${nodes[to].label} has no object named ${packet.gate}.` });
          continue;
        }
        openDocks.add(to as DockId);
        packet.kind = "reply";
        packet.route = packet.trail.slice(0, -1).reverse();
        events.push({ node: to, tone: "reply", message: `${packet.gate} opened. Reply sent to ${nodes[packet.id].label}.` });
      } else if (packet.kind === "reply" && packet.route.length === 0) {
        delivered += 1;
        events.push({ node: to, tone: "reply", message: `${nodes[to].label} received ${packet.gate}’s reply.` });
        continue;
      }

      pending.push(packet);
    }

    if (tick === puzzle.deadline) {
      for (const packet of pending) {
        events.push({
          node: packet.node,
          tone: "error",
          message: `Time expired at ${nodes[packet.node].label} with ${packet.gate}’s ${packet.kind} still in transit.`,
        });
      }
    }
    frames.push({ tick, motions, events, openDocks: [...openDocks], delivered });
    packets = pending;
  }

  return { frames, won: delivered === puzzle.requests.length };
}

"use client";

import { useEffect, useRef, useState, type CSSProperties } from "react";
import styles from "./gateway-comparison.module.css";

type Point = readonly [x: number, y: number];
type Cable = { points: readonly Point[]; distances: number[]; length: number };

const dimensions = { width: 1254, height: 627 };
const cycleMs = 3800;
// The illuminated ticks already drawn on the gateway's budget meter.
const budgetMeter = [
  [591, 298, 599, 301],
  [594, 287, 603, 291],
  [600, 275, 608, 281],
  [609, 265, 616, 272],
  [619, 258, 626, 267],
  [630, 253, 634, 263],
  [642, 251, 643, 261],
  [655, 251, 653, 261],
] as const;

function cable(...points: Point[]): Cable {
  let length = 0;
  const distances = points.map(([x, y], index) => {
    if (index > 0) {
      const [previousX, previousY] = points[index - 1];
      length += Math.hypot(x - previousX, y - previousY);
    }
    return length;
  });
  return { points, distances, length };
}

const apiInput = cable([276, 408], [443, 405]);
const gateways = [
  {
    kind: "api",
    title: "API Gateway",
    input: apiInput,
    reply: apiInput,
    destinations: [
      {
        name: "Service A",
        color: "#ffce78",
        node: [982, 194],
        path: cable([752, 375], [790, 375], [807, 371], [819, 361], [823, 346], [823, 298], [829, 282], [842, 271], [861, 265], [934, 260]),
      },
      {
        name: "Service B",
        color: "#98f0b8",
        node: [1070, 271],
        path: cable([752, 402], [798, 402], [821, 399], [837, 395], [846, 386], [850, 370], [859, 355], [875, 348], [904, 343], [982, 337]),
      },
      {
        name: "Service C",
        color: "#deacf9",
        node: [1152, 370],
        path: cable([714, 418], [746, 431], [786, 431], [852, 431], [883, 431], [913, 424], [978, 424], [1041, 422]),
      },
    ],
    callouts: [
      ["topStart", "One entry point", "Clients reach several services through a single URL."],
      ["topCenter", "Verify the caller", "The gateway checks who is calling before it routes the request."],
      ["bottomCenter", "Count requests", "Set a limit on how many calls each client can make in a time window."],
      ["bottomEnd", "Route to a service", "Allowed requests go to the service that handles them."],
    ],
  },
  {
    kind: "llm",
    title: "LLM Gateway",
    input: cable([276, 326], [452, 326]),
    reply: cable([320, 360], [342, 362], [358, 368], [374, 381], [391, 390], [454, 390]),
    destinations: [
      {
        name: "OpenAI",
        color: "#5ef4ff",
        node: [1060, 132],
        path: cable([755, 290], [796, 286], [822, 284], [833, 280], [841, 269], [845, 251], [846, 232], [851, 222], [864, 216], [881, 213], [934, 213]),
      },
      {
        name: "Claude",
        color: "#ffaf83",
        node: [1060, 355],
        path: cable([752, 350], [784, 351], [805, 358], [817, 370], [823, 388], [826, 405], [836, 419], [851, 426], [879, 430], [943, 430]),
      },
    ],
    callouts: [
      ["topStart", "One endpoint for your models", "The app sends its RelayOrb key and a model name or route."],
      ["topCenter", "Resolve the model", "RelayOrb’s Object Request Broker chooses the configured provider and model."],
      ["bottomStart", "Block requests over budget", "The app’s spending limit includes funds held for calls already in flight."],
      ["bottomCenter", "Reserve before forwarding", "RelayOrb uses the model’s prices, the size of the prompt and the output limit."],
      ["topEnd", "Send to one model", "The selected OpenAI or Claude model streams its reply. The other route stays idle."],
      ["bottomEnd", "Settle from reported tokens", "Record the cost and release unused funds. If usage is missing, charge a high estimate."],
    ],
  },
] as const;

type Gateway = (typeof gateways)[number];

function positionAt(wire: Cable, distance: number): Point {
  if (distance >= wire.length) return wire.points[wire.points.length - 1];
  const end = wire.distances.findIndex((offset) => offset > distance);
  const [x, y] = wire.points[end - 1];
  const [nextX, nextY] = wire.points[end];
  const progress = (distance - wire.distances[end - 1]) /
    (wire.distances[end] - wire.distances[end - 1]);
  return [x + (nextX - x) * progress, y + (nextY - y) * progress];
}

function cableSegment(context: CanvasRenderingContext2D, wire: Cable, from: number, to: number) {
  const [x, y] = positionAt(wire, from);
  context.beginPath();
  context.moveTo(x, y);
  for (let index = 1; index < wire.points.length && wire.distances[index] < to; index++) {
    if (wire.distances[index] > from) {
      const [nextX, nextY] = wire.points[index];
      context.lineTo(nextX, nextY);
    }
  }
  const [endX, endY] = positionAt(wire, to);
  context.lineTo(endX, endY);
}

function trace(
  context: CanvasRenderingContext2D, wire: Cable, progress: number, color: string,
) {
  if (progress <= 0) return;
  cableSegment(context, wire, 0, progress * wire.length);
  context.strokeStyle = color;
  for (const [width, alpha] of [[17, 0.14], [8, 0.25], [3.5, 0.64]]) {
    context.lineWidth = width;
    context.globalAlpha = alpha;
    context.stroke();
  }
  context.globalAlpha = 1;
}

function pulse(
  context: CanvasRenderingContext2D, wire: Cable, progress: number, color: string, direction = 1,
) {
  if (progress <= 0 || progress >= 1) return;
  const head = wire.length * (direction === 1 ? progress : 1 - progress);
  const tail = Math.max(0, Math.min(wire.length, head - direction * 44));
  const gradient = context.createLinearGradient(...positionAt(wire, tail), ...positionAt(wire, head));
  gradient.addColorStop(0, `${color}00`);
  gradient.addColorStop(0.68, color);
  gradient.addColorStop(1, "#fff9ed");
  cableSegment(context, wire, Math.min(head, tail), Math.max(head, tail));
  context.strokeStyle = gradient;
  context.lineWidth = 11;
  context.globalAlpha = 0.34;
  context.stroke();
  context.lineWidth = 4.5;
  context.globalAlpha = 1;
  context.stroke();
}

function ramp(time: number, from: number, to: number) {
  return Math.max(0, Math.min(1, (time - from) / (to - from)));
}

function paintBudgetMeter(context: CanvasRenderingContext2D, progress: number, color: string) {
  if (progress <= 0.19 || progress >= 0.41) return;
  const fade = 1 - ramp(progress, 0.31, 0.41);
  const fill = ramp(progress, 0.19, 0.31) * budgetMeter.length;
  for (const [index, [x, y, endX, endY]] of budgetMeter.entries()) {
    const level = Math.max(0, Math.min(1, fill - index)) * fade;
    if (level === 0) break;
    context.beginPath();
    context.moveTo(x, y);
    context.lineTo(endX, endY);
    context.strokeStyle = color;
    context.lineWidth = 9;
    context.globalAlpha = 0.23 * level;
    context.stroke();
    context.strokeStyle = "#eefffc";
    context.lineWidth = 3;
    context.globalAlpha = 0.93 * level;
    context.stroke();
  }
  context.globalAlpha = 1;
}

function paint(
  context: CanvasRenderingContext2D, gateway: Gateway, route: number, progress: number,
) {
  const { path, color, node: [nodeX, nodeY] } = gateway.destinations[route];
  context.clearRect(0, 0, dimensions.width, dimensions.height);
  context.lineCap = "round";
  context.lineJoin = "round";
  const inbound = ramp(progress, 0, 0.19);
  const outbound = ramp(progress, 0.31, 0.58);
  const reply = ramp(progress, 0.58, 0.79);
  const toApp = ramp(progress, 0.74, 0.96);
  if (progress > 0.52) {
    const radius = gateway.kind === "llm" ? 100 : 72;
    const glow = context.createRadialGradient(nodeX, nodeY, 0, nodeX, nodeY, radius);
    glow.addColorStop(0, color);
    glow.addColorStop(1, `${color}00`);
    context.fillStyle = glow;
    context.globalAlpha = 0.3 * ramp(progress, 0.52, 0.64);
    context.fillRect(nodeX - radius, nodeY - radius, radius * 2, radius * 2);
    context.globalAlpha = 1;
  }
  trace(context, gateway.input, inbound, color);
  trace(context, path, outbound, color);
  trace(context, gateway.reply, toApp > 0 ? 1 : 0, color);
  pulse(context, gateway.input, inbound, color);
  pulse(context, path, outbound, color);
  pulse(context, path, reply, color, -1);
  if (gateway.kind === "llm") {
    pulse(context, path, ramp(progress, 0.65, 0.87), color, -1);
    paintBudgetMeter(context, progress, color);
  }
  pulse(context, gateway.reply, toApp, color, -1);
}

function activity(gateway: Gateway, route: number, progress: number) {
  const name = gateway.destinations[route].name;
  if (progress < 0.19) return "Request enters the gateway";
  if (progress < 0.31) return gateway.kind === "llm" ? "Checking the app’s budget" : "Checking key and rate limit";
  if (progress < 0.58) return `Sending to ${name}`;
  if (progress < 0.96) return gateway.kind === "llm" ? `Streaming from ${name}` : `${name} replies`;
  return gateway.kind === "llm" ? "Usage settled" : "Reply delivered";
}

function GatewayPanel({ gateway, paused }: { gateway: Gateway; paused: boolean }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const clock = useRef({ route: 0, elapsed: 0 });
  const [view, setView] = useState({ route: 0, phase: "Request enters the gateway" });

  useEffect(() => {
    const context = canvas.current?.getContext("2d");
    if (!context) return;
    const drawingContext = context;
    const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)");
    let frame = 0;
    let previous: number | undefined;
    let lastRoute = -1;
    let lastPhase = "";

    function animate(now: number) {
      const run = clock.current;
      run.elapsed += previous === undefined ? 0 : Math.min(now - previous, 80);
      previous = now;
      if (run.elapsed >= cycleMs) {
        run.elapsed -= cycleMs;
        run.route = (run.route + 1) % gateway.destinations.length;
      }
      const progress = run.elapsed / cycleMs;
      paint(drawingContext, gateway, run.route, progress);
      const phase = activity(gateway, run.route, progress);
      if (run.route !== lastRoute || phase !== lastPhase) {
        lastRoute = run.route;
        lastPhase = phase;
        setView({ route: run.route, phase });
      }
      frame = requestAnimationFrame(animate);
    }

    function updatePlayback() {
      cancelAnimationFrame(frame);
      previous = undefined;
      if (reduceMotion.matches) {
        drawingContext.clearRect(0, 0, dimensions.width, dimensions.height);
      } else if (!paused) {
        frame = requestAnimationFrame(animate);
      }
    }

    updatePlayback();
    reduceMotion.addEventListener("change", updatePlayback);
    return () => {
      cancelAnimationFrame(frame);
      reduceMotion.removeEventListener("change", updatePlayback);
    };
  }, [gateway, paused]);

  function selectRoute(route: number) {
    clock.current = { route, elapsed: 0 };
    const still = paused || matchMedia("(prefers-reduced-motion: reduce)").matches;
    setView({
      route,
      phase: still ? `Route to ${gateway.destinations[route].name}` : "Request enters the gateway",
    });
    const context = canvas.current?.getContext("2d");
    if (still && context) paint(context, gateway, route, 1);
  }

  return (
    <article className={`${styles.panel} ${styles[gateway.kind]}`} aria-labelledby={`${gateway.kind}-gateway-title`}>
      <header className={styles.panelHeader}>
        <h3 id={`${gateway.kind}-gateway-title`} className={styles.panelTitle}>{gateway.title}</h3>
        <div className={styles.routes} role="group" aria-label={`${gateway.title} destinations`}>
          {gateway.destinations.map(({ name, color }, route) => (
            <button
              key={name}
              type="button"
              className={styles.route}
              data-active={route === view.route}
              aria-label={`Show the route to ${name}`}
              aria-pressed={route === view.route}
              style={{ "--route-color": color } as CSSProperties}
              onClick={() => selectRoute(route)}
            >
              {name}
            </button>
          ))}
        </div>
        <p className={styles.activity}>{view.phase}</p>
      </header>
      <div className={styles.stage}>
        <div className={styles.scene} aria-hidden="true">
          <canvas ref={canvas} className={styles.traffic} width={dimensions.width} height={dimensions.height} />
        </div>
        <ol className={styles.callouts}>
          {gateway.callouts.map(([position, heading, description]) => (
            <li key={heading} className={`${styles.callout} ${styles[position]}`}>
              <h4>{heading}</h4>
              <p>{description}</p>
            </li>
          ))}
        </ol>
      </div>
    </article>
  );
}

export function GatewayComparison() {
  const [paused, setPaused] = useState(false);

  return (
    <section className="mt-12 sm:mt-16" aria-labelledby="gateway-comparison">
      <div className="mb-5 flex flex-wrap items-center justify-between gap-x-8 gap-y-3 sm:mb-7">
        <h2 id="gateway-comparison" className="scroll-mt-24 text-balance text-2xl font-semibold tracking-tight text-white sm:text-4xl">
          API Gateway vs. LLM Gateway
        </h2>
        <label className={styles.playback}>
          <input type="checkbox" checked={paused} onChange={(event) => setPaused(event.currentTarget.checked)} />
          Pause animation
        </label>
      </div>
      <div className="grid gap-4 sm:gap-6">
        {gateways.map((gateway) => <GatewayPanel key={gateway.kind} gateway={gateway} paused={paused} />)}
      </div>
    </section>
  );
}

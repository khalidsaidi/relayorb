"use client";

import { useEffect, useState, useSyncExternalStore } from "react";
import { Check, ChevronLeft, ChevronRight, CircleAlert, CornerDownRight, Link2, Play, RotateCcw } from "lucide-react";
import { Board, tickDuration } from "./board";
import {
  nodes,
  puzzles,
  relaySlots,
  simulate,
  withinRelayBudget,
  type Bindings,
  type DockId,
  type GateId,
  type Puzzle,
  type RelaySlot,
  type Simulation,
} from "./network";
import "./relay-game.css";

const docks: readonly DockId[] = ["dock-a", "dock-b"];

function subscribeToPuzzle(notify: () => void) {
  window.addEventListener("hashchange", notify);
  return () => window.removeEventListener("hashchange", notify);
}

function readPuzzle() {
  return window.location.hash.slice(1);
}

export function RelayGame() {
  const id = useSyncExternalStore(subscribeToPuzzle, readPuzzle, () => "");
  const index = Math.max(0, puzzles.findIndex((puzzle) => puzzle.id === id));
  const puzzle = puzzles[index];

  return (
    <main className="relay-game">
      <section className="game-brief" aria-labelledby="game-title">
        <h1 id="game-title">Build the network.<br /><em>Bring the reply home.</em></h1>
        <p>RelayOrb is a puzzle game about routing requests and replies through a robot colony.</p>
      </section>

      <nav className="game-puzzles" aria-label="Puzzles">
        {puzzles.map((item, position) => (
          <a key={item.id} href={`#${item.id}`} aria-current={index === position ? "step" : undefined}>
            <span>{String(position + 1).padStart(2, "0")}</span>{item.title}
          </a>
        ))}
      </nav>

      <PuzzleGame key={puzzle.id} puzzle={puzzle} nextPuzzle={puzzles[index + 1]} />
    </main>
  );
}

function PuzzleGame({ puzzle, nextPuzzle }: { puzzle: Puzzle; nextPuzzle?: Puzzle }) {
  const [relays, setRelays] = useState(() => new Set(puzzle.initialRelays));
  const [bindings, setBindings] = useState(puzzle.initialBindings);
  const [simulation, setSimulation] = useState<Simulation>();
  const [tick, setTick] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [placementNote, setPlacementNote] = useState("");
  const [copied, setCopied] = useState(false);
  const [shareUrl, setShareUrl] = useState("");
  const frame = simulation?.frames[tick];
  const lastTick = simulation ? simulation.frames.length - 1 : 0;
  const finished = !!simulation && !playing && tick === lastTick;
  const events = simulation?.frames.slice(0, tick + 1).flatMap(({ tick, events }) =>
    events.map((event) => ({ tick, ...event }))
  ) ?? [];
  const latestEvent = frame?.events.at(-1);
  const summary = playing ? (
    latestEvent?.message ?? "Packets in transit."
  ) : finished ? (
    simulation.won ? "All replies delivered." : latestEvent?.message ?? "A reply failed to arrive."
  ) : simulation ? (
    latestEvent?.message ?? "Inspecting the run."
  ) : (
    puzzle.instruction
  );

  useEffect(() => {
    if (!playing) return;
    const timer = window.setTimeout(() => {
      if (tick < lastTick) setTick(tick + 1);
      else setPlaying(false);
    }, tickDuration);
    return () => window.clearTimeout(timer);
  }, [playing, tick, lastTick]);

  function clearRun() {
    setSimulation(undefined);
    setTick(0);
    setPlacementNote("");
  }

  function toggleRelay(slot: RelaySlot) {
    if (playing) return;
    const next = new Set(relays);
    if (next.has(slot)) next.delete(slot);
    else next.add(slot);
    if (!withinRelayBudget(next, puzzle)) {
      setPlacementNote("Remove an installed relay to free a piece.");
      return;
    }
    setRelays(next);
    clearRun();
  }

  function assignDock(gate: GateId, dock: DockId) {
    setBindings((current: Bindings) => ({ ...current, [gate]: dock }));
    clearRun();
  }

  function run() {
    setSimulation(simulate(puzzle, relays, bindings));
    setTick(1);
    setPlaying(true);
    setPlacementNote("");
  }

  function reset() {
    setRelays(new Set(puzzle.initialRelays));
    setBindings(puzzle.initialBindings);
    clearRun();
  }

  async function share() {
    const link = new URL(`#${puzzle.id}`, window.location.href);
    try {
      await navigator.clipboard.writeText(link.href);
      setCopied(true);
    } catch {
      setShareUrl(link.href);
    }
  }

  return (
    <div className="game-workbench">
      <section className="game-board-panel" aria-label="Colony board">
        <header className="game-board-header">
          <div>
            <p>Colony network</p>
            <h2>{puzzle.title}</h2>
          </div>
          <button className="game-icon-button" type="button" aria-label={copied ? "Puzzle link copied" : "Copy puzzle link"} onClick={share}>
            {copied ? <Check size={18} /> : <Link2 size={18} />}
            <span>{copied ? "Copied" : "Share"}</span>
          </button>
        </header>
        {shareUrl && <input className="game-share-field" aria-label="Puzzle link" readOnly value={shareUrl} onFocus={(event) => event.currentTarget.select()} />}
        <Board puzzle={puzzle} relays={relays} frame={frame} toggleRelay={toggleRelay} running={playing} />
        <div className="game-board-footer">
          <span><i className="game-light game-light--request" /> Request</span>
          <span><i className="game-light game-light--reply" /> Reply</span>
          <span><i className="game-light game-light--socket" /> Relay socket</span>
        </div>
      </section>

      <aside className="game-console" aria-label="Network console">
        <div className="game-console-content">
          <h2>{puzzle.objective}</h2>
          <p className="game-instruction">{puzzle.instruction}</p>

          <fieldset disabled={playing} className="game-controls">
            <legend><span>Relays</span><strong>{relays.size} / {puzzle.relayLimit} installed</strong></legend>
            <div className="game-relay-grid">
              {relaySlots.map((slot) => (
                <button key={slot} type="button" aria-pressed={relays.has(slot)} onClick={() => toggleRelay(slot)}>
                  <span aria-hidden>{relays.has(slot) ? "−" : "+"}</span>
                  {nodes[slot].label}
                </button>
              ))}
            </div>
            {placementNote && <p className="game-placement-note" role="status">{placementNote}</p>}
          </fieldset>

          <fieldset disabled={playing} className="game-controls game-bindings">
            <legend>Broker bindings</legend>
            {puzzle.requests.map(({ gate }) => (
              <label key={gate} className="game-binding">
                <code>{gate}</code>
                <CornerDownRight size={14} aria-hidden />
                <select aria-label={`${gate} dock`} value={bindings[gate]} onChange={(event) => assignDock(gate, event.currentTarget.value as DockId)}>
                  {docks.map((dock) => <option key={dock} value={dock}>{nodes[dock].label}</option>)}
                </select>
              </label>
            ))}
          </fieldset>
        </div>

        <div className="game-console-actions">
          <button className="game-run" type="button" disabled={playing} onClick={run}>
            <Play size={18} fill="currentColor" aria-hidden />{playing ? "Running…" : "Run network"}
          </button>
          <button className="game-icon-button" type="button" disabled={playing} onClick={reset} aria-label="Reset puzzle" title="Reset puzzle">
            <RotateCcw size={18} aria-hidden />
          </button>
        </div>
      </aside>

      <section className="game-trace" aria-label="Packet trace">
        <div className="game-trace-header">
          <div>
            <h2>Packet trace</h2>
            <p className="game-status" data-result={finished ? simulation.won ? "won" : "failed" : undefined} role="status">
              {finished && (simulation.won ? <Check size={16} /> : <CircleAlert size={16} />)}
              {summary}
            </p>
          </div>
          <div className="game-trace-metrics">
            <span>Replies <b>{frame?.delivered ?? 0}/{puzzle.requests.length}</b></span>
            <div className="game-tick-control">
              <button type="button" className="game-icon-button" aria-label="Previous tick" disabled={playing || tick <= 0} onClick={() => setTick(tick - 1)}>
                <ChevronLeft size={16} />
              </button>
              <span>Tick <b>{tick}/{puzzle.deadline}</b></span>
              <button type="button" className="game-icon-button" aria-label="Next tick" disabled={playing || tick >= lastTick} onClick={() => setTick(tick + 1)}>
                <ChevronRight size={16} />
              </button>
            </div>
          </div>
        </div>
        {events.length > 0 && (
          <ol className="game-trace-events">
            {[...events].reverse().map(({ message, tone, tick }, index) => (
              <li key={`${tick}-${index}`} data-tone={tone}>
                <time>{String(tick).padStart(2, "0")}</time>
                <span>{message}</span>
              </li>
            ))}
          </ol>
        )}
        {finished && simulation.won && (
          <div className="game-finish">
            {nextPuzzle ? <a href={`#${nextPuzzle.id}`}>Next puzzle</a> : <strong>Colony network restored.</strong>}
          </div>
        )}
      </section>
    </div>
  );
}

"use client";

import { preload } from "react-dom";
import { useEffect, useState, useSyncExternalStore } from "react";
import { Check, ChevronLeft, ChevronRight, CircleAlert, Link2, Radio, RotateCcw, X } from "lucide-react";
import { Board, tickDuration } from "./board";
import {
  nodes,
  puzzles,
  simulate,
  withinRelayBudget,
  type DockId,
  type GateId,
  type Puzzle,
  type RelaySlot,
  type Simulation,
} from "./network";
import "./relay-game.css";

function subscribeToPuzzle(notify: () => void) {
  window.addEventListener("hashchange", notify);
  return () => window.removeEventListener("hashchange", notify);
}

function readPuzzle() {
  return window.location.hash.slice(1);
}

export function RelayGame() {
  preload("/game/relay-marker.png", { as: "image" });
  const id = useSyncExternalStore(subscribeToPuzzle, readPuzzle, () => "");
  const index = Math.max(0, puzzles.findIndex((puzzle) => puzzle.id === id));
  const puzzle = puzzles[index];

  return (
    <main className="relay-game">
      <header className="game-mission-picker">
        <span>Orbital repair</span>
        <nav className="game-puzzles" aria-label="Puzzles">
          {puzzles.map((item, position) => (
            <a key={item.id} href={`#${item.id}`} aria-current={index === position ? "step" : undefined}>
              <span>{String(position + 1).padStart(2, "0")}</span>{item.title}
            </a>
          ))}
        </nav>
      </header>

      <PuzzleGame key={puzzle.id} puzzle={puzzle} nextPuzzle={puzzles[index + 1]} />
    </main>
  );
}

function PuzzleGame({ puzzle, nextPuzzle }: { puzzle: Puzzle; nextPuzzle?: Puzzle }) {
  const [relays, setRelays] = useState(() => new Set(puzzle.initialRelays));
  const [bindings, setBindings] = useState(puzzle.initialBindings);
  const [carried, setCarried] = useState<RelaySlot | null>(null);
  const [dragBusy, setDragBusy] = useState(false);
  const [brokerOpen, setBrokerOpen] = useState(false);
  const [bindingGate, setBindingGate] = useState<GateId | null>(null);
  const [simulation, setSimulation] = useState<Simulation>();
  const [tick, setTick] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [best, setBest] = useState<number>();
  const [note, setNote] = useState("");
  const [copied, setCopied] = useState(false);
  const [shareUrl, setShareUrl] = useState("");
  const frame = simulation?.frames[tick];
  const lastTick = simulation ? simulation.frames.length - 1 : 0;
  const finished = !!simulation && !playing && tick === lastTick;
  const result = finished ? simulation.won ? "won" : "failed" : undefined;
  const events = simulation?.frames.slice(0, tick + 1).flatMap(({ tick, events }) =>
    events.map((event) => ({ tick, ...event }))
  ) ?? [];
  const latest = frame?.events.at(-1);
  const fault = [...events].reverse().find((event) => event.tone === "error");
  const mode = dragBusy ? "Drop on a highlighted socket."
    : bindingGate ? `Choose a dock for ${bindingGate}.`
    : carried ? "Choose an empty socket."
    : brokerOpen ? "Choose an object in the broker."
    : note;
  const status = playing ? latest?.message ?? "Packets in transit."
    : mode || (result === "won" ? `All replies home in ${tick} ticks.`
      : result === "failed" ? fault?.message ?? "A reply failed to arrive."
      : simulation ? latest?.message ?? "Inspecting the run."
      : puzzle.instruction);

  useEffect(() => {
    if (!playing) return;
    const timer = window.setTimeout(() => {
      if (tick < lastTick) {
        setTick(tick + 1);
      } else {
        setPlaying(false);
        if (simulation?.won) setBest((previous) => Math.min(previous ?? tick, tick));
      }
    }, tickDuration);
    return () => window.clearTimeout(timer);
  }, [playing, tick, lastTick, simulation]);

  function clearRun() {
    setSimulation(undefined);
    setTick(0);
    setNote("");
  }

  function cancelMove() {
    setCarried(null);
    setBindingGate(null);
    setBrokerOpen(false);
    setNote("");
  }

  function install(next: Set<RelaySlot>) {
    if (!withinRelayBudget(next, puzzle)) {
      setNote("Pick up a relay from the board first.");
      return;
    }
    setRelays(next);
    setCarried(null);
    clearRun();
  }

  function move(from: RelaySlot, to: RelaySlot) {
    if (playing || bindingGate || !relays.has(from) || relays.has(to)) return;
    const next = new Set(relays);
    next.delete(from);
    next.add(to);
    install(next);
  }

  function selectRelay(slot: RelaySlot) {
    if (playing || bindingGate) return;
    setBrokerOpen(false);
    if (relays.has(slot)) {
      setNote("");
      setCarried(carried === slot ? null : slot);
    } else if (carried) {
      move(carried, slot);
    } else {
      install(new Set([...relays, slot]));
    }
  }

  function toggleBroker() {
    setCarried(null);
    setBindingGate(null);
    setBrokerOpen(!brokerOpen);
    setNote("");
  }

  function bind(dock: DockId) {
    if (!bindingGate) return;
    setBindings((current) => ({ ...current, [bindingGate]: dock }));
    setBindingGate(null);
    clearRun();
  }

  function run() {
    cancelMove();
    setSimulation(simulate(puzzle, relays, bindings));
    setTick(1);
    setPlaying(true);
  }

  function reset() {
    cancelMove();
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
    <>
      <section className="game-field" aria-label="Colony board" onKeyDown={(event) => {
        if (event.key === "Escape") cancelMove();
      }}>
        <header className="game-field-header">
          <div>
            <h1>{puzzle.title}</h1>
            <p>{puzzle.objective}</p>
          </div>
          <div className="game-field-controls">
            <button className="game-icon-button" type="button" aria-label={copied ? "Puzzle link copied" : "Copy puzzle link"} onClick={share}>
              {copied ? <Check size={17} /> : <Link2 size={17} />}
              <span>{copied ? "Copied" : "Share"}</span>
            </button>
            <button className="game-icon-button" type="button" disabled={playing || dragBusy} onClick={reset} aria-label="Reset puzzle" title="Reset puzzle">
              <RotateCcw size={17} aria-hidden />
            </button>
          </div>
        </header>

        {shareUrl && <input className="game-share-field" aria-label="Puzzle link" readOnly value={shareUrl} onFocus={(event) => event.currentTarget.select()} />}
        <div className="game-display">
          <Board
            puzzle={puzzle}
            relays={relays}
            frame={frame}
            running={playing}
            carried={carried}
            bindings={bindings}
            bindingGate={bindingGate}
            brokerOpen={brokerOpen}
            onRelay={selectRelay}
            onMove={move}
            onDragBusy={(busy) => {
              setDragBusy(busy);
              if (busy) cancelMove();
            }}
            onBroker={toggleBroker}
            onSelectGate={(gate) => { setBindingGate(gate); setBrokerOpen(false); }}
            onDock={bind}
          />
          <div className="game-readout" aria-label="Run status">
            <div><span>Ticks</span><b>{tick}<small>/{puzzle.deadline}</small></b></div>
            <div><span>Replies</span><b>{frame?.delivered ?? 0}<small>/{puzzle.requests.length}</small></b></div>
            <div><span>Relays</span><b>{relays.size}<small>/{puzzle.relayLimit}</small></b></div>
          </div>
          <div className="game-controls-hint">
            Drag a relay to move it <span>·</span> Click the broker to set an address
          </div>
        </div>

        <div className="game-action">
          <div className="game-feedback">
            <p className="game-status" data-result={result} role="status">
              {result === "won" && !mode && <Check size={17} aria-hidden />}
              {result === "failed" && !mode && <CircleAlert size={17} aria-hidden />}
              {status}
            </p>
            {result === "won" && frame && (
              <p className="game-arrivals">
                {puzzle.requests.map(({ robot }) => (
                  <span key={robot}>{nodes[robot].label} <b>{frame.arrivals[robot]}</b></span>
                ))}
                {best !== undefined && <span>Best <b>{best}</b></span>}
              </p>
            )}
          </div>
          <div className="game-action-buttons">
            {(carried || bindingGate || brokerOpen) && (
              <button type="button" className="game-icon-button" aria-label="Cancel move" onClick={cancelMove}><X size={17} /></button>
            )}
            <button className={result === "won" && nextPuzzle ? "game-icon-button" : "game-run"} type="button" disabled={playing || dragBusy} onClick={run}>
              <Radio size={19} aria-hidden />{playing ? "In flight…" : "Send requests"}
            </button>
            {result === "won" && nextPuzzle && <a className="game-run" href={`#${nextPuzzle.id}`}>Next puzzle</a>}
          </div>
        </div>
      </section>

      <details className="game-trace">
        <summary>Packet log{events.length ? ` · ${events.length} events` : ""}</summary>
        <div className="game-trace-content">
          <div className="game-tick-control">
            <button type="button" className="game-icon-button" aria-label="Previous tick" disabled={playing || tick <= 0} onClick={() => setTick(tick - 1)}>
              <ChevronLeft size={16} />
            </button>
            <span>Tick <b>{tick}/{puzzle.deadline}</b></span>
            <button type="button" className="game-icon-button" aria-label="Next tick" disabled={playing || tick >= lastTick} onClick={() => setTick(tick + 1)}>
              <ChevronRight size={16} />
            </button>
          </div>
          {events.length > 0 ? (
            <ol className="game-trace-events">
              {[...events].reverse().map(({ message, tone, tick }, index) => (
                <li key={`${tick}-${index}`} data-tone={tone}>
                  <time>{String(tick).padStart(2, "0")}</time>
                  <span>{message}</span>
                </li>
              ))}
            </ol>
          ) : <p>Send the requests to see what each packet does.</p>}
        </div>
      </details>
    </>
  );
}

"use client";

import { useEffect, useRef, useState, type PointerEvent } from "react";
import { createPortal } from "react-dom";
import {
  ACESFilmicToneMapping,
  AdditiveBlending,
  AmbientLight,
  BoxGeometry,
  CanvasTexture,
  DirectionalLight,
  Group,
  Mesh,
  MeshBasicMaterial,
  MeshStandardMaterial,
  OrthographicCamera,
  PCFShadowMap,
  Plane,
  Raycaster,
  Scene,
  SphereGeometry,
  Sprite,
  SpriteMaterial,
  Vector2,
  Vector3,
  WebGLRenderer,
  type BufferGeometry,
  type Material,
  type Object3D,
} from "three";
import { GLTFLoader } from "three/addons/loaders/GLTFLoader.js";
import {
  links,
  nodes,
  relaySlots,
  type DockId,
  type GateId,
  type Bindings,
  type Frame,
  type NodeId,
  type Puzzle,
  type RelaySlot,
} from "./network";

type BoardState = {
  puzzle: Puzzle;
  relays: ReadonlySet<RelaySlot>;
  frame?: Frame;
  lifted?: RelaySlot;
};
type BoardProps = BoardState & {
  running: boolean;
  carried: RelaySlot | null;
  bindings: Bindings;
  bindingGate: GateId | null;
  brokerOpen: boolean;
  onRelay: (slot: RelaySlot) => void;
  onMove: (from: RelaySlot, to: RelaySlot) => void;
  onDragBusy: (busy: boolean) => void;
  onBroker: () => void;
  onSelectGate: (gate: GateId) => void;
  onDock: (dock: DockId) => void;
};

type Point = { left: string; top: string };
type Pixels = { x: number; y: number };
type Gesture = { pointerId: number; source: RelaySlot; origin: Pixels; active: boolean; outside: boolean };
type DragMarker = {
  source: RelaySlot;
  position: Pixels;
  target: RelaySlot | null;
  phase: "dragging" | "snapping" | "returning";
  duration: number;
  outside: boolean;
};
type Positions = Partial<Record<NodeId, { control: Point; label: Point }>>;

const nodeIds = Object.keys(nodes) as NodeId[];
const dockIds: readonly DockId[] = ["dock-a", "dock-b"];
const relayGripHeight = 0.32;
const touchClearance = 22;
export const tickDuration = 585;

function point(id: NodeId, height = 0.1) {
  return new Vector3(nodes[id].x, height, nodes[id].z);
}

function dispose(root: Object3D) {
  const geometries = new Set<BufferGeometry>();
  const materials = new Set<Material>();
  root.traverse((object) => {
    if (!(object instanceof Mesh)) return;
    geometries.add(object.geometry);
    for (const material of Array.isArray(object.material) ? object.material : [object.material]) {
      materials.add(material);
    }
  });
  for (const geometry of geometries) geometry.dispose();
  for (const material of materials) material.dispose();
}

function createBoard(
  mount: HTMLDivElement,
  onPositions: (positions: Positions) => void,
  onReady: () => void,
  onError: () => void,
) {
  const renderer = new WebGLRenderer({ alpha: true, antialias: true });
  renderer.setPixelRatio(Math.min(window.devicePixelRatio, 1.75));
  renderer.setClearColor(0x000000, 0);
  renderer.toneMapping = ACESFilmicToneMapping;
  renderer.toneMappingExposure = 1.3;
  renderer.shadowMap.enabled = true;
  renderer.shadowMap.type = PCFShadowMap;
  mount.appendChild(renderer.domElement);
  const scene = new Scene();
  const camera = new OrthographicCamera();
  camera.position.set(3.1, 12, 11.7);
  camera.lookAt(0.38, -0.42, 0.02);
  camera.updateMatrixWorld();

  scene.add(new AmbientLight(0xd4c9ff, 1.65));
  const key = new DirectionalLight(0xffdfc2, 3.1);
  key.position.set(-6, 10, 4);
  key.castShadow = true;
  key.shadow.mapSize.set(1024, 1024);
  key.shadow.camera.left = -8;
  key.shadow.camera.right = 8;
  key.shadow.camera.top = 7;
  key.shadow.camera.bottom = -7;
  key.shadow.normalBias = 0.035;
  const rim = new DirectionalLight(0x9acbff, 1.75);
  rim.position.set(2, 4, -7);
  scene.add(key, rim);

  const cableIdle = new MeshStandardMaterial({ color: 0x4c5678, roughness: 0.68 });
  const cableLive = new MeshStandardMaterial({ color: 0x86a9c8, emissive: 0x397584, roughness: 0.48 });
  const cableRequest = new MeshBasicMaterial({ color: 0x55e7d2 });
  const cableReply = new MeshBasicMaterial({ color: 0xffbd7b });
  const cables = links.map(([from, to]) => {
    const start = point(from, 0.044);
    const end = point(to, 0.044);
    const segment = new Mesh<BoxGeometry, Material>(new BoxGeometry(start.distanceTo(end), 0.034, 0.044), cableIdle);
    segment.position.copy(start).lerp(end, 0.5);
    segment.rotation.y = -Math.atan2(end.z - start.z, end.x - start.x);
    scene.add(segment);
    return { from, to, segment };
  });
  const packetShape = new SphereGeometry(0.125, 16, 10);
  const glowCanvas = document.createElement("canvas");
  glowCanvas.width = glowCanvas.height = 64;
  const glowContext = glowCanvas.getContext("2d")!;
  const fade = glowContext.createRadialGradient(32, 32, 0, 32, 32, 32);
  fade.addColorStop(0, "#fff");
  fade.addColorStop(0.24, "#ffffffbc");
  fade.addColorStop(0.55, "#ffffff35");
  fade.addColorStop(1, "#ffffff00");
  glowContext.fillStyle = fade;
  glowContext.fillRect(0, 0, 64, 64);
  const glowTexture = new CanvasTexture(glowCanvas);
  const packetColors = { request: 0x83ffdc, reply: 0xffc982 };
  const packets = ["robot-a", "robot-b"].map((id) => {
    const holder = new Group();
    const core = new Mesh(packetShape, new MeshBasicMaterial({ toneMapped: false }));
    const halo = new Sprite(new SpriteMaterial({
      map: glowTexture,
      blending: AdditiveBlending,
      transparent: true,
      depthWrite: false,
      depthTest: false,
      toneMapped: false,
    }));
    halo.scale.setScalar(1.45);
    const tail = [0.56, 0.35, 0.21].map((scale) => {
      const trail = new Mesh(packetShape, new MeshBasicMaterial({ toneMapped: false }));
      trail.scale.setScalar(scale);
      scene.add(trail);
      return trail;
    });
    holder.add(core, halo);
    holder.visible = false;
    scene.add(holder);
    return { id, holder, core, halo, tail };
  });

  let models: Group | undefined;
  const relayModels = new Map<RelaySlot, { installed: Object3D; empty: Object3D }>();
  let source: Group | undefined;
  let state: BoardState | undefined;
  let frame: Frame | undefined;
  let openDocks = new Set<DockId>();
  let requestAnimation = 0;
  let dragAnimation = 0;
  let movingRelay: Object3D | undefined;
  let lastDrag: DragMarker | null = null;
  const lift = 0.46;
  const pickupPlane = new Plane(new Vector3(0, 1, 0), -(relayGripHeight + lift));
  const raycaster = new Raycaster();
  const pointer = new Vector2();
  const projected = new Vector3();
  let closed = false;
  const render = () => renderer.render(scene, camera);

  function resize() {
    const { clientWidth: width, clientHeight: height } = mount;
    if (!width || !height) return;
    renderer.setSize(width, height, false);
    const viewWidth = Math.max(13, 8.1 * width / height);
    const viewHeight = viewWidth * height / width;
    camera.left = -viewWidth / 2;
    camera.right = viewWidth / 2;
    camera.top = viewHeight / 2;
    camera.bottom = -viewHeight / 2;
    camera.updateProjectionMatrix();

    function screen(at: Vector3) {
      const projected = at.project(camera);
      return { left: `${(projected.x + 1) * 50}%`, top: `${(1 - projected.y) * 50}%` };
    }

    const positions: Positions = {};
    for (const id of nodeIds) {
      const label = point(id);
      label.z += id === "bypass" ? 0.38 : 0.61;
      positions[id] = { control: screen(point(id, relayGripHeight)), label: screen(label) };
    }
    onPositions(positions);
    render();
  }

  const observer = new ResizeObserver(resize);
  observer.observe(mount);

  function syncModels(current: BoardState) {
    if (!source) return;
    if (models) scene.remove(models);
    const layout = new Group();
    models = layout;
    function put(name: string, x: number, z: number) {
      const template = source?.getObjectByName(name);
      if (!template) throw new Error(`The Blender export has no ${name} model.`);
      const model = template.clone(true);
      model.position.set(x, model.position.y, z);
      model.traverse((object) => {
        if (object instanceof Mesh) {
          object.castShadow = name !== "Board";
          object.receiveShadow = true;
        }
      });
      layout.add(model);
      return model;
    }

    put("Board", 0, 0);
    put("Broker", nodes.broker.x, nodes.broker.z);
    for (const { robot } of current.puzzle.requests) {
      put("Robot", nodes[robot].x, nodes[robot].z);
    }
    for (const slot of relaySlots) {
      const { x, z } = nodes[slot];
      relayModels.set(slot, { installed: put("Relay", x, z), empty: put("Socket", x, z) });
    }
    updateRelays(current);
    for (const dock of dockIds) {
      const { x, z } = nodes[dock];
      put("Dock", x, z);
      if (Object.values(current.puzzle.gateLocations).includes(dock)) {
        const gate = put("Gate", x, z);
        gate.name = dock;
      }
    }
    scene.add(layout);
  }

  function updateRelays(current: BoardState) {
    for (const [slot, parts] of relayModels) {
      parts.installed.visible = current.relays.has(slot) && current.lifted !== slot;
      parts.empty.visible = !parts.installed.visible;
    }
  }

  function updateDrag(marker: DragMarker | null) {
    lastDrag = marker;
    cancelAnimationFrame(dragAnimation);
    if (!movingRelay) return;
    const relay = movingRelay;
    if (!marker || marker.outside) {
      if (relay.visible) {
        relay.visible = false;
        render();
      }
      return;
    }

    if (marker.phase === "dragging") {
      const bounds = mount.getBoundingClientRect();
      pointer.set(
        (marker.position.x - bounds.left) / bounds.width * 2 - 1,
        1 - (marker.position.y - bounds.top) / bounds.height * 2,
      );
      raycaster.setFromCamera(pointer, camera);
      if (raycaster.ray.intersectPlane(pickupPlane, projected)) {
        relay.position.set(projected.x, lift, projected.z);
        relay.visible = true;
        render();
      }
      return;
    }

    const from = relay.position.clone();
    const destination = point(marker.target ?? marker.source, 0);
    const start = performance.now();
    const duration = marker.duration;
    function land(now: number) {
      const progress = duration ? Math.min(1, (now - start) / duration) : 1;
      relay.position.lerpVectors(from, destination, 1 - (1 - progress) ** 3);
      relay.visible = true;
      render();
      if (progress < 1) dragAnimation = requestAnimationFrame(land);
    }
    land(start);
  }

  void new GLTFLoader().loadAsync("/game/station.glb").then(({ scene: asset }) => {
    if (closed) {
      dispose(asset);
      return;
    }
    const relayTemplate = asset.getObjectByName("Relay");
    if (!relayTemplate) throw new Error("The Blender export has no relay.");
    source = asset;
    movingRelay = relayTemplate.clone(true);
    movingRelay.visible = false;
    movingRelay.traverse((part) => {
      if (part instanceof Mesh) part.castShadow = true;
    });
    scene.add(movingRelay);
    if (state) syncModels(state);
    displayFrame(frame);
    if (lastDrag) updateDrag(lastDrag);
    onReady();
  }).catch(() => {
    if (!closed) onError();
  });

  function displayFrame(next?: Frame) {
    cancelAnimationFrame(requestAnimation);
    const priorOpenDocks = openDocks;
    openDocks = new Set(next?.openDocks);
    const panels = dockIds.map((dock) => ({ dock, panel: models?.getObjectByName(dock)?.getObjectByName("GatePanel") }));
    const starts = performance.now();
    const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)").matches;
    const motions = next?.motions ?? [];

    function animate(time: number) {
      const progress = reducedMotion ? 1 : Math.min((time - starts) / (tickDuration * 0.94), 1);
      const distance = Math.min(progress / 0.72, 1);
      const gateMotion = motions.length ? Math.max(0, (progress - 0.72) / 0.28) : 1;
      for (const { dock, panel } of panels) {
        if (!panel) continue;
        const wasOpen = priorOpenDocks.has(dock) ? 1 : 0;
        const open = openDocks.has(dock) ? 1 : 0;
        const height = wasOpen + (open - wasOpen) * gateMotion;
        panel.position.y = height * 0.58;
        panel.scale.y = 1 - height * 0.71;
      }
      for (const packet of packets) {
        const motion = motions.find((move) => move.id === packet.id);
        packet.holder.visible = Boolean(motion);
        for (const trail of packet.tail) trail.visible = false;
        if (!motion) continue;
        const held = motion.from === motion.to;
        const from = point(motion.from, 0.69);
        const to = point(motion.to, 0.69);
        packet.holder.position.copy(from).lerp(to, distance);
        const color = held ? 0xff9e65 : packetColors[motion.kind];
        packet.core.material.color.setHex(color);
        packet.halo.material.color.setHex(color);
        packet.halo.material.opacity = held ? 0.65 : 0.88;
        if (!held && distance < 1) {
          packet.tail.forEach((trail, index) => {
            const position = distance - (index + 1) * 0.09;
            trail.visible = position > 0;
            trail.position.copy(from).lerp(to, Math.max(0, position));
            trail.material.color.setHex(color);
          });
        }
      }
      render();
      if (motions.length && progress < 1) requestAnimation = requestAnimationFrame(animate);
    }
    animate(starts);
  }

  return {
    updateDrag,
    update(current: BoardState) {
      if (state?.puzzle !== current.puzzle) syncModels(current);
      updateRelays(current);
      state = current;
      frame = current.frame;
      const active = new Set<NodeId>(["broker", ...dockIds, ...current.relays, ...current.puzzle.requests.map(({ robot }) => robot)]);
      for (const { from, to, segment } of cables) {
        const traffic = frame?.motions.find((move) => (
          (move.from === from && move.to === to) || (move.from === to && move.to === from)
        ));
        segment.material = traffic?.kind === "request" ? cableRequest
          : traffic?.kind === "reply" ? cableReply
            : active.has(from) && active.has(to) ? cableLive : cableIdle;
      }
      displayFrame(frame);
    },
    close() {
      closed = true;
      observer.disconnect();
      cancelAnimationFrame(requestAnimation);
      cancelAnimationFrame(dragAnimation);
      if (source) dispose(source);
      dispose(scene);
      cableIdle.dispose();
      cableLive.dispose();
      cableRequest.dispose();
      cableReply.dispose();
      for (const packet of packets) packet.halo.material.dispose();
      glowTexture.dispose();
      renderer.dispose();
      renderer.domElement.remove();
    },
  };
}

export function Board({
  puzzle, relays, frame, running, carried, bindings, bindingGate, brokerOpen,
  onRelay, onMove, onDragBusy, onBroker, onSelectGate, onDock,
}: BoardProps) {
  const mount = useRef<HTMLDivElement>(null);
  const controller = useRef<ReturnType<typeof createBoard> | null>(null);
  const buttons = useRef<Partial<Record<RelaySlot, HTMLButtonElement>>>({});
  const gesture = useRef<Gesture | null>(null);
  const suppressClick = useRef(false);
  const settleTimer = useRef<number | undefined>(undefined);
  const [positions, setPositions] = useState<Positions>({});
  const [loadError, setLoadError] = useState(false);
  const [relayReady, setRelayReady] = useState(false);
  const [marker, setMarker] = useState<DragMarker | null>(null);
  const lifted = marker?.source;
  const dragging = marker?.phase === "dragging";

  useEffect(() => {
    const element = mount.current;
    if (!element) return;
    try {
      controller.current = createBoard(element, setPositions, () => setRelayReady(true), () => setLoadError(true));
    } catch {
      queueMicrotask(() => setLoadError(true));
    }
    return () => {
      controller.current?.close();
      controller.current = null;
    };
  }, []);

  useEffect(() => {
    controller.current?.update({ puzzle, relays, frame, lifted });
  }, [puzzle, relays, frame, lifted]);

  useEffect(() => {
    controller.current?.updateDrag(marker);
  }, [marker]);

  useEffect(() => () => window.clearTimeout(settleTimer.current), []);

  useEffect(() => {
    if (!dragging) return;
    document.documentElement.classList.add("relay-pointer-grabbing");
    return () => document.documentElement.classList.remove("relay-pointer-grabbing");
  }, [dragging]);

  const alerts = frame?.events.filter(({ tone }) => tone === "wait" || tone === "error");

  function location(id: NodeId) {
    if (!loadError || positions[id]) return positions[id];
    const { x, z } = nodes[id];
    const left = `${50 + x * 8}%`;
    return { control: { left, top: `${49 + z * 10}%` }, label: { left, top: `${57 + z * 10}%` } };
  }

  function socketAt(x: number, y: number) {
    const hit = document.elementFromPoint(x, y)?.closest<HTMLButtonElement>("[data-relay-slot]");
    if (!hit) return null;
    const slot = relaySlots.find((name) => buttons.current[name] === hit);
    return slot && !relays.has(slot) ? slot : null;
  }

  function startGesture(event: PointerEvent<HTMLButtonElement>, slot: RelaySlot) {
    suppressClick.current = false;
    if (!relays.has(slot) || running || bindingGate || marker || gesture.current || !event.isPrimary || event.button !== 0) return;
    gesture.current = {
      pointerId: event.pointerId,
      source: slot,
      origin: { x: event.clientX, y: event.clientY },
      active: false,
      outside: false,
    };
    event.currentTarget.setPointerCapture(event.pointerId);
  }

  function moveGesture(event: PointerEvent<HTMLDivElement>) {
    const current = gesture.current;
    if (!current || current.pointerId !== event.pointerId) return;
    if (!current.active) {
      if (Math.hypot(event.clientX - current.origin.x, event.clientY - current.origin.y) < 5) return;
      current.active = true;
      suppressClick.current = true;
      onDragBusy(true);
    }
    const bounds = mount.current!.getBoundingClientRect();
    const { clientX: x, clientY: y } = event;
    current.outside = x < bounds.left || x > bounds.right || y < bounds.top || y > bounds.bottom;
    setMarker({
      source: current.source,
      position: { x, y: y - (event.pointerType === "touch" ? touchClearance : 0) },
      target: socketAt(x, y),
      phase: "dragging",
      duration: 0,
      outside: current.outside,
    });
  }

  function settleGesture(pointerId: number, target: RelaySlot | null) {
    const current = gesture.current;
    if (!current || current.pointerId !== pointerId) return;
    gesture.current = null;

    const sourceButton = buttons.current[current.source];
    if (sourceButton?.hasPointerCapture(pointerId)) sourceButton.releasePointerCapture(pointerId);
    if (!current.active) return;

    const anchor = buttons.current[target ?? current.source]!.getBoundingClientRect();
    const position = { x: anchor.left + anchor.width / 2, y: anchor.top + anchor.height / 2 };
    const duration = matchMedia("(prefers-reduced-motion: reduce)").matches ? 0 : 220;
    setMarker({
      source: current.source,
      position,
      target,
      phase: target ? "snapping" : "returning",
      duration,
      outside: !target && current.outside,
    });
    settleTimer.current = window.setTimeout(() => {
      if (target) onMove(current.source, target);
      setMarker(null);
      onDragBusy(false);
    }, duration);
  }

  return (
    <div
      className="game-stage"
      data-binding={Boolean(bindingGate)}
      onPointerMove={moveGesture}
      onPointerUp={(event) => settleGesture(event.pointerId, socketAt(event.clientX, event.clientY))}
      onPointerCancel={(event) => settleGesture(event.pointerId, null)}
      onLostPointerCapture={(event) => settleGesture(event.pointerId, null)}
      onKeyDown={(event) => {
        if (event.key !== "Escape" || !gesture.current) return;
        event.stopPropagation();
        settleGesture(gesture.current.pointerId, null);
      }}
    >
      <div className="game-canvas" ref={mount} aria-hidden />
      {loadError && <p className="game-render-note">3D is unavailable in this browser. Use the labelled sockets and docks.</p>}
      {relaySlots.map((slot) => {
        const at = location(slot);
        if (!at) return null;
        const installed = relays.has(slot);
        const problem = alerts?.find(({ node }) => node === slot);
        return (
          <div key={slot}>
            <button
              className="game-slot-target"
              style={at.control}
              type="button"
              disabled={running || Boolean(bindingGate)}
              data-installed={installed}
              data-selected={carried === slot}
              data-relay-slot={slot}
              data-lifted={lifted === slot}
              data-drag-valid={dragging && !installed}
              data-drag-target={marker?.target === slot}
              data-alert={problem?.tone}
              aria-pressed={carried === slot}
              aria-label={`${installed ? "Pick up relay at" : "Place relay at"} ${nodes[slot].label}`}
              ref={(button) => {
                if (button) buttons.current[slot] = button;
                else delete buttons.current[slot];
              }}
              onPointerDown={(event) => startGesture(event, slot)}
              onClick={(event) => {
                if (event.detail && suppressClick.current) {
                  suppressClick.current = false;
                  return;
                }
                if (!marker) onRelay(slot);
              }}
            />
            <span
              className="game-board-label"
              data-inactive={!installed}
              data-drag-target={marker?.target === slot}
              style={at.label}
            >
              {nodes[slot].label}
            </span>
          </div>
        );
      })}
      {(["robot-a", "robot-b", "broker", "dock-a", "dock-b"] as const).map((id) => {
        const at = location(id);
        if (!at) return null;
        if (id.startsWith("robot") && !puzzle.requests.some(({ robot }) => robot === id)) return null;
        const gate = Object.entries(puzzle.gateLocations).find(([, dock]) => dock === id)?.[0];
        const problem = alerts?.find(({ node }) => node === id);

        if (id === "broker") {
          return (
            <div key={id}>
              <button
                type="button"
                className="game-node-target game-broker-target"
                style={at.control}
                disabled={running || Boolean(marker)}
                aria-label="Edit broker bindings"
                aria-expanded={brokerOpen}
                onClick={onBroker}
              />
              <span className="game-board-label" data-alert={problem?.tone} style={at.label}>Broker</span>
              {brokerOpen && (
                <div className="game-broker-menu" style={at.label} aria-label="Broker bindings">
                  <strong>Choose a gate</strong>
                  {puzzle.requests.map(({ gate }) => (
                    <button key={gate} type="button" onClick={() => onSelectGate(gate)}>
                      {gate}<span>{bindings[gate] ? nodes[bindings[gate]].label : "Unassigned"}</span>
                    </button>
                  ))}
                </div>
              )}
            </div>
          );
        }

        return (
          <div key={id}>
            {bindingGate && (id === "dock-a" || id === "dock-b") && (
              <button
                type="button"
                className="game-node-target game-dock-target"
                style={at.control}
                aria-label={`Bind ${bindingGate} to ${nodes[id].label}`}
                onClick={() => onDock(id)}
              />
            )}
            <span className="game-board-label" data-alert={problem?.tone} style={at.label}>
              {nodes[id].label}{gate && <b> / {gate}</b>}
            </span>
          </div>
        );
      })}
      {marker && (!relayReady || marker.outside) && createPortal(
        <div
          aria-hidden
          className="game-relay-marker"
          data-phase={marker.phase}
          style={{ left: marker.position.x, top: marker.position.y, transitionDuration: `${marker.duration}ms` }}
        />,
        document.body,
      )}
    </div>
  );
}

"use client";

import { useEffect, useRef, useState } from "react";
import {
  AmbientLight,
  BoxGeometry,
  DirectionalLight,
  Group,
  Mesh,
  MeshBasicMaterial,
  MeshStandardMaterial,
  OrthographicCamera,
  Scene,
  SphereGeometry,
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
  type Frame,
  type NodeId,
  type Puzzle,
  type RelaySlot,
} from "./network";

type BoardState = { puzzle: Puzzle; relays: ReadonlySet<RelaySlot>; frame?: Frame };
type BoardProps = BoardState & { running: boolean; toggleRelay: (slot: RelaySlot) => void };
type Point = { left: string; top: string };
type Positions = Partial<Record<NodeId, { control: Point; label: Point }>>;

const nodeIds = Object.keys(nodes) as NodeId[];
const dockIds: readonly DockId[] = ["dock-a", "dock-b"];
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

function createBoard(mount: HTMLDivElement, onPositions: (positions: Positions) => void, onError: () => void) {
  const renderer = new WebGLRenderer({ alpha: true, antialias: true });
  renderer.setPixelRatio(Math.min(window.devicePixelRatio, 1.75));
  renderer.setClearColor(0x000000, 0);
  mount.appendChild(renderer.domElement);
  const scene = new Scene();
  const camera = new OrthographicCamera();
  camera.position.set(1.7, 12.5, 10.3);
  camera.lookAt(0, -0.16, 0.15);
  camera.updateMatrixWorld();

  scene.add(new AmbientLight(0xc1d5ff, 2.0));
  const key = new DirectionalLight(0xffe5d0, 3.0);
  key.position.set(-5, 8, 6);
  const rim = new DirectionalLight(0x7eadff, 2.4);
  rim.position.set(3, 4, -6);
  scene.add(key, rim);

  const cableIdle = new MeshStandardMaterial({ color: 0x334666, roughness: 0.6 });
  const cableLive = new MeshStandardMaterial({ color: 0x7196b0, emissive: 0x2a5162, roughness: 0.5 });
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
  const packetHalo = new SphereGeometry(0.205, 16, 10);
  const packetColors = { request: 0x83ffdc, reply: 0xffc982 };
  const packets = ["robot-a", "robot-b"].map((id) => {
    const holder = new Group();
    const core = new Mesh(packetShape, new MeshBasicMaterial());
    const halo = new Mesh(packetHalo, new MeshBasicMaterial({ opacity: 0.22, transparent: true, depthWrite: false }));
    holder.add(core, halo);
    holder.visible = false;
    scene.add(holder);
    return { id, holder, core, halo };
  });

  let models: Group | undefined;
  let source: Group | undefined;
  let state: BoardState | undefined;
  let frame: Frame | undefined;
  let requestAnimation = 0;
  let closed = false;
  const render = () => renderer.render(scene, camera);

  function resize() {
    const { clientWidth: width, clientHeight: height } = mount;
    if (!width || !height) return;
    renderer.setSize(width, height, false);
    const viewWidth = Math.max(12.2, 7.8 * width / height);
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
      positions[id] = { control: screen(point(id, 0.32)), label: screen(label) };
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
      layout.add(model);
      return model;
    }

    put("Board", 0, 0);
    put("Broker", nodes.broker.x, nodes.broker.z);
    for (const { robot } of current.puzzle.requests) {
      put("Robot", nodes[robot].x, nodes[robot].z);
    }
    for (const slot of relaySlots) {
      put(current.relays.has(slot) ? "Relay" : "Socket", nodes[slot].x, nodes[slot].z);
    }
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

  void new GLTFLoader().loadAsync("/game/colony.glb").then(({ scene: asset }) => {
    if (closed) {
      dispose(asset);
      return;
    }
    source = asset;
    if (state) syncModels(state);
    displayFrame(frame);
  }).catch(() => {
    if (!closed) onError();
  });

  function displayFrame(next?: Frame) {
    cancelAnimationFrame(requestAnimation);
    for (const dock of dockIds) {
      const panel = models?.getObjectByName(dock)?.getObjectByName("GatePanel");
      if (panel) {
        const open = next?.openDocks.includes(dock);
        panel.position.y = open ? 0.58 : 0;
        panel.scale.y = open ? 0.29 : 1;
      }
    }
    const starts = performance.now();
    const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)").matches;
    const motions = next?.motions ?? [];

    function animate(time: number) {
      const progress = reducedMotion ? 1 : Math.min((time - starts) / (tickDuration * 0.83), 1);
      for (const packet of packets) {
        const motion = motions.find((move) => move.id === packet.id);
        packet.holder.visible = Boolean(motion);
        if (!motion) continue;
        const held = motion.from === motion.to;
        const from = point(motion.from, 0.69);
        const to = point(motion.to, 0.69);
        packet.holder.position.copy(from).lerp(to, progress);
        const color = held ? 0xff9e65 : packetColors[motion.kind];
        packet.core.material.color.setHex(color);
        packet.halo.material.color.setHex(color);
      }
      render();
      if (motions.length && progress < 1) requestAnimation = requestAnimationFrame(animate);
    }
    animate(starts);
  }

  return {
    update(current: BoardState) {
      if (state?.puzzle !== current.puzzle || state.relays !== current.relays) syncModels(current);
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
      if (source) dispose(source);
      dispose(scene);
      cableIdle.dispose();
      cableLive.dispose();
      cableRequest.dispose();
      cableReply.dispose();
      renderer.dispose();
      renderer.domElement.remove();
    },
  };
}

export function Board({ puzzle, relays, frame, running, toggleRelay }: BoardProps) {
  const mount = useRef<HTMLDivElement>(null);
  const controller = useRef<ReturnType<typeof createBoard> | null>(null);
  const [positions, setPositions] = useState<Positions>({});
  const [loadError, setLoadError] = useState(false);

  useEffect(() => {
    const element = mount.current;
    if (!element) return;
    try {
      controller.current = createBoard(element, setPositions, () => setLoadError(true));
    } catch {
      queueMicrotask(() => setLoadError(true));
    }
    return () => {
      controller.current?.close();
      controller.current = null;
    };
  }, []);

  useEffect(() => {
    controller.current?.update({ puzzle, relays, frame });
  }, [puzzle, relays, frame]);

  const alerts = frame?.events.filter(({ tone }) => tone === "wait" || tone === "error");

  return (
    <div className="game-stage">
      <div className="game-canvas" ref={mount} aria-hidden />
      {loadError && <p className="game-canvas-error">The 3D board could not load. Use the relay controls in the console.</p>}
      {relaySlots.map((slot) => {
        const at = positions[slot];
        if (!at || loadError) return null;
        const installed = relays.has(slot);
        const problem = alerts?.find(({ node }) => node === slot);
        return (
          <div key={slot}>
            <button
              className="game-slot-target"
              style={at.control}
              type="button"
              disabled={running}
              data-installed={installed}
              data-alert={problem?.tone}
              aria-label={`${installed ? "Remove relay from" : "Place relay at"} ${nodes[slot].label}`}
              onClick={() => toggleRelay(slot)}
            />
            <span className="game-board-label" data-inactive={!installed} style={at.label}>{nodes[slot].label}</span>
          </div>
        );
      })}
      {(["robot-a", "robot-b", "broker", "dock-a", "dock-b"] as const).map((id) => {
        const at = positions[id];
        if (!at || loadError) return null;
        if (id.startsWith("robot") && !puzzle.requests.some(({ robot }) => robot === id)) return null;
        const gate = Object.entries(puzzle.gateLocations).find(([, dock]) => dock === id)?.[0];
        const problem = alerts?.find(({ node }) => node === id);
        return (
          <span key={id} className="game-board-label" data-alert={problem?.tone} style={at.label}>
            {nodes[id].label}{gate && <b> / {gate}</b>}
          </span>
        );
      })}
    </div>
  );
}

import { listen } from "@tauri-apps/api/event";

/**
 * A peer connection's state.
 */
export type PeerConnState = "connecting" | "online" | "disconnected" | "offline";

/** A remote peer this device currently has a connection entry for. */
export interface PeerStatus {
  /** uuid. */
  id: string;
  state: PeerConnState;
  /** Raw `RTCPeerConnectionState`, kept for logs. */
  pc: string;
  /** Raw `RTCIceConnectionState`, kept for logs. */
  ice: string;
  /** Channels currently carried by this peer. */
  channelIds: number[];
}

interface PeerStatusEvent {
  target: string;
  pc: string;
  ice: string;
}

/** Turn state into extension-readable ones. */
function normalize(pc: string): PeerConnState {
  switch (pc) {
    case "connected":
      return "online";
    case "disconnected":
      return "disconnected";
    case "new":
    case "connecting":
      return "connecting";
    default:
      return "offline";
  }
}

const connStates = new Map<string, { pc: string; ice: string }>();
/** channelId -> peer */
const peerOfChannel = new Map<number, string>();
const listeners = new Set<() => void>();
let snapshot: PeerStatus[] = [];
let listenersReady: Promise<void> | null = null;

/** Get all channels owned by a peer. */
function channelsOf(target: string): number[] {
  const ids: number[] = [];
  for (const [id, owner] of peerOfChannel) {
    if (owner === target) ids.push(id);
  }
  return ids;
}

/** Publish the current status. */
function publish(): void {
  for (const [target, conn] of connStates) {
    // A peer that is gone and carries no channel has nothing left to report.
    if (normalize(conn.pc) === "offline" && channelsOf(target).length === 0) {
      connStates.delete(target);
    }
  }

  snapshot = [...connStates].map(([id, conn]) => ({
    id,
    state: normalize(conn.pc),
    pc: conn.pc,
    ice: conn.ice,
    channelIds: channelsOf(id),
  }));
  listeners.forEach((l) => l());
}

/** Start receiving `peer-status`. */
export function ensurePeerListeners(): Promise<void> {
  if (listenersReady) return listenersReady;
  listenersReady = listen<PeerStatusEvent>("peer-status", (e) => {
    connStates.set(e.payload.target, { pc: e.payload.pc, ice: e.payload.ice });
    publish();
  }).then(() => undefined);
  return listenersReady;
}

/** Record a channel's owner. */
export function trackChannel(target: string, channelId: number): void {
  peerOfChannel.set(channelId, target);
  if (!connStates.has(target)) connStates.set(target, { pc: "new", ice: "new" });
  publish();
}

/** Drop a channel from its peer's Map. */
export function untrackChannel(channelId: number): void {
  if (peerOfChannel.delete(channelId)) publish();
}

/** The peer connection's current state, or null when there is no entry for it. */
export function getPeerStatus(target: string): PeerStatus | null {
  return snapshot.find((p) => p.id === target) ?? null;
}

/** The full peer status list. */
export function listPeerStatus(): PeerStatus[] {
  return snapshot;
}

/**
 * Subscribe to the peer status list.
 * 
 * The handler receives the current list at subscribe time.
 *
 * @returns An unsubscribe function.
 */
export function subscribePeers(cb: () => void): () => void {
  listeners.add(cb);
  return () => {
    listeners.delete(cb);
  };
}

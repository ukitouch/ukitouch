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
/** channelId -> peer and current extension's id */
const peerOfChannel = new Map<number, { target: string; extId: string }>();
/** extId -> the peer it is dialing */
const dialing = new Map<string, string>();
const listeners = new Set<() => void>();
let listenersReady: Promise<void> | null = null;

/** Whether any extension still carries a channel on this peer. */
function carriesAnyChannel(target: string): boolean {
  for (const owner of peerOfChannel.values()) {
    if (owner.target === target) return true;
  }
  return false;
}

/** Whether `extId` carries a channel on `target`. */
function carriesChannel(target: string, extId: string): boolean {
  for (const owner of peerOfChannel.values()) {
    if (owner.target === target && owner.extId === extId) return true;
  }
  return false;
}

/** Whether any extension is dialing this peer. */
function isDialing(target: string): boolean {
  for (const dialed of dialing.values()) {
    if (dialed === target) return true;
  }
  return false;
}

/** The status of `target` for `extId`, or null when it has no stake in it. */
function viewOf(target: string, extId: string, conn: { pc: string; ice: string }): PeerStatus | null {
  if (!carriesChannel(target, extId) && dialing.get(extId) !== target) return null;
  return {
    id: target,
    state: normalize(conn.pc),
    pc: conn.pc,
    ice: conn.ice,
  };
}

/** Publish the current status. */
function publish(): void {
  for (const [target, conn] of connStates) {
    // the peer nothing left to report
    if (normalize(conn.pc) === "offline" && !carriesAnyChannel(target) && !isDialing(target)) {
      connStates.delete(target);
    }
  }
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
export function trackChannel(target: string, channelId: number, extId: string): void {
  peerOfChannel.set(channelId, { target, extId });
  if (!connStates.has(target)) connStates.set(target, { pc: "new", ice: "new" });
  publish();
}

/** Drop a channel from its peer's Map. */
export function untrackChannel(channelId: number): void {
  if (peerOfChannel.delete(channelId)) publish();
}

/** Record that `extId` is dialing `target`. */
export function beginDial(extId: string, target: string): void {
  dialing.set(extId, target);
  publish();
}

/** The peer `extId` is dialing, or null when it isn't. */
export function dialTarget(extId: string): string | null {
  return dialing.get(extId) ?? null;
}

/** `extId` is no longer dialing. */
export function endDial(extId: string): void {
  if (dialing.delete(extId)) publish();
}

/** The peer connection's current state, or null when there is no entry for it. */
export function getPeerStatus(target: string, extId: string): PeerStatus | null {
  const conn = connStates.get(target);
  if (!conn) return null;
  return viewOf(target, extId, conn);
}

/** The full peer status list. */
export function listPeerStatus(extId: string): PeerStatus[] {
  const peers: PeerStatus[] = [];
  for (const [target, conn] of connStates) {
    const status = viewOf(target, extId, conn);
    if (status) peers.push(status);
  }
  return peers;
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

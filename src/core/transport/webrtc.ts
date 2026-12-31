import { Channel as IpcChannel, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { deviceUuid, genTempId } from "../identity";
import type { Channel, ChannelState } from ".";
import { ensurePeerListeners, trackChannel, untrackChannel, beginDial, endDial, dialTarget } from "./peers";
import { createStore } from "../utils/store";
import { toDisposable, type Disposable } from "../types";
import { showToast } from "../../api";

//#region Config

/** localStorage key holding {@link serverConfig}. */
export const SERVER_CONFIG_KEY = "ukitouch.serverConfig";

/** Server settings, edited on the settings page. */
export interface ServerConfig {
  /** Full WebSocket URL of the signaling server. */
  signalingUrl: string;
  /** ICE server URLs, e.g. ["stun:host:3478", "turn:user:pass@host:3478"]. */
  iceServers: string[];
}

const serverConfig = loadServerConfig();

function loadServerConfig(): ServerConfig {
  try {
    const saved = JSON.parse(localStorage.getItem(SERVER_CONFIG_KEY) ?? "null");
    return {
      signalingUrl:
        typeof saved?.signalingUrl === "string" ? saved.signalingUrl : "",
      iceServers: Array.isArray(saved?.iceServers)
        ? saved.iceServers.filter((s: unknown): s is string => typeof s === "string")
        : [],
    };
  } catch {
    return { signalingUrl: "", iceServers: [] };
  }
}

//#endregion
//#region Signaling

interface Forwarded {
  from: string;
  value: Record<string, unknown>;
}

interface SignalingError {
  error: string;
  [key: string]: unknown;
}

interface SignalingApi {
  connect(url: string, id: string, force?: boolean): Promise<void>;
  send(to: string, payload: Record<string, unknown>): Promise<void>;
  query(id: string): Promise<boolean>;
  disconnect(): Promise<void>;
  onForward(h: (f: Forwarded) => void): () => void;
  onNotice(h: (message: string) => void): () => void;
  onError(h: (e: SignalingError) => void): () => void;
  onStatus(h: (status: SignalingStatus) => void): () => void;
}

/** Connection lifecycle reported by `net::signaling::Status`. */
type SignalingStatus = "Connecting" | "Connected" | "Disconnected";

interface ForwardEvent {
  name: string;
  from: string;
  value: Record<string, unknown>;
}
interface NoticeEvent {
  name: string;
  message: string;
}
interface ErrorEvent {
  name: string;
  error: SignalingError;
}
interface StatusEvent {
  name: string;
  status: SignalingStatus;
}

/**
 * @param name unique name for the signaling connection
 */
function createSignaling(name: string): SignalingApi {
  const forwardHandlers = new Set<(f: Forwarded) => void>();
  const noticeHandlers = new Set<(message: string) => void>();
  const errorHandlers = new Set<(e: SignalingError) => void>();
  const statusHandlers = new Set<(status: SignalingStatus) => void>();
  let unlisten: Promise<UnlistenFn> | null = null;

  /** Listen event from backend. */
  async function initSigListener(): Promise<void> {
    if (unlisten) return;
    const [f, n, err, s] = await Promise.all([
      listen<ForwardEvent>("sig-forward", (e) => {
        if (e.payload.name === name) {
          forwardHandlers.forEach((h) =>
            h({ from: e.payload.from, value: e.payload.value })
          );
        }
      }),
      listen<NoticeEvent>("sig-notice", (e) => {
        if (e.payload.name === name) {
          noticeHandlers.forEach((h) => h(e.payload.message));
        }
      }),
      listen<ErrorEvent>("sig-error", (e) => {
        if (e.payload.name === name) {
          errorHandlers.forEach((h) => h(e.payload.error));
        }
      }),
      listen<StatusEvent>("sig-status", (e) => {
        if (e.payload.name === name) {
          statusHandlers.forEach((h) => h(e.payload.status));
        }
      }),
    ]);
    unlisten = Promise.resolve(() => {
      f();
      n();
      err();
      s();
    });
  }

  return {
    async connect(url, id, force = false) {
      await initSigListener();
      await invoke("sig_connect", { name, url, id, force });
    },
    send(to, payload) {
      return invoke("sig_send", { name, to, payload });
    },
    query(id) {
      return invoke<boolean>("sig_query", { name, id });
    },
    disconnect() {
      return invoke("sig_disconnect", { name });
    },
    onForward(h) {
      forwardHandlers.add(h);
      return () => {
        forwardHandlers.delete(h);
      };
    },
    onNotice(h) {
      noticeHandlers.add(h);
      return () => {
        noticeHandlers.delete(h);
      };
    },
    onError(h) {
      errorHandlers.add(h);
      return () => {
        errorHandlers.delete(h);
      };
    },
    onStatus(h) {
      statusHandlers.add(h);
      return () => {
        statusHandlers.delete(h);
      };
    },
  };
}

/** Shared primary (uuid) signaling connection. */
const signaling = createSignaling("primary");

/** An ICE server entry the backend refused, with the reason it is unusable. */
export interface IceReject {
  entry: string;
  reason: string;
}

export async function applyIceServers(iceServers: string[]): Promise<IceReject[]> {
  return await invoke("net_configure", { iceServers });
}

/** Set ICE servers and connect the permanent signaling connection. */
export async function startSignaling(): Promise<void> {
  await invoke("net_configure", { iceServers: serverConfig.iceServers });
  await ensurePeerListeners();
  await ensureChannelListeners();
  signaling.onNotice((m) => console.warn("[sig]", m));
  signaling.onError((e) => console.warn("[sig]", e));
  signaling.onStatus((s) => console.log("[sig] primary", s));
  await signaling.connect(serverConfig.signalingUrl, deviceUuid, true);
}

/**
 * Reload server config and reconnect to the signaling server.
 */
export async function reconnectSignaling(next: ServerConfig): Promise<void> {
  const tempIdOn = isTempIdOn();
  Object.assign(serverConfig, next);

  await invoke("webrtc_close_all").catch((e) =>
    console.error("[webrtc] close all failed", e)
  );
  await disableTempId();
  await signaling.disconnect();
  await startSignaling();
  if (tempIdOn) await enableTempId();
}


//#endregion
//#region Temp-id

/** Pending temp id map to be store as uuid for an actual device */
const pendingResolves = new Map<string, (uuid: string) => void>();
let signalingTemp: ReturnType<typeof createSignaling> | null = null;

signaling.onForward((f) => {
  // A resolve reply carries the target device's uuid.
  if (typeof f.value.uuid === "string") {
    const resolve = pendingResolves.get(f.from);
    if (resolve) {
      pendingResolves.delete(f.from);
      resolve(f.value.uuid);
    }
  }
});

function resolveUuid(tempId: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pendingResolves.delete(tempId);
      reject(new Error(`could not resolve id \`${tempId}\``));
    }, 5000);
    pendingResolves.set(tempId, (uuid) => {
      clearTimeout(timer);
      resolve(uuid);
    });
    signaling.send(tempId, { resolve: true }).catch((e) => {
      clearTimeout(timer);
      pendingResolves.delete(tempId);
      reject(e);
    });
  });
}

/** Translate a dial target (temp-id or uuid) to a uuid. */
async function resolveTarget(targetId: string): Promise<string> {
  return /^\d{9}$/.test(targetId) ? resolveUuid(targetId) : targetId;
}

export const tempIdStore = createStore<{ enabled: boolean; id: string | null }>({
  enabled: false,
  id: null,
});

function isTempIdOn(): boolean {
  return tempIdStore.get().enabled;
}

/** Collisions tolerated before giving up on a temp id. */
const TEMP_ID_ATTEMPTS = 5;

/** Pick a temp id no one holds. */
async function pickTempId(): Promise<string> {
  for (let i = 0; i < 20; i++) {
    const id = genTempId();
    if (!(await signaling.query(id))) return id;
  }
  throw new Error("no free temp id");
}

export async function enableTempId(): Promise<string> {
  if (!serverConfig.signalingUrl) {
    showToast("no signaling server configured", "error");
    throw new Error("no signaling configured");
  }
  if (signalingTemp) {
    await signalingTemp.disconnect();
    signalingTemp = null;
  }

  const sig = createSignaling("temp");
  signalingTemp = sig;

  /** Id this connection is trying to hold. */
  let current = "";
  let collisions = 0;

  sig.onForward((f) => {
    if (f.value.resolve === true) {
      sig.send(f.from, { uuid: deviceUuid }).catch(console.error);
    }
  });
  sig.onNotice((m) => console.warn("[sig] temp", m));
  sig.onError((e) => {
    console.warn("[sig] temp", e);
    if (e.error !== "id_taken") {
      showToast(e.error, "error");
      return;
    }

    if (e.id !== current || signalingTemp !== sig) return;

    if (collisions++ >= TEMP_ID_ATTEMPTS) {
      showToast("temporary id unavailable", "error");
      void disableTempId();
      return;
    }

    void registerTemp();
  });

  /** Register a fresh temp id. */
  async function registerTemp(): Promise<string | null> {
    try {
      current = await pickTempId();
      tempIdStore.set({ enabled: true, id: current });
      await sig.connect(serverConfig.signalingUrl, current);
      return current;
    } catch (e) {
      showToast(`temporary id unavailable: ${e}`, "error");
      await disableTempId();
      return null;
    }
  }

  const id = await registerTemp();
  if (id === null) throw new Error("temporary id unavailable");
  return id;
}

export async function disableTempId(): Promise<void> {
  await signalingTemp?.disconnect();
  signalingTemp = null;
  tempIdStore.set({ enabled: false, id: null });
}

//#endregion
//#region WebRTC data channels

interface ChannelOpenEvent {
  channel_id: number;
  label: string;
  target: string;
}
interface ChannelReadyEvent {
  channel_id: number;
}
interface ChannelCloseEvent {
  channel_id: number;
  reason: string;
}

let listenersReady: Promise<void> | null = null;
const channels = new Map<number, WebRtcChannel>();
const incomingHandlers = new Map<string, Set<(ch: WebRtcChannel) => void>>();

function ensureChannelListeners(): Promise<void> {
  if (listenersReady) return listenersReady;
  listenersReady = Promise.all([
    listen<ChannelOpenEvent>("channel-open", (e) => {
      const ch = new WebRtcChannel(e.payload.channel_id, e.payload.label, e.payload.target);
      channels.set(ch.channelId, ch);
      trackChannel(ch.peerId, ch.channelId, e.payload.label);
      // Route by label (the dialing extension's id), unmatched labels stay inert.
      incomingHandlers.get(e.payload.label)?.forEach((h) => h(ch));
    }),
    listen<ChannelReadyEvent>("channel-ready", (e) => {
      channels.get(e.payload.channel_id)?.handleOpen();
    }),
    listen<ChannelCloseEvent>("channel-close", (e) => {
      const ch = channels.get(e.payload.channel_id);
      if (ch) {
        channels.delete(e.payload.channel_id);
        untrackChannel(e.payload.channel_id);
        ch.handleClose(e.payload.reason);
      }
    }),
  ]).then(() => { });
  return listenersReady;
}

function toBytes(
  data: string | ArrayBuffer | ArrayBufferView | Blob
): Uint8Array {
  if (typeof data === "string") return new TextEncoder().encode(data);
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  throw new Error("Blob send not supported");
}

/** A channel opened over the Rust WebRTC layer. */
class WebRtcChannel implements Channel {
  readonly label: string;
  readonly channelId: number;
  /** The uuid of the peer connection carrying this channel. */
  readonly peerId: string;
  channelState: ChannelState = "connecting";
  bufferedAmount: number = 0;
  onStateChange: ((state: ChannelState) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onclose: ((ev: Event) => void) | null = null;
  onopen: ((ev: Event) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  /** Frontend end of the inbound stream. */
  private ipc = new IpcChannel<string | ArrayBuffer>();
  /** Sends must be queued to keep their order. */
  private outbox: Promise<unknown> = Promise.resolve();
  /** Pipes bridged into this channel, to unbind when it closes. */
  private pipes = new Set<number>();

  constructor(channelId: number, label: string, peerId: string) {
    this.channelId = channelId;
    this.label = label;
    this.peerId = peerId;
    this.ipc.onmessage = (data) => this.deliver(data);
    void invoke("webrtc_bind", {
      channelId,
      onData: this.ipc,
    }).catch((e) => console.error("[webrtc] bind failed", e));
  }

  send(data: string | ArrayBuffer | ArrayBufferView | Blob): void {
    const bytes = toBytes(data);
    const text = typeof data === "string";
    this.bufferedAmount += bytes.byteLength;
    this.outbox = this.outbox.then(() =>
      invoke("webrtc_send", {
        channelId: this.channelId,
        data: bytes,
        text,
      })
        .catch((e) => {
          console.error("[webrtc] send failed", e);
          this.onerror?.(new Event("error"));
        })
        .finally(() => {
          this.bufferedAmount -= bytes.byteLength;
        })
    );
  }

  async close(): Promise<void> {
    if (this.channelState === "idle") return;
    this.setState("disconnecting");
    this.unbindPipes();
    try {
      await invoke("webrtc_close_channel", {
        channelId: this.channelId,
      });
    } catch (e) {
      console.error("[webrtc] close failed", e);
    }
    this.handleClose("user closed");
  }

  getRtt(): Promise<number | null> {
    return invoke<number | null>("channel_rtt", {
      channel: { kind: "webrtc", channelId: this.channelId },
    });
  }

  async bindPipe(addr: string): Promise<Disposable> {
    const { id } = await invoke<{ id: number }>("pipe_bind", {
      target: { kind: "webrtc", channelId: this.channelId },
      addr,
    });
    this.pipes.add(id);
    return toDisposable(() => this.unbindPipe(id));
  }

  /** Close one pipe, if it is still ours. */
  private unbindPipe(id: number): void {
    if (!this.pipes.delete(id)) return;
    invoke("pipe_unbind", { id }).catch((e) =>
      console.error("[webrtc] pipe unbind failed", e)
    );
  }

  /** Drop every pipe bridged into this channel. */
  private unbindPipes(): void {
    for (const id of this.pipes) void invoke("pipe_unbind", { id }).catch(() => { });
    this.pipes.clear();
  }

  /** Deliver an incoming message: text as a string, bytes as raw. */
  deliver(data: string | ArrayBuffer): void {
    if (!this.onmessage) return;
    this.onmessage(
      new MessageEvent("message", {
        data: typeof data === "string" ? data : new Uint8Array(data),
      })
    );
  }

  handleOpen(): void {
    if (this.channelState === "idle") return;
    this.setState("open");
    this.onopen?.(new Event("open"));
  }

  /** Close the channel on the given transport-side reason. */
  handleClose(reason: string) {
    if (this.channelState === "idle") return;
    this.unbindPipes();
    this.setState("idle");
    this.onclose?.(
      new CustomEvent("close", {
        detail: { reason },
      })
    );
  }

  /** Move to a new state and notify the kernel. */
  setState(next: ChannelState) {
    this.channelState = next;
    this.onStateChange?.(next);
  }
}

/** Open a channel to target. */
export async function openChannel(
  target: string,
  label: string
): Promise<Channel> {
  await ensureChannelListeners();
  await ensurePeerListeners();
  const uuid = await resolveTarget(target);
  beginDial(label, uuid);
  try {
    await invoke("webrtc_connect", { target: uuid });
    const channelId = await invoke<number>("webrtc_open_channel", { target: uuid, label });
    const ch = new WebRtcChannel(channelId, label, uuid);
    ch.setState("open");
    channels.set(channelId, ch);
    trackChannel(uuid, channelId, label);
    return ch;
  } finally {
    endDial(label);
  }
}

/**
 * Abort `extId`'s in-progress connection (if any) at the network level.
 */
export async function cancelConnection(extId: string): Promise<void> {
  const uuid = dialTarget(extId);
  endDial(extId);
  if (!uuid) return;
  try {
    await invoke("webrtc_cancel", { target: uuid });
  } catch (e) {
    console.error("[webrtc] cancel failed", e);
  }
}

/**
 * Register a handler for incoming channels.
 *
 * @param extId The extension id whose channels to route here.
 * @param handler Receives each incoming channel.
 * @returns An unsubscribe function that removes the handler.
 */
export function onChannel(extId: string, handler: (ch: Channel) => void): () => void {
  void ensureChannelListeners();
  let handlers = incomingHandlers.get(extId);
  if (!handlers) {
    handlers = new Set();
    incomingHandlers.set(extId, handlers);
  }
  handlers.add(handler);
  return () => {
    handlers.delete(handler);
    if (handlers.size === 0) incomingHandlers.delete(extId);
  };
}

//#endregion
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { createStore } from "../utils/store";
import { Channel, ChannelState } from ".";

/** A peripheral advertising a BLE service. */
export interface BleDevice {
  /** Mac address. */
  address: string;
  name: string | null;
  rssi: number | null;
}

interface BleScanResultEvent {
  device: BleDevice;
}

interface BleScanRemoveEvent {
  address: string;
}

//#region Discovery

/** The running peripheral (advertising) round. */
export const bleAdvertiseStore = createStore<{ enabled: boolean }>({
  enabled: false,
});

/** Start advertising the UART service (Android peripheral role). */
export async function startBleAdvertise(): Promise<void> {
  await invoke("ble_peripheral_start");
  bleAdvertiseStore.set({ enabled: true });
}

/** Stop advertising the UART service. */
export async function stopBleAdvertise(): Promise<void> {
  await invoke("ble_peripheral_stop");
  bleAdvertiseStore.set({ enabled: false });
}

/** The running scan round and the devices it has seen so far. */
export const bleScanStore = createStore<{ enabled: boolean; devices: BleDevice[] }>({
  enabled: false,
  devices: [],
});

let scanListenerReady: Promise<void> | null = null;

/**
 * Start a scan round if not running. Discoveries arrive as
 * `ble-scan-result` events and land in {@link bleScanStore}.
 */
export async function startBleScan(): Promise<void> {
  if (!scanListenerReady) {
    scanListenerReady = Promise.all([
      listen<BleScanResultEvent>("ble-scan-result", (e) => {
        const { enabled, devices } = bleScanStore.get();
        if (!enabled) return;
        const next = devices.filter((d) => d.address !== e.payload.device.address);
        next.push(e.payload.device);
        bleScanStore.set({ devices: next });
      }),
      listen<BleScanRemoveEvent>("ble-scan-remove", (e) => {
        const { devices } = bleScanStore.get();
        bleScanStore.set({
          devices: devices.filter((d) => d.address !== e.payload.address),
        });
      }),
    ]).then(() => { });
  }

  await scanListenerReady;
  await invoke("ble_scan_start");
  bleScanStore.set({ enabled: true, devices: [] });
}

/** Stop the running scan round, if any. */
export async function stopBleScan(): Promise<void> {
  await invoke("ble_scan_stop");
  bleScanStore.set({ enabled: false });
}

//#endregion
//#region Channels

interface BleChannelOpenEvent {
  channel_id: number;
  label: string;
}
interface BleChannelDataEvent {
  channel_id: number;
  data: string; // base64
  /** Whether the message is text. */
  text: boolean;
}
interface BleChannelCloseEvent {
  channel_id: number;
  reason: string;
}

let channelListenersReady: Promise<void> | null = null;
const channels = new Map<number, BleChannel>();
const incomingHandlers = new Map<string, Set<(ch: Channel) => void>>();

function ensureChannelListeners(): Promise<void> {
  if (channelListenersReady) return channelListenersReady;
  channelListenersReady = Promise.all([
    listen<BleChannelOpenEvent>("ble-channel-open", (e) => {
      const ch = new BleChannel(e.payload.channel_id, e.payload.label);
      ch.setState("open");
      channels.set(ch.channelId, ch);
      incomingHandlers
        .get(e.payload.label)
        ?.forEach((h) => h(ch));
    }),
    listen<BleChannelDataEvent>("ble-channel-data", (e) => {
      const ch = channels.get(e.payload.channel_id);
      const bytes = Uint8Array.from(atob(e.payload.data), (c) => c.charCodeAt(0));
      ch?.deliver(e.payload.text, bytes);
    }),
    listen<BleChannelCloseEvent>("ble-channel-close", (e) => {
      const ch = channels.get(e.payload.channel_id);
      if (ch) {
        channels.delete(ch.channelId);
        ch.handleClose(e.payload.reason);
      }
    }),
  ]).then(() => { });
  return channelListenersReady;
}

/**
 * Register a handler for incoming BLE channels.
 *
 * @param extId The extension id whose channels to route here.
 * @param handler Receives each incoming channel.
 * @returns An unsubscribe function that removes the handler.
 */
export function onBleChannel(
  extId: string,
  handler: (ch: Channel) => void
): () => void {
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

function toBytes(
  data: string | ArrayBuffer | ArrayBufferView | Blob
): Uint8Array {
  if (typeof data === "string") return new TextEncoder().encode(data);
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  throw new Error("Blob send not supported");
}

/** A channel opened over the Rust Bluetooth LE layer. */
class BleChannel implements Channel {
  readonly label: string;
  readonly channelId: number;
  channelState: ChannelState = "open";
  bufferedAmount: number = 0;
  onStateChange: ((state: ChannelState) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onclose: ((ev: Event) => void) | null = null;
  onopen: ((ev: Event) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;

  constructor(channelId: number, label: string) {
    this.channelId = channelId;
    this.label = label;
  }

  send(data: string | ArrayBuffer | ArrayBufferView | Blob): void {
    const bytes = toBytes(data);
    const text = typeof data === "string";
    invoke("ble_send", { channelId: this.channelId, data: bytes, text }).catch(
      (e) => {
        console.error("[ble] send failed", e);
        this.onerror?.(new Event("error"));
      }
    );
  }

  async close(): Promise<void> {
    if (this.channelState === "idle") return;
    this.setState("disconnecting");
    try {
      await invoke("ble_close_channel", { channelId: this.channelId });
    } catch (e) {
      console.error("[ble] close failed", e);
    }
    this.handleClose("user closed");
  }

  getRtt(): Promise<number | null> {
    return invoke<number | null>("channel_rtt", {
      channel: { kind: "ble", channelId: this.channelId },
    });
  }

  /**
   * Deliver an incoming message.
   *
   * text as a string, bytes as raw
   */
  deliver(text: boolean, bytes: Uint8Array): void {
    if (!this.onmessage) return;
    this.onmessage(
      new MessageEvent("message", {
        data: text ? new TextDecoder().decode(bytes) : bytes,
      })
    );
  }

  /** Close the channel on the given transport-side reason. */
  handleClose(reason: string) {
    if (this.channelState === "idle") return;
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

/** Extensions currently dialing, label -> address. */
const dials = new Map<string, string>();

/** Connect to `address` and open a BLE channel labelled `label`. */
export async function openBleChannel(
  label: string,
  address: string
): Promise<Channel> {
  await ensureChannelListeners();

  dials.set(label, address);
  let channelId: number;
  try {
    channelId = await invoke<number>("ble_open_channel", {
      address,
      label,
    });
  } finally {
    dials.delete(label);
  }
  const ch = new BleChannel(channelId, label);
  ch.setState("open");
  channels.set(channelId, ch);
  return ch;
}

/**
 * Abort `extId`'s in-progress BLE dial if any.
 */
export async function cancelBleConnection(extId: string): Promise<void> {
  const address = dials.get(extId);
  if (!address) return;
  dials.delete(extId);
  await invoke("ble_cancel_open", { address });
}

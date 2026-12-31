import {
  createStore,
  UsbDevice,
  type BleDevice,
  type Channel,
  type ChannelState,
  type DeviceRecord,
  type NetContext,
} from "@ukitouch/extension";

interface PingState {
  logs: string[];
  /** The connection state. */
  connection: ChannelState;
  devices: DeviceRecord[];
}

export const pingStore = createStore<PingState>({
  logs: [],
  connection: "idle",
  devices: [],
});

let ctxRef: NetContext | null = null;
let channel: Channel | null = null;
let lastPingAt = 0;

/** Wire a channel into the store and message log. */
function bindChannel(ch: Channel): void {
  channel = ch;

  ch.onmessage = (e) => {
    const text =
      typeof e.data === "string"
        ? e.data
        : new TextDecoder().decode(e.data instanceof Uint8Array ? e.data : new Uint8Array(e.data));
    if (text === "ping") {
      ch.send("pong");
      log("recv ping, replied pong");
    } else if (text === "pong") {
      log(`pong (rtt ${Date.now() - lastPingAt}ms)`);
    } else {
      log(`recv "${text}"`);
    }
  };

  ch.onclose = (e) => {
    if (channel === ch) channel = null;
    log(`channel closed: ${(e as CustomEvent).detail?.reason ?? "<no detail>"}`);
  };

  ch.onerror = () => log("send error");
}

/** Logic entry */
export function initPing(ctx: NetContext): void {
  ctxRef = ctx;
  pingStore.set({ devices: ctx.getKnownDevices() });
  ctx.onDeviceSeen((devices) => pingStore.set({ devices }));

  // Log every peer status change.
  let lastStates = new Map<string, string>();
  ctx.onPeerStatus((peers) => {
    const next = new Map(
      peers.map((p) => [p.id, `${p.state} (pc=${p.pc} ice=${p.ice})`])
    );
    for (const [target, desc] of next) {
      if (lastStates.get(target) !== desc) log(`peer ${target} -> ${desc}`);
    }
    for (const target of lastStates.keys()) {
      if (!next.has(target)) log(`peer ${target} -> gone`);
    }
    lastStates = next;
  });

  // A remote peer opening a "ping" channel lands here.
  ctx.onChannel((ch) => {
    log("incoming channel");
    bindChannel(ch);
  });

  ctx.onStateChange((connection) => {
    pingStore.set({ connection })
  });
}

/** Dial with a specific. */
async function dial(request: Parameters<NetContext["openChannel"]>[0], label: string): Promise<void> {
  if (!ctxRef) return;
  log(`connecting to ${label}...`);
  try {
    const ch = await ctxRef.openChannel(request);
    bindChannel(ch);
    log("connected");
  } catch (err) {
    log(`connect failed: ${String(err)}`);
  }
}

/** Dial by a user-entered id. */
export function openPingChannel(targetId: string): Promise<void> {
  return dial({ transport: "webrtc", target: targetId.replace(/\D/g, "") }, targetId);
}

/** Dial a known device directly by uuid. */
export function openPingChannelByUuid(uuid: string, label: string): Promise<void> {
  return dial({ transport: "webrtc", target: uuid }, label);
}

/** Dial a USB device by serial. */
export function openUsbPingChannel(device?: UsbDevice): Promise<void> {
  return dial({ transport: "usb", device }, device?.serial ?? "Desktop");
}

/** Dial a BLE peripheral by the address a scan returned. */
export function openBlePingChannel(device: BleDevice): Promise<void> {
  return dial({ transport: "ble", address: device.address }, device.name ?? device.address);
}

/** Cancel an in-progress connect. */
export function cancelConnect(): void {
  if (!ctxRef) return;
  log("cancelled");
  void ctxRef.cancelOpenChannel().catch((e) => log(`cancel failed: ${String(e)}`));
}

/** Close the active channel and reset. */
export function disconnect(): void {
  if (!ctxRef) return;
  log("disconnecting...");
  void ctxRef.closeChannel().catch((e) => log(`close failed: ${String(e)}`));
}

export function sendPing(): void {
  if (!channel) return;
  lastPingAt = Date.now();
  channel.send("ping");
  log("ping");
}

export function measureRtt(): void {
  if (!channel) return;
  channel.getRtt().then(
    (ms) => log(ms === null ? "rtt null" : `rtt ${ms.toFixed(1)}ms`),
    (e) => log(`rtt failed: ${String(e)}`),
  );
}

function log(line: string): void {
  const stamp = new Date().toLocaleTimeString();
  pingStore.set({
    logs: [...pingStore.get().logs, `${stamp} ${line}`].slice(-100),
  });
}
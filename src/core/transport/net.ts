import { hostCapabilities } from "../utils/ui";
import { deviceStore } from "../devices";
import { getHostInfo } from "../hostinfo";
import { onChannel, openChannel, cancelConnection } from "./webrtc";
import { onUsbChannel, openUsbChannel } from "./usb";
import { onBleChannel, openBleChannel, cancelBleConnection } from "./ble";
import {
  ensurePeerListeners,
  getPeerStatus,
  listPeerStatus,
  subscribePeers,
} from "./peers";
import { deviceUuid } from "../identity";
import type { CoreProtocol } from "../db";
import type { Channel, ChannelState, OpenSpec } from ".";
import type { Disposable, HostInfo, NetContext as NetContext } from "../types";
import { toDisposable } from "../types";

/** A message to exchange two peers' host info. */
interface HelloMsg {
  uuid: string;
  hostInfo: HostInfo;
}

function parseHello(data: unknown): HelloMsg | null {
  if (typeof data !== "string") return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(data);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null) return null;
  const { uuid, hostInfo } = parsed as { uuid?: unknown; hostInfo?: unknown };
  if (typeof uuid !== "string" || typeof hostInfo !== "object" || hostInfo === null)
    return null;
  return { uuid, hostInfo: hostInfo as HostInfo };
}

/**
 * Wrap an opened channel to exchange host info by sending {@link HelloMsg}.
 */
function attachHello(
  raw: Channel,
  direction: "in" | "out",
  extId: string,
  protocol: CoreProtocol
): Channel {
  let extOnmessage: Channel["onmessage"] = null;

  // Consume the peer's hello by shape.
  raw.onmessage = (ev) => {
    if (typeof ev.data === "string") {
      const hello = parseHello(ev.data);
      if (hello) {
        void deviceStore
          .recordConnection({
            uuid: hello.uuid,
            direction,
            protocol,
            extension: extId,
            hostInfo: hello.hostInfo,
          })
          .catch((err) => console.error("[devices] record failed:", err));
        return;
      }
    }
    extOnmessage?.(ev);
  };

  // Send our hello right after the channel opens.
  Promise.resolve(getHostInfo())
    .then((hostInfo) => raw.send(JSON.stringify({ uuid: deviceUuid, hostInfo })))
    .catch((err) => console.error("[net] hello send failed:", err));

  // Proxy the channel to intercept the peer's hello.
  // This makes sure extension will not receive the hello message.
  return new Proxy(raw, {
    get(target, prop) {
      if (prop === "onmessage") return extOnmessage;
      return Reflect.get(target, prop);
    },
    set(target, prop, value) {
      if (prop === "onmessage") {
        extOnmessage = value;
        return true;
      }
      return Reflect.set(target, prop, value);
    },
  });
}

/**
 * Create a {@link NetContext} for an extension.
 */
export function makeContext(extId: string): NetContext {
  const subscriptions: Disposable[] = [];
  let channel: Channel | null = null;
  let state: ChannelState = "idle";
  const listeners = new Set<(state: ChannelState) => void>();

  /** Record a state transition and notify subscribers. */
  const publish = (next: ChannelState) => {
    state = next;
    for (const l of listeners) l(next);
  };

  /** Bind a channel as this extension's current one. */
  const bindChannel = (ch: Channel): Channel => {
    channel = ch;
    ch.onStateChange = (next) => {
      if (channel === ch) {
        publish(next);
        if (next === "idle") channel = null;
      }
    };
    publish(ch.channelState);
    return ch;
  };

  // Each guard states why its state forbids the call.
  const guard = {
    openChannel: () => {
      if (state === "connecting")
        throw new Error("openChannel: already connecting");
      if (state === "open")
        throw new Error("openChannel: already connected, close it first");
      if (state === "disconnecting")
        throw new Error("openChannel: disconnecting in progress");
    },
    cancelOpenChannel: () => {
      if (state !== "connecting")
        throw new Error(`cancelOpenChannel: nothing to cancel (state "${state}")`);
    },
    bindPipe: () => {
      if (state !== "open")
        throw new Error(`bindPipe: channel is not open (state "${state}")`);
    },
    closeChannel: () => {
      if (state === "disconnecting")
        throw new Error("closeChannel: already closing");
      if (state !== "open")
        throw new Error(`closeChannel: no open channel (state "${state}")`);
    },
  };

  return {
    ...hostCapabilities,
    subscriptions,
    get channelState() {
      return state;
    },
    onStateChange: (handler) => {
      listeners.add(handler);
      return toDisposable(() => {
        listeners.delete(handler);
      });
    },
    openChannel: async (request: OpenSpec) => {
      guard.openChannel();
      publish("connecting");
      const { transport } = request;
      let open: Promise<Channel>;
      if (transport === "usb") {
        open = openUsbChannel(extId, request.device).then((ch) =>
          bindChannel(attachHello(ch, "out", extId, "usb"))
        );
      } else if (transport === "ble") {
        open = openBleChannel(extId, request.address).then((ch) =>
          bindChannel(attachHello(ch, "out", extId, "ble"))
        );
      } else if (transport === "webrtc") {
        open = openChannel(request.target, extId).then((ch) =>
          bindChannel(attachHello(ch, "out", extId, "webrtc"))
        );
      } else {
        open = Promise.reject(
          new Error(`transport not implemented: ${transport}`)
        );
      }
      return open.catch((err) => {
        if (state === "connecting") publish("idle");
        throw err;
      });
    },
    onChannel: (handler) => {
      const unsubs = [
        onChannel(extId, (ch) => handler(bindChannel(attachHello(ch, "in", extId, "webrtc")))),
        onUsbChannel(extId, (ch) => handler(bindChannel(attachHello(ch, "in", extId, "usb")))),
        onBleChannel(extId, (ch) => handler(bindChannel(attachHello(ch, "in", extId, "ble")))),
      ];
      return toDisposable(() => {
        for (const unsub of unsubs) unsub();
      });
    },
    bindPipe: (ch, addr) => {
      guard.bindPipe();
      if (ch !== channel) {
        return Promise.reject(new Error("bindPipe: not the current channel"));
      }
      if (!ch.bindPipe) {
        return Promise.reject(new Error("this transport has no pipes"));
      }
      return ch.bindPipe(addr);
    },
    cancelOpenChannel: async () => {
      guard.cancelOpenChannel();
      await Promise.all([cancelConnection(extId), cancelBleConnection(extId)]);
      if (state === "connecting") publish("idle");
    },
    closeChannel: async () => {
      guard.closeChannel();
      await channel?.close();
    },
    getKnownDevices: () => deviceStore.getSnapshot().devices,
    getPeerStatus: (target) => getPeerStatus(target, extId),
    onPeerStatus: (handler) => {
      void ensurePeerListeners();
      handler(listPeerStatus(extId));
      const unsub = subscribePeers(() => handler(listPeerStatus(extId)));
      return toDisposable(unsub);
    },
    onDeviceSeen: (handler) => {
      // First callback waits for the store to finish loading
      void deviceStore.init().then(() => {
        handler(deviceStore.getSnapshot().devices);
      });
      const unsub = deviceStore.subscribe(() =>
        handler(deviceStore.getSnapshot().devices)
      );
      return toDisposable(unsub);
    },
  };
}

import type { Channel, ChannelState, OpenSpec } from "./transport";
import type { PeerStatus } from "./transport/peers";
import type { DeviceRecord } from "./db/types";

/** A handle that can be released to free a subscription or listener. */
export interface Disposable {
  dispose(): void;
}

/** A host's information. */
export interface HostInfo {
  /** Hostname reported by the peer, nullable. */
  name: string | null;
  platform: Platform | null;
  /** OS description, e.g. "Windows 11". */
  os: string | null;
}

/**
 * Wrap a cleanup function as a `Disposable`.
 *
 * @param fn - The cleanup to run when {@link Disposable.dispose} is called.
 * @returns A `Disposable` that runs `fn` exactly once on dispose.
 */
export function toDisposable(fn: () => void): Disposable {
  return { dispose: fn };
}

/** Shell layout */
export type Layout = "withSidebar" | "fullscreen";

/** Host platforms. */
export type Platform = "windows" | "linux" | "android";

/** API the host hands to an extension's logic layer (activate). */
export interface NetContext {
  /**
   * Disposables to release together when the extension is deactivated or
   * uninstalled.
   */
  readonly subscriptions: Disposable[];
  /**
   * Request a shell layout for the extension's view.
   */
  setLayout(layout: Layout): void;
  /**
   * Current connection state.
   */
  readonly channelState: ChannelState;
  /**
   * Subscribe to connection state changes.
   *
   * @param handler - Called on every state transition.
   * @returns A `Disposable` that unsubscribes the handler.
   */
  onStateChange(handler: (state: ChannelState) => void): Disposable;
  /**
   * Open a channel labelled with this extension's ID.
   *
   * @param request - The transport-specific open request.
   * @returns A promise resolving to the opened channel once the handshake completes.
   */
  openChannel(request: OpenSpec): Promise<Channel>;
  /**
   * Handle an incoming channel that a remote peer opened with this extension's id.
   *
   * @param handler - Receives each incoming channel.
   * @returns A `Disposable` that unregisters the handler.
   */
  onChannel(handler: (channel: Channel) => void): Disposable;
  /**
   * Bridge a native extension's loopback pipe into an opened channel.
   *
   * @param channel - A channel opened by this extension.
   * @param addr - The loopback address the native extension listens on.
   * @returns A `Disposable` that unbinds the pipe.
   */
  bindPipe(channel: Channel, addr: string): Promise<Disposable>;
  /**
   * Abort an in-progress `openChannel`.
   *
   * @returns A promise that resolves once the pending connection is cancelled.
   */
  cancelOpenChannel(): Promise<void>;
  /**
   * Close the current channel and wait for the backend to finish tearing it
   * down.
   *
   * @returns A promise that resolves once the backend confirms the close.
   */
  closeChannel(): Promise<void>;
  /**
   * Read the current known-device list.
   *
   * @returns Device Record
   */
  getKnownDevices(): DeviceRecord[];
  /**
   * Subscribe to the known-device list. The handler receives the full current
   * list immediately, then again on every change.
   *
   * @param handler - Receives the full known-device list.
   * @returns A `Disposable` that unsubscribes the handler.
   */
  onDeviceSeen(handler: (devices: DeviceRecord[]) => void): Disposable;
  /**
   * Read one peer connection's current state.
   *
   * @param target - The peer's uuid.
   * @returns The peer's status, or null when no connection entry exists for it.
   */
  getPeerStatus(target: string): PeerStatus | null;
  /**
   * Subscribe to the peer connection status.
   *
   * @param handler - Receives the status of every peer with a live entry.
   * @returns A `Disposable` that unsubscribes the handler.
   */
  onPeerStatus(handler: (peers: PeerStatus[]) => void): Disposable;
}

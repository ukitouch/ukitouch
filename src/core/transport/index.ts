import type { Disposable } from "../types";
import { UsbDevice } from "./usb";

/**
 * A bidirectional message channel between two devices.
 * 
 * TODO: Bluetooth transport is still ongoing
 */
export interface Channel {
  /** Extension's id.  */
  readonly label: string;
  readonly channelState: ChannelState;
  /** Bytes queued but not yet sent. Used for backpressure checks */
  readonly bufferedAmount: number;
  send(data: string | ArrayBuffer | ArrayBufferView | Blob): void;
  /**
   * Close the channel and wait for the backend to finish tearing it down.
   */
  close(): Promise<void>;
  /**
   * Called by the transport class when the channel reaches a new state.
   */
  onStateChange?: ((state: ChannelState) => void) | null;
  onmessage: ((ev: MessageEvent) => void) | null;
  onclose: ((ev: Event) => void) | null;
  onopen: ((ev: Event) => void) | null;
  onerror: ((ev: Event) => void) | null;
  /**
   * Bridge a loopback TCP address into this channel.
   *
   * @param addr - The native extension's loopback address.
   * @returns A `Disposable` that unbinds the pipe.
   */
  bindPipe?(addr: string): Promise<Disposable>;
  /**
   * Round-trip time measured for this this channel.
   *
   * @returns Milliseconds, or null when it cannot be measured.
   */
  getRtt(): Promise<number | null>;
}

export type ChannelState = "idle" | "connecting" | "open" | "disconnecting";

/** Arguments specific to the WebRTC transport. */
export interface WebRtcOpenSpec {
  transport: "webrtc";
  /**
   * The other device's id (uuid or temp id).
   */
  target: string;
}

/**
 * USB transport
 */
export interface UsbOpenSpec {
  transport: "usb";
  /** 
   * The device that will dial, not null for desktop, null for Android
   */
  device?: UsbDevice;
}

/** Bluetooth LE transport, the Microchip UART service. */
export interface BleOpenSpec {
  transport: "ble";
  /**
   * The peripheral's mac address.
   *
   * Addresses are random on many devices and change between advertisements,
   * always scan first.
   */
  address: string;
}

/** Everything an extension needs to open a channel over some transport. */
export type OpenSpec = WebRtcOpenSpec | UsbOpenSpec | BleOpenSpec;

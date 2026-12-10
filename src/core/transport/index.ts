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
  readonly readyState: ChannelReadyState;
  /** Bytes queued but not yet sent. Used for backpressure checks */
  readonly bufferedAmount: number;
  send(data: string | ArrayBuffer | ArrayBufferView | Blob): void;
  close(): void;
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

export type ChannelReadyState = "connecting" | "open" | "closed";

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

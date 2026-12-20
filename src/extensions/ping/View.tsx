import { useEffect, useState, useSyncExternalStore } from "react";
import {
  cancelConnect,
  disconnect,
  measureRtt,
  openPingChannel,
  openPingChannelByUuid,
  openUsbPingChannel,
  openBlePingChannel,
  pingStore,
  sendPing,
} from "./api";
import type { ChannelState } from "@ukitouch/extension";
import {
  Button,
  PageHeader,
  PeerDeviceSearch,
  refreshUsbDevices,
  startBleScan,
  stopBleScan,
  bleScanStore,
  BleDeviceSelect,
  type BtDevice,
  type Platform,
  UsbDeviceSelect,
  usbStore,
  getHostInfo,
  UsbDevice,
  showToast,
} from "@ukitouch/extension";

type Mode = "webrtc" | "usb" | "ble";

/** Button label for the current state. */
function connectLabel(status: ChannelState): string {
  switch (status) {
    case "connecting":
      return "Cancel";
    case "open":
      return "Disconnect";
    case "disconnecting":
      return "Disconnecting";
    default:
      return "Connect";
  }
}

export default function PingView() {
  const state = useSyncExternalStore(pingStore.subscribe, pingStore.get);
  const [mode, setMode] = useState<Mode>("webrtc");
  const [query, setQuery] = useState("");
  const [selectedUuid, setSelectedUuid] = useState<string | null>(null);
  const [usbDevice, setUsbDevice] = useState<UsbDevice | null>(null);
  const [bleDevice, setBleDevice] = useState<BtDevice | null>(null);
  const bleScan = useSyncExternalStore(
    bleScanStore.subscribe,
    () => bleScanStore.get()
  );
  const usbDevices = useSyncExternalStore(
    usbStore.subscribe,
    () => usbStore.get().devices
  );

  // drop the selection when the picked device goes away
  useEffect(() => {
    if (bleDevice && !bleScan.devices.some((d) => d.address === bleDevice.address)) {
      setBleDevice(null);
    }
  }, [bleScan.devices, bleDevice]);
  useEffect(() => {
    if (usbDevice && !usbDevices.some((d) => d.serial === usbDevice.serial)) {
      setUsbDevice(null);
    }
  }, [usbDevices, usbDevice]);

  const [platform, setPlatform] = useState<Platform | null>(null);
  const isDesktop = platform === "windows" || platform === "linux";

  const status = state.connection;
  const canConnect = selectedUuid !== null || query.trim() !== "";

  useEffect(() => {
    void getHostInfo().then((i) => setPlatform(i.platform));
  }, []);

  function onWebrtcConnect() {
    if (status === "disconnecting") return;
    if (status === "connecting") cancelConnect();
    else if (status === "open") disconnect();
    else if (selectedUuid) {
      const dev = state.devices.find((d) => d.uuid === selectedUuid);
      if (dev) {
        const label = dev.remark ?? dev.name ?? "Unknown device";
        void openPingChannelByUuid(dev.uuid, label);
      }
    } else if (query.trim()) {
      void openPingChannel(query.trim());
    }
  }

  function onUsbConnectClick() {
    if (status === "disconnecting") return;
    if (status === "connecting") cancelConnect();
    else if (status === "open") disconnect();
    else {
      void openUsbPingChannel(usbDevice ?? undefined);
    }
  }

  async function onBleScanToggle() {
    try {
      if (bleScan.enabled) await stopBleScan();
      else await startBleScan();
    } catch (e) {
      console.error("[ping] ble scan toggle failed", e);
      showToast(`Scan error: ${String(e)}`, "error");
    }
  }

  const ble = (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2">
        {bleScan.devices.length > 0 && (
          <BleDeviceSelect
            devices={bleScan.devices}
            value={bleDevice?.address}
            onChange={setBleDevice}
          />
        )}
        {bleScan.devices.length === 0 && (
          <p className="text-xs text-3">
            No BLE devices, scan first.
          </p>
        )}
        <Button onClick={() => void onBleScanToggle()}>
          {bleScan.enabled ? "Stop scan" : "Scan"}
        </Button>
      </div>
      <div className="flex flex-wrap gap-2">
        <Button
          onClick={() => {
            if (status === "disconnecting") return;
            if (status === "connecting") cancelConnect();
            else if (status === "open") disconnect();
            else if (bleDevice) void openBlePingChannel(bleDevice);
          }}
          disabled={(status === "idle" && !bleDevice) || status === "disconnecting" || bleScan.devices.length === 0}
        >
          {connectLabel(status)}
        </Button>
        <Button
          onClick={sendPing}
          disabled={status !== "open"}
        >
          Ping
        </Button>
        <Button
          onClick={measureRtt}
          disabled={status !== "open"}
        >
          RTT
        </Button>
      </div>
    </div>
  );

  const webrtc = (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <PeerDeviceSearch
          devices={state.devices}
          selectedUuid={selectedUuid}
          text={query}
          onTextChange={(text) => {
            setQuery(text);
            setSelectedUuid(null);
          }}
          onSelect={(uuid, label) => {
            setSelectedUuid(uuid);
            setQuery(label);
          }}
          onCreate={(id) => {
            setSelectedUuid(null);
            setQuery(id);
            onWebrtcConnect();
          }}
        />
        <div className="flex gap-2">
          <Button
            onClick={onWebrtcConnect}
            disabled={status === "disconnecting" || (status === "idle" && !canConnect)}
          >
            {connectLabel(status)}
          </Button>
          <Button
            onClick={sendPing}
            disabled={status !== "open"}
          >
            Ping
          </Button>
          <Button
            onClick={measureRtt}
            disabled={status !== "open"}
          >
            RTT
          </Button>
        </div>
      </div>
    </div>
  );

  const desktop = (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2">
        {usbDevices.length > 0 && (
          <UsbDeviceSelect
            devices={usbDevices}
            value={usbDevice?.serial}
            onChange={setUsbDevice}
          />
        )}
        {usbDevices.length === 0 && (
          <p className="flex-1 text-xs text-3">
            No USB devices (plug in with USB debugging on, then refresh)
          </p>
        )}
        <Button
          onClick={() => void refreshUsbDevices()}
        >
          Refresh
        </Button>
      </div>
      <div className="flex flex-wrap gap-2">
        <Button
          onClick={onUsbConnectClick}
          disabled={usbDevices.length === 0 || status === "disconnecting"}
        >
          {connectLabel(status)}
        </Button>
        <Button
          onClick={sendPing}
          disabled={status !== "open"}
        >
          Ping
        </Button>
        <Button
          onClick={measureRtt}
          disabled={status !== "open"}
        >
          RTT
        </Button>
      </div>
    </div>
  );

  const android = (
    <>
      <span className="text-sm text-2">Plug the USB cable into the desktop and make sure its USB listener is enabled.</span>
      <div className="flex flex-wrap gap-2">
        <Button onClick={onUsbConnectClick}>
          {connectLabel(status)}
        </Button>
        <Button
          onClick={sendPing}
          disabled={status !== "open"}
        >
          Ping
        </Button>
        <Button
          onClick={measureRtt}
          disabled={status !== "open"}
        >
          RTT
        </Button>
      </div>
    </>
  );

  const usb = isDesktop ? desktop : android;

  return (
    <div className="p-6 max-w-lg flex flex-col gap-4">
      <PageHeader title="Ping" subtitle="Template extension" />

      <div className="flex gap-1 rounded-md p-1 w-fit bg-window">
        {(["webrtc", "usb", "ble"] as const).map((m) => (
          <button
            key={m}
            onClick={() => setMode(m)}
            className={`px-3 py-1 rounded-md text-sm transition-colors button-toggle-ghost ${mode === m
              ? "active"
              : ""
              }`}
          >
            {m === "webrtc" ? "WebRTC" : m === "usb" ? "USB" : "BLE"}
          </button>
        ))}
      </div>

      {mode === "webrtc" ? (
        webrtc
      ) : mode === "usb" ? (
        usb
      ) : (
        ble
      )}

      <pre className="rounded-md p-3 text-xs h-64 overflow-auto bg-window select-text">
        {state.logs.join("\n")}
      </pre>
    </div>
  );
}
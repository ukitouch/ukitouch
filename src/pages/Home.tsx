import { useState, useSyncExternalStore } from "react";
import { disableTempId, enableTempId, tempIdStore } from "../core/transport/webrtc";
import { Button } from "../components/Button";
import { PageHeader } from "../components/PageHeader";
import { SettingRow } from "../components/SettingRow";
import { Select } from "../components/Select";
import { Toggle } from "../components/Toggle";
import { toggleUsbListener, usbListenerStore, type UsbListenerMode } from "../core/transport/usb";
import { showToast } from "../components/Toast";
import {
  startBleAdvertise,
  stopBleAdvertise,
  bleAdvertiseStore,
} from "../core/transport/ble";

async function copyText(text: string): Promise<void> {
  try {
    await import("@tauri-apps/plugin-clipboard-manager").then((m) =>
      m.writeText(text),
    );
    return;
  } catch {
    // fall back to the Web Clipboard API for plain-browser dev
  }
  if (!navigator.clipboard) throw new Error("clipboard unavailable");
  await navigator.clipboard.writeText(text);
}

function HomePage() {
  const tmpEnabled = useSyncExternalStore(
    tempIdStore.subscribe,
    () => tempIdStore.get().enabled
  );
  const tempId = useSyncExternalStore(
    tempIdStore.subscribe,
    () => tempIdStore.get().id ?? "---------"
  );
  const [copied, setCopied] = useState(false);
  const [toggling, setToggling] = useState(false);

  async function toggle() {
    if (toggling) return;
    setToggling(true);
    try {
      if (tmpEnabled) {
        await disableTempId();
      } else {
        await enableTempId();
      }
    } catch (e) {
      console.error("[tempid] toggle failed", e);
    } finally {
      window.setTimeout(() => setToggling(false), 500);
    }
  }

  return (
    <div className="p-6 max-w-lg flex flex-col gap-4">
      <PageHeader title="ukitouch" />

      <SettingRow
        label="Temporary ID"
        action={
          <Button
            disabled={toggling}
            onClick={() => void toggle()}
          >
            {tmpEnabled ? "Hide" : "Show"}
          </Button>
        }
      >
        <div className="flex items-center gap-2 rounded-md px-3 py-2 bg-box">
          <code className="flex-1 break-all text-sm text-2">
            {tempId.replace(/(.{3})(?=.)/g, "$1 ")}
          </code>
          {tmpEnabled ? (
            copied ? (
              <svg
                className="text-3"
                width="16"
                height="16"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
              >
                <polyline points="20 6 9 17 4 12" />
              </svg>
            ) : (
              <svg
                className="transition-colors cursor-pointer interactive-text-1"
                onClick={async () => {
                  await copyText(tempId);
                  setCopied(true);
                  window.setTimeout(() => setCopied(false), 1500);
                }}
                aria-label="Copy temporary ID"
                width="16"
                height="16"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
              >
                <rect x="9" y="9" width="13" height="13" rx="2" ry="2" />
                <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
              </svg>
            )
          ) : (
            <></>
          )}
        </div>
      </SettingRow>

      <div className="flex items-center gap-3">
        <span className="text-xs text-3">
          {tmpEnabled
            ? "Anyone with this ID can reach you."
            : "Only known contacts can reach you."}
        </span>
      </div>

      <UsbListenerSection />

      <BleAdvertiseSection />
    </div>
  );
}

/**
 * BLE peripheral advertising toggle.
 */
function BleAdvertiseSection() {
  const enabled = useSyncExternalStore(
    bleAdvertiseStore.subscribe,
    () => bleAdvertiseStore.get().enabled
  );
  const [toggling, setToggling] = useState(false);

  async function toggle(next: boolean) {
    if (toggling) return;
    setToggling(true);
    try {
      if (next) await startBleAdvertise();
      else await stopBleAdvertise();
    } catch (e) {
      console.error("[ble] advertise toggle failed", e);
      showToast(`Advertising error: ${String(e)}`, "error");
    } finally {
      window.setTimeout(() => setToggling(false), 500);
    }
  }

  return (
    <SettingRow
      label="Bluetooth Advertising"
      action={
        <Toggle
          checked={enabled}
          disabled={toggling}
          onChange={(next) => void toggle(next)}
          ariaLabel="Bluetooth Advertising"
        />
      }
      hint="Lets a nearby device connect over Bluetooth LE"
    >
      <div className="rounded-md px-3 py-2 bg-box">
        <span className="text-sm text-2">
          {enabled
            ? "Advertising, other devices can connect"
            : "Not advertising"}
        </span>
      </div>
    </SettingRow>
  );
}

/**
 * Android-only USB listener toggle.
 */
function UsbListenerSection() {
  const enabled = useSyncExternalStore(
    usbListenerStore.subscribe,
    () => usbListenerStore.get().enabled
  );
  const always = useSyncExternalStore(
    usbListenerStore.subscribe,
    () => usbListenerStore.get().always
  );
  const [toggling, setToggling] = useState(false);

  const mode: UsbListenerMode = always ? "always" : enabled ? "enable" : "disable";

  async function toggle(next: UsbListenerMode) {
    if (toggling) return;
    setToggling(true);
    try {
      await toggleUsbListener(next);
    } catch (e) {
      console.error("[usb] listener toggle failed", e);
    } finally {
      window.setTimeout(() => setToggling(false), 500);
    }
  }

  return (
    <SettingRow
      label="USB Listener"
      action={
        <Select
          value={mode}
          options={[
            { value: "disable", label: "Disable" },
            { value: "enable", label: "Enable" },
            { value: "always", label: "Always" },
          ]}
          onChange={(m) => void toggle(m)}
          ariaLabel="USB Listener"
        />
      }
      hint="USB debugging must be enabled on phone"
    >
      <div className="rounded-md px-3 py-2 bg-box">
        <span className="text-sm text-2">
          {enabled
            ? always
              ? "Will accept USB connections, auto-starts on launch"
              : "Will accept USB connections"
            : "USB connection request will be rejected"}
        </span>
      </div>
    </SettingRow>
  );
}

export default HomePage;

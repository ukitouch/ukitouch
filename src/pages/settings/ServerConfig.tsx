import { useState } from "react";
import { EditableField } from "../../components/EditableField";
import { Prompt } from "../../components/Prompt";
import {
  applyIceServers,
  reconnectSignaling,
  SERVER_CONFIG_KEY,
  type ServerConfig,
} from "../../core/transport/webrtc";
import { useConfirm } from "../../components/Confirm";
import { showToast } from "../../components/Toast";

/** Read server config from localStorage. */
function readServerConfig(): ServerConfig {
  try {
    const raw = localStorage.getItem(SERVER_CONFIG_KEY);
    if (raw) {
      const parsed = JSON.parse(raw);
      if (typeof parsed.signalingUrl === "string" && Array.isArray(parsed.iceServers)) {
        return parsed as ServerConfig;
      }
    }
  } catch {
    // ignore parse errors, fall through to defaults
  }
  return {
    signalingUrl: "",
    iceServers: []
  }
}

/** Persist server config to localStorage. */
function saveServerConfig(config: ServerConfig) {
  localStorage.setItem(SERVER_CONFIG_KEY, JSON.stringify(normalizeServerConfig(config)));
}

/** Trim and drop empty entries. */
function normalizeServerConfig(config: ServerConfig): ServerConfig {
  return {
    signalingUrl: config.signalingUrl.trim(),
    iceServers: config.iceServers.map((s) => s.trim()).filter(Boolean),
  };
}

/** `null` closed, `{ index: null }` adding. */
type Editing = { index: number | null } | null;

function IceEntry({
  entry,
  reason,
  onEdit,
}: {
  entry: string;
  reason?: string;
  onEdit(): void;
}) {
  return (
    <div
      onClick={onEdit}
      className="interactive-row flex items-center gap-2 rounded-md px-2 py-1.5 cursor-pointer"
    >
      <span
        className={`flex-1 min-w-0 truncate text-sm font-mono ${reason ? "text-warn" : "text-2"
          }`}
      >
        {entry}
      </span>
      {reason && (
        <span className="text-xs text-warn shrink-0">{reason}</span>
      )}
    </div>
  );
}

export default function ServerConfig() {
  const [serverConfig, setServerConfig] = useState<ServerConfig>(readServerConfig);
  const [rejects, setRejects] = useState<Record<string, string>>({});
  const [editing, setEditing] = useState<Editing>(null);
  const confirm = useConfirm();

  /** Save a new config, then offer to reconnect onto it right away. */
  const applyServerConfig = async (next: ServerConfig) => {
    const normalized = normalizeServerConfig(next);
    const changed = normalized.signalingUrl !== serverConfig.signalingUrl;

    setServerConfig(normalized);
    saveServerConfig(normalized);
    if (!changed) return;

    const ok = await confirm({
      title: "Reconnect now?",
      message:
        "A new signaling server needs a reconnect, but will close all existing WebRTC connections. You can also apply it by restarting the app.",
      confirmText: "Reconnect",
      confirmStyle: "normal",
      cancelText: "Later",
    });
    if (ok) {
      try {
        await reconnectSignaling(normalized);
      } catch (e) {
        showToast(`reconnect failed: ${e}`, "error");
        return;
      }
    }
    showToast(
      ok
        ? "server config saved, reconnected"
        : "server config saved, restart to apply"
    );
  };

  const updateSignalingUrl = (value: string) =>
    applyServerConfig({ ...serverConfig, signalingUrl: value });

  const commitIceServer = async (value: string): Promise<string | undefined> => {
    const entry = value.trim();
    const at = editing?.index ?? null;
    const iceServers =
      at === null
        ? [...serverConfig.iceServers, entry]
        : serverConfig.iceServers.map((s, i) => (i === at ? entry : s));

    const normalized = normalizeServerConfig({ ...serverConfig, iceServers });

    const dropped = await applyIceServers(normalized.iceServers);
    const reason = dropped.find((r) => r.entry === entry)?.reason;
    if (reason) return reason;

    setServerConfig(normalized);
    saveServerConfig(normalized);
    setRejects(Object.fromEntries(dropped.map((r) => [r.entry, r.reason])));

    showToast(
      at === null ? "ice server added"
        : entry ? "ice server updated"
          : "ice server deleted"
    );
  };

  return (
    <div className="py-3">
      <div className="text-sm font-medium mb-2 text-2">Server Configuration</div>

      <div className="px-4">
        <EditableField
          label="Signaling URL"
          value={serverConfig.signalingUrl}
          placeholder="e.g. wss://your-signaling-server.example.com"
          onSave={updateSignalingUrl}
        />

        <div className="text-sm mb-1 text-1">ICE Server</div>
        <div className="flex flex-col px-4 space-y-0.5 gap-1">
          {serverConfig.iceServers.map((entry, index) => (
            <IceEntry
              key={index}
              entry={entry}
              reason={rejects[entry]}
              onEdit={() => setEditing({ index })}
            />
          ))}
          <div
            onClick={() => setEditing({ index: null })}
            className="flex items-center justify-center rounded-md interactive-row-dashed px-2 py-1.5 text-sm text-1 cursor-pointer"
          >
            Add
          </div>
        </div>
      </div>

      <Prompt
        open={editing !== null}
        title="ICE Server"
        value={editing === null || editing.index === null ? "" : serverConfig.iceServers[editing.index]}
        tip={"e.g. stun:host:3478, turn:user:pass@host:3478"}
        onSave={commitIceServer}
        onClose={() => setEditing(null)}
      />
    </div>
  )
}

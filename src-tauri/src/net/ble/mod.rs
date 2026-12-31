//! Bluetooth LE transport: channels over a GATT UART-style service.

pub mod central;
pub mod peripheral;
pub mod probe;

#[cfg(target_os = "android")]
pub mod jni;

use std::collections::HashMap;
use std::sync::Arc;

use btleplug::api::Peripheral;
use btleplug::platform::{Adapter, Peripheral as BPeripheral};
use tauri::State;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Kind byte of a binary message.
const KIND_BINARY: u8 = 0;
/// Kind byte of a text message.
const KIND_TEXT: u8 = 1;
/// Kind byte of the first frame, carrying the dialer's extension id.
const KIND_HELLO: u8 = 2;
/// Kind byte of a disconnect notification.
const KIND_BYE: u8 = 3;
/// Kind byte of an RTT probe, see [`probe`].
pub(super) const KIND_RTT: u8 = 4;

/// The UART service both BLE roles use.
pub(super) const UART_SERVICE: &str = "6E400001-B5A3-F393-E0A9-E50E24DCCA9E";

/// Frame bytes reserved beyond the ATT payload: length prefix + kind byte.
const FRAME_OVERHEAD: usize = 5;

/// One `[len][kind][payload]` frame.
pub(super) fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = (payload.len() as u32).to_le_bytes().to_vec();
    v.push(kind);
    v.extend_from_slice(payload);
    v
}

/// A message channel over one peripheral connection.
pub struct BleChannel {
    /// Owner extension.
    pub ext_id: String,
    /// The peripheral behind this channel.
    pub peripheral: Option<btleplug::platform::Peripheral>,
    /// Queue of outgoing frames, drained by the writer task.
    pub tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Set when the channel closes, kills the tasks.
    pub cancel: CancellationToken,
}

#[derive(Default)]
pub struct BleState {
    pub adapter: Option<Adapter>,
    /// channel_id -> channel
    pub channels: HashMap<u64, Arc<BleChannel>>,
    pub next_channel_id: u64,
    /// address -> peripheral.
    pub devices: HashMap<String, BPeripheral>,
    /// Round-trip probing of each open channel, keyed by channel id.
    pub probes: HashMap<u64, probe::State>,
    /// Running scan round, `None` when not scanning.
    pub scan: Option<ScanState>,
    /// In-progress `ble_open_channel` calls, keyed by address.
    pub pending: HashMap<String, Arc<BleChannel>>,
    /// Reassembly buffer of the inbound (peripheral role) writes.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub inbound_buf: Vec<u8>,
    /// The extension id claimed by the current connection's handshake,
    /// set by the first `KIND_HELLO` frame.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub inbound_owner: Option<String>,
}

/// One running scan round.
pub struct ScanState {
    pub handle: tokio::task::JoinHandle<()>,
    pub cancel: CancellationToken,
}

/// The app-global `NetState`, set once at startup.
///
/// The platform roles reach it from non-Tauri contexts (the JNI callbacks,
/// the bluer notify-session watcher) that cannot use tauri's state injection.
static NET_STATE: std::sync::OnceLock<Arc<crate::net::state::NetState>> =
    std::sync::OnceLock::new();

/// Record the state for the platform callbacks. Called once at startup.
pub fn set_net_state(ns: Arc<crate::net::state::NetState>) {
    let _ = NET_STATE.set(ns);
}

/// The app-global state, if it has been recorded.
pub fn net_state() -> Option<Arc<crate::net::state::NetState>> {
    NET_STATE.get().cloned()
}

/// Check if bluetooth is on.
#[cfg(target_os = "android")]
pub(crate) async fn ble_is_on() -> Result<bool, String> {
    use tauri::Manager;
    let ns = net_state().ok_or("ble plugin not ready")?;
    let handle = ns
        .app
        .try_state::<peripheral::BlePeripheral>()
        .and_then(|p| p.handle.clone())
        .ok_or("ble peripheral plugin not registered")?;
    handle
        .run_mobile_plugin_async::<bool>("isBluetoothOn", serde_json::json!({}))
        .await
        .map_err(|e| e.to_string())
}

/// Ensure the scan permission on Android.
///
/// Below Android 12 the location permission gates BLE scanning.
#[cfg(target_os = "android")]
pub(crate) async fn ensure_scan_permission() -> Result<(), String> {
    use tauri::Manager;
    let ns = net_state().ok_or("ble plugin not ready")?;
    let handle = ns
        .app
        .try_state::<peripheral::BlePeripheral>()
        .and_then(|p| p.handle.clone())
        .ok_or("ble peripheral plugin not registered")?;
    handle
        .run_mobile_plugin_async::<()>("ensureScanPermission", serde_json::json!({}))
        .await
        .map_err(|e| e.to_string())
}

/// Pull one frame out of the reassembly buffer if one is complete.
pub(super) fn take_frame(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    if buf.len() < FRAME_OVERHEAD {
        return None;
    }
    let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    if buf.len() < FRAME_OVERHEAD + len {
        return None;
    }
    let kind = buf[4];
    let payload = buf[FRAME_OVERHEAD..FRAME_OVERHEAD + len].to_vec();
    buf.drain(..FRAME_OVERHEAD + len);
    Some((kind, payload))
}

/// Release the local state and drop the link.
///
/// For the central side, drop the [`Peripheral`].
///
/// For the peripheral side, GATT connection should be automatically dropped.
///
/// TODO: add a test to guard this
pub(crate) async fn close_channel(
    ns: &Arc<crate::net::state::NetState>,
    channel_id: u64,
    reason: &str,
) {
    use serde_json::json;
    use tauri::Emitter;

    let ch = {
        let Ok(mut ble) = ns.ble.lock() else { return };
        ble.probes.remove(&channel_id);
        ble.channels.remove(&channel_id)
    };
    let Some(ch) = ch else { return };

    ch.cancel.cancel();
    if let Some(p) = &ch.peripheral {
        let _ = p.disconnect().await;
    }
    let _ = ns.app.emit(
        "ble-channel-close",
        json!({ "channel_id": channel_id, "reason": reason }),
    );
}

/// Close a channel.
#[tauri::command]
pub async fn ble_close_channel(
    state: State<'_, Arc<crate::net::state::NetState>>,
    channel_id: u64,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    // an inbound channel is closed with BYE signal, an outbound one
    // by dropping the link
    let inbound = {
        let Ok(ble) = ns.ble.lock() else { return Ok(()) };
        ble.channels
            .get(&channel_id)
            .is_some_and(|c| c.peripheral.is_none())
    };
    if inbound {
        peripheral::close_inbound_channel(&ns, channel_id, "user closed").await;
    } else {
        close_channel(&ns, channel_id, "user closed").await;
    }
    Ok(())
}

/// Send one framed message on a channel.
#[tauri::command]
pub async fn ble_send(
    state: State<'_, Arc<crate::net::state::NetState>>,
    channel_id: u64,
    data: Vec<u8>,
    text: bool,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    let ch = {
        let ble = ns.ble.lock().map_err(|e| e.to_string())?;
        ble.channels
            .get(&channel_id)
            .cloned()
            .ok_or("channel not found".to_string())?
    };
    let f = frame(if text { KIND_TEXT } else { KIND_BINARY }, &data);
    ch.tx
        .send(f)
        .map_err(|_| "channel writer is gone".to_string())
}

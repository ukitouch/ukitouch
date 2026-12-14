//! Bluetooth LE transport: channels over a GATT UART-style service.

pub mod central;
pub mod peripheral;

#[cfg(target_os = "android")]
pub mod jni;

use std::collections::HashMap;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use btleplug::api::{Characteristic, Manager as _, Peripheral, ValueNotification};
use btleplug::platform::{Manager, Peripheral as BPeripheral};
use futures_util::StreamExt;
use serde_json::json;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::central::{find_peripheral, uart_pair, write_chunked};

/// Kind byte of a binary message.
const KIND_BINARY: u8 = 0;
/// Kind byte of a text message.
const KIND_TEXT: u8 = 1;
/// Kind byte of the first frame, carrying the dialer's extension id.
const KIND_HELLO: u8 = 2;
/// Kind byte of a disconnect notification.
const KIND_BYE: u8 = 3;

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
pub struct BtChannel {
    /// Owner extension.
    #[allow(dead_code)]
    pub ext_id: String,
    /// The peripheral behind this channel.
    pub peripheral: Option<BPeripheral>,
    /// Characteristic used for outgoing writes.
    #[allow(dead_code)]
    pub write: Option<Characteristic>,
    /// Queue of outgoing frames, drained by the writer task.
    pub tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Set when the channel closes, kills the tasks.
    pub cancel: CancellationToken,
}

#[derive(Default)]
pub struct BtState {
    /// channel_id -> channel
    pub channels: HashMap<u64, Arc<BtChannel>>,
    pub next_channel_id: u64,
    /// Running scan round, `None` when not scanning.
    pub scan: Option<ScanState>,
    /// Reassembly buffer of the inbound (peripheral role) writes.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub inbound_buf: HashMap<String, Vec<u8>>,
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
        let Ok(mut bt) = ns.bt.lock() else { return };
        bt.channels.remove(&channel_id)
    };
    let Some(ch) = ch else { return };

    ch.cancel.cancel();
    if let Some(p) = &ch.peripheral {
        let _ = p.disconnect().await;
    }
    let _ = ns.app.emit(
        "bt-channel-close",
        json!({ "channel_id": channel_id, "reason": reason }),
    );
}

/// Connect to a peripheral and open a channel on its UART service.
///
/// Returns the channel id for `bt_send` and `bt_close_channel`.
#[tauri::command]
pub async fn bt_open_channel(
    app: AppHandle,
    state: State<'_, Arc<crate::net::state::NetState>>,
    address: String,
    label: String,
) -> Result<u64, String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    let service = Uuid::parse_str(UART_SERVICE).map_err(|e| e.to_string())?;

    // new manager
    let manager = Manager::new().await.map_err(|e| e.to_string())?;
    let adapters = manager.adapters().await.map_err(|e| e.to_string())?;
    let Some(adapter) = adapters.into_iter().next() else {
        return Err("no bluetooth adapter".into());
    };

    // discover services and characteristics
    let peripheral = find_peripheral(&adapter, &address).await?;
    peripheral.connect().await.map_err(|e| e.to_string())?;
    peripheral
        .discover_services()
        .await
        .map_err(|e| e.to_string())?;

    let pair = uart_pair(&peripheral, &service)?;
    let payload = peripheral.mtu().saturating_sub(FRAME_OVERHEAD as u16) as usize;
    let payload = payload.max(1);

    // create channel
    let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cancel = CancellationToken::new();

    let channel_id = {
        let mut bt = ns.bt.lock().map_err(|e| e.to_string())?;
        let id = bt.next_channel_id;
        bt.next_channel_id += 1;
        id
    };
    let ch = Arc::new(BtChannel {
        ext_id: label.clone(),
        peripheral: Some(peripheral.clone()),
        write: pair.write.clone(),
        tx,
        cancel: cancel.clone(),
    });
    ns.bt
        .lock()
        .map_err(|e| e.to_string())?
        .channels
        .insert(channel_id, ch);

    // Handshake: the first frame includes the channel label(extension id).
    if let Some(c) = &pair.write {
        let hello = frame(KIND_HELLO, label.as_bytes());
        write_chunked(&peripheral, c, &hello, payload)
            .await
            .map_err(|e| format!("handshake: {e}"))?;
    }

    // Writer: frames go out one ATT write at a time, chunked to the payload.
    let wperipheral = peripheral.clone();
    let wchar = pair.write.clone();
    let wcancel = cancel.clone();
    tokio::spawn(async move {
        let mut rx = rx;
        loop {
            tokio::select! {
                frame = rx.recv() => {
                    let Some(frame) = frame else { break };
                    if let Some(c) = &wchar {
                        if let Err(e) = write_chunked(&wperipheral, c, &frame, payload).await {
                            eprintln!("[bt] write failed: {e}");
                            break;
                        }
                    }
                }
                _ = wcancel.cancelled() => break,
            }
        }
    });

    // Reader: notifications become frames, frames become events.
    let rperipheral = peripheral.clone();
    let rnotify = pair.notify;
    let rcancel = cancel.clone();
    let rapp = app.clone();
    let rns = ns.clone();
    tokio::spawn(async move {
        if let Err(e) = rperipheral.subscribe(&rnotify).await {
            eprintln!("[bt] subscribe failed: {e}");
        }
        let Ok(notes) = rperipheral.notifications().await else {
            close_channel(&rns, channel_id, "notification stream gone").await;
            return;
        };
        let mut notes = notes;
        let mut buf: Vec<u8> = Vec::new();

        loop {
            tokio::select! {
                note = notes.next() => {
                    let Some(ValueNotification { value, .. }) = note else {
                        // the peer is gone, tear the channel down
                        close_channel(&rns, channel_id, "peer disconnected").await;
                        break;
                    };
                    buf.extend_from_slice(&value);
                    let mut bye = false;
                    while let Some((kind, payload)) = take_frame(&mut buf) {
                        if kind == KIND_BYE {
                            // the peer is closing, release the link
                            bye = true;
                            break;
                        }
                        let _ = rapp.emit(
                            "bt-channel-data",
                            json!({ "channel_id": channel_id, "data": B64.encode(&payload), "text": kind == KIND_TEXT }),
                        );
                    }
                    if bye {
                        close_channel(&rns, channel_id, "peer closed").await;
                        break;
                    }
                }
                _ = rcancel.cancelled() => break,
            }
        }
    });

    Ok(channel_id)
}

/// Close a channel.
#[tauri::command]
pub async fn bt_close_channel(
    state: State<'_, Arc<crate::net::state::NetState>>,
    channel_id: u64,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    // an inbound channel is closed with BYE signal, an outbound one
    // by dropping the link
    let inbound = {
        let Ok(bt) = ns.bt.lock() else { return Ok(()) };
        bt.channels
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
pub async fn bt_send(
    state: State<'_, Arc<crate::net::state::NetState>>,
    channel_id: u64,
    data: Vec<u8>,
    text: bool,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    let ch = {
        let bt = ns.bt.lock().map_err(|e| e.to_string())?;
        bt.channels
            .get(&channel_id)
            .cloned()
            .ok_or("channel not found".to_string())?
    };
    let f = frame(if text { KIND_TEXT } else { KIND_BINARY }, &data);
    ch.tx
        .send(f)
        .map_err(|_| "channel writer is gone".to_string())
}

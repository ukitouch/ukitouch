//! BLE central role: scan, connect, and read/write over btleplug.

use std::sync::Arc;

use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral, ScanFilter,
    ValueNotification, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral as BPeripheral};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::json;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    frame, take_frame, BtChannel, ScanState, KIND_BINARY, KIND_HELLO, KIND_TEXT, UART_SERVICE,
};

/// A discovered peripheral, for the frontend's device list.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BtDevice {
    pub address: String,
    pub name: Option<String>,
    pub rssi: Option<i16>,
}

/// Initialize the droidplug backend.
#[cfg(target_os = "android")]
pub fn init(env: &mut jni::Env<'_>) -> Result<(), String> {
    btleplug::platform::init(env).map_err(|e| e.to_string())
}

/// Start scanning for UART peripherals until stopped.
///
/// Discoveries are pushed as `bt-scan-result` events.
#[tauri::command]
pub async fn bt_scan_start(
    state: State<'_, Arc<crate::net::state::NetState>>,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    {
        let bt = ns.bt.lock().map_err(|e| e.to_string())?;
        if bt.scan.is_some() {
            return Ok(());
        }
    }

    // new manager
    let manager = Manager::new().await.map_err(|e| e.to_string())?;
    let adapters = manager.adapters().await.map_err(|e| e.to_string())?;
    let Some(adapter) = adapters.into_iter().next() else {
        return Err("no bluetooth adapter".into());
    };
    adapter
        .start_scan(ScanFilter {
            services: vec![Uuid::parse_str(UART_SERVICE).map_err(|e| e.to_string())?],
        })
        .await
        .map_err(|e| e.to_string())?;

    // scan task
    let cancel = CancellationToken::new();
    let scancel = cancel.clone();
    let sapp = ns.app.clone();
    let handle = tokio::spawn(async move {
        scan_loop(adapter, scancel, sapp).await;
    });

    let mut bt = ns.bt.lock().map_err(|e| e.to_string())?;
    bt.scan = Some(ScanState { handle, cancel });
    Ok(())
}

/// Drive the adapter's event stream, emitting one `bt-scan-result` per device seen.
async fn scan_loop(adapter: Adapter, cancel: CancellationToken, app: AppHandle) {
    let service = match Uuid::parse_str(UART_SERVICE) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[bt] bad uart service uuid: {e}");
            return;
        }
    };
    let events = match adapter.events().await {
        Ok(e) => e,
        Err(e) => {
            eprintln!("[bt] scan event stream: {e}");
            let _ = adapter.stop_scan().await;
            return;
        }
    };
    let mut events = events;
    let mut seen: HashMap<String, BtDevice> = HashMap::new();

    loop {
        tokio::select! {
            event = events.next() => {
                let Some(event) = event else { break };
                let id = match event {
                    CentralEvent::DeviceDiscovered(id) | CentralEvent::DeviceUpdated(id) => id,
                    CentralEvent::ServicesAdvertisement { id, services } => {
                        if !services.contains(&service) {
                            continue;
                        }
                        id
                    }
                    _ => continue,
                };
                let Ok(p) = adapter.peripheral(&id).await else {
                    continue;
                };
                let Ok(Some(props)) = p.properties().await else {
                    continue;
                };
                if !props.services.contains(&service) {
                    continue;
                }
                let dev = BtDevice {
                    address: props.address.to_string(),
                    name: props.local_name.clone().or(props.advertisement_name.clone()),
                    rssi: props.rssi,
                };
                let fresh = !seen.contains_key(&dev.address);
                seen.insert(dev.address.clone(), dev.clone());
                if fresh {
                    let _ = app.emit("bt-scan-result", json!({ "device": dev }));
                }
            }
            _ = cancel.cancelled() => break,
        }
    }
    let _ = adapter.stop_scan().await;
}

/// Stop the running scan round if any.
#[tauri::command]
pub async fn bt_scan_stop(
    state: State<'_, Arc<crate::net::state::NetState>>,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    let scan = {
        let mut bt = ns.bt.lock().map_err(|e| e.to_string())?;
        bt.scan.take()
    };
    let Some(scan) = scan else { return Ok(()) };
    scan.cancel.cancel();
    let _ = scan.handle.await;
    Ok(())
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
    let payload = peripheral
        .mtu()
        .saturating_sub(super::FRAME_OVERHEAD as u16) as usize;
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
                        if kind == super::KIND_BYE {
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
    let ch = {
        let Ok(mut bt) = ns.bt.lock() else { return };
        bt.channels.remove(&channel_id)
    };
    let Some(ch) = ch else { return };

    ch.cancel.cancel();
    if let Some(p) = &ch.peripheral {
        let _ = p.disconnect().await;
    }
    use tauri::Emitter;
    let _ = ns.app.emit(
        "bt-channel-close",
        serde_json::json!({ "channel_id": channel_id, "reason": reason }),
    );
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
        super::peripheral::close_inbound_channel(&ns, channel_id, "user closed").await;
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

/// Look up a peripheral by address among the adapter's known peripherals.
async fn find_peripheral(adapter: &Adapter, address: &str) -> Result<BPeripheral, String> {
    for p in adapter.peripherals().await.map_err(|e| e.to_string())? {
        if let Some(props) = p.properties().await.map_err(|e| e.to_string())? {
            if props.address.to_string() == address {
                return Ok(p);
            }
        }
    }

    // TODO: need a test to assert the address will not change during advertising
    Err(format!("peripheral {address} not known"))
}

/// A characteristic pair of one GATT service.
pub(super) struct UartPair {
    /// Characteristic the peripheral writes to send data.
    pub notify: Characteristic,
    /// Characteristic the peripheral accepts writes on.
    pub write: Option<Characteristic>,
}

/// Pick the write/notify characteristic pair inside `service`.
pub(super) fn uart_pair(peripheral: &BPeripheral, service: &Uuid) -> Result<UartPair, String> {
    let mut notify = None;
    let mut write = None;
    for c in peripheral.characteristics() {
        if &c.service_uuid != service {
            continue;
        }
        if c.properties.contains(CharPropFlags::NOTIFY) {
            notify = Some(c.clone());
        }
        if c.properties
            .intersects(CharPropFlags::WRITE | CharPropFlags::WRITE_WITHOUT_RESPONSE)
        {
            write = Some(c);
        }
    }
    let Some(notify) = notify else {
        return Err("service has no notify characteristic".into());
    };
    Ok(UartPair { notify, write })
}

/// Write `data` in MTU-sized chunks.
pub(super) async fn write_chunked(
    peripheral: &BPeripheral,
    c: &Characteristic,
    data: &[u8],
    payload: usize,
) -> Result<(), String> {
    let mut chunks = data.chunks(payload).peekable();
    while let Some(chunk) = chunks.next() {
        let write_type = if chunks.peek().is_none() {
            WriteType::WithResponse
        } else {
            WriteType::WithoutResponse
        };
        peripheral
            .write(c, chunk, write_type)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

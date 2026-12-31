//! BLE central role: scan, connect, and read/write over btleplug.

use std::sync::Arc;

use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use btleplug::api::{
    Central, CentralEvent, CentralState, CharPropFlags, Characteristic, Manager as _, Peripheral,
    ScanFilter, ValueNotification, WriteType,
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
    frame, take_frame, BleChannel, ScanState, FRAME_OVERHEAD, KIND_BYE, KIND_HELLO, KIND_RTT,
    KIND_TEXT, UART_SERVICE,
};

use super::close_channel;

/// A discovered peripheral, for the frontend's device list.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BleDevice {
    pub address: String,
    pub name: Option<String>,
    pub rssi: Option<i16>,
}

/// Initialize the droidplug backend.
#[cfg(target_os = "android")]
pub fn init(env: &mut jni::Env<'_>) -> Result<(), String> {
    btleplug::platform::init(env).map_err(|e| e.to_string())
}

/// Open the manager and adapter if not exist.
async fn ensure_adapter(ns: &Arc<crate::net::state::NetState>) -> Result<Adapter, String> {
    {
        let ble = ns.ble.lock().map_err(|e| e.to_string())?;
        if let Some(adapter) = &ble.adapter {
            return Ok(adapter.clone());
        }
    }
    let manager = Manager::new().await.map_err(|e| e.to_string())?;
    let adapters = manager.adapters().await.map_err(|e| e.to_string())?;
    let Some(adapter) = adapters.into_iter().next() else {
        return Err("no bluetooth adapter".into());
    };
    let mut ble = ns.ble.lock().map_err(|e| e.to_string())?;
    ble.adapter = Some(adapter.clone());
    Ok(adapter)
}

/// Start scanning for UART peripherals until stopped.
///
/// Discoveries are pushed as `ble-scan-result` events and recorded in the
/// state's device table.
#[tauri::command]
pub async fn ble_scan_start(
    state: State<'_, Arc<crate::net::state::NetState>>,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    {
        let ble = ns.ble.lock().map_err(|e| e.to_string())?;
        if ble.scan.is_some() {
            return Ok(());
        }
    }

    #[cfg(target_os = "android")]
    if !super::ble_is_on().await? {
        return Err("bluetooth is off".into());
    }

    #[cfg(target_os = "android")]
    super::ensure_scan_permission().await?;

    let adapter = ensure_adapter(&ns).await?;
    if let Ok(CentralState::PoweredOff) = adapter.adapter_state().await {
        return Err("bluetooth is off".into());
    }
    match adapter
        .start_scan(ScanFilter {
            services: vec![Uuid::parse_str(UART_SERVICE).map_err(|e| e.to_string())?],
        })
        .await
    {
        Ok(()) => {}
        Err(btleplug::Error::NoAdapterAvailable) => return Err("bluetooth is off".into()),
        Err(e) => return Err(e.to_string()),
    }

    // scan task
    let cancel = CancellationToken::new();
    let scancel = cancel.clone();
    let sapp = ns.app.clone();
    let snss = ns.clone();
    let handle = tokio::spawn(async move {
        scan_loop(adapter, scancel, sapp, snss).await;
    });

    let mut ble = ns.ble.lock().map_err(|e| e.to_string())?;
    ble.scan = Some(ScanState { handle, cancel });
    Ok(())
}

/// Drive the adapter's event stream, emitting one `ble-scan-result` per device seen.
async fn scan_loop(
    adapter: Adapter,
    cancel: CancellationToken,
    app: AppHandle,
    ns: Arc<crate::net::state::NetState>,
) {
    let service = match Uuid::parse_str(UART_SERVICE) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[ble] bad uart service uuid: {e}");
            return;
        }
    };
    let events = match adapter.events().await {
        Ok(e) => e,
        Err(e) => {
            eprintln!("[ble] scan event stream: {e}");
            let _ = adapter.stop_scan().await;
            return;
        }
    };
    let mut events = events;
    let mut seen: HashMap<String, BleDevice> = HashMap::new();

    // A device that stops being reported (went away without a disconnect event)
    // is dropped after a while
    let mut last_seen: HashMap<String, std::time::Instant> = HashMap::new();
    let expire_after = std::time::Duration::from_secs(10);
    let mut sweep = tokio::time::interval(std::time::Duration::from_secs(5));

    loop {
        tokio::select! {
            _ = sweep.tick() => {
                let now = std::time::Instant::now();
                let stale: Vec<String> = last_seen
                    .iter()
                    .filter(|(_, t)| now.duration_since(**t) > expire_after)
                    .map(|(a, _)| a.clone())
                    .collect();
                for address in stale {
                    last_seen.remove(&address);
                    seen.remove(&address);
                    if let Ok(mut ble) = ns.ble.lock() {
                        ble.devices.remove(&address);
                    }
                    let _ = app.emit("ble-scan-remove", json!({ "address": address }));
                }
            }
            event = events.next() => {
                let Some(event) = event else { break };
                let id = match event {
                    CentralEvent::DeviceDiscovered(id) | CentralEvent::DeviceUpdated(id) => id,
                    CentralEvent::DeviceDisconnected(id) => {
                        // forget the device the same way the adapter does
                        let address = {
                            let Ok(ble) = ns.ble.lock() else { continue };
                            ble.devices.iter()
                                .find(|(_, p)| p.id() == id)
                                .map(|(a, _)| a.clone())
                        };
                        if let Some(address) = address {
                            seen.remove(&address);
                            if let Ok(mut ble) = ns.ble.lock() {
                                ble.devices.remove(&address);
                            }
                            let _ =
                                app.emit("ble-scan-remove", json!({ "address": address }));
                        }
                        continue;
                    }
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
                let dev = BleDevice {
                    address: props.address.to_string(),
                    name: props.local_name.clone().or(props.advertisement_name.clone()),
                    rssi: props.rssi,
                };

                // record for dialing
                if let Ok(mut ble) = ns.ble.lock() {
                    ble.devices.insert(dev.address.clone(), p.clone());
                }
                last_seen.insert(dev.address.clone(), std::time::Instant::now());

                // emit to frontend on new or changed
                seen.insert(dev.address.clone(), dev.clone());
                let _ = app.emit("ble-scan-result", json!({ "device": dev }));
            }
            _ = cancel.cancelled() => break,
        }
    }
    let _ = adapter.stop_scan().await;
}

/// Stop the running scan round if any.
#[tauri::command]
pub async fn ble_scan_stop(
    state: State<'_, Arc<crate::net::state::NetState>>,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    let scan = {
        let mut ble = ns.ble.lock().map_err(|e| e.to_string())?;
        ble.scan.take()
    };
    let Some(scan) = scan else { return Ok(()) };
    scan.cancel.cancel();
    let _ = scan.handle.await;
    Ok(())
}

/// Connect to a peripheral and open a channel on its UART service.
///
/// Returns the channel id for `ble_send` and `ble_close_channel`.
#[tauri::command]
pub async fn ble_open_channel(
    app: AppHandle,
    state: State<'_, Arc<crate::net::state::NetState>>,
    address: String,
    label: String,
) -> Result<u64, String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    let service = Uuid::parse_str(UART_SERVICE).map_err(|e| e.to_string())?;

    #[cfg(target_os = "android")]
    if !super::ble_is_on().await? {
        return Err("bluetooth is off".into());
    }

    let adapter = ensure_adapter(&ns).await?;
    if let Ok(CentralState::PoweredOff) = adapter.adapter_state().await {
        return Err("bluetooth is off".into());
    }

    let cancel = CancellationToken::new();
    let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
    {
        let mut ble = ns.ble.lock().map_err(|e| e.to_string())?;
        if ble.pending.contains_key(&address) {
            return Err(format!("connection to {address} already in progress"));
        }
        ble.pending.insert(
            address.clone(),
            Arc::new(BleChannel {
                ext_id: label.clone(),
                peripheral: None,
                tx: tx.clone(),
                cancel: cancel.clone(),
            }),
        );
    }

    // get peripheral
    let found = {
        let ble = ns.ble.lock().map_err(|e| e.to_string())?;
        ble.devices.get(&address).cloned()
    };
    let peripheral = match ensure_adapter(&ns).await {
        Ok(_) => match found {
            Some(p) => Ok(p),
            None => {
                drop_pending(&ns, &address);
                return Err(format!("unkown peripheral {address}"));
            }
        },
        Err(e) => {
            drop_pending(&ns, &address);
            return Err(e);
        }
    };
    let peripheral = match peripheral {
        Ok(p) => p,
        Err(e) => {
            drop_pending(&ns, &address);
            return Err(e);
        }
    };

    if cancel.is_cancelled() {
        drop_pending(&ns, &address);
        return Err("cancelled".into());
    }
    if let Err(e) = peripheral.connect().await {
        drop_pending(&ns, &address);
        return Err(e.to_string());
    }
    if let Err(e) = peripheral.discover_services().await {
        drop_pending(&ns, &address);
        let _ = peripheral.disconnect().await;
        return Err(e.to_string());
    }
    if cancel.is_cancelled() {
        drop_pending(&ns, &address);
        let _ = peripheral.disconnect().await;
        return Err("cancelled".into());
    }

    let pair = match uart_pair(&peripheral, &service) {
        Ok(p) => p,
        Err(e) => {
            drop_pending(&ns, &address);
            let _ = peripheral.disconnect().await;
            return Err(e);
        }
    };
    let payload = peripheral.mtu().saturating_sub(FRAME_OVERHEAD as u16) as usize;
    let payload = payload.max(1);

    // create channel
    let channel_id = {
        let mut ble = ns.ble.lock().map_err(|e| e.to_string())?;
        let id = ble.next_channel_id;
        ble.next_channel_id += 1;
        let ch = Arc::new(BleChannel {
            ext_id: label.clone(),
            peripheral: Some(peripheral.clone()),
            tx: tx.clone(),
            cancel: cancel.clone(),
        });
        ble.pending.remove(&address);
        ble.channels.insert(id, ch);
        id
    };

    // Round-trip probing runs alongside the writer and reader.
    {
        let mut ble = ns.ble.lock().map_err(|e| e.to_string())?;
        ble.probes.insert(channel_id, super::probe::State::default());
    }
    tokio::spawn(super::probe::run(ns.clone(), channel_id));

    // Handshake: the first frame includes the channel label(extension id).
    if let Some(c) = &pair.write {
        let hello = frame(KIND_HELLO, label.as_bytes());
        if let Err(e) = write_chunked(&peripheral, c, &hello, payload).await {
            close_channel(&ns, channel_id, "handshake failed").await;
            return Err(format!("handshake: {e}"));
        }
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
                            eprintln!("[ble] write failed: {e}");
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
            eprintln!("[ble] subscribe failed: {e}");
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
                        if kind == KIND_RTT {
                            super::probe::handle(&rns, channel_id, &payload).await;
                            continue;
                        }
                        let _ = rapp.emit(
                            "ble-channel-data",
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

/// Remove the opening channel for `address`.
fn drop_pending(ns: &Arc<crate::net::state::NetState>, address: &str) {
    if let Ok(mut ble) = ns.ble.lock() {
        ble.pending.remove(address);
    }
}

/// Abort an in-progress `ble_open_channel` for `address`, if any.
#[tauri::command]
pub async fn ble_cancel_open(
    state: State<'_, Arc<crate::net::state::NetState>>,
    address: String,
) -> Result<(), String> {
    let ns: Arc<crate::net::state::NetState> = state.inner().clone();
    let pending = {
        let mut ble = ns.ble.lock().map_err(|e| e.to_string())?;
        ble.pending.remove(&address)
    };
    if let Some(pending) = pending {
        pending.cancel.cancel();
    }
    Ok(())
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

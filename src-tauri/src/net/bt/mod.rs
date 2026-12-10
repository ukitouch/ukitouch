//! Bluetooth LE transport: channels over a GATT UART-style service.

pub mod peripheral;

#[cfg(target_os = "android")]
pub mod jni;

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(target_os = "android")]
use std::sync::OnceLock;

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

/// Kind byte of a binary message.
const KIND_BINARY: u8 = 0;
/// Kind byte of a text message.
const KIND_TEXT: u8 = 1;
/// Kind byte of the first frame, carrying the dialer's extension id.
const KIND_HELLO: u8 = 2;

/// The UART service both BLE roles use.
const UART_SERVICE: &str = "6E400001-B5A3-F393-E0A9-E50E24DCCA9E";

/// Frame bytes reserved beyond the ATT payload: length prefix + kind byte.
const FRAME_OVERHEAD: usize = 5;

/// One `[len][kind][payload]` frame, see [`crate::net::usb::frame`].
fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = (payload.len() as u32).to_le_bytes().to_vec();
    v.push(kind);
    v.extend_from_slice(payload);
    v
}

/// A characteristic pair of one GATT service.
struct UartPair {
    /// Characteristic the peripheral writes to send data.
    notify: Characteristic,
    /// Characteristic the peripheral accepts writes on.
    write: Option<Characteristic>,
}

/// A message channel over one peripheral connection.
pub struct BtChannel {
    /// Owner extension.
    ext_id: String,
    /// The peripheral behind this channel.
    peripheral: Option<BPeripheral>,
    /// Characteristic used for outgoing writes.
    #[allow(dead_code)]
    write: Option<Characteristic>,
    /// Queue of outgoing frames, drained by the writer task.
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Set when the channel closes, kills the tasks.
    cancel: CancellationToken,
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

/// A discovered peripheral, for the frontend's device list.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BtDevice {
    pub address: String,
    pub name: Option<String>,
    pub rssi: Option<i16>,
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
    tokio::spawn(async move {
        if let Err(e) = rperipheral.subscribe(&rnotify).await {
            eprintln!("[bt] subscribe failed: {e}");
        }
        let Ok(notes) = rperipheral.notifications().await else {
            return;
        };
        let mut notes = notes;
        let mut buf: Vec<u8> = Vec::new();

        loop {
            tokio::select! {
                note = notes.next() => {
                    let Some(ValueNotification { value, .. }) = note else { break };
                    buf.extend_from_slice(&value);
                    while let Some((kind, payload)) = take_frame(&mut buf) {
                        let _ = rapp.emit(
                            "bt-channel-data",
                            json!({ "channel_id": channel_id, "data": B64.encode(&payload), "text": kind == KIND_TEXT }),
                        );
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
    let ch = {
        let mut bt = ns.bt.lock().map_err(|e| e.to_string())?;
        bt.channels
            .remove(&channel_id)
            .ok_or("channel not found".to_string())?
    };
    ch.cancel.cancel();
    if let Some(p) = &ch.peripheral {
        let _ = p.disconnect().await;
    }
    let _ = ns.app.emit(
        "bt-channel-close",
        json!({ "channel_id": channel_id, "reason": "user closed" }),
    );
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

/// Start the inbound write queue's consumer task.
///
/// Called from the app setup, on the tokio runtime.
#[cfg(target_os = "android")]
pub fn start_inbound_queue(ns: Arc<crate::net::state::NetState>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let _ = INBOUND_QUEUE.set(tx);
    tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            let Ok(mut bt) = ns.bt.lock() else { continue };
            feed_inbound(&ns, &mut bt, &bytes);
        }
    });
}

/// Queue one raw write from the peripheral's GATT server for routing.
///
/// Called by the JNI entry (Android), this only hands the bytes to
/// the consumer task started by `start_inbound_queue`.
#[cfg(target_os = "android")]
pub fn push_inbound(bytes: Vec<u8>) {
    if let Some(queue) = INBOUND_QUEUE.get() {
        let _ = queue.send(bytes);
    }
}

/// The inbound write queue, set up on first use.
#[cfg(target_os = "android")]
static INBOUND_QUEUE: OnceLock<mpsc::UnboundedSender<Vec<u8>>> = OnceLock::new();

/// Open an inbound channel on the Android peripheral role.
///
/// `bt` is the held `BtState` lock. Returns the channel id.
#[cfg(target_os = "android")]
pub fn open_inbound_channel(
    ns: &Arc<crate::net::state::NetState>,
    bt: &mut std::sync::MutexGuard<'_, crate::net::bt::BtState>,
    label: &str,
) -> Result<u64, String> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cancel = CancellationToken::new();

    let channel_id = {
        let id = bt.next_channel_id;
        bt.next_channel_id += 1;
        id
    };
    let ch = Arc::new(BtChannel {
        ext_id: label.to_string(),
        peripheral: None,
        write: None,
        tx,
        cancel: cancel.clone(),
    });
    bt.channels.insert(channel_id, ch.clone());

    // Writer: frames go back out as GATT notifications via the plugin.
    let wcancel = cancel.clone();
    let wapp = ns.app.clone();
    tokio::spawn(async move {
        while let Some(f) = rx.recv().await {
            if wcancel.is_cancelled() {
                break;
            }
            #[cfg(target_os = "android")]
            if let Err(e) = peripheral::notify_frame(&wapp, &f).await {
                eprintln!("[bt] notify failed: {e}");
                break;
            }
            #[cfg(not(target_os = "android"))]
            break;
        }
    });

    let _ = ns.app.emit(
        "bt-channel-open",
        json!({ "channel_id": channel_id, "label": label }),
    );
    Ok(channel_id)
}

/// Feed the central's raw write bytes into the inbound routing.
#[cfg(target_os = "android")]
pub fn feed_inbound(
    ns: &Arc<crate::net::state::NetState>,
    bt: &mut std::sync::MutexGuard<'_, crate::net::bt::BtState>,
    bytes: &[u8],
) {
    let mut buf = bt.inbound_buf.remove("").unwrap_or_default();
    buf.extend_from_slice(bytes);
    let mut owner = bt.inbound_owner.take();
    while let Some((kind, payload)) = take_frame(&mut buf) {
        if kind == KIND_HELLO {
            // handshake
            let id = String::from_utf8_lossy(&payload).to_string();
            owner = Some(id.clone());
            match bt
                .channels
                .iter()
                .find(|(_, c)| c.ext_id == id)
                .map(|(cid, _)| *cid)
            {
                Some(cid) => {
                    let _ = ns
                        .app
                        .emit("bt-channel-open", json!({ "channel_id": cid, "label": id }));
                }
                None => match open_inbound_channel(ns, bt, &id) {
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("[bt] inbound channel: {e}");
                        bt.inbound_buf.insert("".to_string(), buf);
                        bt.inbound_owner = owner;
                        return;
                    }
                },
            }
            continue;
        }

        // data frame
        let Some(id) = &owner else {
            eprintln!("[bt] inbound data before handshake, dropped");
            bt.inbound_buf.insert("".to_string(), buf);
            bt.inbound_owner = owner;
            return;
        };
        let Some(channel_id) = bt
            .channels
            .iter()
            .find(|(_, c)| c.ext_id == *id)
            .map(|(cid, _)| *cid)
        else {
            eprintln!("[bt] inbound channel for {id:?} vanished, dropped");
            bt.inbound_buf.insert("".to_string(), buf);
            bt.inbound_owner = owner;
            return;
        };
        let _ = ns.app.emit(
            "bt-channel-data",
            json!({ "channel_id": channel_id, "data": B64.encode(&payload), "text": kind == KIND_TEXT }),
        );
    }
    if !buf.is_empty() {
        bt.inbound_buf.insert("".to_string(), buf);
    }
    bt.inbound_owner = owner;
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

/// Pick the write/notify characteristic pair inside `service`.
fn uart_pair(peripheral: &BPeripheral, service: &Uuid) -> Result<UartPair, String> {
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
async fn write_chunked(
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

/// Pull one frame out of the reassembly buffer if one is complete.
fn take_frame(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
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

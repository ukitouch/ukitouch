//! BLE central role: scan, connect, and read/write over btleplug.

use std::sync::Arc;

use std::collections::HashMap;

use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral, ScanFilter,
    WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral as BPeripheral};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::json;
use tauri::{AppHandle, Emitter, State};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{ScanState, UART_SERVICE};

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

/// Look up a peripheral by address among the adapter's known peripherals.
pub(super) async fn find_peripheral(
    adapter: &Adapter,
    address: &str,
) -> Result<BPeripheral, String> {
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

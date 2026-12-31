//! BLE peripheral role.

use tauri::plugin::{Builder, TauriPlugin};
use tauri::{Manager, State};

use super::UART_SERVICE;

#[cfg(any(target_os = "linux", windows))]
pub(super) const UART_TX: &str = "6E400002-B5A3-F393-E0A9-E50E24DCCA9E";
#[cfg(any(target_os = "linux", windows))]
pub(super) const UART_RX: &str = "6E400003-B5A3-F393-E0A9-E50E24DCCA9E";

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "android")]
use tauri::plugin::PluginHandle;

#[derive(Default)]
pub(crate) struct BlePeripheral {
    #[cfg(target_os = "android")]
    pub(crate) handle: Option<PluginHandle<tauri::Wry>>,
}

/// The inbound write queue, set up at app startup.
static INBOUND_QUEUE: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<Vec<u8>>> =
    std::sync::OnceLock::new();

#[allow(unused_variables)]
pub fn init() -> TauriPlugin<tauri::Wry> {
    Builder::new("ble-peripheral")
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            {
                let handle =
                    api.register_android_plugin("com.syome.ukitouch", "BlePeripheralPlugin")?;
                app.manage(BlePeripheral {
                    handle: Some(handle),
                });
            }
            #[cfg(not(target_os = "android"))]
            app.manage(BlePeripheral::default());
            Ok(())
        })
        .build()
}

/// Start advertising the UART service and open the GATT server.
#[tauri::command]
pub async fn ble_peripheral_start(state: State<'_, BlePeripheral>) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        if !super::ble_is_on().await? {
            return Err("bluetooth is off".into());
        }
        return android::start(state).await;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = &state;
        linux::start().await
    }
    #[cfg(windows)]
    {
        let _ = &state;
        return windows::start().await;
    }
}

/// Stop advertising and close the GATT server.
#[tauri::command]
pub async fn ble_peripheral_stop(state: State<'_, BlePeripheral>) -> Result<(), String> {
    #[cfg(target_os = "android")]
    return android::stop(state).await;
    #[cfg(target_os = "linux")]
    {
        let _ = &state;
        linux::stop();
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = &state;
        return windows::stop();
    }
}

/// Queue one raw write from the peripheral's GATT server for routing.
pub(crate) fn push_inbound(bytes: Vec<u8>) {
    if let Some(queue) = INBOUND_QUEUE.get() {
        let _ = queue.send(bytes);
    }
}

/// Send `KIND_BYE` to the central, then release the local state.
///
/// TODO: a test to guard that `BYE` was sent before the state released
pub(crate) async fn close_inbound_channel(
    ns: &std::sync::Arc<crate::net::state::NetState>,
    channel_id: u64,
    reason: &str,
) {
    let f = super::frame(super::KIND_BYE, b"");
    #[cfg(target_os = "android")]
    let r = android::notify(&ns.app, &f).await;
    #[cfg(target_os = "linux")]
    let r = linux::notify(&f);
    #[cfg(windows)]
    let r = windows::notify(&f);
    if let Err(e) = r {
        eprintln!("[ble] bye failed: {e}");
    }

    // release the inbound owner state while we are here
    {
        let Ok(mut ble) = ns.ble.lock() else { return };
        if let Some(owner) = &ble.inbound_owner {
            if ble
                .channels
                .get(&channel_id)
                .is_some_and(|c| &c.ext_id == owner)
            {
                ble.inbound_owner = None;
                ble.inbound_buf.clear();
            }
        }
    }
    super::close_channel(ns, channel_id, reason).await;
}

/// Start the inbound write queue's consumer task.
///
/// Called from the app setup, on the tokio runtime.
pub fn start_inbound_queue(ns: std::sync::Arc<crate::net::state::NetState>) {
    use tokio::sync::mpsc;
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let _ = INBOUND_QUEUE.set(tx);
    tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            let Ok(mut ble) = ns.ble.lock() else { continue };
            feed_inbound(&ns, &mut ble, &bytes);
        }
    });
}

/// Open an inbound channel on the peripheral role.
///
/// Returns the channel id.
pub(crate) fn open_inbound_channel(
    ns: &std::sync::Arc<crate::net::state::NetState>,
    ble: &mut std::sync::MutexGuard<'_, super::BleState>,
    label: &str,
) -> Result<u64, String> {
    use serde_json::json;
    use tauri::Emitter;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::BleChannel;

    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cancel = CancellationToken::new();

    let channel_id = {
        let id = ble.next_channel_id;
        ble.next_channel_id += 1;
        id
    };
    let ch = std::sync::Arc::new(BleChannel {
        ext_id: label.to_string(),
        peripheral: None,
        tx,
        cancel: cancel.clone(),
    });
    ble.channels.insert(channel_id, ch.clone());

    // Round-trip probing runs alongside the writer.
    ble.probes.insert(channel_id, super::probe::State::default());
    tokio::spawn(super::probe::run(ns.clone(), channel_id));

    // Writer: frames go back out as GATT notifications.
    let wcancel = cancel.clone();
    #[cfg(target_os = "android")]
    let wapp = ns.app.clone();
    tokio::spawn(async move {
        while let Some(f) = rx.recv().await {
            if wcancel.is_cancelled() {
                break;
            }
            #[cfg(target_os = "android")]
            let r = android::notify(&wapp, &f).await;
            #[cfg(target_os = "linux")]
            let r = linux::notify(&f);
            #[cfg(windows)]
            let r = windows::notify(&f);
            if let Err(e) = r {
                eprintln!("[ble] notify failed: {e}");
                break;
            }
        }
    });

    let _ = ns.app.emit(
        "ble-channel-open",
        json!({ "channel_id": channel_id, "label": label }),
    );
    Ok(channel_id)
}

/// Close the current inbound channel when the platform notices the
/// central disconnected.
#[cfg(any(target_os = "linux", windows))]
pub(super) async fn close_inbound_local() {
    let Some(ns) = super::net_state() else {
        return;
    };
    let channel_id = {
        let Ok(mut ble) = ns.ble.lock() else { return };
        let Some(owner) = ble.inbound_owner.take() else {
            ble.inbound_buf.clear();
            return;
        };
        let id = ble
            .channels
            .iter()
            .find(|(_, c)| c.ext_id == owner)
            .map(|(id, _)| *id);
        ble.inbound_buf.clear();
        id
    };
    let Some(channel_id) = channel_id else { return };
    super::close_channel(&ns, channel_id, "peer disconnected").await;
}

/// Feed the central's raw write bytes into the inbound routing.
pub(crate) fn feed_inbound(
    ns: &std::sync::Arc<crate::net::state::NetState>,
    ble: &mut std::sync::MutexGuard<'_, super::BleState>,
    bytes: &[u8],
) {
    use base64::Engine;
    use serde_json::json;
    use tauri::Emitter;

    use super::{take_frame, KIND_BYE, KIND_HELLO, KIND_RTT, KIND_TEXT};

    let mut buf = std::mem::take(&mut ble.inbound_buf);
    buf.extend_from_slice(bytes);
    let mut owner = ble.inbound_owner.take();
    let mut bye: Option<u64> = None;
    while let Some((kind, payload)) = take_frame(&mut buf) {
        if kind == KIND_BYE {
            // the central is closing, release our side
            bye = owner
                .as_ref()
                .and_then(|id| ble.channels.iter().find(|(_, c)| c.ext_id == *id))
                .map(|(cid, _)| *cid);
            owner = None;
            break;
        }
        if kind == KIND_HELLO {
            // handshake
            let id = String::from_utf8_lossy(&payload).to_string();
            owner = Some(id.clone());
            match ble
                .channels
                .iter()
                .find(|(_, c)| c.ext_id == id)
                .map(|(cid, _)| *cid)
            {
                Some(cid) => {
                    let _ = ns
                        .app
                        .emit("ble-channel-open", json!({ "channel_id": cid, "label": id }));
                }
                None => match open_inbound_channel(ns, ble, &id) {
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("[ble] inbound channel: {e}");
                        ble.inbound_buf = buf;
                        ble.inbound_owner = owner;
                        return;
                    }
                },
            }
            continue;
        }

        if kind == KIND_RTT {
            let cid = owner
                .as_ref()
                .and_then(|id| ble.channels.iter().find(|(_, c)| c.ext_id == *id))
                .map(|(cid, _)| *cid);
            if let Some(cid) = cid {
                let rns = ns.clone();
                let rpayload = payload.clone();
                tauri::async_runtime::spawn(async move {
                    super::probe::handle(&rns, cid, &rpayload).await;
                });
            }
            continue;
        }

        // data frame
        let Some(id) = &owner else {
            eprintln!("[ble] inbound data before handshake, dropped");
            ble.inbound_buf = buf;
            ble.inbound_owner = owner;
            return;
        };
        let Some(channel_id) = ble
            .channels
            .iter()
            .find(|(_, c)| c.ext_id == *id)
            .map(|(cid, _)| *cid)
        else {
            eprintln!("[ble] inbound channel for {id:?} vanished, dropped");
            ble.inbound_buf = buf;
            ble.inbound_owner = owner;
            return;
        };
        let _ = ns.app.emit(
            "ble-channel-data",
            json!({ "channel_id": channel_id, "data": base64::engine::general_purpose::STANDARD.encode(&payload), "text": kind == KIND_TEXT }),
        );
    }
    if !buf.is_empty() {
        ble.inbound_buf = buf;
    }
    ble.inbound_owner = owner;

    // BYE found, close the channel.
    if let Some(cid) = bye {
        let ns = ns.clone();
        tauri::async_runtime::spawn(async move {
            super::close_channel(&ns, cid, "peer closed").await;
        });
    }
}

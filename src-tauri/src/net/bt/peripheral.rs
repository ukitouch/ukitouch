//! BLE peripheral role.
//!
//! TODO: currently only Android implemented

use tauri::plugin::{Builder, TauriPlugin};
use tauri::{Manager, State};

#[derive(Default)]
pub struct BlePeripheral {
    #[cfg(target_os = "android")]
    handle: Option<tauri::plugin::PluginHandle<tauri::Wry>>,
}

#[allow(unused_variables)]
pub fn init() -> TauriPlugin<tauri::Wry> {
    Builder::new("ble-peripheral")
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            {
                app.manage(BlePeripheral {
                    handle: Some(
                        api.register_android_plugin("com.syome.ukitouch", "BlePeripheralPlugin")?,
                    ),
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
        let handle = state
            .handle
            .as_ref()
            .ok_or("ble peripheral plugin not registered")?;
        handle
            .run_mobile_plugin_async::<()>(
                "start",
                serde_json::json!({ "serviceUuid": super::UART_SERVICE }),
            )
            .await
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state;
        Err("not implemented yet".into())
    }
}

/// Stop advertising and close the GATT server.
#[tauri::command]
pub async fn ble_peripheral_stop(state: State<'_, BlePeripheral>) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let handle = state
            .handle
            .as_ref()
            .ok_or("ble peripheral plugin not registered")?;
        handle
            .run_mobile_plugin_async::<()>("stop", serde_json::json!({}))
            .await
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state;
        Err("not implemented yet".into())
    }
}

/// Notify the connected central with one frame, base64-encoded.
///
/// Used by the inbound channel writer, see [`open_inbound_channel`].
#[cfg(target_os = "android")]
pub async fn notify_frame(app: &tauri::AppHandle, frame: &[u8]) -> Result<(), String> {
    use base64::Engine;
    let handle = app
        .try_state::<BlePeripheral>()
        .and_then(|p| p.handle.clone())
        .ok_or("ble peripheral plugin not registered")?;
    handle
        .run_mobile_plugin_async::<()>(
            "notify",
            serde_json::json!({ "data": base64::engine::general_purpose::STANDARD.encode(frame) }),
        )
        .await
        .map_err(|e| e.to_string())
}

/// Start the inbound write queue's consumer task.
///
/// Called from the app setup, on the tokio runtime.
#[cfg(target_os = "android")]
pub fn start_inbound_queue(ns: std::sync::Arc<crate::net::state::NetState>) {
    use tokio::sync::mpsc;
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
static INBOUND_QUEUE: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<Vec<u8>>> =
    std::sync::OnceLock::new();

/// Open an inbound channel on the Android peripheral role.
///
/// Returns the channel id.
#[cfg(target_os = "android")]
pub fn open_inbound_channel(
    ns: &std::sync::Arc<crate::net::state::NetState>,
    bt: &mut std::sync::MutexGuard<'_, super::BtState>,
    label: &str,
) -> Result<u64, String> {
    use serde_json::json;
    use tauri::Emitter;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::BtChannel;

    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cancel = CancellationToken::new();

    let channel_id = {
        let id = bt.next_channel_id;
        bt.next_channel_id += 1;
        id
    };
    let ch = std::sync::Arc::new(BtChannel {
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
            if let Err(e) = notify_frame(&wapp, &f).await {
                eprintln!("[bt] notify failed: {e}");
                break;
            }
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
    ns: &std::sync::Arc<crate::net::state::NetState>,
    bt: &mut std::sync::MutexGuard<'_, super::BtState>,
    bytes: &[u8],
) {
    use base64::Engine;
    use serde_json::json;
    use tauri::Emitter;

    use super::{take_frame, KIND_HELLO, KIND_TEXT};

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
            json!({ "channel_id": channel_id, "data": base64::engine::general_purpose::STANDARD.encode(&payload), "text": kind == KIND_TEXT }),
        );
    }
    if !buf.is_empty() {
        bt.inbound_buf.insert("".to_string(), buf);
    }
    bt.inbound_owner = owner;
}

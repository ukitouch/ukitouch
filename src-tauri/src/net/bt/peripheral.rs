//! BLE peripheral role.
//!
//! TODO: currently only Android implemented

use tauri::plugin::{Builder, TauriPlugin};
use tauri::Manager;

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
pub async fn ble_peripheral_start(state: tauri::State<'_, BlePeripheral>) -> Result<(), String> {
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
pub async fn ble_peripheral_stop(state: tauri::State<'_, BlePeripheral>) -> Result<(), String> {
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
/// Used by the inbound channel writer, see [`crate::net::bt::open_inbound_channel`].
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

//! Android peripheral role: the Kotlin `BlePeripheralPlugin` GATT server.

use tauri::{Manager, State};

use super::{BlePeripheral, UART_SERVICE};

/// Start advertising through the plugin.
pub(super) async fn start(state: State<'_, BlePeripheral>) -> Result<(), String> {
    let handle = state
        .handle
        .as_ref()
        .ok_or("ble peripheral plugin not registered")?;
    handle
        .run_mobile_plugin_async::<()>("start", serde_json::json!({ "serviceUuid": UART_SERVICE }))
        .await
        .map_err(|e| e.to_string())
}

/// Stop advertising through the plugin.
pub(super) async fn stop(state: State<'_, BlePeripheral>) -> Result<(), String> {
    let handle = state
        .handle
        .as_ref()
        .ok_or("ble peripheral plugin not registered")?;
    handle
        .run_mobile_plugin_async::<()>("stop", serde_json::json!({}))
        .await
        .map_err(|e| e.to_string())
}

/// Notify the connected central with one frame, base64-encoded.
pub(super) async fn notify(app: &tauri::AppHandle, frame: &[u8]) -> Result<(), String> {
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

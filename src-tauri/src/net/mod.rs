pub mod ble;
pub mod pipe;
pub mod state;
pub mod usb;
pub mod webrtc;

use serde::Deserialize;
use std::sync::Arc;
use tauri::State;

use crate::net::state::NetState;

/// A channel on a given transport.
#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ChanRef {
    #[serde(rename_all = "camelCase")]
    Webrtc { channel_id: u64 },
    #[serde(rename_all = "camelCase")]
    Usb { channel_id: u64 },
    #[serde(rename_all = "camelCase")]
    Ble { channel_id: u64 },
}

/// Read the round-trip time measured for the `channel`.
///
/// `None` when it cannot be measured.
#[tauri::command]
pub async fn channel_rtt(
    net: State<'_, Arc<NetState>>,
    channel: ChanRef,
) -> Result<Option<f64>, String> {
    match channel {
        ChanRef::Webrtc { channel_id } => webrtc::channel::rtt(net.inner(), channel_id).await,
        ChanRef::Usb { channel_id } => usb::probe::read(net.inner(), channel_id),
        ChanRef::Ble { channel_id } => ble::probe::read(net.inner(), channel_id),
    }
}

#[cfg(test)]
pub mod test_util {
    use std::sync::Arc;

    use tauri::AppHandle;

    use super::state::NetState;

    /// App handle for NetState.
    ///
    /// Unsure if further will free this from NetState, but for now it's fine.
    pub fn app() -> &'static AppHandle {
        static HANDLE: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();
        HANDLE.get_or_init(|| {
            let app = tauri::Builder::default()
                .any_thread()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let handle = app.handle().clone();
            std::mem::forget(app);
            handle
        })
    }

    pub fn net_state() -> Arc<NetState> {
        Arc::new(NetState::new(app().clone()))
    }
}

pub mod pipe;
pub mod state;
pub mod usb;
pub mod webrtc;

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

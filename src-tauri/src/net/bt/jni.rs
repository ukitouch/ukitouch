//! JNI entry from the local `BlePeripheralPlugin`.

use std::sync::{Arc, OnceLock};

use tauri::Emitter;

use super::peripheral::push_inbound;

/// The app-global `NetState`.
static NET_STATE: OnceLock<Arc<crate::net::state::NetState>> = OnceLock::new();

/// Record the state for the JNI callbacks. Called once at plugin setup.
pub fn set_net_state(ns: Arc<crate::net::state::NetState>) {
    let _ = NET_STATE.set(ns);
}

fn net_state() -> Option<Arc<crate::net::state::NetState>> {
    NET_STATE.get().cloned()
}

/// Initialize the droidplug backend. Called from `MainActivity` at startup.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_syome_ukitouch_MainActivity_nativeBleInit(
    mut env: jni::EnvUnowned<'_>,
    _this: jni::objects::JObject<'_>,
) {
    let mut err = None;
    env.with_env(|env| {
        err = super::central::init(env).err();
        Ok::<(), jni::errors::Error>(())
    })
    .resolve::<jni::errors::LogErrorAndDefault>();
    if let Some(e) = err {
        eprintln!("[bt] droidplug init failed: {e}");
    }
}

/// `com.syome.ukitouch.BlePeripheralPlugin.nativeWrite(byte[])`.
///
/// One raw write from the central: queue it for the inbound routing,
/// where the first frame is the handshake and later frames are data.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_syome_ukitouch_BlePeripheralPlugin_nativeWrite(
    mut env: jni::EnvUnowned<'_>,
    _this: jni::objects::JObject<'_>,
    bytes: jni::objects::JByteArray<'_>,
) {
    // writes need no state here
    let arr = env
        .with_env(|env| {
            env.convert_byte_array(bytes)
                .map_err(jni::errors::Error::from)
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
    if arr.is_empty() {
        return;
    }
    push_inbound(arr);
}

/// `com.syome.ukitouch.BlePeripheralPlugin.nativeConnectionState(connected)`.
///
/// Close the inbound channel of the current
/// owner if any on central disconnected.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_syome_ukitouch_BlePeripheralPlugin_nativeConnectionState(
    _env: jni::EnvUnowned<'_>,
    _this: jni::objects::JObject<'_>,
    connected: jni::sys::jboolean,
) {
    if connected == jni::sys::JNI_TRUE {
        return;
    }
    let Some(ns) = net_state() else { return };
    let (channel_id, ch) = {
        let mut bt = ns.bt.lock().unwrap();
        let Some(owner) = bt.inbound_owner.take() else {
            return;
        };
        let id = bt
            .channels
            .iter()
            .find(|(_, c)| c.ext_id == owner)
            .map(|(id, _)| *id);
        bt.inbound_buf.clear();
        match id {
            Some(id) => (Some(id), bt.channels.remove(&id)),
            None => (None, None),
        }
    };
    let (channel_id, Some(ch)) = (channel_id, ch) else {
        return;
    };
    ch.cancel.cancel();
    let _ = ns.app.emit(
        "bt-channel-close",
        serde_json::json!({ "channel_id": channel_id, "reason": "central disconnected" }),
    );
}

//! JNI entry from the local `BlePeripheralPlugin`.

use super::peripheral::push_inbound;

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
        eprintln!("[ble] droidplug init failed: {e}");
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
    let Some(ns) = super::net_state() else { return };
    let channel_id = {
        let mut ble = ns.ble.lock().unwrap();
        let Some(owner) = ble.inbound_owner.take() else {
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
    // the central is gone
    tauri::async_runtime::spawn(async move {
        super::close_channel(&ns, channel_id, "the other device disconnected").await;
    });
}

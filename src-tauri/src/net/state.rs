//! Central networking state shared by the WebRTC, USB, Bluetooth, and pipe layers.

use std::sync::Mutex;
use tauri::AppHandle;

use crate::net::usb::UsbState;

use super::ble::BleState;
use super::webrtc::WebrtcState;

pub struct NetState {
    /// WebRTC peers and their signaling connections.
    pub webrtc: Mutex<WebrtcState>,
    /// USB (adb) channels.
    pub usb: Mutex<UsbState>,
    /// Bluetooth LE channels.
    pub ble: Mutex<BleState>,
    /// Frontend event emitter.
    pub app: AppHandle,
}

impl NetState {
    pub fn new(app: AppHandle) -> Self {
        Self {
            webrtc: Mutex::new(WebrtcState::default()),
            usb: Mutex::new(UsbState::default()),
            ble: Mutex::new(BleState::default()),
            app,
        }
    }
}
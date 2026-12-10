//! Bluetooth LE transport: channels over a GATT UART-style service.

pub mod central;
pub mod peripheral;

#[cfg(target_os = "android")]
pub mod jni;

use std::collections::HashMap;
use std::sync::Arc;

use btleplug::api::Characteristic;
use btleplug::platform::Peripheral as BPeripheral;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Kind byte of a binary message.
const KIND_BINARY: u8 = 0;
/// Kind byte of a text message.
const KIND_TEXT: u8 = 1;
/// Kind byte of the first frame, carrying the dialer's extension id.
const KIND_HELLO: u8 = 2;

/// The UART service both BLE roles use.
pub(super) const UART_SERVICE: &str = "6E400001-B5A3-F393-E0A9-E50E24DCCA9E";

/// Frame bytes reserved beyond the ATT payload: length prefix + kind byte.
const FRAME_OVERHEAD: usize = 5;

/// One `[len][kind][payload]` frame.
pub(super) fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = (payload.len() as u32).to_le_bytes().to_vec();
    v.push(kind);
    v.extend_from_slice(payload);
    v
}

/// A message channel over one peripheral connection.
pub struct BtChannel {
    /// Owner extension.
    #[allow(dead_code)]
    pub ext_id: String,
    /// The peripheral behind this channel.
    pub peripheral: Option<BPeripheral>,
    /// Characteristic used for outgoing writes.
    #[allow(dead_code)]
    pub write: Option<Characteristic>,
    /// Queue of outgoing frames, drained by the writer task.
    pub tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Set when the channel closes, kills the tasks.
    pub cancel: CancellationToken,
}

#[derive(Default)]
pub struct BtState {
    /// channel_id -> channel
    pub channels: HashMap<u64, Arc<BtChannel>>,
    pub next_channel_id: u64,
    /// Running scan round, `None` when not scanning.
    pub scan: Option<ScanState>,
    /// Reassembly buffer of the inbound (peripheral role) writes.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub inbound_buf: HashMap<String, Vec<u8>>,
    /// The extension id claimed by the current connection's handshake,
    /// set by the first `KIND_HELLO` frame.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub inbound_owner: Option<String>,
}

/// One running scan round.
pub struct ScanState {
    pub handle: tokio::task::JoinHandle<()>,
    pub cancel: CancellationToken,
}

/// Pull one frame out of the reassembly buffer if one is complete.
pub(super) fn take_frame(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    if buf.len() < FRAME_OVERHEAD {
        return None;
    }
    let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    if buf.len() < FRAME_OVERHEAD + len {
        return None;
    }
    let kind = buf[4];
    let payload = buf[FRAME_OVERHEAD..FRAME_OVERHEAD + len].to_vec();
    buf.drain(..FRAME_OVERHEAD + len);
    Some((kind, payload))
}

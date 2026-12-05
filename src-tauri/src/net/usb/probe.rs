//! RTT probing of a usb channel.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;

use crate::net::state::NetState;

use super::KIND_RTT;

/// Payload byte of a probe we send.
const PROBE: u8 = 0;
/// Payload byte answering a probe.
const REPLY: u8 = 1;

/// RTT probe interval
const INTERVAL: Duration = Duration::from_secs(2);
/// Max number of RTT probes to send before giving up.
const MAX_MISSED: u32 = 4;

/// A channel's round-trip probing.
#[derive(Default)]
pub struct State {
    /// When we sent a probe.
    sent: Option<Instant>,
    /// When we received a reply.
    rtt_ms: Option<f64>,
    /// Failed attemps of probing.
    missed: u32,
}

/// Read the round trip last measured for a channel.
pub fn read(ns: &Arc<NetState>, channel_id: u64) -> Result<Option<f64>, String> {
    let ch = {
        let usb = ns.usb.lock().map_err(|e| e.to_string())?;
        usb.channels
            .get(&channel_id)
            .cloned()
            .ok_or("channel not found".to_string())?
    };
    let rtt_ms = ch.probe.lock().unwrap().rtt_ms;
    Ok(rtt_ms)
}

/// Handle an incoming probe frame, answering it if it asks for one.
pub async fn handle(ns: &Arc<NetState>, channel_id: u64, payload: &[u8]) {
    let ch = {
        let usb = ns.usb.lock().unwrap();
        usb.channels.get(&channel_id).cloned()
    };
    let Some(ch) = ch else { return };

    match payload.first().copied() {
        Some(PROBE) => {
            let mut write = ch.write.lock().await;
            let _ = write.write_all(&[1, 0, 0, 0, KIND_RTT, REPLY]).await;
        }
        Some(REPLY) => {
            let mut probe = ch.probe.lock().unwrap();
            probe.missed = 0;
            if let Some(sent) = probe.sent.take() {
                probe.rtt_ms = Some(sent.elapsed().as_secs_f64() * 1000.0);
            }
        }
        _ => {}
    }
}

/// Measure the RTT of a channel and cache it.
pub async fn run(ns: Arc<NetState>, channel_id: u64) {
    let mut tick = tokio::time::interval(INTERVAL);
    loop {
        tick.tick().await;
        let ch = {
            let usb = ns.usb.lock().unwrap();
            usb.channels.get(&channel_id).cloned()
        };
        let Some(ch) = ch else { return };

        {
            let mut probe = ch.probe.lock().unwrap();
            if probe.sent.take().is_some() {
                probe.missed += 1;
            }
            if probe.missed >= MAX_MISSED {
                return;
            }
            probe.sent = Some(Instant::now());
        }

        let mut write = ch.write.lock().await;
        if write
            .write_all(&[1, 0, 0, 0, KIND_RTT, PROBE])
            .await
            .is_err()
        {
            return;
        }
    }
}

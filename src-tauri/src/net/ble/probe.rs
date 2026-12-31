//! RTT probing of a bluetooth channel.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::net::state::NetState;

use super::frame;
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
    let rtt_ms = {
        let probes = ns.ble.lock().map_err(|e| e.to_string())?;
        probes.probes.get(&channel_id).and_then(|s| s.rtt_ms)
    };
    Ok(rtt_ms)
}

/// Handle an incoming probe frame, answering it if it asks for one.
pub async fn handle(ns: &Arc<NetState>, channel_id: u64, payload: &[u8]) {
    match payload.first().copied() {
        Some(PROBE) => {
            let tx = {
                let Ok(ble) = ns.ble.lock() else { return };
                ble.channels.get(&channel_id).map(|c| c.tx.clone())
            };
            let Some(tx) = tx else { return };
            let _ = tx.send(frame(KIND_RTT, &[REPLY]));
        }
        Some(REPLY) => {
            let Ok(mut probes) = ns.ble.lock() else { return };
            let Some(probe) = probes.probes.get_mut(&channel_id) else {
                return;
            };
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
        {
            let Ok(ble) = ns.ble.lock() else { return };
            if !ble.channels.contains_key(&channel_id) {
                return;
            }
        }

        let tx = {
            let Ok(mut probes) = ns.ble.lock() else { return };
            let Some(probe) = probes.probes.get_mut(&channel_id) else {
                return;
            };
            if probe.sent.take().is_some() {
                probe.missed += 1;
            }
            if probe.missed >= MAX_MISSED {
                return;
            }
            probe.sent = Some(Instant::now());
            let Some(ch) = probes.channels.get(&channel_id) else {
                return;
            };
            ch.tx.clone()
        };

        if tx.send(frame(KIND_RTT, &[PROBE])).is_err() {
            return;
        }
    }
}

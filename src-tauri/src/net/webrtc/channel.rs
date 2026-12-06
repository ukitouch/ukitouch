use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use serde_json::json;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::Emitter;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{RTCStatsReportEntry, StatsSelector};

use super::peer;
use crate::net::state::NetState;

/// The peer's data channel reader takes at most `u16::MAX` bytes per message.
pub(crate) const MAX_MESSAGE: usize = u16::MAX as usize;

/// Max bytes held before the frontend binds.
const INBOUND_CAP: usize = 4 * 1024 * 1024;

/// A data channel with send buffering until it opens.
pub struct ChannelHandle {
    /// The other end of this channel.
    pub target: String,
    pub dc: Arc<dyn DataChannel>,
    pub open: std::sync::atomic::AtomicBool,
    /// Pending (bytes, text) sends queued before the channel opened.
    pub buffer: Mutex<Vec<(Vec<u8>, bool)>>,
    /// Signals when the channel transitions to open.
    pub opened: tokio::sync::Notify,
    /// Where inbound messages go.
    pub inbound: Mutex<Inbound>,
}

/// The frontend's end of a channel's inbound stream.
#[derive(Default)]
pub struct Inbound {
    sink: Option<Channel<InvokeResponseBody>>,
    buffered: Vec<(Vec<u8>, bool)>,
    bytes: usize,
}

impl ChannelHandle {
    pub fn new(target: &str, dc: Arc<dyn DataChannel>) -> Self {
        Self {
            target: target.to_string(),
            dc,
            open: std::sync::atomic::AtomicBool::new(false),
            buffer: Mutex::new(Vec::new()),
            opened: tokio::sync::Notify::new(),
            inbound: Mutex::new(Inbound::default()),
        }
    }
}

/// Point a channel at the frontend's sink and flush the backlog.
pub fn bind(
    state: &Arc<NetState>,
    channel_id: u64,
    sink: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    let handle = find_channel(state, channel_id)?;

    let buffered = {
        let mut inbound = handle.inbound.lock().unwrap();
        inbound.sink = Some(sink.clone());
        inbound.bytes = 0;
        std::mem::take(&mut inbound.buffered)
    };
    for (data, text) in buffered {
        forward(&sink, &data, text);
    }
    Ok(())
}

/// Forward one message to the frontend.
fn forward(sink: &Channel<InvokeResponseBody>, data: &[u8], text: bool) {
    let body = match (text, std::str::from_utf8(data)) {
        (true, Ok(s)) => InvokeResponseBody::Json(serde_json::to_string(s).unwrap()),
        _ => InvokeResponseBody::Raw(data.to_vec()),
    };
    let _ = sink.send(body);
}

/// Forward one inbound message, or buffer it until [`bind`].
fn push_inbound(handle: &Arc<ChannelHandle>, data: &[u8], text: bool) {
    let sink = {
        let mut inbound = handle.inbound.lock().unwrap();
        match &inbound.sink {
            Some(sink) => Some(sink.clone()),
            None => {
                inbound.bytes += data.len();
                inbound.buffered.push((data.to_vec(), text));
                while inbound.bytes > INBOUND_CAP && !inbound.buffered.is_empty() {
                    let (old, _) = inbound.buffered.remove(0);
                    inbound.bytes -= old.len();
                }
                None
            }
        }
    };
    if let Some(sink) = sink {
        forward(&sink, data, text);
    }
}

/// Send bytes out on a channel. Buffers until the channel opens.
pub async fn send(
    state: &Arc<NetState>,
    channel_id: u64,
    data: Vec<u8>,
    text: bool,
) -> Result<(), String> {
    if data.len() > MAX_MESSAGE {
        return Err(format!("message too large: {} bytes", data.len()));
    }

    let handle = find_channel(state, channel_id)?;
    if !handle.open.load(Ordering::SeqCst) {
        handle.buffer.lock().unwrap().push((data, text));
        return Ok(());
    }
    send_now(&handle, data, text).await
}

async fn send_now(handle: &ChannelHandle, data: Vec<u8>, text: bool) -> Result<(), String> {
    let res = if text {
        handle
            .dc
            .send_text(String::from_utf8_lossy(&data).as_ref())
            .await
    } else {
        handle.dc.send(BytesMut::from(data.as_slice())).await
    };
    res.map(|_| ()).map_err(|e| e.to_string())
}

/// Open a data channel on `target`'s connection. Blocks until it opens.
pub async fn open_channel(
    state: &Arc<NetState>,
    target: String,
    label: String,
) -> Result<u64, String> {
    let peer = peer::get_peer(state, target.clone()).await?;
    let dc: Arc<dyn DataChannel> =
        peer.pc
            .create_data_channel(&label, None)
            .await
            .map_err(|e| {
                peer::remove_peer(state, &target, "create data channel failed");
                e.to_string()
            })?;
    let handle = Arc::new(ChannelHandle::new(&target, dc));

    let channel_id = {
        let mut w = state.webrtc.lock().unwrap();
        let id = w.next_channel_id;
        w.next_channel_id += 1;
        w.channels.lock().unwrap().insert(id, handle.clone());
        id
    };
    wire_channel(
        state.clone(),
        channel_id,
        handle.clone(),
        "data channel closed",
    );

    // error handling
    let mut aborted = peer.cancelled.subscribe();
    if !handle.open.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::select! {
            _ = handle.opened.notified() => {}
            _ = aborted.changed() => {}
            _ = tokio::time::sleep(Duration::from_secs(10)) => {
                let conn = peer.conn.lock().unwrap().clone();
                eprintln!(
                    "[webrtc] channel open timed out: target={} pc_state={:?} ice={:?} has_remote_desc={}",
                    target,
                    conn.pc,
                    conn.ice,
                    peer.pc.remote_description().await.is_some(),
                );
                peer::remove_peer(state, &target, "channel open timed out");
                drop_entry(state, channel_id);
                return Err("channel open timed out".into());
            }
        }
    }
    if !handle.open.load(std::sync::atomic::Ordering::SeqCst) {
        let reason = aborted
            .borrow()
            .clone()
            .unwrap_or_else(|| "connect cancelled".into());
        peer::remove_peer(state, &target, &reason);
        drop_entry(state, channel_id);
        return Err(reason);
    }
    Ok(channel_id)
}

/// Remove a channel from the registry without events, for dials that never
/// completed.
fn drop_entry(state: &Arc<NetState>, channel_id: u64) {
    state
        .webrtc
        .lock()
        .unwrap()
        .channels
        .lock()
        .unwrap()
        .remove(&channel_id);
}

/// Close a single channel on a peer.
///
/// Will drop the peer once its last channel is gone.
pub async fn close_channel(state: &Arc<NetState>, channel_id: u64) -> Result<(), String> {
    let handle = remove_channel(state, channel_id)?;
    handle.dc.close().await.map_err(|e| e.to_string())
}

/// Register an incoming channel.
pub async fn register_incoming(
    state: Arc<NetState>,
    target: String,
    dc: Arc<dyn DataChannel>,
) -> Result<u64, String> {
    {
        let w = state.webrtc.lock().unwrap();
        if !w.peers.contains_key(&target) {
            return Err("no peer for target".into());
        }
    }
    let label = dc.label().await.unwrap_or_default();
    let handle = Arc::new(ChannelHandle::new(&target, dc));
    let channel_id = {
        let mut w = state.webrtc.lock().unwrap();
        let id = w.next_channel_id;
        w.next_channel_id += 1;
        w.channels.lock().unwrap().insert(id, handle.clone());
        id
    };
    let _ = state.app.emit(
        "channel-open",
        json!({ "channel_id": channel_id, "label": label, "target": target }),
    );
    wire_channel(state, channel_id, handle, "data channel closed");
    Ok(channel_id)
}

/// Drain a channel's event stream and wire it to the frontend.
pub fn wire_channel(
    state: Arc<NetState>,
    channel_id: u64,
    handle: Arc<ChannelHandle>,
    close_reason: &str,
) {
    let net = state.clone();
    let reason = close_reason.to_string();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = handle.dc.poll().await {
            match event {
                DataChannelEvent::OnOpen => {
                    handle.open.store(true, Ordering::SeqCst);
                    let _ = net
                        .app
                        .emit("channel-ready", json!({ "channel_id": channel_id }));
                    let queued: Vec<_> = handle.buffer.lock().unwrap().drain(..).collect();
                    for (data, text) in queued {
                        let _ = send_now(&handle, data, text).await;
                    }
                    handle.opened.notify_one();
                }
                DataChannelEvent::OnMessage(msg) => {
                    push_inbound(&handle, &msg.data, msg.is_string);
                }
                DataChannelEvent::OnClose | DataChannelEvent::OnError => {
                    break;
                }
                _ => {}
            }
        }

        let _ = net.app.emit(
            "channel-close",
            json!({ "channel_id": channel_id, "reason": reason }),
        );
        let _ = remove_channel(&net, channel_id);
    });
}

/// Round-trip time measured for the peer connection carrying `channel_id`,
///
/// `None` until ICE has measured the selected pair.
pub async fn rtt(state: &Arc<NetState>, channel_id: u64) -> Result<Option<f64>, String> {
    let target = find_channel(state, channel_id)?.target.clone();
    let pc = state
        .webrtc
        .lock()
        .unwrap()
        .peers
        .get(&target)
        .map(|p| p.pc.clone());
    let Some(pc) = pc else { return Ok(None) };

    let report = pc.get_stats(Instant::now(), StatsSelector::None).await;
    let rtt = report.iter().find_map(|entry| match entry {
        RTCStatsReportEntry::IceCandidatePair(pair) if pair.nominated => {
            Some(pair.current_round_trip_time * 1000.0)
        }
        _ => None,
    });
    Ok(rtt)
}

/// Find a channel by id.
fn find_channel(state: &Arc<NetState>, channel_id: u64) -> Result<Arc<ChannelHandle>, String> {
    let w = state.webrtc.lock().unwrap();
    let handle = w.channels.lock().unwrap().get(&channel_id).cloned();
    drop(w);
    handle.ok_or_else(|| "channel not found".to_string())
}

/// Emit `channel-close` and drop every channel registered under `target`,
/// used when the whole peer goes away.
pub(crate) async fn close_channels_in_target(state: &Arc<NetState>, target: &str, reason: &str) {
    let channels: Vec<(u64, Arc<ChannelHandle>)> = state
        .webrtc
        .lock()
        .unwrap()
        .channels
        .lock()
        .unwrap()
        .extract_if(|_, c| c.target == target)
        .map(|(id, c)| (id, c))
        .collect();
    let app = state.app.clone();
    let reason = reason.to_string();
    for (channel_id, handle) in channels {
        let _ = app.emit(
            "channel-close",
            json!({ "channel_id": channel_id, "reason": reason }),
        );
        let _ = handle.dc.close().await;
    }
}

/// Remove a channel by id, dropping its peer if it was the last one.
fn remove_channel(state: &Arc<NetState>, channel_id: u64) -> Result<Arc<ChannelHandle>, String> {
    let handle = {
        let w = state.webrtc.lock().unwrap();
        let removed = w.channels.lock().unwrap().remove(&channel_id);
        removed.ok_or_else(|| "channel not found".to_string())?
    };
    // tear this peer down if no channels left
    let empty = {
        let w = state.webrtc.lock().unwrap();
        w.peers.contains_key(&handle.target)
            && !w
                .channels
                .lock()
                .unwrap()
                .values()
                .any(|c| c.target == handle.target)
    };
    if empty {
        peer::remove_peer(state, &handle.target, "last channel closed");
    }
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::test_util::{app, net_state};

    fn channels_of(state: &Arc<NetState>, target: &str) -> usize {
        state
            .webrtc
            .lock()
            .unwrap()
            .channels
            .lock()
            .unwrap()
            .values()
            .filter(|c| c.target == target)
            .count()
    }

    /// A teardown from an older attempt dropped the peer, the following dial should re-create it
    /// instead of trusting it is right here.
    /// See https://github.com/ukitouch/ukitouch/issues/13
    #[test]
    fn open_channel_ensures_the_peer() {
        tauri::async_runtime::block_on(async {
            let state = net_state();
            let target = "1234567890";
            let statuses: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let seen = statuses.clone();
            tauri::Listener::listen(app(), "peer-status", move |e| {
                seen.lock().unwrap().push(e.payload().to_string());
            });

            assert!(state.webrtc.lock().unwrap().peers.is_empty());
            let _ = open_channel(&state, target.to_string(), "label".into()).await;

            assert!(
                statuses.lock().unwrap().iter().any(|s| s.contains(target)),
                "the dial failed without creating a connection to `{target}`"
            );
            assert_eq!(channels_of(&state, target), 0);
        });
    }
}

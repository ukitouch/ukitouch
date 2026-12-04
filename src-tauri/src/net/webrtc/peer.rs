use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use webrtc::data_channel::DataChannel;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateInit, RTCIceConnectionState, RTCIceGatheringState,
    RTCPeerConnectionIceErrorEvent, RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSdpType,
    RTCSessionDescription, RTCSignalingState,
};

use super::channel;
use super::signaling::Event;
use crate::net::state::NetState;

#[derive(Default, Clone)]
pub struct ConnState {
    pub pc: RTCPeerConnectionState,
    pub ice: RTCIceConnectionState,
}

/// Report a peer connection's status to the frontend.
fn emit_conn_state(state: &Arc<NetState>, target: &str, conn: ConnState) {
    let _ = state.app.emit(
        "peer-status",
        json!({ "target": target, "pc": conn.pc.to_string(), "ice": conn.ice.to_string() }),
    );
}

pub struct Peer {
    pub pc: Arc<dyn PeerConnection>,
    /// Latest states reported by this connection.
    pub conn: Mutex<ConnState>,
    /// Remote candidates that arrived before the remote description was set.
    pub pending_candidates: Mutex<Vec<RTCIceCandidateInit>>,
    /// Wakes pending `open_channel`s, set to `Some(reason)` when the peer is aborted.
    pub cancelled: tokio::sync::watch::Sender<Option<String>>,
}

/// Bridges a peer connection's events back to signaling and the frontend.
///
/// `pc` is filled in once the connection this handler belongs to exists.
struct Handler {
    state: Arc<NetState>,
    target: String,
    pc: Mutex<Option<Arc<dyn PeerConnection>>>,
}

impl Handler {
    fn peer(&self) -> Option<Arc<Peer>> {
        let own = self.pc.lock().unwrap().clone()?;
        self.state
            .webrtc
            .lock()
            .unwrap()
            .peers
            .get(&self.target)
            .filter(|p| Arc::ptr_eq(&p.pc, &own))
            .cloned()
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(init) = event.candidate.to_json() {
            let _ = super::signal_send(
                &self.state,
                "primary",
                &self.target,
                json!({ "candidate": init }),
            )
            .await;
        }
    }

    async fn on_negotiation_needed(&self) {
        let state = self.state.clone();
        let target = self.target.clone();
        let Some(peer) = self.peer() else {
            return;
        };
        let pc = peer.pc.clone();
        tauri::async_runtime::spawn(async move {
            let Ok(offer) = pc.create_offer(None).await else {
                return;
            };
            if pc.set_local_description(offer.clone()).await.is_ok() {
                if let Err(e) =
                    super::signal_send(&state, "primary", &target, json!({ "description": offer }))
                        .await
                {
                    eprintln!("[webrtc] offer send to {} failed: {e}", target);
                    let _ = abort(&state, target, "signaling unavailable").await;
                }
            }
        });
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        let net = self.state.clone();
        let target = self.target.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = channel::register_incoming(net, target, data_channel).await {
                eprintln!("[webrtc] on_data_channel failed: {e}");
            }
        });
    }

    async fn on_connection_state_change(&self, s: RTCPeerConnectionState) {
        eprintln!("[webrtc] pc state {}: {s:?}", self.target);
        let Some(peer) = self.peer() else {
            return;
        };
        let conn = {
            let mut conn = peer.conn.lock().unwrap();
            conn.pc = s;
            conn.clone()
        };
        emit_conn_state(&self.state, &self.target, conn);

        // `Disconnected` is left alone: the ICE agent keeps its keepalives running
        // and either returns to `Connected` or reaches `Failed` on its own timers.
        if s == RTCPeerConnectionState::Failed || s == RTCPeerConnectionState::Closed {
            remove_peer(&self.state, &self.target, "peer connection failed");
        }
    }

    async fn on_ice_connection_state_change(&self, s: RTCIceConnectionState) {
        if let Some(peer) = self.peer() {
            let conn = {
                let mut conn = peer.conn.lock().unwrap();
                conn.ice = s;
                conn.clone()
            };
            emit_conn_state(&self.state, &self.target, conn);
        }
    }

    async fn on_ice_candidate_error(&self, e: RTCPeerConnectionIceErrorEvent) {
        eprintln!(
            "[webrtc] candidate error {}: url={} code={} {} (gathered from {}:{})",
            self.target, e.url, e.error_code, e.error_text, e.address, e.port
        );
    }

    async fn on_ice_gathering_state_change(&self, s: RTCIceGatheringState) {
        eprintln!("[webrtc] gathering {}: {s}", self.target);
    }

    async fn on_signaling_state_change(&self, s: RTCSignalingState) {
        eprintln!("[webrtc] signaling state {}: {s}", self.target);
    }
}

/// Get or create the peer connection to `target`.
async fn get_peer(state: &Arc<NetState>, target: String) -> Result<Arc<Peer>, String> {
    {
        let w = state.webrtc.lock().unwrap();
        if let Some(p) = w.peers.get(&target) {
            return Ok(p.clone());
        }
    }

    let handler = Arc::new(Handler {
        state: state.clone(),
        target: target.clone(),
        pc: Mutex::new(None),
    });

    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(
            state
                .webrtc
                .lock()
                .unwrap()
                .ice_servers
                .lock()
                .unwrap()
                .clone(),
        )
        .build();

    let pc: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_configuration(config)
            .with_handler(handler.clone())
            .with_udp_addrs(vec!["0.0.0.0:0", "[::]:0"])
            .build()
            .await
            .map_err(|e| {
                eprintln!("[webrtc] build failed: {e}");
                // usually triggered by a poor network, see if other issues occur in the future
                "network unavailable".to_string()
            })?,
    );

    // The handler was built before its connection existed.
    *handler.pc.lock().unwrap() = Some(pc.clone());

    let peer = {
        let mut w = state.webrtc.lock().unwrap();
        // Another caller may have built the same target while this one was coming up.
        if let Some(existing) = w.peers.get(&target) {
            let loser = pc.clone();
            tauri::async_runtime::spawn(async move {
                let _ = loser.close().await;
            });
            return Ok(existing.clone());
        }
        let peer = Arc::new(Peer {
            pc,
            conn: Mutex::new(ConnState::default()),
            pending_candidates: Mutex::new(Vec::new()),
            cancelled: tokio::sync::watch::channel(None).0,
        });
        w.peers.insert(target.clone(), peer.clone());
        peer
    };

    emit_conn_state(&state, &target, peer.conn.lock().unwrap().clone());

    Ok(peer)
}

/// Establish a peer connection to `target`, reusing a live one.
pub async fn connect(state: &Arc<NetState>, target: String) -> Result<(), String> {
    get_peer(state, target).await?;
    Ok(())
}

/// The first `a=fingerprint:` line of an SDP, or None.
fn fingerprint_of(sdp: &str) -> Option<String> {
    sdp.lines()
        .find_map(|l| l.strip_prefix("a=fingerprint:").map(str::to_string))
}

/// Handle an incoming signaling message (SDP / ICE) from `from`.
async fn handle_signal(state: &Arc<NetState>, from: String, value: Value) -> Result<(), String> {
    // Remote peer aborted the connection.
    if value.get("cancel").is_some() {
        return abort(state, from, "remote aborted").await;
    }

    if let Some(desc) = value.get("description") {
        let desc: RTCSessionDescription =
            serde_json::from_value(desc.clone()).map_err(|e| e.to_string())?;
        // A changed DTLS fingerprint means the remote app restarted. Drop the stale peer
        // (pion's implicit ICE restart keeps the stale DTLS/SCTP session).
        if desc.sdp_type == RTCSdpType::Offer {
            let existing = state.webrtc.lock().unwrap().peers.get(&from).cloned();
            if let Some(existing) = existing {
                if let Some(old) = existing.pc.remote_description().await {
                    if let (Some(o), Some(n)) =
                        (fingerprint_of(&old.sdp), fingerprint_of(&desc.sdp))
                    {
                        if o != n {
                            eprintln!(
                                "[webrtc] {from} offers a new DTLS identity, dropping stale peer"
                            );
                            remove_peer(state, &from, "stale peer replaced");
                        }
                    }
                }
            }
        }
        let peer = get_peer(state, from.clone()).await?;
        if desc.sdp_type == RTCSdpType::Offer {
            peer.pc
                .set_remote_description(desc.clone())
                .await
                .map_err(|e| e.to_string())?;
            let answer = peer
                .pc
                .create_answer(None)
                .await
                .map_err(|e| e.to_string())?;
            peer.pc
                .set_local_description(answer.clone())
                .await
                .map_err(|e| e.to_string())?;
            super::signal_send(state, "primary", &from, json!({ "description": answer })).await?;
        } else {
            peer.pc
                .set_remote_description(desc)
                .await
                .map_err(|e| e.to_string())?;
        }

        // Add any candidates that were buffered before the remote description arrived.
        let pending: Vec<_> = peer.pending_candidates.lock().unwrap().drain(..).collect();
        for c in pending {
            let _ = peer.pc.add_ice_candidate(c).await;
        }
    } else if let Some(cand) = value.get("candidate") {
        let cand: RTCIceCandidateInit =
            serde_json::from_value(cand.clone()).map_err(|e| e.to_string())?;
        let peer = get_peer(state, from).await?;
        if peer.pc.remote_description().await.is_none() {
            // Trickle candidate arrived before the remote description.
            peer.pending_candidates.lock().unwrap().push(cand);
        } else {
            peer.pc
                .add_ice_candidate(cand)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Route SDP/ICE to the peer layer, everything else to the frontend.
pub async fn route(app: &AppHandle, state: &Arc<NetState>, name: &str, ev: Event) {
    match ev {
        Event::Forward { from, value } => {
            if value.get("description").is_some()
                || value.get("candidate").is_some()
                || value.get("cancel").is_some()
            {
                if let Err(e) = handle_signal(state, from.clone(), value).await {
                    eprintln!("[webrtc] handle_signal error from {from}: {e}");
                }
            } else {
                let _ = app.emit(
                    "sig-forward",
                    json!({ "name": name, "from": from, "value": value }),
                );
            }
        }
        Event::Notice(msg) => {
            let _ = app.emit("sig-notice", json!({ "name": name, "message": msg }));
        }
        Event::Error(value) => {
            // peer is offline, fail the pending connection
            if value.get("error").and_then(Value::as_str) == Some("offline") {
                if let Some(to) = value.get("to").and_then(Value::as_str) {
                    let _ = abort(state, to.to_string(), "peer is offline").await;
                }
            }
            let _ = app.emit("sig-error", json!({ "name": name, "error": value }));
        }
        Event::Status(status) => {
            let _ = app.emit("sig-status", json!({ "name": name, "status": status }));
        }
    }
}

/// Drop a peer from the map, close its channels, and actually close the
/// PeerConnection (the map must never hold a live PC it doesn't know about).
pub fn remove_peer(state: &Arc<NetState>, target: &str, reason: &str) {
    let peer = state.webrtc.lock().unwrap().peers.remove(target);
    if let Some(peer) = peer {
        emit_conn_state(
            state,
            target,
            ConnState {
                pc: RTCPeerConnectionState::Closed,
                ice: RTCIceConnectionState::Closed,
            },
        );
        // Wake any dial blocked on this peer's open.
        let _ = peer.cancelled.send(Some(reason.to_string()));
        let net = state.clone();
        let target = target.to_string();
        let reason = reason.to_string();
        tauri::async_runtime::spawn(async move {
            channel::close_channels_in_target(&net, &target, &reason).await;
            let _ = peer.pc.close().await;
        });
    }
}

/// Tear down every peer connection.
pub async fn close_all(state: &Arc<NetState>) -> Result<(), String> {
    let peers: Vec<(String, Arc<Peer>)> = state.webrtc.lock().unwrap().peers.drain().collect();
    for (target, peer) in peers {
        emit_conn_state(
            state,
            &target,
            ConnState {
                pc: RTCPeerConnectionState::Closed,
                ice: RTCIceConnectionState::Closed,
            },
        );
        let _ = peer.cancelled.send(Some("connection closed".to_string()));
        channel::close_channels_in_target(state, &target, "connection closed").await;
        let _ = peer.pc.close().await;
    }
    Ok(())
}

/// Tear down a pending peer connection.
pub async fn abort(state: &Arc<NetState>, target: String, reason: &str) -> Result<(), String> {
    let peer = state.webrtc.lock().unwrap().peers.remove(&target);
    let Some(peer) = peer else {
        return Ok(()); // nothing pending
    };
    emit_conn_state(
        state,
        &target,
        ConnState {
            pc: RTCPeerConnectionState::Closed,
            ice: RTCIceConnectionState::Closed,
        },
    );
    let _ = peer.cancelled.send(Some(reason.to_string()));
    let _ = peer.pc.close().await;
    Ok(())
}

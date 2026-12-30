pub mod bridge;
pub mod channel;
pub mod peer;
pub mod signaling;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;
use webrtc::peer_connection::RTCIceServer;

use signaling::{SignalingReceiver, SignalingSender};

use crate::net::state::NetState;

#[derive(Default)]
pub struct WebrtcState {
    /// Target uuid -> peer.
    pub peers: HashMap<String, Arc<peer::Peer>>,
    /// channel_id -> channel.
    pub channels: Mutex<HashMap<u64, Arc<channel::ChannelHandle>>>,
    /// Named signaling connections ("primary", "temp").
    pub signaling: Mutex<HashMap<String, SignalingSender>>,
    /// Routes each signaling connection's events into this module.
    pub routes: Mutex<HashMap<String, tauri::async_runtime::JoinHandle<()>>>,
    /// ICE servers for new peer connections.
    pub ice_servers: Mutex<Vec<RTCIceServer>>,
    next_channel_id: u64,
}

/// Attach a signaling client under `name` and spawn its event router.
/// Returns the previous connection under the same name, if any.
pub fn signal_attach(
    state: Arc<NetState>,
    name: String,
    sender: SignalingSender,
    mut recv: SignalingReceiver,
) -> Option<SignalingSender> {
    let w = state.webrtc.lock().unwrap();
    if let Some(h) = w.routes.lock().unwrap().remove(&name) {
        h.abort();
    }
    let prev = w.signaling.lock().unwrap().insert(name.clone(), sender);
    let app = state.app.clone();
    let net = state.clone();
    let name_task = name.clone();
    let handle = tauri::async_runtime::spawn(async move {
        while let Some(ev) = recv.recv().await {
            peer::route(&app, &net, &name_task, ev).await;
        }
    });
    w.routes.lock().unwrap().insert(name, handle);
    prev
}

/// Remove the connection under `name` and stop its router.
pub fn signal_detach(state: &Arc<NetState>, name: &str) -> Option<SignalingSender> {
    let w = state.webrtc.lock().unwrap();
    w.routes.lock().unwrap().remove(name);
    let prev = w.signaling.lock().unwrap().remove(name);
    prev
}

pub async fn signal_send(
    state: &Arc<NetState>,
    name: &str,
    to: &str,
    payload: Value,
) -> Result<(), String> {
    let sender = get_signaling(state, name)?;
    sender.send(to, payload).await.map_err(|e| e.to_string())
}

pub async fn signal_query(state: &Arc<NetState>, name: &str, id: &str) -> Result<bool, String> {
    let sender = get_signaling(state, name)?;
    sender.query(id).await.map_err(|e| e.to_string())
}

fn get_signaling(state: &Arc<NetState>, name: &str) -> Result<SignalingSender, String> {
    state
        .webrtc
        .lock()
        .unwrap()
        .signaling
        .lock()
        .unwrap()
        .get(name)
        .cloned()
        .ok_or("connection not found".into())
}

/// An invalid ICE server reported to frontend.
#[derive(Serialize)]
pub struct IceReject {
    pub entry: String,
    pub reason: &'static str,
}

/// Set the ICE servers used for new peer connections.
pub fn set_ice_servers(state: &Arc<NetState>, urls: Vec<String>) -> Vec<IceReject> {
    let mut servers = Vec::new();
    let mut rejects = Vec::new();
    for entry in urls {
        match parse_ice_server(&entry) {
            Ok(server) => servers.push(server),
            Err(reason) => rejects.push(IceReject { entry, reason }),
        }
    }
    *state.webrtc.lock().unwrap().ice_servers.lock().unwrap() = servers;
    rejects
}

fn parse_ice_server(raw: &str) -> Result<RTCIceServer, &'static str> {
    let Some((scheme, rest)) = raw.split_once(':') else {
        return Err("Invalid ICE url.");
    };

    let server = match scheme {
        // stun:host:port
        "stun" => RTCIceServer {
            urls: vec![format!("stun:{}", rest.split('?').next().unwrap())],
            ..Default::default()
        },
        // turn:user:pass@host:port
        "turn" => {
            let (userinfo, authority) = rest
                .rsplit_once('@')
                .filter(|(u, _)| u.contains(':'))
                .ok_or("turn needs user:pass@host")?;
            let (username, credential) = userinfo.split_once(':').unwrap();
            RTCIceServer {
                urls: vec![format!("{scheme}:{authority}")],
                username: username.to_owned(),
                credential: credential.to_owned(),
            }
        }
        _ => return Err("Only `stun:` and `turn:` supported."),
    };

    if server.urls().is_err() {
        return Err("Invalid ICE url.");
    }
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> Option<(String, String, String)> {
        parse_ice_server(raw)
            .ok()
            .map(|s| (s.urls.join(","), s.username, s.credential))
    }

    #[test]
    fn accepts_stun() {
        assert_eq!(
            parsed("stun:example.com:3478"),
            Some(("stun:example.com:3478".into(), String::new(), String::new()))
        );
        assert_eq!(parsed("stun:example.com").unwrap().0, "stun:example.com");
        assert_eq!(
            parsed("stun:[2001:db8::1]:3478").unwrap().0,
            "stun:[2001:db8::1]:3478"
        );
        assert_eq!(
            parsed("stun:example.com?transport=udp").unwrap().0,
            "stun:example.com"
        );
    }

    #[test]
    fn accepts_turn() {
        assert_eq!(
            parsed("turn:user:pass@example.com:3478"),
            Some(("turn:example.com:3478".into(), "user".into(), "pass".into()))
        );
        assert_eq!(
            parsed("turn:user:a:b@relay.example.com"),
            Some(("turn:relay.example.com".into(), "user".into(), "a:b".into()))
        );
    }

    #[test]
    fn rejects_invalid_servers() {
        let cases = vec![
            ("", "Invalid ICE url."),
            ("example.com:3478", "Only `stun:` and `turn:` supported."),
            (
                "turns:relay.example.com",
                "Only `stun:` and `turn:` supported.",
            ),
            ("stun:", "Invalid ICE url."),
            ("stun:host:3478:extra", "Invalid ICE url."),
            ("stun:2001:db8::1:3478", "Invalid ICE url."),
            ("turn:user@host", "turn needs user:pass@host"),
            ("turn::@host", "Invalid ICE url."),
        ];
        for (raw, reason) in cases {
            let rejects = parse_ice_server(raw).err();
            assert_eq!(rejects.as_deref(), Some(reason), "{raw:?}");
        }
    }
}

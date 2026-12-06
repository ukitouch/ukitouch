#[cfg(not(target_os = "android"))]
mod adb;
pub mod probe;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::json;
use tauri::{AppHandle, Emitter, State};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[cfg(not(target_os = "android"))]
use self::adb::{
    dial_forward, ensure_reverse, list_adb_devices, release_idle_adb, usb_poll_loop, Adb,
};

use crate::net::state::NetState;

const REVERSE_PORT: u16 = 21700;
const FORWARD_PORT: u16 = 21701;

/// Kind byte of a binary message.
const KIND_BINARY: u8 = 0;
/// Kind byte of a text message.
const KIND_TEXT: u8 = 1;
/// Kind byte of an RTT probe, see [`probe`].
const KIND_RTT: u8 = 2;

/// One `[len][kind][payload]` wire frame.
fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = (payload.len() as u32).to_le_bytes().to_vec();
    v.push(kind);
    v.extend_from_slice(payload);
    v
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const ACCEPT_RETRY_DELAY: Duration = Duration::from_secs(2);

pub struct UsbState {
    /// serial -> adb connection
    #[cfg(not(target_os = "android"))]
    pub devices: HashMap<String, Adb>,
    /// channel_id -> channel
    channels: HashMap<u64, Arc<UsbChannel>>,
    next_channel_id: u64,
    pub listener_handle: Option<JoinHandle<()>>,
    /// handle to check for new devices
    #[cfg(not(target_os = "android"))]
    pub poll_handle: Option<JoinHandle<()>>,
}

impl Default for UsbState {
    fn default() -> Self {
        Self {
            #[cfg(not(target_os = "android"))]
            devices: HashMap::new(),
            channels: HashMap::new(),
            next_channel_id: 0,
            listener_handle: None,
            #[cfg(not(target_os = "android"))]
            poll_handle: None,
        }
    }
}

/// One established channel.
struct UsbChannel {
    write: tokio::sync::Mutex<OwnedWriteHalf>,
    /// Host port of this channel's forward tunnel, removed on close.
    forward_port: Option<u16>,
    /// An RTT probe.
    probe: std::sync::Mutex<probe::State>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub serial: String,
    pub description: String,
}

#[tauri::command]
pub fn usb_list_devices() -> Result<Vec<DeviceInfo>, String> {
    #[cfg(target_os = "android")]
    {
        // nothing to enumerate on the phone, it dials the desktop directly
        return Ok(Vec::new());
    }
    #[cfg(not(target_os = "android"))]
    list_adb_devices()
        .map(|devices| {
            devices
                .into_iter()
                .map(|d| DeviceInfo {
                    serial: d.serial,
                    description: d.description,
                })
                .collect()
        })
        .map_err(|e| e.to_string())
}

/// Open a channel, returns the channel id for usb_send and usb_close_channel.
///
/// serial is not required for Android.
#[tauri::command]
pub async fn usb_open_channel(
    state: State<'_, Arc<NetState>>,
    serial: Option<String>,
    label: String,
) -> Result<u64, String> {
    let ns: Arc<NetState> = state.inner().clone();

    #[cfg(not(target_os = "android"))]
    let (mut stream, forward_port) = {
        let serial = serial.ok_or_else(|| "serial is required".to_string())?;
        match dial_forward(&ns, &serial).await {
            Ok(tunnel) => tunnel,
            Err(e) => {
                release_idle(&ns);
                return Err(e);
            }
        }
    };
    #[cfg(target_os = "android")]
    let (mut stream, forward_port) = {
        let _ = serial;
        dial_reverse(&ns, &label).await?
    };

    // send the label, wait for the peer's ack
    if let Err(e) = handshake(&mut stream, &label).await {
        if let Some(port) = forward_port {
            remove_forward(&ns, port);
        }
        release_idle(&ns);
        return Err(e);
    }

    let (read, write) = stream.into_split();

    let channel_id = {
        let mut usb = ns.usb.lock().map_err(|e| e.to_string())?;
        let id = usb.next_channel_id;
        usb.next_channel_id += 1;
        id
    };
    let ch = Arc::new(UsbChannel {
        write: tokio::sync::Mutex::new(write),
        forward_port,
        probe: std::sync::Mutex::new(probe::State::default()),
    });
    ns.usb
        .lock()
        .map_err(|e| e.to_string())?
        .channels
        .insert(channel_id, ch);

    let app = ns.app.clone();
    tokio::spawn(read_loop(
        app,
        ns.clone(),
        channel_id,
        read,
        forward_port,
        "peer closed",
    ));
    tokio::spawn(probe::run(ns.clone(), channel_id));

    Ok(channel_id)
}

#[tauri::command]
pub async fn usb_close_channel(
    state: State<'_, Arc<NetState>>,
    channel_id: u64,
) -> Result<(), String> {
    let ns: Arc<NetState> = state.inner().clone();
    close_channel_inner(&ns, channel_id).await
}

async fn close_channel_inner(ns: &Arc<NetState>, channel_id: u64) -> Result<(), String> {
    let ch = {
        let mut usb = ns.usb.lock().map_err(|e| e.to_string())?;
        usb.channels
            .remove(&channel_id)
            .ok_or("channel not found".to_string())?
    };
    if let Some(port) = ch.forward_port {
        remove_forward(ns, port);
    }
    let _ = ch.write.lock().await.shutdown().await;
    let _ = ns.app.emit(
        "usb-channel-close",
        json!({ "channel_id": channel_id, "reason": "user closed" }),
    );
    release_idle(ns);
    Ok(())
}

/// Whether the usb listener is currently running.
#[tauri::command]
pub fn usb_listen_state(state: State<'_, Arc<NetState>>) -> Result<bool, String> {
    let ns: Arc<NetState> = state.inner().clone();
    let usb = ns.usb.lock().map_err(|e| e.to_string())?;
    Ok(usb.listener_handle.is_some())
}

#[tauri::command]
pub async fn usb_listen_start(
    app: AppHandle,
    state: State<'_, Arc<NetState>>,
) -> Result<(), String> {
    let ns: Arc<NetState> = state.inner().clone();

    {
        let usb = ns.usb.lock().map_err(|e| e.to_string())?;
        if usb.listener_handle.is_some() {
            return Ok(());
        }
    }

    #[cfg(not(target_os = "android"))]
    let bind_addr = format!("127.0.0.1:{}", REVERSE_PORT);

    #[cfg(target_os = "android")]
    let bind_addr = format!("127.0.0.1:{}", FORWARD_PORT);

    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| e.to_string())?;

    // Desktop's listen is a loop that check for new devices' plug in, and open a reverse tunnel for them.
    #[cfg(not(target_os = "android"))]
    if let Err(e) = ensure_reverse(&ns) {
        drop(listener);
        release_idle(&ns);
        return Err(e);
    }

    let handle = tokio::spawn(usb_listen_loop(app, ns.clone(), listener));

    #[cfg(not(target_os = "android"))]
    let poll = tokio::spawn(usb_poll_loop(ns.clone()));

    {
        let mut usb = ns.usb.lock().map_err(|e| e.to_string())?;
        usb.listener_handle = Some(handle);
        #[cfg(not(target_os = "android"))]
        {
            usb.poll_handle = Some(poll);
        }
    }

    Ok(())
}

#[tauri::command]
pub fn usb_listen_stop(state: State<'_, Arc<NetState>>) -> Result<(), String> {
    let ns: Arc<NetState> = state.inner().clone();
    usb_listen_stop_inner(&ns)
}

fn usb_listen_stop_inner(ns: &Arc<NetState>) -> Result<(), String> {
    {
        let mut usb = ns.usb.lock().map_err(|e| e.to_string())?;

        if usb.listener_handle.is_none() {
            return Err("Not listening".to_string());
        }

        if let Some(handle) = usb.listener_handle.take() {
            handle.abort();
        }

        #[cfg(not(target_os = "android"))]
        if let Some(poll) = usb.poll_handle.take() {
            poll.abort();
        }

        #[cfg(not(target_os = "android"))]
        for dev in usb.devices.values() {
            let _ = dev.reverse_remove(&format!("tcp:{}", REVERSE_PORT));
        }
    }
    release_idle(ns);

    Ok(())
}

/// Send data on a channel.
#[tauri::command]
pub async fn usb_send(
    state: State<'_, Arc<NetState>>,
    channel_id: u64,
    data: Vec<u8>,
    text: bool,
) -> Result<(), String> {
    let ns: Arc<NetState> = state.inner().clone();
    send(&ns, channel_id, data, text).await
}

/// Write `data` to a channel's stream as one framed message.
pub async fn send(
    ns: &Arc<NetState>,
    channel_id: u64,
    data: Vec<u8>,
    text: bool,
) -> Result<(), String> {
    let ch = {
        let usb = ns.usb.lock().map_err(|e| e.to_string())?;
        usb.channels
            .get(&channel_id)
            .cloned()
            .ok_or("channel not found".to_string())?
    };
    let mut write = ch.write.lock().await;
    write
        .write_all(&frame(if text { KIND_TEXT } else { KIND_BINARY }, &data))
        .await
        .map_err(|e| e.to_string())
}

/// Drop the adb connections when all channels are useless.
fn release_idle(ns: &Arc<NetState>) {
    #[cfg(target_os = "android")]
    let _ = ns;
    #[cfg(not(target_os = "android"))]
    release_idle_adb(ns);
}

/// Remove the forward tunnel of `port`.
fn remove_forward(ns: &Arc<NetState>, port: u16) {
    #[cfg(target_os = "android")]
    let _ = (ns, port);
    #[cfg(not(target_os = "android"))]
    for dev in ns.usb.lock().unwrap().devices.values() {
        let _ = dev.forward_remove(&format!("tcp:{}", port));
    }
}

/// Dial the reverse address.
#[cfg(target_os = "android")]
async fn dial_reverse(
    _ns: &Arc<NetState>,
    _label: &str,
) -> Result<(TcpStream, Option<u16>), String> {
    let stream = TcpStream::connect(format!("127.0.0.1:{}", REVERSE_PORT))
        .await
        .map_err(|_| "the other peer is not accepting USB connections".to_string())?;
    Ok((stream, None))
}

async fn usb_listen_loop(app: AppHandle, ns: Arc<NetState>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                eprintln!("[usb] Received connection: {}", addr);

                let app = app.clone();
                tokio::spawn(handle_accept(app, ns.clone(), stream));
            }
            Err(e) => {
                eprintln!("[usb] accept failed: {e}");
                sleep(ACCEPT_RETRY_DELAY).await;
            }
        }
    }
}

/// Handshake, register as a channel, and read until the connection ends.
async fn handle_accept(app: AppHandle, ns: Arc<NetState>, mut stream: TcpStream) {
    let label = match timeout(HANDSHAKE_TIMEOUT, read_label(&mut stream)).await {
        Ok(Ok(label)) => label,
        _ => return,
    };
    if stream.write_all(b"\n").await.is_err() {
        return;
    }
    let (read, write) = stream.into_split();

    let channel_id = {
        let mut usb = ns.usb.lock().unwrap();
        let id = usb.next_channel_id;
        usb.next_channel_id += 1;
        id
    };
    let ch = Arc::new(UsbChannel {
        write: tokio::sync::Mutex::new(write),
        forward_port: None,
        probe: std::sync::Mutex::new(probe::State::default()),
    });
    ns.usb.lock().unwrap().channels.insert(channel_id, ch);

    let _ = app.emit(
        "usb-channel-open",
        json!({ "channel_id": channel_id, "label": label }),
    );
    tokio::spawn(probe::run(ns.clone(), channel_id));
    read_loop(app, ns, channel_id, read, None, "peer closed").await;
}

/// Send `{label}\n`, wait for the peer's `\n` ack.
async fn handshake(stream: &mut TcpStream, label: &str) -> Result<(), String> {
    let ack = timeout(HANDSHAKE_TIMEOUT, async {
        stream.write_all(format!("{label}\n").as_bytes()).await?;
        let mut buf = [0u8; 1];
        stream.read_exact(&mut buf).await?;
        Ok::<_, std::io::Error>(buf[0])
    })
    .await;
    match ack {
        Ok(Ok(b'\n')) => Ok(()),
        _ => Err("the other peer is not accepting USB connections".into()),
    }
}

/// Read the dialer's `{label}\n` line.
async fn read_label(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte).await {
            Ok(0) | Err(_) => return Err("label read failed".into()),
            Ok(_) => {
                if byte[0] == b'\n' {
                    return Ok(String::from_utf8_lossy(&buf).into_owned());
                }
                buf.push(byte[0]);
            }
        }
    }
}

/// Read one `[len][kind][payload]` frame.
///
/// Returns `None` when the peer closed cleanly or the framing broke.
async fn read_frame<R: AsyncRead + Unpin>(read: &mut R) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    match read.read_exact(&mut head).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return None,
        Err(e) => {
            eprintln!("[usb] frame header error: {e}");
            return None;
        }
    }

    let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; len];
    if let Err(e) = read.read_exact(&mut payload).await {
        eprintln!("[usb] frame payload error: {e}");
        return None;
    }

    Some((head[4], payload))
}

/// Loop that emit `usb-channel-data` per message, emit `usb-channel-close` on EOF.
///
/// `reason` is reported when the stream ends.
async fn read_loop(
    app: AppHandle,
    ns: Arc<NetState>,
    channel_id: u64,
    mut read: OwnedReadHalf,
    forward_port: Option<u16>,
    reason: &str,
) {
    while let Some((kind, payload)) = read_frame(&mut read).await {
        if kind == KIND_RTT {
            probe::handle(&ns, channel_id, &payload).await;
            continue;
        }
        let _ = app.emit(
            "usb-channel-data",
            json!({ "channel_id": channel_id, "data": B64.encode(&payload), "text": kind == KIND_TEXT }),
        );
    }

    if let Some(port) = forward_port {
        remove_forward(&ns, port);
    }

    let closed = ns
        .usb
        .lock()
        .unwrap()
        .channels
        .remove(&channel_id)
        .is_some();
    if closed {
        let _ = app.emit(
            "usb-channel-close",
            json!({ "channel_id": channel_id, "reason": reason }),
        );
    }

    release_idle(&ns);
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use crate::net::state::NetState;
    use crate::net::usb::adb::Adb;

    /// A state with one test device in `devices`.
    fn setup() -> Arc<NetState> {
        let ns: Arc<NetState> = Arc::new(NetState::new(crate::net::test_util::app().clone()));
        ns.usb
            .lock()
            .unwrap()
            .devices
            .insert("TEST-DEV".into(), Adb::Fake);
        ns
    }

    /// Whether the state still holds the device.
    fn adb_held(ns: &Arc<NetState>) -> bool {
        !ns.usb.lock().unwrap().devices.is_empty()
    }

    /// Register a channel over an in-process TCP pair.
    async fn channel(ns: &Arc<NetState>) -> (u64, tokio::net::tcp::OwnedReadHalf, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer, ours) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept(),);
        let peer = peer.unwrap();
        let (read, write) = ours.unwrap().0.into_split();

        let id = {
            let mut usb = ns.usb.lock().unwrap();
            let id = usb.next_channel_id;
            usb.next_channel_id += 1;
            id
        };
        ns.usb.lock().unwrap().channels.insert(
            id,
            Arc::new(UsbChannel {
                write: tokio::sync::Mutex::new(write),
                forward_port: None,
                probe: std::sync::Mutex::new(probe::State::default()),
            }),
        );
        (id, read, peer)
    }

    /// Mark the listener as up.
    fn fake_listener(ns: &Arc<NetState>) {
        ns.usb.lock().unwrap().listener_handle = Some(tokio::spawn(std::future::pending::<()>()));
    }

    /// A stale adb connection must not be in the map.
    #[tokio::test]
    async fn adb_does_not_stale() {
        /*
         * peer disconnects: the channel ends, the listener should holds adb
         *
         * TODO: this does cause https://github.com/ukitouch/ukitouch/issues/12,
         * but currently we don't have any idea of what we actually can do but
         * guard this. Check out the issue for more details.
         */
        {
            let ns = setup();
            fake_listener(&ns);
            let (id, read, peer) = channel(&ns).await;

            let loop_task = tokio::spawn(read_loop(
                crate::net::test_util::app().clone(),
                ns.clone(),
                id,
                read,
                None,
                "peer closed",
            ));
            drop(peer);
            loop_task.await.unwrap();

            assert!(ns.usb.lock().unwrap().channels.is_empty());
            assert!(adb_held(&ns), "adb must stay while the listener is up");
        }

        // listener stops with a live channel: adb must wait for it
        {
            let ns = setup();
            fake_listener(&ns);
            let (id, _read, peer) = channel(&ns).await;

            usb_listen_stop_inner(&ns).unwrap();
            assert_eq!(
                ns.usb.lock().unwrap().channels.len(),
                1,
                "channel must survive"
            );
            assert!(adb_held(&ns), "adb must stay while a channel is alive");

            // the channel goes: should be dropped
            close_channel_inner(&ns, id).await.unwrap();
            assert!(!adb_held(&ns), "adb must go once the channel is gone");
            drop(peer);
        }

        // channel closes with no listener: adb should go immediately
        {
            let ns = setup();
            let (id, _read, peer) = channel(&ns).await;

            close_channel_inner(&ns, id).await.unwrap();
            assert!(!adb_held(&ns), "adb must go once the channel is gone");
            drop(peer);
        }
    }
}

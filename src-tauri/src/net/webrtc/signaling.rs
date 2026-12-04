//! Signaling client speaking the `p2psig` server protocol.
//!
//! Wire protocol:
//! - client -> server `{"register": "<id>", "force": bool}`    register an id
//! - client -> server `{"query": "<id>"}`                      server replies `{"id":"..","registered":bool}`
//! - client -> server `{"from": "<a>", "to": "<b>", ...}`      server forwards the same text to `b`

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

/// Events pushed up from the signaling socket.
#[derive(Debug)]
pub enum Event {
    /// The server forwarded a message to us from another peer.
    Forward {
        from: String,
        value: Value,
    },
    /// Bare-string server notice / error.
    Notice(String),
    Error(Value),
    /// Connection lifecycle change.
    Status(Status),
}

/// Connection lifecycle, pushed up as [`Event::Status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Status {
    /// A connection attempt is active, or about to be.
    Connecting,
    /// Socket is up and the id has been registered.
    Connected,
    /// Socket is gone, a retry follows unless `disconnect` was called.
    Disconnected,
}

/// First reconnection delay.
const RETRY_MIN: Duration = Duration::from_secs(5);
/// Longest reconnection delay.
const RETRY_MAX: Duration = Duration::from_secs(15);

/// Retry delay before attempt.
///
/// We might not need a complicated logic to handle a reconnect
/// like max attempts then get user to trigger it manually. A bounded
/// increasing delay is enough
fn retry_delay(attempt: u32) -> Duration {
    RETRY_MIN.saturating_mul(attempt).min(RETRY_MAX)
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WriteHalf = futures_util::stream::SplitSink<Ws, Message>;

/// `Send` half of a signaling connection.
#[derive(Clone)]
pub struct SignalingSender {
    /// Own registration id on the server.
    id: String,
    /// Current write sink, `None` while the connection is down.
    write: Arc<Mutex<Option<WriteHalf>>>,
    /// In-flight `query` calls keyed by the queried id.
    pending_queries: Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    /// Set by `disconnect` to stop the reconnect loop.
    closed: Arc<AtomicBool>,
}

/// `Receive` half of a signaling connection.
pub struct SignalingReceiver {
    rx: mpsc::Receiver<Event>,
}

impl SignalingSender {
    /// Send `payload` to peer `to`.
    pub async fn send(&self, to: &str, payload: Value) -> Result<(), Error> {
        let mut map = serde_json::Map::new();
        map.insert("from".into(), Value::String(self.id.clone()));
        map.insert("to".into(), Value::String(to.to_string()));
        if let Value::Object(rest) = payload {
            map.extend(rest);
        }

        let text = serde_json::Value::Object(map).to_string();
        let mut guard = self.write.lock().await;
        let w = guard.as_mut().ok_or(Error::Other("not connected".into()))?;
        w.send(Message::Text(text.into()))
            .await
            .map_err(Error::Send)
    }

    /// Close the connection and stop reconnecting.
    pub async fn disconnect(&self) -> Result<(), Error> {
        self.closed.store(true, Ordering::SeqCst);
        let mut guard = self.write.lock().await;
        if let Some(w) = guard.as_mut() {
            let _ = w.send(Message::Close(None)).await;
        }
        Ok(())
    }

    /// Ask the server whether `id` is currently registered. Timeouts if the
    /// server never replies.
    pub async fn query(&self, id: &str) -> Result<bool, Error> {
        let (tx, rx) = oneshot::channel();
        self.pending_queries
            .lock()
            .unwrap()
            .insert(id.to_string(), tx);
        {
            let mut guard = self.write.lock().await;
            let w = guard.as_mut().ok_or(Error::Other("not connected".into()))?;
            w.send(Message::Text(
                serde_json::json!({ "query": id }).to_string().into(),
            ))
            .await
            .map_err(Error::Send)?;
        }
        tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .map_err(|_| Error::Other("query timed out".into()))?
            .map_err(|_| Error::Other("query timed out".into()))
    }
}

impl SignalingReceiver {
    /// Next event from the server.
    pub async fn recv(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
}

async fn handle_text(
    text: String,
    tx: &mpsc::Sender<Event>,
    pending_queries: &std::sync::Mutex<HashMap<String, oneshot::Sender<bool>>>,
    write: &Mutex<Option<WriteHalf>>,
) {
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        // bare-string errors/notices
        let _ = tx.send(Event::Notice(text)).await;
        return;
    };

    // query reply: {"id": ..., "registered": bool}
    if let (Some(id), Some(registered)) = (
        v.get("id").and_then(Value::as_str),
        v.get("registered").and_then(Value::as_bool),
    ) {
        if let Some(tx) = pending_queries.lock().unwrap().remove(id) {
            let _ = tx.send(registered);
        }
        return;
    }

    // heartbeat
    if v.get("ping").is_some() {
        if let Some(w) = write.lock().await.as_mut() {
            let _ = w
                .send(Message::Text(
                    serde_json::json!({ "pong": true }).to_string().into(),
                ))
                .await;
        }
        return;
    }

    if v.get("error").is_some() {
        let _ = tx.send(Event::Error(v)).await;
        return;
    }

    // forwarded message carries from/to
    if let Some(from) = v.get("from").and_then(Value::as_str) {
        let ev = Event::Forward {
            from: from.to_string(),
            value: v,
        };
        let _ = tx.send(ev).await;
        return;
    }

    // unknown JSON: treat as notice
    let _ = tx.send(Event::Notice(text)).await;
}

/// Start connecting and registering `id` on the server.
///
/// Returns immediately, the socket lives in a supervisor task that keeps
/// retrying until [`SignalingSender::disconnect`] is called.
pub fn connect(url: &str, id: String, force: bool) -> (SignalingSender, SignalingReceiver) {
    let url = url.to_string();
    let (tx, rx) = mpsc::channel(64);
    let write: Arc<Mutex<Option<WriteHalf>>> = Arc::new(Mutex::new(None));
    let pending_queries: Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<bool>>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let closed = Arc::new(AtomicBool::new(false));

    let pq = pending_queries.clone();
    let write_mgr = write.clone();
    let closed_mgr = closed.clone();
    let tx_mgr = tx.clone();
    let id_mgr = id.clone();
    tokio::spawn(async move {
        // One attempt per iteration: connect, register, drain, then retry.
        let mut attempt: u32 = 0;
        loop {
            if closed_mgr.load(Ordering::SeqCst) {
                break;
            }
            let _ = tx_mgr.send(Event::Status(Status::Connecting)).await;

            // connect
            let (mut write, mut read) = match connect_async(&url).await {
                Ok((ws, _)) => ws.split(),
                Err(e) => {
                    attempt += 1;
                    let delay = retry_delay(attempt);
                    eprintln!("[sig] connect failed: {e}, retry in {delay:?}");
                    tokio::time::sleep(delay).await;
                    continue;
                }
            };

            // register
            if write
                .send(Message::Text(
                    serde_json::json!({ "register": id_mgr, "force": force })
                        .to_string()
                        .into(),
                ))
                .await
                .is_err()
            {
                attempt += 1;
                let delay = retry_delay(attempt);
                eprintln!("[sig] register failed; retry in {delay:?}");
                tokio::time::sleep(delay).await;
                continue;
            }

            // drain
            *write_mgr.lock().await = Some(write);
            let _ = tx_mgr.send(Event::Status(Status::Connected)).await;
            while let Some(msg) = read.next().await {
                if closed_mgr.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(Message::Text(t)) = msg {
                    handle_text(t.to_string(), &tx_mgr, &pq, &write_mgr).await;
                }
            }

            // retry (or stop)
            *write_mgr.lock().await = None;
            let _ = tx_mgr.send(Event::Status(Status::Disconnected)).await;
            if closed_mgr.load(Ordering::SeqCst) {
                break;
            }

            attempt = 1;
            eprintln!("[sig] dropped; retry in {RETRY_MIN:?}");
            tokio::time::sleep(RETRY_MIN).await;
        }
    });

    let sender = SignalingSender {
        id,
        write,
        pending_queries,
        closed,
    };
    let receiver = SignalingReceiver { rx };
    (sender, receiver)
}

#[derive(Debug)]
pub enum Error {
    Send(tokio_tungstenite::tungstenite::Error),
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Send(e) => write!(f, "send: {e}"),
            Error::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for Error {}

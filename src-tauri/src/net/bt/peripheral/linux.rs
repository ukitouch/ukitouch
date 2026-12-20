//! Linux peripheral role over bluer.

use bluer::{
    adv::Advertisement,
    agent::Agent,
    gatt::local::{
        characteristic_control, service_control, Application, Characteristic,
        CharacteristicControlEvent, CharacteristicNotify, CharacteristicNotifyMethod,
        CharacteristicWrite, CharacteristicWriteMethod, Service,
    },
    Session,
};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::UART_SERVICE;
use crate::net::bt::peripheral::push_inbound;

const UART_TX: &str = "6E400002-B5A3-F393-E0A9-E50E24DCCA9E";
const UART_RX: &str = "6E400003-B5A3-F393-E0A9-E50E24DCCA9E";

/// The live bluer role. Dropping the handles stops
/// advertising, unregisters the GATT application and the agent.
pub(super) struct LinuxPeripheral {
    _agent: AgentHandle,
    _adv: AdvertisementHandle,
    _app: ApplicationHandle,
    /// Frames to notify out on the TX characteristic.
    pub(super) notify_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    /// Cancellation for the reader/writer tasks.
    pub(super) cancel: CancellationToken,
}

use bluer::adv::AdvertisementHandle;
use bluer::agent::AgentHandle;
use bluer::gatt::local::ApplicationHandle;

/// The running Linux peripheral, for the notify path outside of the state.
pub(super) static LINUX: std::sync::Mutex<Option<LinuxPeripheral>> = std::sync::Mutex::new(None);

/// Start advertising if not already, storing the running role.
pub(super) async fn start() -> Result<(), String> {
    if is_running() {
        return Ok(());
    }
    let p = serve().await?;
    if let Ok(mut g) = LINUX.lock() {
        *g = Some(p);
    }
    Ok(())
}

/// Stop the running role if any.
pub(super) fn stop() {
    if let Ok(mut g) = LINUX.lock() {
        if let Some(p) = g.take() {
            p.cancel.cancel();
        }
    }
}

/// Whether the role is running.
fn is_running() -> bool {
    LINUX.lock().map(|g| g.is_some()).unwrap_or(false)
}

/// Notify one frame on the TX characteristic.
pub(super) fn notify(frame: &[u8]) -> Result<(), String> {
    let tx = LINUX
        .lock()
        .map_err(|_| "not advertising".to_string())?
        .as_ref()
        .ok_or("not advertising".to_string())?
        .notify_tx
        .clone();
    tx.send(frame.to_vec())
        .map_err(|_| "notify task is gone".to_string())
}

/// The channel id of the current inbound owner, if any.
fn inbound_channel_id(bt: &super::super::BtState) -> Option<u64> {
    let owner = bt.inbound_owner.as_ref()?;
    bt.channels
        .iter()
        .find(|(_, c)| &c.ext_id == owner)
        .map(|(id, _)| *id)
}

/// Close the current inbound channel when the platform notices the
/// central disconnected.
async fn close_inbound_local() {
    let Some(ns) = crate::net::bt::net_state() else {
        return;
    };
    let channel_id = {
        let Ok(mut bt) = ns.bt.lock() else { return };
        let id = inbound_channel_id(&bt);
        bt.inbound_owner = None;
        bt.inbound_buf.clear();
        id
    };
    let Some(channel_id) = channel_id else { return };
    super::super::close_channel(&ns, channel_id, "peer disconnected").await;
}

/// Advertise the UART service and serve the GATT application.
async fn serve() -> Result<LinuxPeripheral, String> {
    let err = |e: bluer::Error| match e.kind {
        bluer::ErrorKind::NotReady => "bluetooth is off".to_string(),
        other => other.to_string(),
    };

    let session = Session::new().await.map_err(err)?;
    let adapter = session.default_adapter().await.map_err(err)?;
    if !adapter.is_powered().await.map_err(err)? {
        return Err("bluetooth is off".to_string());
    }
    adapter.set_powered(true).await.map_err(err)?;

    let agent = Agent {
        request_default: true,
        ..Default::default()
    };
    let agent_hnd = session.register_agent(agent).await.map_err(err)?;

    let adv = Advertisement {
        advertisement_type: bluer::adv::Type::Peripheral,
        service_uuids: [Uuid::parse_str(UART_SERVICE).map_err(|e| e.to_string())?]
            .into_iter()
            .collect(),
        discoverable: Some(true),
        local_name: Some("ukitouch".to_string()),
        ..Default::default()
    };
    let adv_hnd = adapter.advertise(adv).await.map_err(err)?;

    let (rx_ctrl, rx_handle) = characteristic_control();
    let (tx_ctrl, tx_handle) = characteristic_control();
    let (_svc_ctrl, svc_handle) = service_control();

    let (notify_tx, notify_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let cancel = CancellationToken::new();

    let app = Application {
        services: vec![Service {
            uuid: Uuid::parse_str(UART_SERVICE).map_err(|e| e.to_string())?,
            primary: true,
            characteristics: vec![
                // The central writes here, feeding the inbound routing.
                Characteristic {
                    uuid: Uuid::parse_str(UART_TX).map_err(|e| e.to_string())?,
                    write: Some(CharacteristicWrite {
                        write: true,
                        write_without_response: true,
                        method: CharacteristicWriteMethod::Io,
                        ..Default::default()
                    }),
                    control_handle: rx_handle,
                    ..Default::default()
                },
                // The page notifies here, the central receives.
                Characteristic {
                    uuid: Uuid::parse_str(UART_RX).map_err(|e| e.to_string())?,
                    notify: Some(CharacteristicNotify {
                        notify: true,
                        method: CharacteristicNotifyMethod::Io,
                        ..Default::default()
                    }),
                    control_handle: tx_handle,
                    ..Default::default()
                },
            ],
            control_handle: svc_handle,
            ..Default::default()
        }],
        ..Default::default()
    };
    let app_hnd = adapter.serve_gatt_application(app).await.map_err(err)?;

    // Writes from the central, each into the inbound routing.
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut rx_ctrl = rx_ctrl;
            let mut reader: Option<bluer::gatt::CharacteristicReader> = None;
            loop {
                tokio::select! {
                    evt = rx_ctrl.next() => {
                        if let Some(CharacteristicControlEvent::Write(req)) = evt {
                            match req.accept() {
                                Ok(r) => reader = Some(r),
                                Err(e) => eprintln!("[bt] accept write: {e}"),
                            }
                        }
                    }
                    bytes = async {
                        match reader.as_mut() {
                            Some(r) => r.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match bytes {
                            Ok(bytes) if !bytes.is_empty() => push_inbound(bytes),
                        // write session over, the next Write request brings a new reader
                            _ => reader = None,
                        }
                    }
                    _ = cancel.cancelled() => break,
                }
            }
        });
    }

    // Frames out to the central, chunked to the notify MTU.
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut tx_ctrl = tx_ctrl;
            let mut notify_rx = notify_rx;
            let mut writer: Option<bluer::gatt::CharacteristicWriter> = None;
            // the negotiated MTU, set when the notify session opens
            let mut mtu = 23;
            loop {
                tokio::select! {
                    evt = tx_ctrl.next() => {
                        if let Some(CharacteristicControlEvent::Notify(w)) = evt {
                            mtu = w.mtu();
                            writer = Some(w);
                        }
                    }
                    frame = notify_rx.recv() => {
                        let Some(frame) = frame else { break };
                        let Some(writer) = writer.as_ref() else { continue };
                        for chunk in frame.chunks(mtu) {
                            if writer.send(chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                    // the central went away, bluez tears the notify session down
                    _ = async {
                        match writer.as_ref() {
                            Some(w) => w.closed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        writer = None;
                        close_inbound_local().await;
                    }
                    _ = cancel.cancelled() => break,
                }
            }
        });
    }

    Ok(LinuxPeripheral {
        _agent: agent_hnd,
        _adv: adv_hnd,
        _app: app_hnd,
        notify_tx,
        cancel,
    })
}

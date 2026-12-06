use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use adb_client::server::ADBServer;
use adb_client::server_device::ADBServerDevice;
use adb_client::usb::ADBUSBDevice;
use adb_client::{ADBDeviceExt, Result as AdbResult};
use rusb::{Context, UsbContext};
use tokio::net::TcpStream;

use super::{FORWARD_PORT, REVERSE_PORT};
use crate::net::state::NetState;

const USB_POLL_INTERVAL: Duration = Duration::from_secs(2);

fn adb_server_running() -> bool {
    !ADBServer::default().should_start_server()
}

/// A connected adb device.
pub(crate) struct AdbDevice {
    vid: u16,
    pid: u16,
    pub(crate) serial: String,
    pub(crate) description: String,
}

/// Enumerate connected adb devices with their serials.
///
/// adb_client only reports vid/pid, the serial is read from the same physical device.
pub(crate) fn list_adb_devices() -> Result<Vec<AdbDevice>, String> {
    let known = adb_client::usb::find_all_connected_adb_devices().map_err(|e| e.to_string())?;
    let context = Context::new().map_err(|e| e.to_string())?;
    let mut devices = vec![];
    for device in context.devices().map_err(|e| e.to_string())?.iter() {
        let Ok(des) = device.device_descriptor() else {
            continue;
        };
        let Some(known) = known
            .iter()
            .find(|d| d.vendor_id == des.vendor_id() && d.product_id == des.product_id())
        else {
            continue;
        };
        let handle = device.open().map_err(|e| e.to_string())?;
        let serial = handle
            .read_serial_number_string_ascii(&des)
            .map_err(|e| e.to_string())?;
        if serial.is_empty() {
            return Err(format!(
                "adb device {:04x}:{:04x} has no serial number",
                des.vendor_id(),
                des.product_id()
            ));
        }
        devices.push(AdbDevice {
            vid: des.vendor_id(),
            pid: des.product_id(),
            serial,
            description: known.device_description.clone(),
        });
    }
    Ok(devices)
}

/// Backend for adb operations.
pub enum Adb {
    /// ADB server
    Server(ADBServerDevice),
    /// USB direct
    Usb(ADBUSBDevice),
    /// Test obly.
    #[cfg(test)]
    Fake,
}

impl Adb {
    fn new(d: &AdbDevice) -> AdbResult<Self> {
        if adb_server_running() {
            Ok(Self::Server(ADBServerDevice::new(d.serial.clone(), None)))
        } else {
            ADBUSBDevice::new(d.vid, d.pid).map(Self::Usb)
        }
    }

    fn reverse(&self, remote: &str, local: &str) -> AdbResult<()> {
        match self {
            Self::Server(d) => d.reverse(remote.to_string(), local.to_string()),
            Self::Usb(d) => d.reverse(remote, local),
            #[cfg(test)]
            Self::Fake => Ok(()),
        }
    }

    pub(crate) fn reverse_remove(&self, remote: &str) -> AdbResult<()> {
        match self {
            Self::Server(d) => d.reverse_remove(remote.to_string()),
            Self::Usb(d) => d.reverse_remove(remote),
            #[cfg(test)]
            Self::Fake => Ok(()),
        }
    }

    fn forward(&self, local: &str, remote: &str) -> AdbResult<String> {
        match self {
            Self::Server(d) => d.forward(local.to_string(), remote.to_string()),
            Self::Usb(d) => d.forward(local, remote),
            #[cfg(test)]
            Self::Fake => Ok("tcp:0".to_string()),
        }
    }

    pub(crate) fn forward_remove(&self, local: &str) -> AdbResult<()> {
        match self {
            Self::Server(d) => d.forward_remove(local.to_string()),
            Self::Usb(d) => d.forward_remove(local),
            #[cfg(test)]
            Self::Fake => Ok(()),
        }
    }
}

/// Ensure the reverse tunnel exists on every pluged-in device.
pub fn ensure_reverse(ns: &Arc<NetState>) -> Result<(), String> {
    let devices = list_adb_devices()?;
    let mut state = ns.usb.lock().map_err(|e| e.to_string())?;
    for d in devices {
        let device = match state.devices.entry(d.serial.clone()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(Adb::new(&d).map_err(|e| e.to_string())?)
            }
        };
        device
            .reverse(
                &format!("tcp:{}", REVERSE_PORT),
                &format!("tcp:{}", REVERSE_PORT),
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Set up the adb tunnels, connect to the forward address.
pub async fn dial_forward(
    ns: &Arc<NetState>,
    serial: &str,
) -> Result<(TcpStream, Option<u16>), String> {
    // Reuse or create the adb connection, then set up this channel's tunnels.
    let ns_block = ns.clone();
    let serial = serial.to_string();
    let forward_port = tokio::task::spawn_blocking(move || {
        let target = list_adb_devices()?
            .into_iter()
            .find(|d| d.serial == serial)
            .ok_or_else(|| format!("no usb device with serial {serial}"))?;
        let mut state = ns_block.usb.lock().map_err(|e| e.to_string())?;
        let device = match state.devices.entry(target.serial.clone()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(Adb::new(&target).map_err(|e| e.to_string())?)
            }
        };

        // forward
        let forward_local = device
            .forward(&format!("tcp:{}", FORWARD_PORT), "tcp:0")
            .map_err(|e| e.to_string())?;

        forward_local
            .strip_prefix("tcp:")
            .unwrap_or("")
            .parse()
            .map_err(|_| format!("bad forward address: {forward_local}"))
    })
    .await
    .map_err(|e| e.to_string())??;

    let stream = TcpStream::connect(format!("127.0.0.1:{}", forward_port))
        .await
        .map_err(|_| "the other peer is not accepting USB connections".to_string())?;
    Ok((stream, Some(forward_port)))
}

/// Keep the device map and reverse tunnels in sync while the listener is up.
pub async fn usb_poll_loop(ns: Arc<NetState>) {
    let mut interval = tokio::time::interval(USB_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let Ok(devices) = list_adb_devices() {
            let mut state = ns.usb.lock().unwrap();
            let serials: HashSet<&str> = devices.iter().map(|d| d.serial.as_str()).collect();
            state.devices.retain(|k, _| serials.contains(k.as_str()));
        }
        if let Err(e) = ensure_reverse(&ns) {
            eprintln!("[usb] device sync failed: {e}");
        }
    }
}

/// Drop the adb connections when nothing not listening and no channel left.
///
/// Dropping releases the USB interface claim and every forward of the device.
pub(crate) fn release_idle_adb(ns: &Arc<NetState>) {
    let idle = {
        let Ok(mut usb) = ns.usb.lock() else {
            return;
        };
        if usb.listener_handle.is_some() || !usb.channels.is_empty() {
            return;
        }
        std::mem::take(&mut usb.devices)
    };
    drop(idle);
}

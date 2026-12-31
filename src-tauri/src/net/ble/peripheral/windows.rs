//! Windows peripheral role over WinRT.

use std::sync::Mutex;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use windows::core::{IInspectable, Result as WinResult, GUID};
use windows::Devices::Bluetooth::BluetoothError;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicProperties, GattLocalCharacteristic, GattLocalCharacteristicParameters,
    GattProtectionLevel, GattServiceProvider, GattServiceProviderAdvertisingParameters,
    GattWriteOption, GattWriteRequestedEventArgs,
};
use windows::Foundation::TypedEventHandler;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Streams::{DataReader, IBuffer};

use super::{push_inbound, UART_RX, UART_SERVICE, UART_TX};

/// The live WinRT role.
struct WindowsPeripheral {
    /// The provider, drop to unregister the service.
    provider: GattServiceProvider,
    _tx: GattLocalCharacteristic,
    _rx: GattLocalCharacteristic,
    /// Frames to notify out on the RX characteristic.
    notify_tx: mpsc::UnboundedSender<Vec<u8>>,
    cancel: CancellationToken,
}

/// The running Windows peripheral, for the notify path outside of the state.
static WINDOWS: Mutex<Option<WindowsPeripheral>> = Mutex::new(None);

/// Start advertising if not already, storing the running role.
pub(super) async fn start() -> Result<(), String> {
    if WINDOWS.lock().map(|g| g.is_some()).unwrap_or(false) {
        return Ok(());
    }
    let p = serve().await?;
    if let Ok(mut g) = WINDOWS.lock() {
        *g = Some(p);
    }
    Ok(())
}

/// Stop the running role if any.
pub(super) fn stop() -> Result<(), String> {
    let p = match WINDOWS.lock() {
        Ok(mut g) => g.take(),
        Err(_) => return Err("bluetooth state poisoned".into()),
    };
    if let Some(p) = p {
        let _ = p.provider.StopAdvertising();
        p.cancel.cancel();
    }
    Ok(())
}

/// Notify one frame on the RX characteristic.
pub(super) fn notify(frame: &[u8]) -> Result<(), String> {
    let tx = WINDOWS
        .lock()
        .map_err(|_| "not advertising".to_string())?
        .as_ref()
        .ok_or("not advertising".to_string())?
        .notify_tx
        .clone();
    tx.send(frame.to_vec())
        .map_err(|_| "notify task is gone".to_string())
}

fn guid(s: &str) -> Result<GUID, String> {
    let u = uuid::Uuid::parse_str(s).map_err(|e| e.to_string())?;
    Ok(GUID::from_u128(u.as_u128()))
}

fn bluetooth_err(e: BluetoothError) -> String {
    match e {
        BluetoothError::RadioNotAvailable
        | BluetoothError::DisabledByUser
        | BluetoothError::DisabledByPolicy => "bluetooth is off".into(),
        BluetoothError::NotSupported => "bluetooth peripheral role is not supported".into(),
        other => format!("bluetooth error {}", other.0),
    }
}

fn check(e: BluetoothError) -> Result<(), String> {
    if e == BluetoothError::Success {
        Ok(())
    } else {
        Err(bluetooth_err(e))
    }
}

fn buffer_bytes(buf: &IBuffer) -> WinResult<Vec<u8>> {
    let len = buf.Length()? as usize;
    let reader = DataReader::FromBuffer(buf)?;
    let mut bytes: Vec<u8> = vec![0u8; len];
    reader.ReadBytes(&mut bytes)?;
    let _ = reader.Close();
    Ok(bytes)
}

/// Advertise the UART service and serve the GATT application.
async fn serve() -> Result<WindowsPeripheral, String> {
    let service_uuid = guid(UART_SERVICE)?;
    let tx_uuid = guid(UART_TX)?;
    let rx_uuid = guid(UART_RX)?;

    let result = GattServiceProvider::CreateAsync(service_uuid)
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())?;
    check(result.Error().map_err(|e| e.to_string())?)?;
    let provider = result.ServiceProvider().map_err(|e| e.to_string())?;
    let service = provider.Service().map_err(|e| e.to_string())?;

    // write characteristic for frames from the central
    let tx_params = GattLocalCharacteristicParameters::new().map_err(|e| e.to_string())?;
    tx_params
        .SetCharacteristicProperties(
            GattCharacteristicProperties::Write
                | GattCharacteristicProperties::WriteWithoutResponse,
        )
        .map_err(|e| e.to_string())?;
    tx_params
        .SetWriteProtectionLevel(GattProtectionLevel::Plain)
        .map_err(|e| e.to_string())?;
    let tx_result = service
        .CreateCharacteristicAsync(tx_uuid, &tx_params)
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())?;
    check(tx_result.Error().map_err(|e| e.to_string())?)?;
    let tx_char = tx_result.Characteristic().map_err(|e| e.to_string())?;

    // notify characteristic for frames sent to the central
    let rx_params = GattLocalCharacteristicParameters::new().map_err(|e| e.to_string())?;
    rx_params
        .SetCharacteristicProperties(GattCharacteristicProperties::Notify)
        .map_err(|e| e.to_string())?;
    rx_params
        .SetReadProtectionLevel(GattProtectionLevel::Plain)
        .map_err(|e| e.to_string())?;
    let rx_result = service
        .CreateCharacteristicAsync(rx_uuid, &rx_params)
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())?;
    check(rx_result.Error().map_err(|e| e.to_string())?)?;
    let rx_char = rx_result.Characteristic().map_err(|e| e.to_string())?;

    // Writes from the central, each into the inbound routing.
    let write_handler =
        TypedEventHandler::<GattLocalCharacteristic, GattWriteRequestedEventArgs>::new(
            |_sender, args| {
                let args = args.ok()?.clone();
                let deferral = args.GetDeferral()?;
                tauri::async_runtime::spawn(async move {
                    if let Ok(op) = args.GetRequestAsync() {
                        if let Ok(request) = op.await {
                            if let Ok(buf) = request.Value() {
                                if let Ok(bytes) = buffer_bytes(&buf) {
                                    push_inbound(bytes);
                                }
                            }
                            if request.Option().ok() == Some(GattWriteOption::WriteWithResponse) {
                                let _ = request.Respond();
                            }
                        }
                    }
                    let _ = deferral.Complete();
                });
                Ok(())
            },
        );
    tx_char
        .WriteRequested(&write_handler)
        .map_err(|e| e.to_string())?;

    // The central went away when its subscription drops.
    let sub_char = rx_char.clone();
    let sub_handler =
        TypedEventHandler::<GattLocalCharacteristic, IInspectable>::new(move |_sender, _| {
            let char = sub_char.clone();
            tauri::async_runtime::spawn(async move {
                let gone = char
                    .SubscribedClients()
                    .ok()
                    .and_then(|c| c.Size().ok())
                    .is_some_and(|n| n == 0);
                if gone {
                    super::close_inbound_local().await;
                }
            });
            Ok(())
        });
    rx_char
        .SubscribedClientsChanged(&sub_handler)
        .map_err(|e| e.to_string())?;

    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cancel = CancellationToken::new();

    // Frames out to the central, chunked to the max notification size.
    {
        let cancel = cancel.clone();
        let rx_char = rx_char.clone();
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    frame = notify_rx.recv() => match frame {
                        Some(frame) => frame,
                        None => break,
                    },
                    _ = cancel.cancelled() => break,
                };
                let mtu = rx_char
                    .SubscribedClients()
                    .ok()
                    .and_then(|c| c.GetAt(0).ok())
                    .and_then(|c| c.MaxNotificationSize().ok())
                    .map(|s| s as usize)
                    .filter(|s| *s > 0)
                    .unwrap_or(20);
                for chunk in frame.chunks(mtu) {
                    let op = match CryptographicBuffer::CreateFromByteArray(chunk) {
                        Ok(buf) => match rx_char.NotifyValueAsync(&buf) {
                            Ok(op) => op,
                            Err(_) => break,
                        },
                        Err(_) => break,
                    };
                    if op.await.is_err() {
                        break;
                    }
                }
            }
        });
    }

    // start advertising
    let params = GattServiceProviderAdvertisingParameters::new().map_err(|e| e.to_string())?;
    params.SetIsConnectable(true).map_err(|e| e.to_string())?;
    params.SetIsDiscoverable(true).map_err(|e| e.to_string())?;
    provider
        .StartAdvertisingWithParameters(&params)
        .map_err(|e| e.to_string())?;

    Ok(WindowsPeripheral {
        provider,
        _tx: tx_char,
        _rx: rx_char,
        notify_tx,
        cancel,
    })
}

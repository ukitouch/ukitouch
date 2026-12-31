package com.syome.ukitouch

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.content.pm.PackageManager
import android.os.Build
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import app.tauri.annotation.Command
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothGattCharacteristic
import android.bluetooth.BluetoothGattDescriptor
import android.bluetooth.BluetoothGattServer
import android.bluetooth.BluetoothGattServerCallback
import android.bluetooth.BluetoothGattService
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import android.bluetooth.le.AdvertiseCallback
import android.bluetooth.le.AdvertiseData
import android.bluetooth.le.AdvertiseSettings
import android.bluetooth.le.BluetoothLeAdvertiser
import android.content.Context
import android.location.LocationManager
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.Logger
import app.tauri.plugin.Invoke
import app.tauri.plugin.Plugin
import java.util.UUID

private val UART_SERVICE = UUID.fromString("6E400001-B5A3-F393-E0A9-E50E24DCCA9E")
private val UART_TX = UUID.fromString("6E400002-B5A3-F393-E0A9-E50E24DCCA9E")
private val UART_RX = UUID.fromString("6E400003-B5A3-F393-E0A9-E50E24DCCA9E")
private val CCCD = UUID.fromString("00002902-0000-1000-8000-00805f9b34fb")

@InvokeArg
class BleStartArgs {
  var serviceUuid: String = UART_SERVICE.toString()
}

@InvokeArg
class BleNotifyArgs {
  var data: String = ""
}

/**
 * BLE peripheral role: advertise the UART service and serve a GATT server.
 */
@TauriPlugin
class BlePeripheralPlugin(private val activity: Activity) : Plugin(activity) {
  private var server: BluetoothGattServer? = null
  private var advertiser: BluetoothLeAdvertiser? = null
  private var advCallback: AdvertiseCallback? = null
  private var negotiatedMtu: Int = 23

  /** Inbound writes and connection events, straight into the Rust ble layer. */
  external fun nativeWrite(value: ByteArray)
  external fun nativeConnectionState(connected: Int)

  /** Whether the system bluetooth is on. */
  @Command
  @SuppressLint("MissingPermission")
  fun isBluetoothOn(invoke: Invoke) {
    val bluetoothManager =
      activity.getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager
    val adapter = bluetoothManager.adapter
    invoke.resolveObject(adapter != null && adapter.state == BluetoothAdapter.STATE_ON)
  }

  @Command
  @SuppressLint("MissingPermission")
  fun start(invoke: Invoke) {
    val tag = Logger.tags("BlePeripheral")
    Logger.info(tag, "start called")
    val serviceUuid = UUID.fromString(invoke.parseArgs(BleStartArgs::class.java).serviceUuid)
    val bluetoothManager =
      activity.getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager
    val adapter = bluetoothManager.adapter

    // system states check
    if (adapter == null || adapter.state != BluetoothAdapter.STATE_ON) {
      Logger.error(tag, "bluetooth is off", null)
      invoke.reject("bluetooth is off")
      return
    }
    if (!hasBlePermissions()) {
      Logger.error(tag, "bluetooth permission denied", null)
      requestBlePermissions()
      invoke.reject("bluetooth permission denied")
      return
    }

    server = bluetoothManager.openGattServer(activity, object : BluetoothGattServerCallback() {
      override fun onCharacteristicWriteRequest(
        device: BluetoothDevice,
        requestId: Int,
        characteristic: BluetoothGattCharacteristic,
        preparedWrite: Boolean,
        responseNeeded: Boolean,
        offset: Int,
        value: ByteArray
      ) {
        if (characteristic.uuid == UART_TX) {
          nativeWrite(value)
        }
        if (responseNeeded) {
          server?.sendResponse(device, requestId, 0, offset, value)
        }
      }

      override fun onDescriptorWriteRequest(
        device: BluetoothDevice,
        requestId: Int,
        descriptor: BluetoothGattDescriptor,
        preparedWrite: Boolean,
        responseNeeded: Boolean,
        offset: Int,
        value: ByteArray
      ) {
        if (responseNeeded) {
          server?.sendResponse(device, requestId, 0, offset, null)
        }
      }

      override fun onMtuChanged(device: BluetoothDevice, mtu: Int) {
        negotiatedMtu = mtu
      }

      override fun onConnectionStateChange(
        device: BluetoothDevice,
        status: Int,
        newState: Int
      ) {
        val connected = newState == BluetoothGattServer.STATE_CONNECTED
        nativeConnectionState(if (connected) 1 else 0)
      }
    })

    val service = BluetoothGattService(
      serviceUuid,
      BluetoothGattService.SERVICE_TYPE_PRIMARY
    )

    // write characteristic for frames from the central
    val tx = BluetoothGattCharacteristic(
      UART_TX,
      BluetoothGattCharacteristic.PROPERTY_WRITE or BluetoothGattCharacteristic.PROPERTY_WRITE_NO_RESPONSE,
      BluetoothGattCharacteristic.PERMISSION_WRITE
    )

    // notify characteristic for frames sent to the central
    val rx = BluetoothGattCharacteristic(
      UART_RX,
      BluetoothGattCharacteristic.PROPERTY_NOTIFY,
      BluetoothGattCharacteristic.PERMISSION_READ
    ).apply {
      addDescriptor(
        BluetoothGattDescriptor(
          CCCD,
          BluetoothGattDescriptor.PERMISSION_READ or BluetoothGattDescriptor.PERMISSION_WRITE
        ).apply { value = byteArrayOf(0, 0) }
      )
    }
    service.addCharacteristic(tx)
    service.addCharacteristic(rx)
    val added = server?.addService(service)

    startAdvertising(adapter, serviceUuid)

    invoke.resolve()
  }

  /**
   * Make sure the system location for BLE scanning is available.
   *
   * Only Android 12- needs.
   */
  @Command
  fun ensureScanPermission(invoke: Invoke) {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
      invoke.resolve()
      return
    }
    val locationService =
      activity.getSystemService(Context.LOCATION_SERVICE) as LocationManager
    @Suppress("DEPRECATION") val providerEnabled =
      listOf(
        LocationManager.GPS_PROVIDER,
        LocationManager.NETWORK_PROVIDER,
        LocationManager.PASSIVE_PROVIDER,
      ).any { locationService.isProviderEnabled(it) }
    if (!providerEnabled) {
      invoke.reject("system location is needed for this device")
      return
    }
    if (ContextCompat.checkSelfPermission(activity, Manifest.permission.ACCESS_FINE_LOCATION) ==
      PackageManager.PERMISSION_GRANTED
    ) {
      invoke.resolve()
      return
    }
    ActivityCompat.requestPermissions(activity, blePermissions(), 0x81)
    // The request runs async, the next scan attempt re-checks the grant.
    invoke.reject("location permission is needed for this device")
  }

  @Command
  @SuppressLint("MissingPermission")
  fun stop(invoke: Invoke) {
    try {
      advertiser?.stopAdvertising(advCallback)
    } catch (_: Exception) {}
    advertiser = null
    advCallback = null
    try {
      server?.clearServices()
      server?.close()
    } catch (_: Exception) {}
    server = null
    invoke.resolve()
  }

  /** Push `data` (base64) to the connected central. */
  @Command
  @SuppressLint("MissingPermission")
  fun notify(invoke: Invoke) {
    val data = invoke.parseArgs(BleNotifyArgs::class.java).data
    val bytes = android.util.Base64.decode(data, android.util.Base64.NO_WRAP)

    val srv = server ?: run { invoke.reject("not advertising"); return }
    // Some ROMs backport the Android 12 restriction to older versions,
    // try the manager API first and fall back to the gatt server's list.
    val bluetoothManager =
      activity.getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager
    val device =
      try {
        bluetoothManager.getConnectedDevices(BluetoothProfile.GATT_SERVER).firstOrNull()
          ?: @Suppress("DEPRECATION") srv.connectedDevices.firstOrNull()
      } catch (_: SecurityException) {
        @Suppress("DEPRECATION") srv.connectedDevices.firstOrNull()
      }
    if (device == null) { invoke.reject("no central connected"); return }

    val char = srv.getService(UART_SERVICE)?.getCharacteristic(UART_RX)
    if (char == null) { invoke.reject("no rx characteristic"); return }
    // one notify carries at most mtu - 3 bytes, chunk the frame
    val payloadMtu = (negotiatedMtu - 3).coerceIn(20, 512)
    var ok = true
    var offset = 0
    while (offset < bytes.size) {
      val end = minOf(offset + payloadMtu, bytes.size)
      char.value = bytes.copyOfRange(offset, end)
      ok = srv.notifyCharacteristicChanged(device, char, false)
      if (!ok) break
      offset = end
    }
    if (ok) invoke.resolve() else invoke.reject("notify failed")
  }

  @SuppressLint("MissingPermission")
  private fun startAdvertising(adapter: BluetoothAdapter, serviceUuid: UUID) {
    val tag = Logger.tags("BlePeripheral")
    val adv = adapter.bluetoothLeAdvertiser
    if (adv == null) {
      Logger.error(tag, "no BLE advertiser (device unsupported?)", null)
      return
    }

    advertiser = adv
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP) {
      val settings = AdvertiseSettings.Builder()
        .setAdvertiseMode(AdvertiseSettings.ADVERTISE_MODE_LOW_LATENCY)
        .setTxPowerLevel(AdvertiseSettings.ADVERTISE_TX_POWER_HIGH)
        .setTimeout(0)
        .build()
      val data = AdvertiseData.Builder()
        .addServiceUuid(android.os.ParcelUuid(serviceUuid))
        .build()
      adv.startAdvertising(settings, data, object : AdvertiseCallback() {
        override fun onStartSuccess(settingsInEffect: AdvertiseSettings) {}
        override fun onStartFailure(errorCode: Int) {}
      }.also { advCallback = it })
    }
  }

  private fun hasBlePermissions(): Boolean {
    val needed = blePermissions()
    return needed.all {
      ContextCompat.checkSelfPermission(activity, it) == PackageManager.PERMISSION_GRANTED
    }
  }

  private fun requestBlePermissions() {
    ActivityCompat.requestPermissions(activity, blePermissions(), 0x81)
  }

  private fun blePermissions(): Array<String> {
    return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
      arrayOf(Manifest.permission.BLUETOOTH_CONNECT, Manifest.permission.BLUETOOTH_ADVERTISE)
    } else {
      arrayOf(Manifest.permission.ACCESS_FINE_LOCATION)
    }
  }
}
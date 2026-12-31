import { useEffect } from "react";
import { BleDevice } from "../core/transport/ble";
import { Select } from "./Select";

export interface BleDeviceSelectProps {
  devices: readonly BleDevice[];
  /** Selected address. */
  value?: string;
  /** Calls when the user selects a device. */
  onChange: (device: BleDevice) => void;
  className?: string;
}

/** BLE peripheral picker: selects by address and reports the full device. */
export function BleDeviceSelect({
  devices,
  value,
  onChange,
  className,
}: BleDeviceSelectProps) {
  useEffect(() => {
    if (devices.length && value === undefined) {
      onChange(devices[0]);
    }
  }, [devices, value, onChange]);

  const handleChange = (address: string) => {
    const device = devices.find((device) => device.address === address);
    if (device) onChange(device);
  };

  return (
    <Select
      value={value ?? ""}
      options={devices.map((device) => ({
        value: device.address,
        label: `${device.name ?? device.address} (${device.rssi ?? "?"}dBm)`,
      }))}
      onChange={handleChange}
      ariaLabel="Bluetooth device"
      className={className}
    />
  );
}
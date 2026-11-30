//! USB descriptor parsing: device descriptor and configuration
//! descriptor walking to find a Bulk-Only mass-storage interface.
//!
//! All functions here are pure (they only read the byte slices given
//! to them) and host-testable.
//!
//! Descriptor layout reminders:
//! * Every descriptor starts with `bLength`, then `bDescriptorType`
//!   (1 = device, 2 = configuration, 4 = interface, 5 = endpoint).
//! * Device descriptor: `bMaxPacketSize0` at offset 7, `idVendor` at
//!   8, `idProduct` at 10, `bNumConfigurations` at 17.
//! * Configuration descriptor: `wTotalLength` at 2..4 (LE),
//!   `bConfigurationValue` at 5.
//! * Interface descriptor: interface number at 2, `bInterfaceClass`
//!   at 5, `bInterfaceSubClass` at 6, `bInterfaceProtocol` at 7.
//!   Mass storage is class `0x08`, subclass `0x06` (SCSI transparent
//!   command set), protocol `0x50` (Bulk-Only Transport).
//! * Endpoint descriptor: `bEndpointAddress` at 2 (bit 7 = IN,
//!   bits 0..3 = number), `bmAttributes` at 3 (bits 0..1: 2 = bulk),
//!   `wMaxPacketSize` at 4..6 (LE).

use crate::UsbError;

/// Mass-storage interface class.
pub const MASS_STORAGE_CLASS: u8 = 0x08;
/// Mass-storage subclass: SCSI transparent command set.
pub const MASS_STORAGE_SUBCLASS: u8 = 0x06;
/// Mass-storage protocol: Bulk-Only Transport.
pub const MASS_STORAGE_PROTOCOL: u8 = 0x50;

/// Parsed USB device descriptor (18 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceDescriptor {
    /// USB specification version, BCD (e.g. `0x0200`).
    pub usb_version: u16,
    /// Device class (0 when the class is per-interface).
    pub device_class: u8,
    /// Device subclass.
    pub device_subclass: u8,
    /// Device protocol.
    pub device_protocol: u8,
    /// Control endpoint max packet size.
    pub max_packet_size_0: u8,
    /// Vendor ID.
    pub vendor_id: u16,
    /// Product ID.
    pub product_id: u16,
    /// Device release version, BCD.
    pub device_version: u16,
    /// Index of the manufacturer string (0 = none).
    pub manufacturer: u8,
    /// Index of the product string (0 = none).
    pub product: u8,
    /// Index of the serial-number string (0 = none).
    pub serial: u8,
    /// Number of configurations.
    pub num_configurations: u8,
}

impl DeviceDescriptor {
    /// Parse an 18-byte device descriptor. Rejects short buffers and
    /// descriptors whose type is not 1 (device).
    pub fn parse(buf: &[u8]) -> Result<Self, UsbError> {
        if buf.len() < 18 || buf[0] < 18 || buf[1] != 1 {
            return Err(UsbError::BadDescriptor);
        }
        Ok(Self {
            usb_version: u16::from_le_bytes([buf[2], buf[3]]),
            device_class: buf[4],
            device_subclass: buf[5],
            device_protocol: buf[6],
            max_packet_size_0: buf[7],
            vendor_id: u16::from_le_bytes([buf[8], buf[9]]),
            product_id: u16::from_le_bytes([buf[10], buf[11]]),
            device_version: u16::from_le_bytes([buf[12], buf[13]]),
            manufacturer: buf[14],
            product: buf[15],
            serial: buf[16],
            num_configurations: buf[17],
        })
    }
}

/// A Bulk-Only mass-storage interface found in a configuration
/// descriptor, with its bulk endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MassStorageInterface {
    /// Interface number (for the Mass Storage Reset class request).
    pub interface_number: u8,
    /// Value to pass to SET_CONFIGURATION.
    pub config_value: u8,
    /// Bulk-IN endpoint address (e.g. `0x81`).
    pub bulk_in_ep: u8,
    /// Bulk-OUT endpoint address (e.g. `0x02`).
    pub bulk_out_ep: u8,
    /// Bulk-IN max packet size.
    pub bulk_in_max_packet: u16,
    /// Bulk-OUT max packet size.
    pub bulk_out_max_packet: u16,
}

/// Read `wTotalLength` from a 9-byte configuration-descriptor header
/// (the first GET_DESCRIPTOR(configuration) read). This is the length
/// to request for the full configuration descriptor.
pub fn config_total_length(buf: &[u8]) -> Result<u16, UsbError> {
    if buf.len() < 9 || buf[0] < 9 || buf[1] != 2 {
        return Err(UsbError::BadDescriptor);
    }
    let total = u16::from_le_bytes([buf[2], buf[3]]);
    if total < 9 {
        return Err(UsbError::BadDescriptor);
    }
    Ok(total)
}

/// Walk a full configuration descriptor and find the first
/// Bulk-Only mass-storage interface (class `0x08`, subclass `0x06`,
/// protocol `0x50`) that has both a bulk-IN and a bulk-OUT endpoint.
/// Returns [`UsbError::NotMassStorage`] when there is none.
pub fn find_mass_storage_interface(config: &[u8]) -> Result<MassStorageInterface, UsbError> {
    if config.len() < 9 || config[0] < 9 || config[1] != 2 {
        return Err(UsbError::BadDescriptor);
    }
    let config_value = config[5];
    let mut pos = 0usize;
    // Interface most recently seen (if it is mass storage); endpoints
    // after it belong to it until the next interface descriptor.
    let mut current: Option<MassStorageInterface> = None;
    // First complete mass-storage interface (both bulk endpoints seen).
    let mut found: Option<MassStorageInterface> = None;
    while pos + 2 <= config.len() {
        let len = config[pos] as usize;
        let dtype = config[pos + 1];
        if len < 2 || pos + len > config.len() {
            break;
        }
        let d = &config[pos..pos + len];
        match dtype {
            4 => {
                // Interface descriptor. Stop once an interface is
                // complete: later interfaces cannot add endpoints to it.
                if found.is_some() {
                    break;
                }
                if len >= 9
                    && d[5] == MASS_STORAGE_CLASS
                    && d[6] == MASS_STORAGE_SUBCLASS
                    && d[7] == MASS_STORAGE_PROTOCOL
                {
                    current = Some(MassStorageInterface {
                        interface_number: d[2],
                        config_value,
                        bulk_in_ep: 0,
                        bulk_out_ep: 0,
                        bulk_in_max_packet: 0,
                        bulk_out_max_packet: 0,
                    });
                } else {
                    current = None;
                }
            }
            5 => {
                // Endpoint descriptor, belonging to the interface most
                // recently seen.
                if let Some(iface) = current.as_mut() {
                    if len >= 7 && d[3] & 0x03 == 0x02 {
                        // Bulk endpoint.
                        let addr = d[2];
                        let maxp = u16::from_le_bytes([d[4], d[5]]);
                        if addr & 0x80 != 0 {
                            iface.bulk_in_ep = addr;
                            iface.bulk_in_max_packet = maxp;
                        } else {
                            iface.bulk_out_ep = addr;
                            iface.bulk_out_max_packet = maxp;
                        }
                        if iface.bulk_in_ep != 0 && iface.bulk_out_ep != 0 {
                            found = Some(*iface);
                        }
                    }
                }
            }
            _ => {}
        }
        pos += len;
    }
    found.ok_or(UsbError::NotMassStorage)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A realistic device descriptor: USB 2.0, class 0 (per-interface),
    /// 64-byte control max packet, vendor 0x0781, product 0x5567.
    fn device_blob() -> [u8; 18] {
        [
            18, 1, 0x00, 0x02, 0x00, 0x00, 0x00, 64, 0x81, 0x07, 0x67, 0x55, 0x00, 0x01,
            1, 2, 3, 1,
        ]
    }

    /// A realistic configuration: config (value 1, total 32) +
    /// interface 0 (MSC, BOT) + bulk-OUT ep 2 (64) + bulk-IN ep 1 (64).
    fn config_blob() -> [u8; 32] {
        let mut b = [0u8; 32];
        // Configuration descriptor.
        b[0..9].copy_from_slice(&[9, 2, 32, 0, 1, 1, 0, 0x80, 50]);
        // Interface descriptor: number 0, class 8, subclass 6, protocol 0x50.
        b[9..18].copy_from_slice(&[9, 4, 0, 0, 2, 8, 6, 0x50, 0]);
        // Endpoint OUT: address 0x02, bulk, max packet 64.
        b[18..25].copy_from_slice(&[7, 5, 0x02, 0x02, 64, 0, 0]);
        // Endpoint IN: address 0x81, bulk, max packet 64.
        b[25..32].copy_from_slice(&[7, 5, 0x81, 0x02, 64, 0, 0]);
        b
    }

    #[test]
    fn device_descriptor_parses() {
        let d = DeviceDescriptor::parse(&device_blob()).unwrap();
        assert_eq!(d.usb_version, 0x0200);
        assert_eq!(d.max_packet_size_0, 64);
        assert_eq!(d.vendor_id, 0x0781);
        assert_eq!(d.product_id, 0x5567);
        assert_eq!(d.device_version, 0x0100);
        assert_eq!(d.manufacturer, 1);
        assert_eq!(d.product, 2);
        assert_eq!(d.serial, 3);
        assert_eq!(d.num_configurations, 1);
    }

    #[test]
    fn device_descriptor_rejects_bad_input() {
        assert_eq!(
            DeviceDescriptor::parse(&[0u8; 17]),
            Err(UsbError::BadDescriptor)
        );
        let mut wrong_type = device_blob();
        wrong_type[1] = 2;
        assert_eq!(
            DeviceDescriptor::parse(&wrong_type),
            Err(UsbError::BadDescriptor)
        );
        let mut short_len = device_blob();
        short_len[0] = 8;
        assert_eq!(
            DeviceDescriptor::parse(&short_len),
            Err(UsbError::BadDescriptor)
        );
    }

    #[test]
    fn config_total_length_reads_header() {
        assert_eq!(config_total_length(&config_blob()[..9]), Ok(32));
        assert_eq!(
            config_total_length(&[9, 2, 0, 0, 1, 1, 0, 0, 0]),
            Err(UsbError::BadDescriptor)
        );
        assert_eq!(
            config_total_length(&[9, 1, 32, 0, 1, 1, 0, 0, 0]),
            Err(UsbError::BadDescriptor)
        );
    }

    #[test]
    fn find_mass_storage_interface_happy_path() {
        let iface = find_mass_storage_interface(&config_blob()).unwrap();
        assert_eq!(iface.interface_number, 0);
        assert_eq!(iface.config_value, 1);
        assert_eq!(iface.bulk_out_ep, 0x02);
        assert_eq!(iface.bulk_in_ep, 0x81);
        assert_eq!(iface.bulk_out_max_packet, 64);
        assert_eq!(iface.bulk_in_max_packet, 64);
    }

    #[test]
    fn find_mass_storage_interface_rejects_wrong_protocol() {
        // Protocol 0x01 (CBI) is not Bulk-Only.
        let mut b = config_blob();
        b[16] = 0x01;
        assert_eq!(
            find_mass_storage_interface(&b),
            Err(UsbError::NotMassStorage)
        );
        // Subclass 0x02 (ATAPI) is not SCSI transparent.
        let mut b = config_blob();
        b[15] = 0x02;
        assert_eq!(
            find_mass_storage_interface(&b),
            Err(UsbError::NotMassStorage)
        );
    }

    #[test]
    fn interrupt_endpoints_do_not_count() {
        // Both endpoints interrupt (attributes 0x03): no bulk endpoints.
        let mut b = config_blob();
        b[21] = 0x03;
        b[28] = 0x03;
        assert_eq!(
            find_mass_storage_interface(&b),
            Err(UsbError::NotMassStorage)
        );
    }

    #[test]
    fn missing_bulk_in_is_rejected() {
        // IN endpoint is an interrupt endpoint; OUT is bulk.
        let mut b = config_blob();
        b[28] = 0x03;
        assert_eq!(
            find_mass_storage_interface(&b),
            Err(UsbError::NotMassStorage)
        );
    }

    #[test]
    fn mass_storage_after_hid_interface_is_found() {
        // Config: HID interface first, then the MSC interface.
        let mut b = [0u8; 41];
        b[0..9].copy_from_slice(&[9, 2, 41, 0, 2, 1, 0, 0x80, 50]);
        // Interface 0: HID (class 3).
        b[9..18].copy_from_slice(&[9, 4, 0, 0, 1, 3, 1, 2, 0]);
        // Endpoint IN interrupt (belongs to HID, must be ignored).
        b[18..25].copy_from_slice(&[7, 5, 0x83, 0x03, 8, 0, 0]);
        // Interface 1: MSC BOT.
        b[25..34].copy_from_slice(&[9, 4, 1, 0, 2, 8, 6, 0x50, 0]);
        // Endpoint OUT bulk 0x02 is missing on purpose; use 0x02/0x81 here.
        b[34..41].copy_from_slice(&[7, 5, 0x02, 0x02, 64, 0, 0]);
        // Only one endpoint for interface 1 -> not complete.
        assert_eq!(
            find_mass_storage_interface(&b),
            Err(UsbError::NotMassStorage)
        );
        // Add the bulk-IN endpoint by extending the blob.
        let mut full = b.to_vec();
        full.extend_from_slice(&[7, 5, 0x81, 0x02, 64, 0, 0]);
        full[2] = 48;
        let iface = find_mass_storage_interface(&full).unwrap();
        assert_eq!(iface.interface_number, 1);
        assert_eq!(iface.bulk_in_ep, 0x81);
        assert_eq!(iface.bulk_out_ep, 0x02);
    }

    #[test]
    fn mass_storage_followed_by_another_interface() {
        // MSC interface first, then a HID interface: the MSC interface
        // must still be found (the walk must not lose it).
        let mut b = config_blob().to_vec();
        b.extend_from_slice(&[9, 4, 1, 0, 1, 3, 1, 2, 0]);
        b.extend_from_slice(&[7, 5, 0x83, 0x03, 8, 0, 0]);
        b[2] = 48;
        let iface = find_mass_storage_interface(&b).unwrap();
        assert_eq!(iface.interface_number, 0);
        assert_eq!(iface.bulk_in_ep, 0x81);
    }
}

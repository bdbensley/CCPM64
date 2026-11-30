//! USB mass-storage devices: enumeration and the [`fatfs::Disk`]
//! implementation.
//!
//! [`Uhci::enumerate`](crate::Uhci::enumerate) walks the two root-hub
//! ports in order and, for each connected mass-storage device, runs
//! the full bring-up: port reset, GET_DESCRIPTOR (device, 8 bytes then
//! full 18), SET_ADDRESS (1 for the first device, 2 for the second),
//! GET_DESCRIPTOR (configuration, 9 bytes then full), SET_CONFIGURATION,
//! then the SCSI probe (INQUIRY, TEST UNIT READY with retries, READ
//! CAPACITY). Devices that fail any step, are not mass storage, or
//! report a block size other than 512 are skipped, and enumeration
//! continues with the next port.
//!
//! Each [`UsbMassStorage`] shares its host controller through a lock
//! (see [`crate::Uhci`]), so two live USB disks serialise on the one
//! controller. `read_sector` / `write_sector` are one-sector
//! READ(10) / WRITE(10) commands; `num_sectors` is the capacity
//! cached at enumeration (last LBA + 1).

use alloc::vec::Vec;
use fatfs::{Disk, DiskError};
use spin::Mutex;

use crate::descriptors::{config_total_length, find_mass_storage_interface, DeviceDescriptor};
use crate::scsi::{inquiry_device_type, MAX_SECTORS_PER_COMMAND};
use crate::uhci::{DeviceState, SetupPacket, UhciCore};
use crate::UsbError;

/// A device found by enumeration, before it is wrapped in a
/// [`UsbMassStorage`]. Plain data — no borrow of the controller.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EnumeratedDevice {
    pub dev: DeviceState,
    pub num_sectors: u64,
    pub vendor_id: u16,
    pub product_id: u16,
    /// INQUIRY vendor string (8 bytes, space-padded).
    pub vendor: [u8; 8],
    /// INQUIRY product string (16 bytes, space-padded).
    pub product: [u8; 16],
}

/// Maximum configuration descriptor size accepted at enumeration
/// (a real MSC config is tens of bytes; 1 KiB is generous).
const MAX_CONFIG_LEN: u16 = 1024;

/// TEST UNIT READY attempts before giving up on a device.
const TUR_RETRIES: u32 = 5;

fn trim_spaces(b: &[u8]) -> &[u8] {
    let mut end = b.len();
    while end > 0 && b[end - 1] == b' ' {
        end -= 1;
    }
    &b[..end]
}

impl<'a> UhciCore<'a> {
    /// Enumerate mass-storage devices on the two root-hub ports, in
    /// port order (up to 2). Failures on one port never stop the other.
    pub(crate) fn enumerate_devices(&mut self) -> Vec<EnumeratedDevice> {
        let mut out: Vec<EnumeratedDevice> = Vec::new();
        for port in 0..2u8 {
            let addr = (out.len() + 1) as u8;
            match self.enumerate_port(port, addr) {
                Ok(Some(info)) => out.push(info),
                Ok(None) => {}
                Err(_) => {}
            }
            if out.len() >= 2 {
                break;
            }
        }
        out
    }

    /// Enumerate one port. `Ok(None)` means nothing usable is there
    /// (no device, low-speed device, or a failed/skipped device is
    /// reported as `Err` and likewise skipped by the caller).
    fn enumerate_port(
        &mut self,
        port: u8,
        address: u8,
    ) -> Result<Option<EnumeratedDevice>, UsbError> {
        if !self.reset_port(port)? {
            return Ok(None);
        }
        let mut dev = DeviceState::new(0, 8);

        // Device descriptor, first 8 bytes: bMaxPacketSize0 lives at
        // offset 7 and decides the control chunking from here on.
        let mut buf8 = [0u8; 8];
        self.control_transfer(
            &dev,
            &SetupPacket::get_descriptor(1, 0, 8),
            Some(&mut buf8),
        )?;
        let max_packet0 = buf8[7];
        if max_packet0 == 0 || max_packet0 > 64 {
            return Err(UsbError::BadDescriptor);
        }
        dev.max_packet0 = max_packet0 as u16;

        // SET_ADDRESS, then the full device descriptor at the new address.
        self.control_transfer(&dev, &SetupPacket::set_address(address), None)?;
        dev.address = address;
        self.delay_ms(2);
        let mut dev_buf = [0u8; 18];
        self.control_transfer(
            &dev,
            &SetupPacket::get_descriptor(1, 0, 18),
            Some(&mut dev_buf),
        )?;
        let desc = DeviceDescriptor::parse(&dev_buf)?;

        // Configuration descriptor: 9-byte header for the total length,
        // then the whole thing.
        let mut cfg_head = [0u8; 9];
        self.control_transfer(
            &dev,
            &SetupPacket::get_descriptor(2, 0, 9),
            Some(&mut cfg_head),
        )?;
        let total = config_total_length(&cfg_head)?;
        if total > MAX_CONFIG_LEN {
            return Err(UsbError::BadDescriptor);
        }
        let mut cfg_buf = alloc::vec![0u8; total as usize];
        self.control_transfer(
            &dev,
            &SetupPacket::get_descriptor(2, 0, total),
            Some(&mut cfg_buf),
        )?;
        let iface = find_mass_storage_interface(&cfg_buf)?;

        // SET_CONFIGURATION, then fill in the device state.
        self.control_transfer(
            &dev,
            &SetupPacket::set_configuration(iface.config_value),
            None,
        )?;
        self.delay_ms(2);
        dev.bulk_in_ep = iface.bulk_in_ep;
        dev.bulk_out_ep = iface.bulk_out_ep;
        dev.bulk_in_max = iface.bulk_in_max_packet;
        dev.bulk_out_max = iface.bulk_out_max_packet;
        dev.interface = iface.interface_number;

        // SCSI probe: INQUIRY (must be direct-access), TEST UNIT
        // READY (sticks can need a moment after configuration), READ
        // CAPACITY (must be 512-byte blocks).
        let inquiry = self.scsi_inquiry(&mut dev)?;
        if inquiry_device_type(&inquiry) != Some(0x00) {
            return Err(UsbError::NotMassStorage);
        }
        let mut ready = false;
        for _ in 0..TUR_RETRIES {
            match self.scsi_test_unit_ready(&mut dev) {
                Ok(()) => {
                    ready = true;
                    break;
                }
                Err(_) => self.delay_ms(100),
            }
        }
        if !ready {
            return Err(UsbError::NotReady);
        }
        let (last_lba, block_size) = self.scsi_read_capacity(&mut dev)?;
        if block_size != 512 {
            return Err(UsbError::BadBlockSize(block_size));
        }
        let mut vendor = [0u8; 8];
        vendor.copy_from_slice(&inquiry[8..16]);
        let mut product = [0u8; 16];
        product.copy_from_slice(&inquiry[16..32]);
        Ok(Some(EnumeratedDevice {
            dev,
            num_sectors: last_lba + 1,
            vendor_id: desc.vendor_id,
            product_id: desc.product_id,
            vendor,
            product,
        }))
    }
}

/// One enumerated USB mass-storage device, usable as a [`fatfs::Disk`].
///
/// The controller is shared with any other `UsbMassStorage` from the
/// same enumeration through a lock; disk I/O never runs in interrupt
/// context, so the lock is only ever contended between tasks, which
/// the scheduler resolves by timeslicing (the holder always runs
/// again and releases it).
pub struct UsbMassStorage<'a> {
    host: &'a Mutex<UhciCore<'a>>,
    dev: DeviceState,
    num_sectors: u64,
    vendor_id: u16,
    product_id: u16,
    vendor: [u8; 8],
    product: [u8; 16],
}

impl<'a> UsbMassStorage<'a> {
    pub(crate) fn from_enumerated(
        host: &'a Mutex<UhciCore<'a>>,
        info: EnumeratedDevice,
    ) -> Self {
        Self {
            host,
            dev: info.dev,
            num_sectors: info.num_sectors,
            vendor_id: info.vendor_id,
            product_id: info.product_id,
            vendor: info.vendor,
            product: info.product,
        }
    }

    /// USB address assigned at enumeration (1 for the first device,
    /// 2 for the second).
    pub fn address(&self) -> u8 {
        self.dev.address
    }

    /// Vendor ID from the device descriptor.
    pub fn vendor_id(&self) -> u16 {
        self.vendor_id
    }

    /// Product ID from the device descriptor.
    pub fn product_id(&self) -> u16 {
        self.product_id
    }

    /// INQUIRY vendor string, trailing spaces trimmed.
    pub fn vendor_string(&self) -> &[u8] {
        trim_spaces(&self.vendor)
    }

    /// INQUIRY product string, trailing spaces trimmed.
    pub fn product_string(&self) -> &[u8] {
        trim_spaces(&self.product)
    }

    /// Maximum sectors per SCSI command (chunking limit for the
    /// internal multi-sector helpers).
    pub fn max_sectors_per_command(&self) -> usize {
        MAX_SECTORS_PER_COMMAND
    }
}

impl<'a> Disk for UsbMassStorage<'a> {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        if lba >= self.num_sectors {
            return Err(DiskError::OutOfRange);
        }
        let mut core = self.host.lock();
        core.scsi_read_sectors(&mut self.dev, lba, buf)
            .map_err(|e| match e {
                UsbError::OutOfRange => DiskError::OutOfRange,
                _ => DiskError::Io,
            })
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        if lba >= self.num_sectors {
            return Err(DiskError::OutOfRange);
        }
        let mut core = self.host.lock();
        core.scsi_write_sectors(&mut self.dev, lba, buf)
            .map_err(|e| match e {
                UsbError::OutOfRange => DiskError::OutOfRange,
                _ => DiskError::Io,
            })
    }

    fn num_sectors(&self) -> u64 {
        self.num_sectors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uhci::{DmaPoolBuffer, FrameList, Uhci};
    use alloc::boxed::Box;

    #[test]
    fn trim_spaces_helper() {
        assert_eq!(trim_spaces(b"SanDisk "), b"SanDisk");
        assert_eq!(trim_spaces(b"        "), b"");
        assert_eq!(trim_spaces(b"USB DISK"), b"USB DISK");
    }

    /// Build a storage without hardware: `Uhci::new` never touches
    /// ports, so a real controller object can back the test. The
    /// controller (and its DMA buffers) are leaked so the storage can
    /// borrow it for `'static`.
    fn test_storage() -> UsbMassStorage<'static> {
        let frame: &'static mut FrameList = Box::leak(Box::new(FrameList::new()));
        let pool: &'static mut DmaPoolBuffer = Box::leak(Box::new(DmaPoolBuffer::new()));
        // Heap addresses are 64-bit, so map the buffers into 32-bit
        // physical space, as a real phys_mem_offset would.
        let offset =
            core::cmp::min(frame.0.as_ptr() as u64, pool.0.as_ptr() as u64) - 0x1000;
        let uhci: &'static mut Uhci<'static> = Box::leak(Box::new(
            Uhci::new(0xC000, &mut frame.0, &mut pool.0, offset).unwrap(),
        ));
        let info = EnumeratedDevice {
            dev: DeviceState::new(1, 64),
            num_sectors: 100,
            vendor_id: 0x0781,
            product_id: 0x5567,
            vendor: *b"SanDisk ",
            product: *b"Ultra USB 3.0   ",
        };
        UsbMassStorage::from_enumerated(uhci.inner_for_test(), info)
    }

    #[test]
    fn disk_accessors_and_out_of_range() {
        let mut disk = test_storage();
        assert_eq!(disk.address(), 1);
        assert_eq!(disk.vendor_id(), 0x0781);
        assert_eq!(disk.product_id(), 0x5567);
        assert_eq!(disk.vendor_string(), b"SanDisk");
        assert_eq!(disk.product_string(), b"Ultra USB 3.0");
        assert_eq!(disk.num_sectors(), 100);
        // Out-of-range LBAs are rejected before any hardware is touched.
        let mut buf = [0u8; 512];
        assert_eq!(
            disk.read_sector(100, &mut buf),
            Err(DiskError::OutOfRange)
        );
        assert_eq!(
            disk.write_sector(100, &buf),
            Err(DiskError::OutOfRange)
        );
        assert_eq!(
            disk.read_sector(u64::MAX, &mut buf),
            Err(DiskError::OutOfRange)
        );
    }
}

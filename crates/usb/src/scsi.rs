//! SCSI command wrappers over BOT: CDB construction and the
//! INQUIRY / TEST UNIT READY / READ CAPACITY / READ(10) / WRITE(10)
//! commands the driver needs.
//!
//! CDB construction and capacity parsing are pure and host-testable.
//! The `UhciCore` methods run the commands through
//! [`crate::uhci::UhciCore::bot_transfer`].
//!
//! Multi-sector reads/writes are split into commands of at most
//! [`MAX_SECTORS_PER_COMMAND`] sectors, so one command's data plus its
//! TDs always fits in a 64 KiB DMA pool (32 sectors = 16 KiB of data
//! + 256 TDs of 32 bytes = 8 KiB, plus CBW/CSW scratch).

use crate::uhci::{DeviceState, UhciCore};
use crate::UsbError;

/// TEST UNIT READY opcode.
pub const SCSI_TEST_UNIT_READY: u8 = 0x00;
/// INQUIRY opcode.
pub const SCSI_INQUIRY: u8 = 0x12;
/// READ CAPACITY(10) opcode.
pub const SCSI_READ_CAPACITY_10: u8 = 0x25;
/// READ(10) opcode.
pub const SCSI_READ_10: u8 = 0x28;
/// WRITE(10) opcode.
pub const SCSI_WRITE_10: u8 = 0x2A;

/// Maximum sectors per READ(10)/WRITE(10) command (see module docs).
pub const MAX_SECTORS_PER_COMMAND: usize = 32;

/// CDB length for an opcode: 6 for the 6-byte commands (INQUIRY,
/// TEST UNIT READY), 10 for the 10-byte commands.
pub const fn scsi_cdb_len(opcode: u8) -> u8 {
    match opcode {
        SCSI_INQUIRY | SCSI_TEST_UNIT_READY => 6,
        _ => 10,
    }
}

/// TEST UNIT READY CDB (6 bytes, zero-filled).
pub fn cdb_test_unit_ready() -> [u8; 16] {
    [0u8; 16]
}

/// INQUIRY CDB (6 bytes): allocation length 36.
pub fn cdb_inquiry() -> [u8; 16] {
    let mut c = [0u8; 16];
    c[0] = SCSI_INQUIRY;
    c[4] = 36;
    c
}

/// READ CAPACITY(10) CDB (10 bytes).
pub fn cdb_read_capacity() -> [u8; 16] {
    let mut c = [0u8; 16];
    c[0] = SCSI_READ_CAPACITY_10;
    c
}

/// READ(10) CDB: LBA (bytes 2..6, big-endian) and transfer length in
/// blocks (bytes 7..9, big-endian).
pub fn cdb_read10(lba: u32, count: u16) -> [u8; 16] {
    let mut c = [0u8; 16];
    c[0] = SCSI_READ_10;
    c[2..6].copy_from_slice(&lba.to_be_bytes());
    c[7..9].copy_from_slice(&count.to_be_bytes());
    c
}

/// WRITE(10) CDB: same layout as [`cdb_read10`].
pub fn cdb_write10(lba: u32, count: u16) -> [u8; 16] {
    let mut c = [0u8; 16];
    c[0] = SCSI_WRITE_10;
    c[2..6].copy_from_slice(&lba.to_be_bytes());
    c[7..9].copy_from_slice(&count.to_be_bytes());
    c
}

/// Parse an 8-byte READ CAPACITY response: last LBA (big-endian u32)
/// and block size in bytes (big-endian u32).
pub fn parse_capacity(buf: &[u8]) -> Result<(u64, u32), UsbError> {
    if buf.len() < 8 {
        return Err(UsbError::BadDescriptor);
    }
    let last_lba = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64;
    let block_size = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    Ok((last_lba, block_size))
}

/// Peripheral device type from an INQUIRY response: bits 0..4 of
/// byte 0 (`0x00` = direct-access block device). The qualifier in
/// bits 5..7 is ignored.
pub fn inquiry_device_type(buf: &[u8]) -> Option<u8> {
    buf.first().map(|b| b & 0x1F)
}

impl<'a> UhciCore<'a> {
    /// INQUIRY, 36-byte response.
    pub(crate) fn scsi_inquiry(&mut self, dev: &mut DeviceState) -> Result<[u8; 36], UsbError> {
        let mut buf = [0u8; 36];
        self.bot_transfer(dev, &cdb_inquiry(), scsi_cdb_len(SCSI_INQUIRY), None, Some(&mut buf))?;
        Ok(buf)
    }

    /// TEST UNIT READY (single attempt; the caller retries if needed).
    pub(crate) fn scsi_test_unit_ready(&mut self, dev: &mut DeviceState) -> Result<(), UsbError> {
        self.bot_transfer(
            dev,
            &cdb_test_unit_ready(),
            scsi_cdb_len(SCSI_TEST_UNIT_READY),
            None,
            None,
        )
    }

    /// READ CAPACITY(10): returns (last LBA, block size in bytes).
    pub(crate) fn scsi_read_capacity(
        &mut self,
        dev: &mut DeviceState,
    ) -> Result<(u64, u32), UsbError> {
        let mut buf = [0u8; 8];
        self.bot_transfer(
            dev,
            &cdb_read_capacity(),
            scsi_cdb_len(SCSI_READ_CAPACITY_10),
            None,
            Some(&mut buf),
        )?;
        parse_capacity(&buf)
    }

    /// Read `buf.len()` bytes (a whole number of 512-byte sectors)
    /// starting at `lba`, chunked into commands of at most
    /// [`MAX_SECTORS_PER_COMMAND`] sectors.
    pub(crate) fn scsi_read_sectors(
        &mut self,
        dev: &mut DeviceState,
        mut lba: u64,
        buf: &mut [u8],
    ) -> Result<(), UsbError> {
        if buf.is_empty() || buf.len() % 512 != 0 {
            return Err(UsbError::InvalidArgument);
        }
        let mut off = 0usize;
        while off < buf.len() {
            if lba > u32::MAX as u64 {
                return Err(UsbError::OutOfRange);
            }
            let remaining = (buf.len() - off) / 512;
            let count = core::cmp::min(remaining, MAX_SECTORS_PER_COMMAND) as u16;
            let chunk = &mut buf[off..off + count as usize * 512];
            self.bot_transfer(
                dev,
                &cdb_read10(lba as u32, count),
                scsi_cdb_len(SCSI_READ_10),
                None,
                Some(chunk),
            )?;
            off += count as usize * 512;
            lba += count as u64;
        }
        Ok(())
    }

    /// Write `buf.len()` bytes (a whole number of 512-byte sectors)
    /// starting at `lba`, chunked like [`UhciCore::scsi_read_sectors`].
    pub(crate) fn scsi_write_sectors(
        &mut self,
        dev: &mut DeviceState,
        mut lba: u64,
        buf: &[u8],
    ) -> Result<(), UsbError> {
        if buf.is_empty() || buf.len() % 512 != 0 {
            return Err(UsbError::InvalidArgument);
        }
        let mut off = 0usize;
        while off < buf.len() {
            if lba > u32::MAX as u64 {
                return Err(UsbError::OutOfRange);
            }
            let remaining = (buf.len() - off) / 512;
            let count = core::cmp::min(remaining, MAX_SECTORS_PER_COMMAND) as u16;
            let chunk = &buf[off..off + count as usize * 512];
            self.bot_transfer(
                dev,
                &cdb_write10(lba as u32, count),
                scsi_cdb_len(SCSI_WRITE_10),
                Some(chunk),
                None,
            )?;
            off += count as usize * 512;
            lba += count as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdb_lengths() {
        assert_eq!(scsi_cdb_len(SCSI_INQUIRY), 6);
        assert_eq!(scsi_cdb_len(SCSI_TEST_UNIT_READY), 6);
        assert_eq!(scsi_cdb_len(SCSI_READ_CAPACITY_10), 10);
        assert_eq!(scsi_cdb_len(SCSI_READ_10), 10);
        assert_eq!(scsi_cdb_len(SCSI_WRITE_10), 10);
    }

    #[test]
    fn cdb_inquiry_bytes() {
        let c = cdb_inquiry();
        assert_eq!(c[0], 0x12);
        assert_eq!(c[4], 36);
        assert_eq!(&c[1..4], &[0, 0, 0]);
        assert_eq!(&c[5..], &[0u8; 11]);
    }

    #[test]
    fn cdb_test_unit_ready_is_zero() {
        assert_eq!(cdb_test_unit_ready(), [0u8; 16]);
    }

    #[test]
    fn cdb_read_capacity_bytes() {
        let c = cdb_read_capacity();
        assert_eq!(c[0], 0x25);
        assert_eq!(&c[1..], &[0u8; 15]);
    }

    #[test]
    fn cdb_read10_layout() {
        // LBA 0x12345678, 3 blocks.
        let c = cdb_read10(0x1234_5678, 3);
        assert_eq!(
            &c[..10],
            &[0x28, 0x00, 0x12, 0x34, 0x56, 0x78, 0x00, 0x00, 0x03, 0x00]
        );
        assert_eq!(&c[10..], &[0u8; 6]);
        // LBA 0, 1 block.
        assert_eq!(&cdb_read10(0, 1)[..10], &[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        // Largest LBA / count.
        let c = cdb_read10(0xFFFF_FFFF, 0xFFFF);
        assert_eq!(&c[2..6], &[0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(&c[7..9], &[0xFF, 0xFF]);
        // WRITE(10) differs only in the opcode.
        let w = cdb_write10(0x1234_5678, 3);
        assert_eq!(w[0], 0x2A);
        assert_eq!(&w[1..10], &cdb_read10(0x1234_5678, 3)[1..10]);
    }

    #[test]
    fn capacity_parses_big_endian() {
        // Last LBA 1023, block size 512.
        let buf = [0x00, 0x00, 0x03, 0xFF, 0x00, 0x00, 0x02, 0x00];
        assert_eq!(parse_capacity(&buf), Ok((1023, 512)));
        // A 1 GiB stick: last LBA 0x1FFFFF, block size 512.
        let buf = [0x00, 0x1F, 0xFF, 0xFF, 0x00, 0x00, 0x02, 0x00];
        assert_eq!(parse_capacity(&buf), Ok((0x1F_FFFF, 512)));
        // 4096-byte blocks (rejected later, but parsed faithfully).
        let buf = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00];
        assert_eq!(parse_capacity(&buf), Ok((0, 4096)));
        assert_eq!(parse_capacity(&[0u8; 7]), Err(UsbError::BadDescriptor));
    }

    #[test]
    fn inquiry_device_types() {
        assert_eq!(inquiry_device_type(&[0x00]), Some(0x00));
        // Removable bit set, still direct-access.
        assert_eq!(inquiry_device_type(&[0x80]), Some(0x00));
        // CD-ROM.
        assert_eq!(inquiry_device_type(&[0x05]), Some(0x05));
        assert_eq!(inquiry_device_type(&[]), None);
    }
}

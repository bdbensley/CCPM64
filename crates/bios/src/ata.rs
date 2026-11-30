//! ATA PIO disk driver, LBA28, primary channel (`0x1F0`–`0x1F7`).
//!
//! Drive 0 is the primary master, drive 1 the primary slave.
//! Transfers are programmed I/O: one 512-byte sector = 256 `u16`
//! words through the data port `0x1F0`.
//!
//! The 400 ns delay required after selecting a drive is done by
//! reading the alternate status port (`0x3F6`) a few times, as is
//! customary — reading it does not clear pending interrupts, unlike
//! reading the regular status port.
//!
//! This module only *compiles* on the host; running it requires real
//! x86 hardware (or QEMU) with an ATA drive on the primary channel.

use x86_64::instructions::port::Port;

/// Data port (16-bit): read/write sector data, 256 words per sector.
const DATA: u16 = 0x1F0;
/// Error (read) / features (write) register.
#[allow(dead_code)]
const ERROR_FEATURES: u16 = 0x1F1;
/// Sector count register.
const SECTOR_COUNT: u16 = 0x1F2;
/// LBA low byte (bits 0–7).
const LBA_LOW: u16 = 0x1F3;
/// LBA mid byte (bits 8–15).
const LBA_MID: u16 = 0x1F4;
/// LBA high byte (bits 16–23).
const LBA_HIGH: u16 = 0x1F5;
/// Drive/head register: `0xE0 | (drive << 4) | (LBA bits 24–27)`.
const DRIVE_HEAD: u16 = 0x1F6;
/// Status (read) / command (write) register.
const STATUS_COMMAND: u16 = 0x1F7;
/// Alternate status register (read-only; reads do not clear IRQ).
const ALT_STATUS: u16 = 0x3F6;

/// Status bits.
const STATUS_BSY: u8 = 0x80; // drive busy
#[allow(dead_code)]
const STATUS_DRDY: u8 = 0x40; // drive ready
const STATUS_DF: u8 = 0x20; // drive fault
const STATUS_DRQ: u8 = 0x08; // data request (ready to transfer)
const STATUS_ERR: u8 = 0x01; // error

/// Read sectors command.
const CMD_READ_SECTORS: u8 = 0x20;
/// Write sectors command.
const CMD_WRITE_SECTORS: u8 = 0x30;
/// Cache flush command.
const CMD_FLUSH_CACHE: u8 = 0xE7;

/// Poll iterations before giving up. Each iteration is one `inb`,
/// so this is on the order of a second on typical hardware.
const POLL_TIMEOUT: u32 = 1_000_000;

/// Maximum LBA for LBA28 (2^28 sectors).
pub const MAX_LBA28: u32 = 1 << 28;

/// Errors from ATA operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtaError {
    /// No drive responded (status read `0xFF`, floating bus).
    NoDrive,
    /// The drive never became ready within the poll timeout.
    Timeout,
    /// The drive reported an error (status ERR / DF bit).
    Error,
    /// LBA is out of range for LBA28 (>= 2^28).
    OutOfRange,
}

/// An ATA disk on the primary channel.
pub struct AtaDisk {
    /// 0 = primary master, 1 = primary slave.
    pub drive: u8,
}

impl AtaDisk {
    pub fn new(drive: u8) -> Self {
        AtaDisk { drive }
    }

    /// True if a drive responds on this channel. Selects the drive,
    /// waits ~400 ns, and reads the status register: `0xFF` means a
    /// floating bus, i.e. no drive.
    pub fn present(&mut self) -> bool {
        self.select_drive(0);
        self.delay_400ns();
        self.read_status() != 0xFF
    }

    /// Read one 512-byte sector at `lba` into `buf`.
    pub fn read_sector(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), AtaError> {
        if lba >= MAX_LBA28 {
            return Err(AtaError::OutOfRange);
        }
        self.select_drive(lba);
        self.delay_400ns();

        self.write_reg(SECTOR_COUNT, 1);
        self.write_reg(LBA_LOW, (lba & 0xFF) as u8);
        self.write_reg(LBA_MID, ((lba >> 8) & 0xFF) as u8);
        self.write_reg(LBA_HIGH, ((lba >> 16) & 0xFF) as u8);
        self.write_reg(STATUS_COMMAND, CMD_READ_SECTORS);

        self.poll_ready()?;

        let mut data: Port<u16> = Port::new(DATA);
        for i in 0..256 {
            let word = unsafe { data.read() };
            buf[i * 2] = word as u8;
            buf[i * 2 + 1] = (word >> 8) as u8;
        }
        Ok(())
    }

    /// Write one 512-byte sector from `buf` at `lba`, then flush the
    /// drive's write cache.
    pub fn write_sector(&mut self, lba: u32, buf: &[u8; 512]) -> Result<(), AtaError> {
        if lba >= MAX_LBA28 {
            return Err(AtaError::OutOfRange);
        }
        self.select_drive(lba);
        self.delay_400ns();

        self.write_reg(SECTOR_COUNT, 1);
        self.write_reg(LBA_LOW, (lba & 0xFF) as u8);
        self.write_reg(LBA_MID, ((lba >> 8) & 0xFF) as u8);
        self.write_reg(LBA_HIGH, ((lba >> 16) & 0xFF) as u8);
        self.write_reg(STATUS_COMMAND, CMD_WRITE_SECTORS);

        self.poll_ready()?;

        let mut data: Port<u16> = Port::new(DATA);
        for i in 0..256 {
            let word = (buf[i * 2] as u16) | ((buf[i * 2 + 1] as u16) << 8);
            unsafe { data.write(word) };
        }

        // Flush the cache and wait for the drive to finish.
        self.write_reg(STATUS_COMMAND, CMD_FLUSH_CACHE);
        self.poll_not_busy()
    }

    /// Select this drive and program LBA bits 24–27 into the
    /// drive/head register.
    fn select_drive(&mut self, lba: u32) {
        let value = 0xE0 | ((self.drive & 1) << 4) | (((lba >> 24) & 0x0F) as u8);
        self.write_reg(DRIVE_HEAD, value);
    }

    /// ~400 ns delay: read the alternate status port a few times.
    fn delay_400ns(&mut self) {
        let mut alt: Port<u8> = Port::new(ALT_STATUS);
        for _ in 0..4 {
            let _ = unsafe { alt.read() };
        }
    }

    fn read_status(&mut self) -> u8 {
        let mut status: Port<u8> = Port::new(STATUS_COMMAND);
        unsafe { status.read() }
    }

    fn write_reg(&mut self, port: u16, value: u8) {
        let mut p: Port<u8> = Port::new(port);
        unsafe { p.write(value) };
    }

    /// Poll until BSY clears and DRQ sets (data ready to transfer).
    /// Returns `Err(Timeout)` if that never happens, `Err(Error)` if
    /// the drive reports ERR or a drive fault.
    fn poll_ready(&mut self) -> Result<(), AtaError> {
        for _ in 0..POLL_TIMEOUT {
            let status = self.read_status();
            if status & STATUS_BSY == 0 {
                if status & (STATUS_ERR | STATUS_DF) != 0 {
                    return Err(AtaError::Error);
                }
                if status & STATUS_DRQ != 0 {
                    return Ok(());
                }
            }
        }
        Err(AtaError::Timeout)
    }

    /// Poll until BSY clears (used after a cache flush, where DRQ is
    /// not expected). ERR/DF still report `Err(Error)`.
    fn poll_not_busy(&mut self) -> Result<(), AtaError> {
        for _ in 0..POLL_TIMEOUT {
            let status = self.read_status();
            if status & STATUS_BSY == 0 {
                if status & (STATUS_ERR | STATUS_DF) != 0 {
                    return Err(AtaError::Error);
                }
                return Ok(());
            }
        }
        Err(AtaError::Timeout)
    }
}

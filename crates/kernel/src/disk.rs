//! Disk layer: an adapter that makes the bios ATA driver look like a
//! [`fatfs::Disk`], the boot-time disk selection (ATA first, then
//! USB, embedded RAM disk fallback), and the RAM-disk fallback
//! (seeded from the full embedded FAT disk image).
//!
//! Disk selection order at boot:
//! 1. ATA drive 1 (primary slave), sector 0 — the two-drive QEMU
//!    setup (`disk/boot.img` + `disk/fat.img`).
//! 2. ATA drive 0 (primary master), sector 0 — a bare FAT image
//!    attached as the only drive.
//! 3. ATA drive 0 at `INSTALL_FAT_LBA` — the install image
//!    (`disk/install.img`) as the only IDE drive: its GPT layout
//!    puts the FAT16 filesystem at a fixed LBA.
//! 4. ATA drive 1 at `INSTALL_FAT_LBA` — the install image as a
//!    second IDE drive.
//! 5. Each enumerated USB mass-storage device, sector 0, then at
//!    `INSTALL_FAT_LBA` — a USB stick with a bare FAT image, or a
//!    stick written with the install image.
//! 6. Embedded RAM disk — the FAT image is compiled into the kernel
//!    (`include_bytes!`), so any UEFI machine can boot and run even
//!    with no disk at all. Volatile: writes are lost on reboot.
//!
//! At most one ATA filesystem is mounted (the first ATA probe that
//! hits wins). USB devices are probed in enumeration order
//! (root-hub port order). The returned list is in drive order: the
//! first entry becomes C:, the next USB entries become UA: and UB:.

use alloc::boxed::Box;
use alloc::vec::Vec;
use bios::AtaDisk;
use fatfs::{Disk, DiskError, Fat16, OffsetDisk, RamDisk, INSTALL_FAT_LBA, TOTAL_SECTORS, DISK_SIZE};
use usb::UsbMassStorage;

/// The FAT disk image is 16 MiB = 32768 sectors.
pub const FAT_DISK_SECTORS: u64 = DISK_SIZE / 512;

/// Adapter: bios `AtaDisk` -> fatfs `Disk`.
pub struct AtaDiskAdapter {
    ata: AtaDisk,
}

impl AtaDiskAdapter {
    pub fn new(ata: AtaDisk) -> Self {
        Self { ata }
    }
}

impl Disk for AtaDiskAdapter {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        self.ata
            .read_sector(lba as u32, buf)
            .map_err(|_| DiskError::Io)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        self.ata
            .write_sector(lba as u32, buf)
            .map_err(|_| DiskError::Io)
    }

    fn num_sectors(&self) -> u64 {
        FAT_DISK_SECTORS
    }
}

/// Where a mounted disk came from (for the boot message).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiskSource {
    /// ATA primary slave, FAT16 filesystem at sector 0.
    AtaDrive1,
    /// ATA primary master, FAT16 filesystem at sector 0.
    AtaDrive0,
    /// ATA primary master, FAT16 filesystem at the install offset.
    AtaDrive0Install,
    /// ATA primary slave, FAT16 filesystem at the install offset.
    AtaDrive1Install,
    /// A USB mass-storage device (FAT16 at sector 0 or at the
    /// install offset).
    Usb,
    /// Embedded image, used as a RAM disk (volatile).
    RamEmbedded,
}

impl DiskSource {
    /// One-line boot message for this source when it is the system
    /// disk (drive C:). The wording is load-bearing:
    /// `tests/install_test.py` asserts the `AtaDrive0Install` and
    /// `Usb` strings verbatim.
    pub fn message(&self) -> &'static str {
        match self {
            DiskSource::AtaDrive1 => "Disk: ATA FAT16 filesystem found (drive C:)",
            DiskSource::AtaDrive0 => {
                "Disk: ATA FAT16 filesystem found on ATA drive 0 (drive C:)"
            }
            DiskSource::AtaDrive0Install => {
                "Disk: ATA FAT16 filesystem found on install image, ATA drive 0 (drive C:)"
            }
            DiskSource::AtaDrive1Install => {
                "Disk: ATA FAT16 filesystem found on install image, ATA drive 1 (drive C:)"
            }
            DiskSource::Usb => "Disk: USB FAT16 filesystem found (drive C:)",
            DiskSource::RamEmbedded => {
                "Disk: no FAT16 filesystem on ATA; using embedded RAM disk (changes lost on reboot)"
            }
        }
    }
}

/// One mounted filesystem candidate: the boxed block device and
/// where it came from.
pub struct Mount {
    /// The block device (already validated as FAT16).
    pub disk: Box<dyn Disk + Send>,
    /// Where it was found.
    pub source: DiskSource,
}

/// Probe one ATA drive for a FAT16 filesystem, first at sector 0 and
/// then at the install-image offset. Returns the mounted candidate on
/// success, `None` if the drive is absent or has no valid FAT16
/// filesystem at either location.
fn try_ata(drive: u8) -> Option<Mount> {
    let mut ata = AtaDisk::new(drive);
    if !ata.present() {
        return None;
    }
    let mut adapter = AtaDiskAdapter::new(ata);
    if Fat16::<AtaDiskAdapter>::is_fat16(&mut adapter) {
        let source = match drive {
            0 => DiskSource::AtaDrive0,
            _ => DiskSource::AtaDrive1,
        };
        return Some(Mount {
            disk: Box::new(adapter),
            source,
        });
    }
    // No FAT at sector 0: try the install-image offset. Note the
    // adapter is moved into the OffsetDisk here; the offset window is
    // validated against the BPB before any write can happen.
    let mut off = OffsetDisk::new(adapter, INSTALL_FAT_LBA, TOTAL_SECTORS);
    if Fat16::<OffsetDisk<AtaDiskAdapter>>::is_fat16(&mut off) {
        let source = match drive {
            0 => DiskSource::AtaDrive0Install,
            _ => DiskSource::AtaDrive1Install,
        };
        return Some(Mount {
            disk: Box::new(off),
            source,
        });
    }
    None
}

/// Probe one USB mass-storage device for a FAT16 filesystem, first at
/// sector 0 and then at the install-image offset.
fn try_usb(disk: UsbMassStorage<'static>) -> Option<Mount> {
    let mut disk = disk;
    if Fat16::<UsbMassStorage>::is_fat16(&mut disk) {
        return Some(Mount {
            disk: Box::new(disk),
            source: DiskSource::Usb,
        });
    }
    let mut off = OffsetDisk::new(disk, INSTALL_FAT_LBA, TOTAL_SECTORS);
    if Fat16::<OffsetDisk<UsbMassStorage>>::is_fat16(&mut off) {
        return Some(Mount {
            disk: Box::new(off),
            source: DiskSource::Usb,
        });
    }
    None
}

/// Probe every device and return the filesystems to mount, in drive
/// order: the first entry becomes C:, the next USB entries become
/// UA: and UB:. At most one ATA filesystem (the first hit) and at
/// most two USB filesystems are returned; the list is capped at
/// three entries. If nothing is found, the single entry is the
/// embedded RAM disk.
pub fn select_disks(usb_disks: Vec<UsbMassStorage<'static>>) -> Vec<Mount> {
    let mut mounts: Vec<Mount> = Vec::new();

    // ATA first: drive 1, then drive 0. At most one ATA filesystem.
    if let Some(m) = try_ata(1) {
        mounts.push(m);
    } else if let Some(m) = try_ata(0) {
        mounts.push(m);
    }

    // Then USB, in enumeration (port) order.
    for disk in usb_disks {
        if mounts.len() >= 3 {
            break;
        }
        if let Some(m) = try_usb(disk) {
            mounts.push(m);
        }
    }

    if mounts.is_empty() {
        mounts.push(Mount {
            disk: Box::new(make_ram_disk()),
            source: DiskSource::RamEmbedded,
        });
    }

    mounts
}

/// The full FAT disk image, compiled into the kernel. Built by
/// `tools/mkfat` (`disk/fat.img`) before the kernel compiles — see
/// `build.sh`. The RAM-disk fallback mounts this image in memory.
pub const FAT_IMG: &[u8] = include_bytes!("../../../disk/fat.img");

/// Seed files for the RAM disk fallback-of-last-resort (used only if
/// the embedded image somehow fails to mount — e.g. a stale build).
pub const README_TXT: &[u8] = b"CCPM64 -- Concurrent DOS, native 64-bit\r\n\r\nCommands: DIR CD MD RD TYPE DEL REN COPY CLS TASK RUN KILL HELP VER BYE\r\nPrograms: TICK (RUN TICK, then KILL it), FILEDEMO\r\n";
pub const TICK_BIN: &[u8] = include_bytes!("../../../disk/tick.bin");
pub const FILEDEMO_BIN: &[u8] = include_bytes!("../../../disk/filedemo.bin");

/// Create a RAM disk from the embedded FAT image. If the image does
/// not mount (stale or corrupt build), fall back to formatting a fresh
/// RAM disk and seeding the files individually instead.
pub fn make_ram_disk() -> RamDisk {
    let mut ram = RamDisk::from_bytes(FAT_IMG.to_vec());
    let ok = {
        let mut fs = Fat16::new(&mut ram);
        fs.mount().is_ok()
    };
    if ok {
        return ram;
    }
    // Fallback: fresh format + seed files.
    let mut ram = RamDisk::new(DISK_SIZE as usize);
    {
        let mut fs = Fat16::new(&mut ram);
        fs.format().expect("RAM disk format failed");
        fs.mount().expect("RAM disk mount failed");
        fs.write_file("/README.TXT", README_TXT)
            .expect("seed README.TXT failed");
        fs.write_file("/TICK.BIN", TICK_BIN)
            .expect("seed TICK.BIN failed");
        fs.write_file("/FILEDEMO.BIN", FILEDEMO_BIN)
            .expect("seed FILEDEMO.BIN failed");
    }
    ram
}

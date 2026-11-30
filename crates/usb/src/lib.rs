#![no_std]
//! USB host stack for CCPM64: UHCI (USB 1.1) host-controller driver,
//! USB enumeration, Mass Storage Bulk-Only Transport (BOT), and SCSI,
//! exposing USB flash drives as [`fatfs::Disk`] implementations.
//!
//! Library crate, `no_std` + `alloc`. It compiles for the host (so
//! `cargo test` can exercise the pure logic: descriptor parsing, CBW/CSW
//! framing, SCSI CDB construction, TD/QH bit construction) and for
//! `x86_64-unknown-none` (nightly). The hardware paths ([`Uhci::init`],
//! [`Uhci::enumerate`], and everything that touches I/O ports or DMA)
//! only *compile* on the host; actually running them requires real x86
//! hardware (or QEMU) with a UHCI controller, ring 0 / port-I/O
//! permission, and the DMA memory described below.
//!
//! Modules:
//! * [`pci`] — PCI config-space scan for a UHCI controller
//!   ([`pci::find_uhci`]).
//! * [`uhci`] — UHCI registers, frame list, queue heads / transfer
//!   descriptors, control and bulk transfers ([`uhci::Uhci`]).
//! * [`descriptors`] — USB device / configuration descriptor parsing.
//! * [`bot`] — Bulk-Only Transport: CBW / CSW framing.
//! * [`scsi`] — SCSI CDB builders (INQUIRY, READ CAPACITY, READ(10),
//!   WRITE(10)) and capacity parsing.
//! * [`storage`] — [`storage::UsbMassStorage`], the [`fatfs::Disk`]
//!   implementation for one enumerated USB stick.
//!
//! # Memory model (read this before integrating)
//!
//! The UHCI hardware reads the frame list, queue heads (QHs), transfer
//! descriptors (TDs), and data buffers **by physical address**, via DMA.
//! This crate therefore never allocates DMA-visible memory itself. The
//! caller provides, and keeps alive for as long as the [`Uhci`] lives:
//!
//! 1. A `&mut [u32; 1024]` frame list, **4 KiB aligned**. Use the
//!    [`uhci::FrameList`] helper (`#[repr(align(4096))]`).
//! 2. A DMA pool, `&mut [u8]`, **page-aligned, 64 KiB recommended**
//!    ([`uhci::DMA_POOL_SIZE`], [`uhci::DmaPoolBuffer`] helper). Minimum
//!    8 KiB: one 512-byte sector plus TD/CBW/CSW scratch. The pool is a
//!    bump allocator for QHs, TDs, and transfer buffers; it is scratch
//!    between transfers, except for the single control/bulk QH allocated
//!    once at [`Uhci::new`].
//! 3. `phys_mem_offset: u64`, so virtual addresses can be translated to
//!    physical ones: `phys = virt - phys_mem_offset`. In the CCPM64
//!    kernel this is `boot_info.physical_memory_offset` (the bootloader
//!    maps all of physical memory at that offset). If the kernel ever
//!    ran with an identity map, the offset is 0.
//!
//! Every link/buffer pointer written into a TD or QH is a physical
//! address computed with that translation. [`Uhci::new`] rejects a
//! misaligned frame list, a misaligned pool, or a translation that does
//! not fit in 32 bits (UHCI is a 32-bit-DMA controller).
//!
//! # Kernel integration sketch
//!
//! ```ignore
//! use usb::{find_uhci, DmaPoolBuffer, FrameList, Uhci};
//! use fatfs::{Disk, Fat16};
//!
//! // Statics, so the DMA buffers live for the whole boot and never move.
//! static mut USB_FRAME_LIST: FrameList = FrameList::new();
//! static mut USB_DMA_POOL: DmaPoolBuffer = DmaPoolBuffer::new();
//!
//! // In kernel_main, after the heap exists (enumerate() allocates Vecs),
//! // with `phys_mem_offset` from BootInfo (as kernel_main already has it):
//! let io_base = find_uhci().expect("no UHCI controller");
//! let mut uhci = unsafe {
//!     Uhci::new(
//!         io_base,
//!         &mut USB_FRAME_LIST.0,
//!         &mut USB_DMA_POOL.0,
//!         phys_mem_offset,
//!     )
//! }.expect("USB DMA buffers unusable");
//! uhci.init().expect("UHCI bring-up failed");
//! let disks = uhci.enumerate(); // Vec<UsbMassStorage>, port order, max 2
//! for d in &disks {
//!     // d.address() -> 1 or 2, d.vendor_id(), d.product_id(),
//!     // d.vendor_string(), d.product_string(), d.num_sectors()
//! }
//! // Mount the first one as drive UA: (check it is FAT16 first, as
//! // kernel/src/disk.rs does for ATA):
//! let mut disk = disks.into_iter().next().expect("no USB mass-storage device");
//! assert!(Fat16::<UsbMassStorage>::is_fat16(&mut disk));
//! let mut fs = Fat16::new(&mut disk);
//! fs.mount().expect("USB disk is not FAT16");
//! ```
//!
//! Notes on that sketch:
//! * `find_uhci()` scans PCI bus 0 for base class `0x0C`, subclass
//!   `0x03`, prog-if `0x00` (UHCI), reads BAR4, and enables I/O space
//!   and bus mastering. QEMU's `piix3-usb` is normally at `00:01.2`, but
//!   the scan does not hardcode any slot.
//! * `enumerate()` returns one [`storage::UsbMassStorage`] per
//!   mass-storage device found (up to 2, one per root-hub port).
//!   Non-mass-storage devices are skipped. All storages share the one
//!   host controller through a lock, so two live USB disks (UA: and UB:)
//!   are safe: transfers are serialised, and no disk I/O ever runs in
//!   interrupt context (the driver only polls).
//! * Enumerate once at boot. Do not mix storages from two different
//!   `enumerate()` calls for the same physical device: each enumeration
//!   resets the ports and rebuilds per-device toggle state.
//! * The driver polls; there are no interrupts. A transfer that never
//!   completes returns [`UsbError::Timeout`] instead of hanging.
//!
//! # Known limits (v1)
//!
//! * UHCI only (USB 1.1 full-speed). No EHCI/xHCI, no low-speed devices
//!   (a low-speed device on a root-hub port is skipped), no hubs (only
//!   the two root-hub ports), no isochronous transfers.
//! * One host controller, up to 2 mass-storage devices.
//! * FAT16 with 512-byte sectors only: a device reporting any other
//!   block size is skipped at enumeration ([`UsbError::BadBlockSize`]).
//! * Single-sector `Disk` calls issue one SCSI READ(10)/WRITE(10) each;
//!   multi-sector transfers (up to 32 sectors per BOT command) are used
//!   only by the internal chunked helpers.
//! * QEMU-only so far: the driver has not been run against real hardware
//!   or a QEMU USB stick yet (see the crate README in the final report).

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod bot;
pub mod descriptors;
pub mod pci;
pub mod scsi;
pub mod storage;
pub mod uhci;

pub use bot::{BotError, Cbw, Csw, check_csw, parse_csw};
pub use descriptors::{config_total_length, find_mass_storage_interface, DeviceDescriptor, MassStorageInterface};
pub use pci::find_uhci;
pub use scsi::{
    cdb_inquiry, cdb_read10, cdb_read_capacity, cdb_test_unit_ready, cdb_write10, parse_capacity,
    scsi_cdb_len,
};
pub use storage::UsbMassStorage;
pub use uhci::{DmaPoolBuffer, FrameList, Uhci, DMA_POOL_SIZE};

/// Errors from USB operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbError {
    /// No UHCI controller was found by the PCI scan.
    NoController,
    /// BAR4 does not describe I/O space.
    BadBar,
    /// The frame list is not 4 KiB aligned, the DMA pool is not
    /// 16-byte aligned, or a virtual address does not translate to a
    /// 32-bit physical address with the given `phys_mem_offset`.
    BadAlignment,
    /// The DMA pool is too small, or a transfer does not fit in it.
    OutOfDmaMemory,
    /// A reset, transfer, or port enable did not finish in time.
    Timeout,
    /// The device stalled an endpoint (TD status STALLED bit).
    Stall,
    /// The host controller reported a transfer error (CRC/timeout,
    /// bitstuff, babble, data-buffer error, or NAK on completion).
    TransferFailed,
    /// Fewer bytes arrived than the transfer requested.
    ShortTransfer,
    /// A USB descriptor was malformed, truncated, or inconsistent.
    BadDescriptor,
    /// The device is not a Bulk-Only mass-storage device (or its
    /// INQUIRY peripheral device type is not direct-access).
    NotMassStorage,
    /// READ CAPACITY reported a block size other than 512 bytes; the
    /// offending size is carried here.
    BadBlockSize(u32),
    /// TEST UNIT READY never succeeded (device not ready).
    NotReady,
    /// LBA or transfer length is out of range.
    OutOfRange,
    /// A caller passed a buffer that is too small, a zero max-packet
    /// size, or another invalid argument.
    InvalidArgument,
    /// A Bulk-Only Transport framing error (see [`BotError`]).
    Bot(BotError),
}

impl From<BotError> for UsbError {
    fn from(e: BotError) -> Self {
        UsbError::Bot(e)
    }
}

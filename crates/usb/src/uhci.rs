//! UHCI host controller: registers, frame list, QHs/TDs, and
//! control/bulk transfers.
//!
//! This module only *compiles* on the host; running it requires a UHCI
//! controller, ring 0, and the caller-provided DMA memory described in
//! the [crate docs](crate).
//!
//! ## Register map (offsets from the I/O base returned by
//! [`crate::find_uhci`])
//!
//! | Offset | Register | Notes |
//! |--------|----------|-------|
//! | `0x00` | USBCMD   | RS (bit 0), HCRESET (bit 1), GRESET (bit 2), CF (bit 6), MaxPkt (bit 7) |
//! | `0x02` | USBSTS   | status bits, cleared by writing 1s |
//! | `0x04` | USBINTR  | 0: polling only, no interrupts |
//! | `0x06` | FRNUM    | 11-bit frame counter, advances 1/ms while running |
//! | `0x08` | FLBASEADD| physical address of the 1024-entry frame list |
//! | `0x0C` | SOF      | start-of-frame timing, 64 |
//! | `0x10` | PORTSC1  | root-hub port 1 |
//! | `0x12` | PORTSC2  | root-hub port 2 |
//!
//! ## Schedule
//!
//! One control/bulk QH is linked from every frame-list entry. Each
//! transfer builds a TD chain in the DMA pool, points the QH's element
//! link at it, and polls the TDs' Active bits. When the chain finishes
//! the QH element link is terminated and the driver waits two frames
//! before the DMA memory is reused, so the controller can never be
//! caught mid-traversal over freed TDs. On a timeout the TDs are first
//! deactivated (Active bit cleared) before unlinking, because the
//! controller retries NAKed TDs forever on its own.
//!
//! ## TD status bits (UHCI spec)
//!
//! Bit 23 Active; bit 22 Stalled; bit 21 Data Buffer Error; bit 20
//! Babble; bit 19 NAK; bit 18 CRC/Timeout; bit 17 Bitstuff; bits 27..28
//! error counter (set to 3, i.e. three retries); bit 29 Short Packet
//! Detect (set on IN TDs so a short packet ends the chain cleanly);
//! bits 0..10 actual length. The error counter lives in bits 27..28,
//! not in the low error-status bits.

use alloc::vec::Vec;
use core::marker::PhantomData;
use core::ptr;
use spin::Mutex;
use x86_64::instructions::port::Port;

use crate::storage::UsbMassStorage;
use crate::UsbError;

/// USBCMD register offset.
pub const REG_USBCMD: u16 = 0x00;
/// USBSTS register offset.
pub const REG_USBSTS: u16 = 0x02;
/// USBINTR register offset.
pub const REG_USBINTR: u16 = 0x04;
/// FRNUM register offset.
pub const REG_FRNUM: u16 = 0x06;
/// FLBASEADD register offset.
pub const REG_FLBASEADD: u16 = 0x08;
/// SOF register offset.
pub const REG_SOF: u16 = 0x0C;
/// PORTSC1 register offset.
pub const REG_PORTSC1: u16 = 0x10;
/// PORTSC2 register offset.
pub const REG_PORTSC2: u16 = 0x12;

/// USBCMD: Run/Stop.
pub const USBCMD_RS: u16 = 1 << 0;
/// USBCMD: Host Controller Reset.
pub const USBCMD_HCRESET: u16 = 1 << 1;
/// USBCMD: Global Reset.
pub const USBCMD_GRESET: u16 = 1 << 2;
/// USBCMD: Configure Flag.
pub const USBCMD_CF: u16 = 1 << 6;
/// USBCMD: Max Packet (1 = 64-byte max packet).
pub const USBCMD_MAXP: u16 = 1 << 7;

/// PORTSC: Current Connect Status.
pub const PORTSC_CCS: u16 = 1 << 0;
/// PORTSC: Connect Status Change (write 1 to clear).
pub const PORTSC_CSC: u16 = 1 << 1;
/// PORTSC: Port Enabled.
pub const PORTSC_PED: u16 = 1 << 2;
/// PORTSC: Port Enable/Disable Change (write 1 to clear).
pub const PORTSC_PEDC: u16 = 1 << 3;
/// PORTSC: Low Speed Device Attached.
pub const PORTSC_LS: u16 = 1 << 8;
/// PORTSC: Port Reset.
pub const PORTSC_RESET: u16 = 1 << 9;

/// TD status: actual length mask (bits 0..10).
pub const TD_ACTLEN_MASK: u32 = 0x7FF;
/// TD status: Bitstuff Error (bit 17).
pub const TD_BITSTUFF: u32 = 1 << 17;
/// TD status: CRC/Timeout Error (bit 18).
pub const TD_CRCTIMEO: u32 = 1 << 18;
/// TD status: NAK Received (bit 19).
pub const TD_NAK: u32 = 1 << 19;
/// TD status: Babble Detected (bit 20).
pub const TD_BABBLE: u32 = 1 << 20;
/// TD status: Data Buffer Error (bit 21).
pub const TD_DBUFERR: u32 = 1 << 21;
/// TD status: Stalled (bit 22).
pub const TD_STALLED: u32 = 1 << 22;
/// TD status: Active (bit 23).
pub const TD_ACTIVE: u32 = 1 << 23;
/// TD status: Interrupt On Complete (bit 24).
pub const TD_IOC: u32 = 1 << 24;
/// TD status: Low Speed Device (bit 26).
pub const TD_LS: u32 = 1 << 26;
/// TD status: error counter, 3 retries (bits 27..28).
pub const TD_C_ERR: u32 = 3 << 27;
/// TD status: Short Packet Detect (bit 29).
pub const TD_SPD: u32 = 1 << 29;
/// TD status bits that mean the transfer failed outright.
pub const TD_ERR_BITS: u32 = TD_BITSTUFF | TD_CRCTIMEO | TD_NAK | TD_BABBLE | TD_DBUFERR;

/// Token PIDs.
pub const PID_OUT: u8 = 0xE1;
/// Token PID for IN transfers.
pub const PID_IN: u8 = 0x69;
/// Token PID for SETUP transfers.
pub const PID_SETUP: u8 = 0x2D;

/// Poll iterations while waiting for a TD chain to finish. Each
/// iteration is a few volatile reads, so this is on the order of a
/// second on typical hardware.
pub const TD_POLL_TIMEOUT: u32 = 50_000_000;

/// Recommended DMA pool size (64 KiB). Minimum is
/// [`MIN_DMA_POOL_SIZE`].
pub const DMA_POOL_SIZE: usize = 64 * 1024;
/// Minimum DMA pool size (8 KiB): one sector plus TD/CBW/CSW scratch.
pub const MIN_DMA_POOL_SIZE: usize = 8 * 1024;

/// Caller-owned frame list: 1024 entries, 4 KiB aligned. Every entry
/// points at the single control/bulk QH once [`Uhci::init`] runs.
#[repr(align(4096))]
pub struct FrameList(pub [u32; 1024]);

impl FrameList {
    /// Zeroed frame list. `const`, so it can initialise a `static`.
    pub const fn new() -> Self {
        Self([0; 1024])
    }
}

/// Caller-owned DMA pool buffer: 64 KiB, page aligned. Holds the QH,
/// TDs, and transfer buffers. See the [crate docs](crate) memory model.
#[repr(align(4096))]
pub struct DmaPoolBuffer(pub [u8; DMA_POOL_SIZE]);

impl DmaPoolBuffer {
    /// Zeroed pool. `const`, so it can initialise a `static`.
    pub const fn new() -> Self {
        Self([0; DMA_POOL_SIZE])
    }
}

/// Translate a virtual address to a 32-bit physical address:
/// `phys = virt - phys_mem_offset`. UHCI is a 32-bit-DMA controller,
/// so anything that does not fit in 32 bits is an error.
pub(crate) fn phys_of(virt: u64, phys_mem_offset: u64) -> Result<u32, UsbError> {
    let phys = virt
        .checked_sub(phys_mem_offset)
        .ok_or(UsbError::BadAlignment)?;
    if phys > u32::MAX as u64 {
        return Err(UsbError::BadAlignment);
    }
    Ok(phys as u32)
}

/// Bump allocator over the caller-provided DMA pool. Allocations are
/// never freed individually; callers take a [`DmaPool::checkpoint`]
/// before a transfer and [`DmaPool::restore`] it afterwards. The QH
/// allocated at [`Uhci::new`] is the only permanent allocation.
pub(crate) struct DmaPool<'a> {
    base_virt: u64,
    base_phys: u32,
    phys_mem_offset: u64,
    len: usize,
    used: usize,
    _marker: PhantomData<&'a mut [u8]>,
}

/// One DMA allocation: virtual address (for the CPU) and physical
/// address (for TD/QH pointers).
#[derive(Clone, Copy, Debug)]
pub(crate) struct DmaAlloc {
    pub virt: u64,
    pub phys: u32,
}

impl<'a> DmaPool<'a> {
    pub(crate) fn new(buf: &'a mut [u8], phys_mem_offset: u64) -> Result<Self, UsbError> {
        let virt = buf.as_mut_ptr() as u64;
        if virt % 16 != 0 {
            return Err(UsbError::BadAlignment);
        }
        let phys = phys_of(virt, phys_mem_offset)?;
        Ok(Self {
            base_virt: virt,
            base_phys: phys,
            phys_mem_offset,
            len: buf.len(),
            used: 0,
            _marker: PhantomData,
        })
    }

    pub(crate) fn alloc(&mut self, size: usize, align: usize) -> Option<DmaAlloc> {
        debug_assert!(align.is_power_of_two());
        let aligned = self.used.next_multiple_of(align);
        let end = aligned.checked_add(size)?;
        if end > self.len {
            return None;
        }
        self.used = end;
        Some(DmaAlloc {
            virt: self.base_virt + aligned as u64,
            phys: self.base_phys.wrapping_add(aligned as u32),
        })
    }

    pub(crate) fn checkpoint(&self) -> usize {
        self.used
    }

    pub(crate) fn restore(&mut self, cp: usize) {
        self.used = cp;
    }

    #[allow(dead_code)]
    pub(crate) fn free_bytes(&self) -> usize {
        self.len - self.used
    }

    #[allow(dead_code)]
    pub(crate) fn virt_to_phys(&self, virt: u64) -> Result<u32, UsbError> {
        phys_of(virt, self.phys_mem_offset)
    }
}

/// Copy bytes from normal memory into a DMA buffer.
unsafe fn dma_write(alloc_virt: u64, data: &[u8]) {
    ptr::copy_nonoverlapping(data.as_ptr(), alloc_virt as *mut u8, data.len());
}

/// Copy bytes out of a DMA buffer into normal memory.
unsafe fn dma_read(alloc_virt: u64, out: &mut [u8]) {
    ptr::copy_nonoverlapping(alloc_virt as *const u8, out.as_mut_ptr(), out.len());
}

/// A UHCI Transfer Descriptor: 32 bytes, 16-byte aligned.
///
/// ```text
/// +0 link pointer, +4 status, +8 token, +12 buffer pointer, +16..32 reserved
/// ```
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct Td {
    /// Link pointer: physical address of the next TD/QH, or 1 to
    /// terminate. Bit 0 terminate, bit 1 QH-select, bit 2 depth-first.
    pub link: u32,
    /// Status: Active (bit 23), error counter (bits 27..28), error bits
    /// (17..22), actual length (bits 0..10).
    pub status: u32,
    /// Token: PID (bits 0..7), device address (8..14), endpoint
    /// (15..18), data toggle (bit 19), max length - 1 (bits 21..31).
    pub token: u32,
    /// Physical address of the data buffer.
    pub buffer: u32,
    /// Reserved, must be zero.
    pub reserved: [u32; 4],
}

/// A UHCI Queue Head: 32 bytes, 16-byte aligned.
///
/// ```text
/// +0 head link pointer, +4 element link pointer, +8..32 reserved
/// ```
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct Qh {
    /// Head link pointer: terminate (1) — this is the only QH.
    pub head_link: u32,
    /// Element link pointer: physical address of the first TD of the
    /// transfer currently running, or 1 to terminate.
    pub element_link: u32,
    /// Reserved, must be zero.
    pub reserved: [u32; 6],
}

const _: () = assert!(core::mem::size_of::<Td>() == 32);
const _: () = assert!(core::mem::size_of::<Qh>() == 32);
const _: () = assert!(core::mem::align_of::<Td>() == 16);
const _: () = assert!(core::mem::align_of::<Qh>() == 16);

/// Build a TD link pointer: the physical address of the next TD
/// (bits 1..2 clear: TD, breadth-first), or 1 to terminate.
pub fn td_link_pointer(phys: u32, terminate: bool) -> u32 {
    if terminate {
        1
    } else {
        phys & !0xF
    }
}

/// Build a QH link pointer (used for frame-list entries pointing at
/// the QH): the physical address with the QH-select bit (bit 1) set,
/// or 1 to terminate.
pub fn qh_link_pointer(phys: u32, terminate: bool) -> u32 {
    if terminate {
        1
    } else {
        (phys & !0xF) | (1 << 1)
    }
}

/// Build a TD token word. `len` is the transfer length in bytes
/// (max 2048); the max-length field holds `len - 1`, and a zero-length
/// transfer encodes `0x7FF`. Pure function, host-testable.
pub fn td_token(pid: u8, address: u8, endpoint: u8, toggle: bool, len: usize) -> u32 {
    let max_len = if len == 0 {
        0x7FF
    } else {
        ((len - 1) & 0x7FF) as u32
    };
    (pid as u32)
        | (((address & 0x7F) as u32) << 8)
        | (((endpoint & 0x0F) as u32) << 15)
        | ((toggle as u32) << 19)
        | (max_len << 21)
}

/// Initial TD status word: Active, error counter 3.
pub fn td_initial_status() -> u32 {
    TD_ACTIVE | TD_C_ERR
}

/// An 8-byte USB setup packet (standard device request).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupPacket(pub [u8; 8]);

impl SetupPacket {
    /// `request_type` (direction / type / recipient), `request`,
    /// `value`, `index`, `length` — all little-endian on the wire.
    pub const fn new(
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
    ) -> Self {
        Self([
            request_type,
            request,
            value as u8,
            (value >> 8) as u8,
            index as u8,
            (index >> 8) as u8,
            length as u8,
            (length >> 8) as u8,
        ])
    }

    /// GET_DESCRIPTOR (device-to-host, standard, device recipient).
    /// `desc_type`: 1 = device, 2 = configuration.
    pub fn get_descriptor(desc_type: u8, index: u8, length: u16) -> Self {
        Self::new(0x80, 0x06, ((desc_type as u16) << 8) | index as u16, 0, length)
    }

    /// SET_ADDRESS (host-to-device, standard, device recipient).
    pub fn set_address(address: u8) -> Self {
        Self::new(0x00, 0x05, address as u16, 0, 0)
    }

    /// SET_CONFIGURATION (host-to-device, standard, device recipient).
    pub fn set_configuration(value: u8) -> Self {
        Self::new(0x00, 0x09, value as u16, 0, 0)
    }

    /// CLEAR_FEATURE(ENDPOINT_HALT) (host-to-device, standard,
    /// endpoint recipient) — used to clear a stall on `endpoint`.
    pub fn clear_feature_endpoint(endpoint: u8) -> Self {
        Self::new(0x02, 0x01, 0, endpoint as u16, 0)
    }

    /// The `wLength` field: how many data bytes the transfer carries.
    pub fn length(&self) -> u16 {
        u16::from_le_bytes([self.0[6], self.0[7]])
    }

    /// True when the data stage is device-to-host (bmRequestType bit 7).
    pub fn data_in(&self) -> bool {
        self.0[0] & 0x80 != 0
    }
}

/// Per-device addressing state: USB address, control max packet size,
/// bulk endpoints, and the data toggles (one per endpoint direction;
/// the control toggle is per-transfer and always restarts at 0 for
/// SETUP).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceState {
    /// USB address assigned by SET_ADDRESS (0 before enumeration).
    pub address: u8,
    /// Control endpoint max packet size, from the device descriptor.
    pub max_packet0: u16,
    /// Bulk-IN endpoint address (e.g. `0x81`).
    pub bulk_in_ep: u8,
    /// Bulk-OUT endpoint address (e.g. `0x02`).
    pub bulk_out_ep: u8,
    /// Bulk-IN max packet size.
    pub bulk_in_max: u16,
    /// Bulk-OUT max packet size.
    pub bulk_out_max: u16,
    /// Next data toggle for bulk-IN.
    pub bulk_in_toggle: bool,
    /// Next data toggle for bulk-OUT.
    pub bulk_out_toggle: bool,
    /// Interface number of the mass-storage interface (for the
    /// Bulk-Only Mass Storage Reset class request).
    pub interface: u8,
}

impl DeviceState {
    /// Fresh state for a device at address 0 (before SET_ADDRESS),
    /// with the default 8-byte control max packet size.
    pub fn new(address: u8, max_packet0: u16) -> Self {
        Self {
            address,
            max_packet0,
            bulk_in_ep: 0,
            bulk_out_ep: 0,
            bulk_in_max: 0,
            bulk_out_max: 0,
            bulk_in_toggle: false,
            bulk_out_toggle: false,
            interface: 0,
        }
    }
}

/// One TD of a chain to execute: PID, target, toggle, DMA buffer.
struct TdDesc {
    pid: u8,
    address: u8,
    endpoint: u8,
    toggle: bool,
    buf_phys: u32,
    len: usize,
}

/// The UHCI host controller's mutable state. Shared between the
/// [`Uhci`] handle and every [`UsbMassStorage`] through a
/// [`Mutex`], so several live USB disks serialise on the one
/// controller. All transfer methods live here and take `&mut self`;
/// callers lock the mutex for the duration of one transfer (or one
/// enumeration).
pub(crate) struct UhciCore<'a> {
    io_base: u16,
    frame_list: &'a mut [u32; 1024],
    frame_list_phys: u32,
    dma: DmaPool<'a>,
    phys_mem_offset: u64,
    qh_virt: u64,
    qh_phys: u32,
    running: bool,
    next_tag: u32,
}

impl<'a> UhciCore<'a> {
    pub(crate) fn new(
        io_base: u16,
        frame_list: &'a mut [u32; 1024],
        dma_pool: &'a mut [u8],
        phys_mem_offset: u64,
    ) -> Result<Self, UsbError> {
        let fl_virt = frame_list.as_mut_ptr() as u64;
        if fl_virt % 4096 != 0 {
            return Err(UsbError::BadAlignment);
        }
        let frame_list_phys = phys_of(fl_virt, phys_mem_offset)?;
        if dma_pool.len() < MIN_DMA_POOL_SIZE {
            return Err(UsbError::OutOfDmaMemory);
        }
        let mut dma = DmaPool::new(dma_pool, phys_mem_offset)?;
        // The single control/bulk QH: permanent allocation, never freed.
        let qh = dma
            .alloc(core::mem::size_of::<Qh>(), 16)
            .ok_or(UsbError::OutOfDmaMemory)?;
        unsafe {
            let p = qh.virt as *mut Qh;
            ptr::write_volatile(
                p,
                Qh {
                    head_link: 1,
                    element_link: 1,
                    reserved: [0; 6],
                },
            );
        }
        Ok(Self {
            io_base,
            frame_list,
            frame_list_phys,
            dma,
            phys_mem_offset,
            qh_virt: qh.virt,
            qh_phys: qh.phys,
            running: false,
            next_tag: 1,
        })
    }

    // ---- Port I/O ----

    fn write_u8(&self, off: u16, value: u8) {
        let mut p: Port<u8> = Port::new(self.io_base + off);
        unsafe { p.write(value) };
    }

    fn read_u16(&self, off: u16) -> u16 {
        let mut p: Port<u16> = Port::new(self.io_base + off);
        unsafe { p.read() }
    }

    fn write_u16(&self, off: u16, value: u16) {
        let mut p: Port<u16> = Port::new(self.io_base + off);
        unsafe { p.write(value) };
    }

    fn write_u32(&self, off: u16, value: u32) {
        let mut p: Port<u32> = Port::new(self.io_base + off);
        unsafe { p.write(value) };
    }

    fn port_read(&self, port: u8) -> u16 {
        self.read_u16(if port == 0 { REG_PORTSC1 } else { REG_PORTSC2 })
    }

    fn port_write(&self, port: u8, value: u16) {
        self.write_u16(if port == 0 { REG_PORTSC1 } else { REG_PORTSC2 }, value);
    }

    // ---- Delays ----

    /// Approximate millisecond delay by busy-looping. Only used before
    /// the controller is running (the frame counter is not advancing
    /// yet). Overshoot is safe here: every use is a minimum wait.
    fn delay_ms_spin(ms: u32) {
        const SPIN_LOOPS_PER_MS: u32 = 100_000;
        for _ in 0..ms.saturating_mul(SPIN_LOOPS_PER_MS) {
            core::hint::spin_loop();
        }
    }

    /// Millisecond delay. While the controller runs, the frame counter
    /// (FRNUM) advances once per millisecond, so this waits for real
    /// frames; before start it falls back to a busy loop. `ms` must be
    /// < 2048 (the frame counter is 11 bits).
    pub(crate) fn delay_ms(&self, ms: u32) {
        if ms == 0 {
            return;
        }
        if !self.running {
            Self::delay_ms_spin(ms);
            return;
        }
        let start = self.read_u16(REG_FRNUM) & 0x7FF;
        let mut guard = 0u32;
        loop {
            let cur = self.read_u16(REG_FRNUM) & 0x7FF;
            if ((cur.wrapping_sub(start)) & 0x7FF) >= ms as u16 {
                break;
            }
            guard += 1;
            if guard > 20_000_000 {
                break;
            }
            core::hint::spin_loop();
        }
    }

    // ---- Bring-up ----

    /// Bring the controller up: HCRESET, global reset (~10 ms),
    /// frame-list base, FRNUM 0, no interrupts, SOF 64, clear USBSTS,
    /// then Run with 64-byte max packet. See the module docs for the
    /// register order.
    pub(crate) fn init(&mut self) -> Result<(), UsbError> {
        self.write_u16(REG_USBCMD, USBCMD_HCRESET);
        let mut ok = false;
        for _ in 0..1_000_000 {
            if self.read_u16(REG_USBCMD) & USBCMD_HCRESET == 0 {
                ok = true;
                break;
            }
        }
        if !ok {
            return Err(UsbError::Timeout);
        }

        self.write_u16(REG_USBCMD, USBCMD_GRESET);
        Self::delay_ms_spin(10);
        self.write_u16(REG_USBCMD, 0);

        let qh_link = qh_link_pointer(self.qh_phys, false);
        for entry in self.frame_list.iter_mut() {
            *entry = qh_link;
        }
        self.write_u32(REG_FLBASEADD, self.frame_list_phys);
        self.write_u16(REG_FRNUM, 0);
        self.write_u16(REG_USBINTR, 0);
        self.write_u8(REG_SOF, 64);
        self.write_u16(REG_USBSTS, 0xFFFF);
        self.write_u16(REG_USBCMD, USBCMD_RS | USBCMD_CF | USBCMD_MAXP);
        self.running = true;
        Ok(())
    }

    /// Reset root-hub port `port` (0 or 1). Returns `Ok(false)` when
    /// nothing is connected, or when a low-speed device is attached
    /// (not supported by this driver); `Ok(true)` when the port is
    /// reset and enabled.
    pub(crate) fn reset_port(&mut self, port: u8) -> Result<bool, UsbError> {
        let v = self.port_read(port);
        if v & PORTSC_CCS == 0 {
            return Ok(false);
        }
        if v & PORTSC_LS != 0 {
            return Ok(false);
        }
        self.port_write(port, v | PORTSC_RESET);
        self.delay_ms(50);
        let v = self.port_read(port);
        // Clear reset AND explicitly enable the port. QEMU's UHCI
        // (and the PIIX3 it models) does not set the enable bit
        // itself when reset completes: in hcd-uhci.c's
        // uhci_port_write, the enable bit comes only from the value
        // the guest writes (`port->ctrl |= val & ~READ_ONLY`), and
        // the reset path only resets the attached device. A driver
        // that waits for the controller to enable the port waits
        // forever.
        self.port_write(port, (v & !PORTSC_RESET) | PORTSC_PED);
        for _ in 0..1000 {
            if self.port_read(port) & PORTSC_PED != 0 {
                break;
            }
            self.delay_ms(1);
        }
        let v = self.port_read(port);
        if v & PORTSC_PED == 0 {
            return Err(UsbError::Timeout);
        }
        // Clear the connect / enable status-change bits (write 1s).
        self.port_write(port, v | PORTSC_CSC | PORTSC_PEDC);
        Ok(true)
    }

    // ---- TD chain execution ----

    fn phys_to_virt(&self, phys: u32) -> u64 {
        phys as u64 + self.phys_mem_offset
    }

    fn td_status(&self, td_phys: u32) -> u32 {
        unsafe {
            let p = self.phys_to_virt(td_phys) as *const Td;
            ptr::read_volatile(ptr::addr_of!((*p).status))
        }
    }

    fn td_set_status(&self, td_phys: u32, status: u32) {
        unsafe {
            let p = self.phys_to_virt(td_phys) as *mut Td;
            ptr::write_volatile(ptr::addr_of_mut!((*p).status), status);
        }
    }

    fn qh_set_element(&self, phys: u32) {
        unsafe {
            let p = self.qh_virt as *mut Qh;
            ptr::write_volatile(ptr::addr_of_mut!((*p).element_link), phys);
        }
    }

    /// Unlink the QH (element link = terminate) and wait two frames,
    /// so the controller has passed the QH before the TD memory is
    /// reused.
    fn finish_chain(&self) {
        self.qh_set_element(1);
        self.delay_ms(2);
    }

    /// Execute a TD chain and return each TD's actual length.
    /// TD memory is freed (checkpoint restored) on return, success or
    /// failure; the caller's data buffers live outside the chain's
    /// checkpoint and are untouched.
    fn run_chain(&mut self, descs: &[TdDesc]) -> Result<Vec<u16>, UsbError> {
        if descs.is_empty() {
            return Ok(Vec::new());
        }
        let cp = self.dma.checkpoint();
        let result = self.run_chain_inner(descs);
        self.dma.restore(cp);
        result
    }

    fn run_chain_inner(&mut self, descs: &[TdDesc]) -> Result<Vec<u16>, UsbError> {
        let mut td_phys: Vec<u32> = Vec::new();
        for _ in descs {
            let a = self
                .dma
                .alloc(core::mem::size_of::<Td>(), 16)
                .ok_or(UsbError::OutOfDmaMemory)?;
            td_phys.push(a.phys);
        }
        for (i, d) in descs.iter().enumerate() {
            let link = if i + 1 < descs.len() {
                td_link_pointer(td_phys[i + 1], false)
            } else {
                1
            };
            let mut status = td_initial_status();
            if d.pid == PID_IN {
                status |= TD_SPD;
            }
            let td = Td {
                link,
                status,
                token: td_token(d.pid, d.address, d.endpoint, d.toggle, d.len),
                buffer: d.buf_phys,
                reserved: [0; 4],
            };
            unsafe {
                let p = self.phys_to_virt(td_phys[i]) as *mut Td;
                ptr::write_volatile(p, td);
            }
        }
        // Hand the chain to the controller.
        self.qh_set_element(td_phys[0]);

        let mut done = false;
        for _ in 0..TD_POLL_TIMEOUT {
            if td_phys.iter().all(|&p| self.td_status(p) & TD_ACTIVE == 0) {
                done = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !done {
            // Abort: deactivate any TD the controller may still be
            // retrying (e.g. a NAK loop), unlink, let it pass the QH.
            for &p in &td_phys {
                let st = self.td_status(p);
                self.td_set_status(p, st & !TD_ACTIVE);
            }
            self.finish_chain();
            return Err(UsbError::Timeout);
        }
        let mut actual: Vec<u16> = Vec::new();
        for &p in &td_phys {
            let st = self.td_status(p);
            if st & TD_STALLED != 0 {
                self.finish_chain();
                return Err(UsbError::Stall);
            }
            if st & TD_ERR_BITS != 0 {
                self.finish_chain();
                return Err(UsbError::TransferFailed);
            }
            // The controller writes the actual length minus one
            // (QEMU: `(len - 1) & 0x7ff`); 0x7FF means zero bytes.
            // Our TDs never request 2048 bytes, so there is no
            // ambiguity with a full 2048-byte transfer.
            let raw = (st & TD_ACTLEN_MASK) as u16;
            actual.push(if raw == TD_ACTLEN_MASK as u16 {
                0
            } else {
                raw + 1
            });
        }
        self.finish_chain();
        Ok(actual)
    }

    // ---- Control transfers ----

    /// Run a control transfer: SETUP TD (toggle 0), DATA TDs chunked
    /// by `dev.max_packet0` (toggles alternating from 1), STATUS TD
    /// (opposite direction, zero-length, toggle 1). For a data-IN
    /// transfer returns the number of bytes actually read (the sum of
    /// the data TDs' actual lengths); otherwise returns 0. `data` must
    /// hold at least `setup.length()` bytes when the setup packet has a
    /// data stage.
    pub(crate) fn control_transfer(
        &mut self,
        dev: &DeviceState,
        setup: &SetupPacket,
        data: Option<&mut [u8]>,
    ) -> Result<usize, UsbError> {
        let data_in = setup.data_in();
        let wlen = setup.length() as usize;
        if wlen > 0 {
            match &data {
                Some(d) if d.len() >= wlen => {}
                _ => return Err(UsbError::InvalidArgument),
            }
        }
        let cp = self.dma.checkpoint();
        let result = self.control_transfer_inner(dev, setup, data, data_in, wlen);
        self.dma.restore(cp);
        result
    }

    fn control_transfer_inner(
        &mut self,
        dev: &DeviceState,
        setup: &SetupPacket,
        data: Option<&mut [u8]>,
        data_in: bool,
        wlen: usize,
    ) -> Result<usize, UsbError> {
        let setup_alloc = self
            .dma
            .alloc(8, 8)
            .ok_or(UsbError::OutOfDmaMemory)?;
        unsafe { dma_write(setup_alloc.virt, &setup.0) };
        let data_alloc = if wlen > 0 {
            Some(self.dma.alloc(wlen, 8).ok_or(UsbError::OutOfDmaMemory)?)
        } else {
            None
        };
        if !data_in {
            if let (Some(d), Some(a)) = (data.as_deref(), data_alloc) {
                unsafe { dma_write(a.virt, &d[..wlen]) };
            }
        }
        let mut descs: Vec<TdDesc> = Vec::new();
        descs.push(TdDesc {
            pid: PID_SETUP,
            address: dev.address,
            endpoint: 0,
            toggle: false,
            buf_phys: setup_alloc.phys,
            len: 8,
        });
        let mut toggle = true;
        if let Some(a) = data_alloc {
            let mut off = 0usize;
            while off < wlen {
                let chunk = core::cmp::min(dev.max_packet0 as usize, wlen - off);
                if chunk == 0 {
                    return Err(UsbError::InvalidArgument);
                }
                descs.push(TdDesc {
                    pid: if data_in { PID_IN } else { PID_OUT },
                    address: dev.address,
                    endpoint: 0,
                    toggle,
                    buf_phys: a.phys.wrapping_add(off as u32),
                    len: chunk,
                });
                toggle = !toggle;
                off += chunk;
            }
        }
        descs.push(TdDesc {
            pid: if data_in { PID_OUT } else { PID_IN },
            address: dev.address,
            endpoint: 0,
            toggle: true,
            buf_phys: 0,
            len: 0,
        });
        let actual = self.run_chain(&descs)?;
        if data_in {
            if let (Some(d), Some(a)) = (data, data_alloc) {
                // actual[0] is the SETUP TD, actual[last] the STATUS TD.
                let total: usize = actual[1..actual.len().saturating_sub(1)]
                    .iter()
                    .map(|&x| x as usize)
                    .sum();
                let n = core::cmp::min(total, d.len());
                unsafe { dma_read(a.virt, &mut d[..n]) };
                return Ok(total);
            }
        }
        Ok(0)
    }

    // ---- Bulk transfers ----

    /// Bulk-IN transfer into `buf`. Returns bytes actually read
    /// (short reads are possible; the per-endpoint toggle is advanced
    /// only past the TDs that actually executed).
    pub(crate) fn bulk_in(
        &mut self,
        dev: &mut DeviceState,
        buf: &mut [u8],
    ) -> Result<usize, UsbError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let cp = self.dma.checkpoint();
        let result = self.bulk_in_inner(dev, buf);
        self.dma.restore(cp);
        result
    }

    fn bulk_in_inner(
        &mut self,
        dev: &mut DeviceState,
        buf: &mut [u8],
    ) -> Result<usize, UsbError> {
        let alloc = self.dma.alloc(buf.len(), 8).ok_or(UsbError::OutOfDmaMemory)?;
        let mut descs: Vec<TdDesc> = Vec::new();
        let mut chunks: Vec<usize> = Vec::new();
        let mut toggle = dev.bulk_in_toggle;
        let mut off = 0usize;
        while off < buf.len() {
            let chunk = core::cmp::min(dev.bulk_in_max as usize, buf.len() - off);
            if chunk == 0 {
                return Err(UsbError::InvalidArgument);
            }
            descs.push(TdDesc {
                pid: PID_IN,
                address: dev.address,
                endpoint: dev.bulk_in_ep,
                toggle,
                buf_phys: alloc.phys.wrapping_add(off as u32),
                len: chunk,
            });
            chunks.push(chunk);
            toggle = !toggle;
            off += chunk;
        }
        let actual = self.run_chain(&descs)?;
        // A short packet ends the transfer: the first TD whose actual
        // length is below its chunk length is the last one that ran.
        let mut completed = actual.len();
        for (i, &a) in actual.iter().enumerate() {
            if (a as usize) < chunks[i] {
                completed = i + 1;
                break;
            }
        }
        let mut next = dev.bulk_in_toggle;
        for _ in 0..completed {
            next = !next;
        }
        dev.bulk_in_toggle = next;
        let total: usize = actual.iter().map(|&x| x as usize).sum();
        let n = core::cmp::min(total, buf.len());
        unsafe { dma_read(alloc.virt, &mut buf[..n]) };
        Ok(n)
    }

    /// Bulk-OUT transfer of `buf`. Updates the bulk-OUT toggle on
    /// success; on error the toggle is left alone (the BOT layer
    /// resets it after clearing a stall).
    pub(crate) fn bulk_out(&mut self, dev: &mut DeviceState, buf: &[u8]) -> Result<(), UsbError> {
        if buf.is_empty() {
            return Ok(());
        }
        let cp = self.dma.checkpoint();
        let result = self.bulk_out_inner(dev, buf);
        self.dma.restore(cp);
        result
    }

    fn bulk_out_inner(&mut self, dev: &mut DeviceState, buf: &[u8]) -> Result<(), UsbError> {
        let alloc = self.dma.alloc(buf.len(), 8).ok_or(UsbError::OutOfDmaMemory)?;
        unsafe { dma_write(alloc.virt, buf) };
        let mut descs: Vec<TdDesc> = Vec::new();
        let mut toggle = dev.bulk_out_toggle;
        let mut off = 0usize;
        while off < buf.len() {
            let chunk = core::cmp::min(dev.bulk_out_max as usize, buf.len() - off);
            if chunk == 0 {
                return Err(UsbError::InvalidArgument);
            }
            descs.push(TdDesc {
                pid: PID_OUT,
                address: dev.address,
                endpoint: dev.bulk_out_ep,
                toggle,
                buf_phys: alloc.phys.wrapping_add(off as u32),
                len: chunk,
            });
            toggle = !toggle;
            off += chunk;
        }
        self.run_chain(&descs)?;
        dev.bulk_out_toggle = toggle;
        Ok(())
    }

    // ---- Stall recovery ----

    /// CLEAR_FEATURE(ENDPOINT_HALT) on `endpoint`, and reset that
    /// endpoint's data toggle to 0 (the device resets its toggle too
    /// when the halt is cleared).
    pub(crate) fn clear_endpoint_halt(
        &mut self,
        dev: &mut DeviceState,
        endpoint: u8,
    ) -> Result<(), UsbError> {
        let setup = SetupPacket::clear_feature_endpoint(endpoint);
        self.control_transfer(dev, &setup, None)?;
        if endpoint == dev.bulk_in_ep {
            dev.bulk_in_toggle = false;
        }
        if endpoint == dev.bulk_out_ep {
            dev.bulk_out_toggle = false;
        }
        Ok(())
    }

    /// Bulk-Only Mass Storage Reset (class request `0xFF` to the
    /// interface), then reset both bulk toggles.
    pub(crate) fn mass_storage_reset(&mut self, dev: &mut DeviceState) -> Result<(), UsbError> {
        let setup = SetupPacket::new(0x21, 0xFF, 0, dev.interface as u16, 0);
        self.control_transfer(dev, &setup, None)?;
        dev.bulk_in_toggle = false;
        dev.bulk_out_toggle = false;
        Ok(())
    }

    /// Next BOT tag (incrementing, wrapping).
    pub(crate) fn next_tag(&mut self) -> u32 {
        let t = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1);
        t
    }
}

/// The UHCI host controller: the public handle. It owns the controller
/// state behind a [`Mutex`]; [`UsbMassStorage`] handles borrow that
/// mutex, so every live USB disk serialises its transfers on the one
/// controller. Construct with [`Uhci::new`], then [`Uhci::init`], then
/// [`Uhci::enumerate`].
pub struct Uhci<'a> {
    io_base: u16,
    inner: Mutex<UhciCore<'a>>,
}

impl<'a> Uhci<'a> {
    /// Create a controller for the I/O base found by
    /// [`crate::find_uhci`]. `frame_list` must be 4 KiB aligned,
    /// `dma_pool` page-aligned (64 KiB recommended, 8 KiB minimum),
    /// and both must stay alive and unmoved while this `Uhci` lives.
    /// Allocates the single control/bulk QH from the DMA pool. Does
    /// not touch the hardware.
    pub fn new(
        io_base: u16,
        frame_list: &'a mut [u32; 1024],
        dma_pool: &'a mut [u8],
        phys_mem_offset: u64,
    ) -> Result<Self, UsbError> {
        let core = UhciCore::new(io_base, frame_list, dma_pool, phys_mem_offset)?;
        Ok(Self {
            io_base,
            inner: Mutex::new(core),
        })
    }

    /// The I/O base address this controller was created with.
    pub fn io_base(&self) -> u16 {
        self.io_base
    }

    /// True once [`Uhci::init`] has started the controller.
    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    /// Bring the controller up (see [`UhciCore::init`]).
    pub fn init(&mut self) -> Result<(), UsbError> {
        self.inner.lock().init()
    }

    /// Enumerate mass-storage devices on the two root-hub ports, in
    /// port order (up to 2). Each returned [`UsbMassStorage`] shares
    /// this controller; non-mass-storage devices are skipped.
    pub fn enumerate(&'a mut self) -> Vec<UsbMassStorage<'a>> {
        let infos = self.inner.lock().enumerate_devices();
        let inner: &'a Mutex<UhciCore<'a>> = &self.inner;
        infos
            .into_iter()
            .map(|info| UsbMassStorage::from_enumerated(inner, info))
            .collect()
    }
}

#[cfg(test)]
impl<'a> Uhci<'a> {
    /// Test hook: the shared controller state, so tests can build a
    /// [`UsbMassStorage`] without hardware.
    pub(crate) fn inner_for_test(&self) -> &Mutex<UhciCore<'a>> {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn td_token_construction() {
        // SETUP, addr 1, ep 0, toggle 0, 8 bytes: 7 << 21 | 1 << 8 | 0x2D.
        assert_eq!(td_token(PID_SETUP, 1, 0, false, 8), 0x00E0_012D);
        // IN, addr 2, ep 1, toggle 1, 64 bytes.
        assert_eq!(td_token(PID_IN, 2, 1, true, 64), 0x07E8_8269);
        // OUT, addr 0, ep 2, toggle 0, 512 bytes: len-1 = 511.
        assert_eq!(td_token(PID_OUT, 0, 2, false, 512), 0x3FE1_00E1);
        // Zero-length: max-length field is 0x7FF.
        let t = td_token(PID_IN, 1, 0, true, 0);
        assert_eq!((t >> 21) & 0x7FF, 0x7FF);
        assert_eq!(t & 0xFF, PID_IN as u32);
        // Address is 7 bits, endpoint 4 bits.
        assert_eq!((td_token(PID_IN, 0xFF, 0xFF, false, 8) >> 8) & 0x7F, 0x7F);
        assert_eq!((td_token(PID_IN, 0, 0xFF, false, 8) >> 15) & 0x0F, 0x0F);
    }

    #[test]
    fn link_pointer_construction() {
        // TD -> TD: raw physical address, low nibble masked off.
        assert_eq!(td_link_pointer(0x1234_5000, false), 0x1234_5000);
        assert_eq!(td_link_pointer(0x1234_5003, false), 0x1234_5000);
        assert_eq!(td_link_pointer(0, true), 1);
        // TD/QH -> QH: QH-select bit (bit 1) set.
        assert_eq!(qh_link_pointer(0x1234_5000, false), 0x1234_5002);
        assert_eq!(qh_link_pointer(0, true), 1);
        // Frame-list entry pointing at a QH: terminate clear, QH bit set.
        let fl = qh_link_pointer(0x2000, false);
        assert_eq!(fl & 1, 0);
        assert_eq!(fl & (1 << 1), 1 << 1);
    }

    #[test]
    fn td_status_bits() {
        assert_eq!(TD_ACTIVE, 1 << 23);
        assert_eq!(TD_STALLED, 1 << 22);
        // Error counter is bits 27..28, value 3.
        assert_eq!(TD_C_ERR, 3 << 27);
        assert_eq!(td_initial_status(), TD_ACTIVE | TD_C_ERR);
        assert_eq!(TD_ACTLEN_MASK, 0x7FF);
        // Error bits are exactly 17..21 (stall, bit 22, is checked
        // separately).
        assert_eq!(TD_ERR_BITS, 0x1F << 17);
    }

    #[test]
    fn td_and_qh_layout() {
        assert_eq!(core::mem::size_of::<Td>(), 32);
        assert_eq!(core::mem::size_of::<Qh>(), 32);
        assert_eq!(core::mem::align_of::<Td>(), 16);
        assert_eq!(core::mem::align_of::<Qh>(), 16);
        // Offsets of the fields the hardware reads.
        assert_eq!(core::mem::offset_of!(Td, link), 0);
        assert_eq!(core::mem::offset_of!(Td, status), 4);
        assert_eq!(core::mem::offset_of!(Td, token), 8);
        assert_eq!(core::mem::offset_of!(Td, buffer), 12);
        assert_eq!(core::mem::offset_of!(Qh, head_link), 0);
        assert_eq!(core::mem::offset_of!(Qh, element_link), 4);
    }

    #[test]
    fn frame_list_and_pool_alignment() {
        let fl = FrameList::new();
        assert_eq!((&fl as *const FrameList as usize) % 4096, 0);
        assert_eq!(fl.0.len(), 1024);
        let pool = DmaPoolBuffer::new();
        assert_eq!((&pool as *const DmaPoolBuffer as usize) % 4096, 0);
        assert_eq!(pool.0.len(), DMA_POOL_SIZE);
        assert_eq!(DMA_POOL_SIZE, 64 * 1024);
    }

    #[test]
    fn phys_translation() {
        assert_eq!(phys_of(0x1_0000, 0), Ok(0x1_0000));
        assert_eq!(phys_of(0x1_0000, 0x1000), Ok(0xF000));
        // Underflow: virt below the offset.
        assert_eq!(phys_of(0x1000, 0x2000), Err(UsbError::BadAlignment));
        // Does not fit in 32 bits.
        assert_eq!(phys_of(0x1_0000_0000, 0), Err(UsbError::BadAlignment));
    }

    #[repr(align(16))]
    struct AlignedBuf([u8; 4096]);

    #[test]
    fn dma_pool_bump_allocation() {
        let mut raw = AlignedBuf([0; 4096]);
        // Host addresses are 64-bit, so the offset must map this buffer
        // into 32-bit physical space, as a real phys_mem_offset would.
        let base = raw.0.as_ptr() as u64;
        let mut pool = DmaPool::new(&mut raw.0, base - 0x1000).unwrap();
        let a = pool.alloc(32, 16).unwrap();
        assert_eq!(a.phys, 0x1000);
        assert_eq!(a.phys % 16, 0);
        assert_eq!(a.virt % 16, 0);
        // Alignment is honoured after an odd-sized allocation.
        let _b = pool.alloc(7, 1).unwrap();
        let c = pool.alloc(32, 16).unwrap();
        assert_eq!(c.phys % 16, 0);
        // Checkpoint / restore reuses memory.
        let cp = pool.checkpoint();
        let _d = pool.alloc(1024, 8).unwrap();
        pool.restore(cp);
        let e = pool.alloc(1024, 8).unwrap();
        assert_eq!(e.phys, _d.phys);
        // Exhaustion returns None.
        assert!(pool.alloc(8192, 8).is_none());
    }

    #[test]
    fn dma_pool_phys_offset() {
        let mut raw = AlignedBuf([0; 4096]);
        let base = raw.0.as_ptr() as u64;
        let mut pool = DmaPool::new(&mut raw.0, base - 0x1000).unwrap();
        let a = pool.alloc(16, 16).unwrap();
        assert_eq!(a.phys, 0x1000);
        assert_eq!(pool.virt_to_phys(base).unwrap(), 0x1000);
    }

    #[test]
    fn uhci_new_validates_buffers() {
        // Misaligned frame list (plain stack array) is rejected.
        let mut plain = [0u32; 1024];
        let mut pool = DmaPoolBuffer::new();
        assert!(matches!(
            Uhci::new(0xC000, &mut plain, &mut pool.0, 0),
            Err(UsbError::BadAlignment)
        ));
        // Too-small DMA pool is rejected. (The offset maps the stack
        // buffers into 32-bit physical space, as a real
        // phys_mem_offset would; with offset 0 the frame-list
        // translation would fail first on a 64-bit host.)
        let mut fl = FrameList::new();
        let mut small = [0u8; 1024];
        let offset =
            core::cmp::min(fl.0.as_ptr() as u64, small.as_ptr() as u64) - 0x1000;
        assert!(matches!(
            Uhci::new(0xC000, &mut fl.0, &mut small, offset),
            Err(UsbError::OutOfDmaMemory)
        ));
        // Happy path: no hardware touched by new().
        let mut fl = FrameList::new();
        let mut pool = DmaPoolBuffer::new();
        let offset =
            core::cmp::min(fl.0.as_ptr() as u64, pool.0.as_ptr() as u64) - 0x1000;
        let uhci = Uhci::new(0xC000, &mut fl.0, &mut pool.0, offset).unwrap();
        assert_eq!(uhci.io_base(), 0xC000);
        assert!(!uhci.is_running());
    }

    #[test]
    fn setup_packet_constructors() {
        let s = SetupPacket::get_descriptor(1, 0, 18);
        assert_eq!(s.0, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x12, 0x00]);
        assert!(s.data_in());
        assert_eq!(s.length(), 18);
        let s = SetupPacket::set_address(2);
        assert_eq!(s.0, [0x00, 0x05, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert!(!s.data_in());
        let s = SetupPacket::set_configuration(1);
        assert_eq!(s.0, [0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let s = SetupPacket::clear_feature_endpoint(0x81);
        assert_eq!(s.0, [0x02, 0x01, 0x00, 0x00, 0x81, 0x00, 0x00, 0x00]);
    }
}

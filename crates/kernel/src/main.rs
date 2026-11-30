//! CCPM64 — a concurrent, native 64-bit DOS (DR-DOS-inspired).
//!
//! Boot: the `bootloader` crate (UEFI) loads this kernel in long
//! mode with paging and a framebuffer set up. `kernel_main` then:
//! * sets up the frame allocator and heap,
//! * brings up the UHCI USB controller and enumerates USB
//!   mass-storage devices (optional — boot continues without USB),
//! * mounts the disks: ATA first, then USB, falling back to the
//!   embedded-image RAM disk; the first filesystem becomes C:, the
//!   USB ones become UA: and UB:,
//! * creates the dual console (framebuffer + serial out, keyboard +
//!   serial in) and the filesystem globals,
//! * remaps the PIC, starts the PIT at 100 Hz, and installs the IDT,
//! * starts the preemptive scheduler with the shell as the first
//!   task.
//!
//! Programs are native 64-bit flat binaries. The kernel loads them
//! into a per-program slot (0x400000 + slot * 0x100000, entry at
//! slot + 0x100), gives them their task's stack, puts the kernel API
//! entry address in RBX, and jumps to them. API function 0 (or a
//! bare `ret`) ends the task.

#![no_std]
#![no_main]

extern crate alloc;

mod console;
mod disk;
mod memory;
mod program;
mod system;

use alloc::boxed::Box;
use bios::{FramebufferConsole, PixelFormat as BiosPixelFormat, Serial};
use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::info::PixelFormat as BootPixelFormat;
use bootloader_api::{entry_point, BootInfo};
use console::DualConsole;
use fatfs::{Disk, Fat16};
use memory::BootFrameAllocator;
use shell::Shell;
use system::KernelSystem;
use x86_64::structures::paging::{OffsetPageTable, PageTable};
use x86_64::{registers::control::Cr3, VirtAddr};

/// Bootloader config: the default, plus a mapping of all physical
/// memory (needed for the frame allocator, the heap, and program
/// loading, which all work through the physical-memory offset).
const BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::new_default());
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

/// Get the active level-4 page table (via the physical-memory offset).
unsafe fn active_level_4_table(physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    let (level_4_table_frame, _) = Cr3::read();
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();
    unsafe { &mut *page_table_ptr }
}

/// Map a bootloader pixel format to the bios crate's.
fn map_pixel_format(f: BootPixelFormat) -> BiosPixelFormat {
    match f {
        BootPixelFormat::Rgb => BiosPixelFormat::Rgb,
        BootPixelFormat::Bgr => BiosPixelFormat::Bgr,
        BootPixelFormat::U8 => BiosPixelFormat::U8,
        _ => BiosPixelFormat::Unknown,
    }
}

/// Bring up the UHCI controller (if present) and enumerate USB
/// mass-storage devices. USB is optional: any failure prints a line
/// and returns an empty list, and boot continues without USB.
/// The returned storages borrow the leaked controller, so they live
/// for the whole boot ('static).
///
/// The DMA buffers (frame list + pool) come from the frame
/// allocator, not from kernel statics: the UHCI driver translates
/// virtual addresses with `phys = virt - phys_mem_offset`, and
/// that only holds for memory in the physical-memory mapping.
/// Kernel statics live in the kernel-image mapping (a different
/// offset), so a static buffer would fail the translation check.
fn init_usb(
    console: &mut DualConsole,
    phys_mem_offset: u64,
    frame_allocator: &mut BootFrameAllocator,
) -> alloc::vec::Vec<usb::UsbMassStorage<'static>> {
    use alloc::vec::Vec;
    let io_base = match usb::find_uhci() {
        Some(base) => base,
        None => {
            console.write_str("USB: no UHCI controller found\r\n");
            return Vec::new();
        }
    };
    // 17 physically contiguous frames: 1 for the 4 KiB frame list,
    // 16 for the 64 KiB DMA pool. Their virtual addresses are
    // phys_mem_offset + phys, so the driver's translation holds.
    // The frames are never freed, so the slices below are 'static.
    const USB_FRAMES: usize = 17;
    let phys = match frame_allocator.allocate_contiguous(USB_FRAMES) {
        Some(p) => p.as_u64(),
        None => {
            console.write_str("USB: no DMA memory available\r\n");
            return Vec::new();
        }
    };
    let fl_virt = phys_mem_offset + phys;
    let pool_virt = fl_virt + 4096;
    unsafe {
        // Zero the buffers (the frame allocator hands out raw pages).
        core::ptr::write_bytes(fl_virt as *mut u8, 0, USB_FRAMES * 4096);
    }
    let frame_list =
        unsafe { &mut *(fl_virt as *mut [u32; 1024]) };
    let dma_pool = unsafe {
        &mut *(pool_virt as *mut [u8; usb::DMA_POOL_SIZE])
    };
    let mut host = match usb::Uhci::new(io_base, frame_list, dma_pool, phys_mem_offset) {
        Ok(h) => h,
        Err(_) => {
            console.write_str("USB: DMA buffers unusable\r\n");
            return Vec::new();
        }
    };
    if host.init().is_err() {
        console.write_str("USB: controller bring-up failed\r\n");
        return Vec::new();
    }
    // Leak the controller: the enumerated storages borrow it, and
    // they must live for the whole boot.
    let host: &'static mut usb::Uhci<'static> = Box::leak(Box::new(host));
    let disks = host.enumerate();
    if disks.is_empty() {
        console.write_str("USB: no mass-storage devices found\r\n");
    }
    disks
}

/// The shell task: runs the DOS shell. `run` never returns (BYE/EXIT
/// shuts QEMU down from inside `KernelSystem::exit`).
fn shell_task_entry() {
    let mut shell = Shell::new(KernelSystem);
    shell.run();
}

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // ---- Memory first: the heap must exist before ANY allocation.
    // (The framebuffer console allocates its text grid on the heap.)
    let phys_mem_offset = boot_info
        .physical_memory_offset
        .into_option()
        .expect("bootloader did not map physical memory");
    let mut frame_allocator = BootFrameAllocator::new(&boot_info.memory_regions);
    unsafe {
        // 32 MiB heap. The RAM-disk fallback copies the whole
        // embedded 16 MiB FAT image into a heap Vec, and the
        // scheduler's task stacks (8 x 64 KiB) plus the framebuffer
        // console grid come from the heap too, so 16 MiB would not
        // be enough — but the heap must also fit in a single
        // physically contiguous usable region, and 48 MiB does not
        // (the 17 MB kernel image fragments RAM), so 32 MiB it is.
        memory::init_heap(&mut frame_allocator, phys_mem_offset, 32 * 1024 * 1024);
    }

    // ---- Framebuffer console (early, for boot messages) ----
    let mut fb_console = {
        let mut fb_opt = boot_info.framebuffer.as_mut();
        match fb_opt.as_mut() {
            Some(fb) => {
                let info = fb.info();
                let addr = fb.buffer_mut().as_mut_ptr() as usize;
                FramebufferConsole::new(
                    addr,
                    info.width,
                    info.height,
                    info.stride,
                    info.bytes_per_pixel,
                    map_pixel_format(info.pixel_format),
                )
            }
            None => {
                // No framebuffer: null console (serial only). The
                // bios console tolerates a null address.
                FramebufferConsole::new(0, 0, 0, 0, 0, BiosPixelFormat::Unknown)
            }
        }
    };
    let _ = &mut fb_console;
    let mut console = DualConsole::new(fb_console);
    console.write_str("CCPM64 -- Concurrent DOS, native 64-bit\r\nBooting...\r\n");

    // ---- Page-table mapper (for program loading) ----
    let mapper = unsafe {
        let l4 = active_level_4_table(VirtAddr::new(phys_mem_offset));
        OffsetPageTable::new(l4, VirtAddr::new(phys_mem_offset))
    };

    // ---- USB: UHCI controller + mass-storage enumeration (optional;
    // a missing or failed controller just means no USB drives) ----
    let usb_disks = init_usb(&mut console, phys_mem_offset, &mut frame_allocator);

    // ---- Disks: ATA first, then USB, RAM-disk fallback. The first
    // filesystem becomes C:, the USB ones become UA: and UB:. ----
    let mounts = disk::select_disks(usb_disks);
    for (i, mount) in mounts.into_iter().enumerate() {
        if i == 0 {
            console.write_str(mount.source.message());
        } else {
            console.write_str("Drive ");
            console.write_str(system::DRIVE_LETTERS[i]);
            console.write_str(": USB FAT16 filesystem found");
        }
        console.write_str("\r\n");
        let disk: &'static mut (dyn Disk + Send) = Box::leak(mount.disk);
        let mut fs = Fat16::new(disk);
        fs.mount().expect("failed to mount the disk");
        system::mount_drive(i, fs);
    }

    // ---- Console global ----
    *system::CONSOLE.lock() = Some(console);

    // ---- Loader state (mapper + frame allocator, leaked to 'static) ----
    let mapper_static: &'static mut OffsetPageTable<'static> = Box::leak(Box::new(mapper));
    let frame_allocator_static: &'static mut BootFrameAllocator =
        Box::leak(Box::new(frame_allocator));
    *system::LOADER.lock() = Some(system::LoaderState {
        mapper: mapper_static,
        frame_allocator: frame_allocator_static,
        phys_mem_offset,
    });

    // ---- Interrupts: PIC remap, IDT, then the PIT (so no IRQ can
    // arrive before the IDT is in place) ----
    bios::pic::remap(0x20, 0x28);
    unsafe {
        sched::init_idt();
    }
    bios::pit::init(100);

    // ---- Banner (via the console global) ----
    system::console_write_str(
        "\r\nCCPM64 0.1.0 -- Concurrent DOS, native 64-bit\r\n(C) 2026 Bensley Computers. Type HELP for commands.\r\n",
    );

    // ---- Scheduler: the shell is the first task. Never returns. ----
    sched::start(shell_task_entry);
}

/// Panic handler: print to the serial port (direct UART access, no
/// locks — the console may be locked when a panic happens) and halt.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    struct SerialWriter(Serial);
    impl Write for SerialWriter {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            self.0.write_str(s);
            Ok(())
        }
    }
    let mut w = SerialWriter(Serial::new());
    let _ = write!(w, "\r\nKERNEL PANIC: {}\r\n", info.message());
    if let Some(loc) = info.location() {
        let _ = write!(w, "at {}:{}:{}\r\n", loc.file(), loc.line(), loc.column());
    }
    loop {
        x86_64::instructions::hlt();
    }
}

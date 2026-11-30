//! Native program loading and running (slot-based).
//!
//! Programs are flat binaries. Unlike cpm64-native (one program at
//! a time at a fixed address), CCPM64 runs programs as *tasks* that
//! can run concurrently, so each program lives in its own *slot*:
//!
//! * Slot `i` code lives at `0x400000 + i * 0x100000` (1 MiB stride),
//!   entry at slot base + `0x100`. The region `base..base+0x100` is
//!   the "zero page" (command tail at `base+0x80`), like CP/M's
//!   page 0.
//! * The program runs on its *task's* stack (64 KiB, heap-allocated
//!   by the scheduler). [`enter_program`] sets RSP to the task stack
//!   top, pushes the [`task_program_exit`] address (so a bare `ret`
//!   ends the task), puts the API entry address in RBX, and jumps
//!   to the program entry.
//!
//! Slots are tracked in [`SLOTS`]: a slot holds the (program name,
//! task id) of the program running in it. A slot is freed when the
//! task in it is observed dead (reaped at the next spawn), and a
//! second `RUN` of the same program while it is alive is refused
//! with `AlreadyRunning`. One instance per program at a time is a
//! v1 limitation (a program binary is linked at its slot address
//! and cannot be relocated).
//!
//! The program's frames are leaked when it exits (the bump frame
//! allocator has no free); the *mappings* are removed when the slot
//! is reused, so the addresses can be reused.

use crate::memory::BootFrameAllocator;
use alloc::string::{String, ToString};
use shell::ProgramError;
use spin::Mutex;
use x86_64::structures::paging::FrameAllocator;
use x86_64::{
    structures::paging::{Mapper, OffsetPageTable, Page, PageTableFlags, Size4KiB},
    VirtAddr,
};

/// Number of program slots (also the max number of concurrent
/// programs).
pub const MAX_PROGRAM_SLOTS: usize = 4;
/// Slot 0 code base.
pub const PROGRAM_SLOT_BASE: u64 = 0x400000;
/// Stride between slot bases (1 MiB).
pub const PROGRAM_SLOT_STRIDE: u64 = 0x100000;
/// Maximum program size: 64 KiB (16 pages) of code.
pub const PROGRAM_MAX_PAGES: usize = 16;

/// Base address of slot `slot`.
pub fn slot_base(slot: usize) -> u64 {
    PROGRAM_SLOT_BASE + slot as u64 * PROGRAM_SLOT_STRIDE
}

/// Entry address of slot `slot` (base + 0x100).
pub fn slot_entry(slot: usize) -> u64 {
    slot_base(slot) + 0x100
}

/// Slot occupancy: (program name, task id) of the program in the
/// slot, or None if the slot is free.
static SLOTS: Mutex<[Option<(String, u32)>; MAX_PROGRAM_SLOTS]> =
    Mutex::new([None, None, None, None]);

/// The slot a program is linked at, by (uppercased, extension-free)
/// program name. Programs are flat binaries linked at a fixed slot
/// address (see their `link.ld`: TICK at 0x400100 = slot 0,
/// FILEDEMO at 0x500100 = slot 1), so a program can only run in the
/// slot it was linked for — loading it anywhere else would make
/// every absolute address in it wrong (page fault). Unknown programs
/// have no known link address and are refused (see `alloc_slot`).
/// v1 limitation: to add a program, link it at a free slot address
/// and add its name here.
pub fn slot_for_program(name: &str) -> Option<usize> {
    let up = name.to_ascii_uppercase();
    let base = up.strip_suffix(".BIN").unwrap_or(&up);
    match base {
        "TICK" => Some(0),
        "FILEDEMO" => Some(1),
        _ => None,
    }
}

/// Find a slot for `name`: the slot it was linked for (reaped first
/// if its previous task is dead). Returns the slot index, or a
/// [`ProgramError`].
pub fn alloc_slot(name: &str) -> Result<usize, ProgramError> {
    let slot = slot_for_program(name).ok_or(ProgramError::LoadFailed)?;
    let mut slots = SLOTS.lock();
    // Reap this slot if its task has died.
    if let Some((_, id)) = slots[slot] {
        if sched::is_dead(id) {
            slots[slot] = None;
        }
    }
    // Already running?
    if let Some((_, _)) = slots[slot] {
        return Err(ProgramError::AlreadyRunning);
    }
    Ok(slot)
}

/// Reserve `slot` for program `name` running as task `id`.
/// (Called after the task is spawned.)
pub fn reserve_slot(slot: usize, name: &str, id: u32) {
    let mut slots = SLOTS.lock();
    slots[slot] = Some((name.to_string(), id));
}

/// Unmap `pages` pages starting at `virt_base` (so the slot can be
/// reused). The frames are leaked (v1).
fn unmap_range(mapper: &mut OffsetPageTable<'static>, virt_base: u64, pages: usize) {
    for i in 0..pages {
        let page =
            Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + (i as u64) * 4096));
        if let Ok((_frame, flush)) = mapper.unmap(page) {
            flush.flush();
        }
    }
}

/// Load `image` (a flat binary linked at [`slot_entry(slot)`]) into
/// `slot`, with `args` as the command tail. The image is mapped and
/// copied; the task itself is created by the caller (the scheduler
/// jumps to the entry via [`enter_program`]).
pub fn load_into_slot(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    slot: usize,
    image: &[u8],
    args: &str,
) -> Result<(), ProgramError> {
    if image.len() > PROGRAM_MAX_PAGES * 4096 - 4096 {
        return Err(ProgramError::LoadFailed);
    }
    let base = slot_base(slot);
    // Free any previous mapping in this slot.
    unmap_range(mapper, base, PROGRAM_MAX_PAGES);

    // The program occupies base .. base + 0x100 + len: the zero page
    // (0x100 bytes: tail at +0x80) then the image at base+0x100.
    let total_bytes = 0x100 + image.len();
    let total_pages = total_bytes.div_ceil(4096);
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
    for i in 0..total_pages {
        let page_addr = base + (i as u64) * 4096;
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(ProgramError::LoadFailed)?;
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(page_addr));
        match unsafe { mapper.map_to(page, frame, flags, frame_allocator) } {
            Ok(flush) => {
                flush.flush();
            }
            Err(_) => {
                return Err(ProgramError::LoadFailed);
            }
        }
        // Zero the page (via the physical-memory mapping).
        let dst = (phys_mem_offset + frame.start_address().as_u64()) as *mut u8;
        unsafe {
            core::ptr::write_bytes(dst, 0, 4096);
        }
    }
    // Copy the image to its virtual address (slot entry).
    unsafe {
        core::ptr::copy_nonoverlapping(image.as_ptr(), slot_entry(slot) as *mut u8, image.len());
    }
    // Command tail at the default DMA (base + 0x80): [len, chars...].
    {
        let tail = args.as_bytes();
        let n = tail.len().min(127);
        let dma = (base + 0x80) as *mut u8;
        unsafe {
            core::ptr::write(dma, n as u8);
            core::ptr::copy_nonoverlapping(tail.as_ptr(), dma.add(1), n);
            core::ptr::write(dma.add(1 + n), 0);
        }
    }
    Ok(())
}

/// Jump to a program. Naked: sets RSP to the task stack top, pushes
/// the [`task_program_exit`] address (so a bare `ret` in the program
/// ends the task), sets RBX to the API entry, and jumps to the
/// program entry. Never returns (the program exits via the API or
/// via the pushed exit address).
///
/// Arguments (System V): RDI = entry, RSI = stack top, RDX = API entry.
#[unsafe(naked)]
pub unsafe extern "C" fn enter_program(entry: u64, stack_top: u64, api_entry: u64) -> ! {
    core::arch::naked_asm!(
        "mov rsp, rsi",
        "lea rax, [rip + {exit}]",
        "push rax",
        "mov rbx, rdx",
        "jmp rdi",
        exit = sym task_program_exit,
    );
}

/// End the current (program) task. Reached by a bare `ret` from a
/// program (the address `enter_program` pushed). Marks the task
/// dead and switches away; never returns.
pub extern "C" fn task_program_exit() -> ! {
    sched::exit_current_task();
}

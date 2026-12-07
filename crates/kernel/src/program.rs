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
//! task id) of the program running in it plus the physical frames
//! backing its pages. When the task dies, [`reap_dead_slots`]
//! unmaps those pages and returns the frames to the frame
//! allocator's free list, so the next load reuses them instead of
//! consuming fresh physical memory. A second `RUN` of the same
//! program while it is alive is refused with `AlreadyRunning`.
//! One instance per program at a time is a v1 limitation (a program
//! binary is linked at its slot address and cannot be relocated).

use crate::memory::BootFrameAllocator;
use alloc::string::{String, ToString};
use shell::ProgramError;
use spin::Mutex;
use x86_64::structures::paging::FrameAllocator;
use x86_64::{
    structures::paging::{Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB},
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

/// The frames backing one loaded program image: page `i` of the
/// slot is backed by the frame at `frame_addrs[i]` for
/// `i < pages`. Tracked so exit can return exactly those frames
/// to the allocator (frame addresses are nonzero — the allocator
/// only hands out frames at or above 16 MiB).
#[derive(Debug, Clone, Copy)]
pub struct LoadedProgram {
    frame_addrs: [u64; PROGRAM_MAX_PAGES],
    pages: usize,
}

impl LoadedProgram {
    fn new() -> Self {
        Self {
            frame_addrs: [0; PROGRAM_MAX_PAGES],
            pages: 0,
        }
    }
}

/// One occupied slot.
struct SlotState {
    /// Program name as spawned (recorded for diagnostics; the
    /// slot is identified by index, the task by id).
    #[allow(dead_code)]
    name: String,
    task_id: u32,
    loaded: LoadedProgram,
}

/// Slot occupancy, or None if the slot is free.
static SLOTS: Mutex<[Option<SlotState>; MAX_PROGRAM_SLOTS]> = Mutex::new([None, None, None, None]);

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

/// Find a slot for `name`: the slot it was linked for. The caller
/// (the spawn path, holding the spawn lock) reaps dead slots
/// first, so an occupied slot here means the program is genuinely
/// still running.
pub fn alloc_slot(name: &str) -> Result<usize, ProgramError> {
    let slot = slot_for_program(name).ok_or(ProgramError::LoadFailed)?;
    let slots = SLOTS.lock();
    if slots[slot].is_some() {
        return Err(ProgramError::AlreadyRunning);
    }
    Ok(slot)
}

/// Reserve `slot` for program `name` running as task `id`, taking
/// ownership of its loaded frames. (Called after the task is
/// spawned.)
pub fn reserve_slot(slot: usize, name: &str, id: u32, loaded: LoadedProgram) {
    let mut slots = SLOTS.lock();
    slots[slot] = Some(SlotState {
        name: name.to_string(),
        task_id: id,
        loaded,
    });
}

/// Unmap the pages of `loaded` in `slot` and return their frames
/// to the allocator. Only frames the mapper actually unmaps are
/// freed, so a frame can never be returned twice through here.
fn release_loaded(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    slot: usize,
    loaded: &LoadedProgram,
) {
    let base = slot_base(slot);
    for i in 0..loaded.pages {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(base + (i as u64) * 4096));
        if let Ok((frame, flush)) = mapper.unmap(page) {
            flush.flush();
            frame_allocator.deallocate_frame(frame);
        }
    }
}

/// Release a loaded program that never got a task (spawn failed
/// after loading): unmap its pages and free its frames.
pub fn release_loaded_program(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    slot: usize,
    loaded: &LoadedProgram,
) {
    release_loaded(mapper, frame_allocator, slot, loaded);
}

/// Reap slots whose tasks have died: unmap their pages and return
/// their frames to the allocator's free list. Returns how many
/// slots were reaped. Called from the spawn path (under the spawn
/// lock), after a foreground program exits, and from TASK/MEM —
/// always in task context, never from the timer handler.
pub fn reap_dead_slots(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
) -> usize {
    // Extract dead slots under the lock; unmap outside it so the
    // slot lock is never held across page-table work.
    let mut dead: [Option<(usize, LoadedProgram)>; MAX_PROGRAM_SLOTS] =
        [None, None, None, None];
    let mut count = 0;
    {
        let mut slots = SLOTS.lock();
        for (i, slot) in slots.iter_mut().enumerate() {
            let is_dead = matches!(slot, Some(s) if sched::is_dead(s.task_id));
            if is_dead {
                let state = slot.take().expect("checked Some");
                dead[count] = Some((i, state.loaded));
                count += 1;
            }
        }
    }
    for (slot, loaded) in dead.into_iter().flatten() {
        release_loaded(mapper, frame_allocator, slot, &loaded);
    }
    count
}

/// Unmap every page in `slot`'s range, freeing any frame the
/// mapper returns. Defensive cleanup before a load: after
/// `reap_dead_slots` the slot should already be empty, but this
/// also clears mappings left by any path that did not track them.
fn release_slot_mappings(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    slot: usize,
) {
    let base = slot_base(slot);
    for i in 0..PROGRAM_MAX_PAGES {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(base + (i as u64) * 4096));
        if let Ok((frame, flush)) = mapper.unmap(page) {
            flush.flush();
            frame_allocator.deallocate_frame(frame);
        }
    }
}

/// Load `image` (a flat binary linked at [`slot_entry(slot)`]) into
/// `slot`, with `args` as the command tail. The image is mapped and
/// copied; the task itself is created by the caller (the scheduler
/// jumps to the entry via [`enter_program`]). On success the
/// caller owns the returned frames and must either reserve them
/// with [`reserve_slot`] or release them with
/// [`release_loaded_program`]. On failure every frame mapped by
/// this call is freed before returning.
pub fn load_into_slot(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    slot: usize,
    image: &[u8],
    args: &str,
) -> Result<LoadedProgram, ProgramError> {
    if image.len() > PROGRAM_MAX_PAGES * 4096 - 4096 {
        return Err(ProgramError::LoadFailed);
    }
    let base = slot_base(slot);
    // Free any previous mapping in this slot (frames returned to
    // the allocator, not leaked).
    release_slot_mappings(mapper, frame_allocator, slot);

    // The program occupies base .. base + 0x100 + len: the zero page
    // (0x100 bytes: tail at +0x80) then the image at base+0x100.
    let total_bytes = 0x100 + image.len();
    let total_pages = total_bytes.div_ceil(4096);
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
    let mut loaded = LoadedProgram::new();
    for i in 0..total_pages {
        let page_addr = base + (i as u64) * 4096;
        let frame = match frame_allocator.allocate_frame() {
            Some(frame) => frame,
            None => {
                // Out of frames: unwind the pages mapped so far.
                release_loaded(mapper, frame_allocator, slot, &loaded);
                return Err(ProgramError::LoadFailed);
            }
        };
        let frame_addr = frame.start_address().as_u64();
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(page_addr));
        match unsafe { mapper.map_to(page, frame, flags, frame_allocator) } {
            Ok(flush) => {
                flush.flush();
            }
            Err(_) => {
                // The leaf frame was not mapped; return it and
                // unwind the pages mapped so far.
                frame_allocator.deallocate_frame(PhysFrame::containing_address(
                    x86_64::PhysAddr::new(frame_addr),
                ));
                release_loaded(mapper, frame_allocator, slot, &loaded);
                return Err(ProgramError::LoadFailed);
            }
        }
        loaded.frame_addrs[i] = frame_addr;
        loaded.pages += 1;
        // Zero the page (via the physical-memory mapping).
        let dst = (phys_mem_offset + frame_addr) as *mut u8;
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
    Ok(loaded)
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

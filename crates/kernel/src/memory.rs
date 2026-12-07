//! Physical memory management: a frame allocator over the
//! bootloader's usable regions, and the kernel heap.
//!
//! The frame allocator only hands out frames at or above 16 MiB.
//! The bootloader, the kernel image, and legacy low-memory areas all
//! live below 16 MiB, so skipping that range keeps the allocator from
//! ever handing out a frame the bootloader or kernel is using.
//!
//! Single frames are recycled through a free list: program pages
//! unmapped at task exit are returned with
//! [`BootFrameAllocator::deallocate_frame`] and handed out again by
//! the next load, so repeated RUN/exit cycles do not consume fresh
//! physical memory. Contiguous allocations (the heap, the USB DMA
//! pool) are boot-time only and still come from the bump cursor.

use alloc::vec::Vec;
use bootloader_api::info::{MemoryRegion, MemoryRegionKind};
use linked_list_allocator::LockedHeap;
use x86_64::{
    structures::paging::{FrameAllocator, PhysFrame, Size4KiB},
    PhysAddr,
};

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// Frames below this address are never handed out.
pub const MIN_FRAME_ADDR: u64 = 16 * 1024 * 1024;

/// Frame allocator counters, surfaced by the shell's MEM command so
/// reclamation is observable (and testable) at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    /// Frames currently sitting in the free list.
    pub free_list_frames: usize,
    /// Frames ever handed out (single + contiguous).
    pub allocated_frames: u64,
    /// Frames ever returned via `deallocate_frame`.
    pub freed_frames: u64,
    /// Single-frame allocations served from the free list.
    pub reused_frames: u64,
}

impl FrameStats {
    /// Frames handed out and not yet returned. After warmup this
    /// stays flat across program load/exit cycles: the heap, the USB
    /// pool, and page-table frames are permanent, program pages are
    /// freed and reused.
    pub fn outstanding_frames(&self) -> u64 {
        self.allocated_frames.saturating_sub(self.freed_frames)
    }
}

/// Frame allocator over the usable memory regions: a bump cursor
/// for fresh frames plus a free list of returned single frames.
pub struct BootFrameAllocator {
    regions: [(u64, u64); 32],
    region_count: usize,
    current: usize,
    next: u64,
    /// Returned single frames available for reuse (physical
    /// addresses). Only pushed to after the heap exists (program
    /// unload), so the Vec never allocates before `init_heap`.
    free_list: Vec<u64>,
    allocated_frames: u64,
    freed_frames: u64,
    reused_frames: u64,
}

impl BootFrameAllocator {
    pub fn new(memory_regions: &[MemoryRegion]) -> Self {
        let mut regions = [(0u64, 0u64); 32];
        let mut count = 0;
        for region in memory_regions {
            if region.kind != MemoryRegionKind::Usable {
                continue;
            }
            // Clamp to >= 16 MiB.
            let start = region.start.max(MIN_FRAME_ADDR);
            let end = region.end;
            if end <= start || end - start < 4096 {
                continue;
            }
            if count < 32 {
                regions[count] = (start, end);
                count += 1;
            }
        }
        let next = if count > 0 { regions[0].0 } else { 0 };
        Self {
            regions,
            region_count: count,
            current: 0,
            next,
            free_list: Vec::new(),
            allocated_frames: 0,
            freed_frames: 0,
            reused_frames: 0,
        }
    }

    /// True if `addr` is a page-aligned frame inside a usable
    /// region this allocator manages.
    fn region_contains(&self, addr: u64) -> bool {
        if addr % 4096 != 0 {
            return false;
        }
        self.regions[..self.region_count]
            .iter()
            .any(|&(start, end)| addr >= start && addr + 4096 <= end)
    }

    /// Return a single frame to the free list. Returns false (and
    /// changes nothing) for a frame outside the managed regions or
    /// one already in the free list, so a double free cannot put
    /// the same frame into circulation twice. The caller must have
    /// unmapped the frame first; this allocator does not track
    /// mappings.
    pub fn deallocate_frame(&mut self, frame: PhysFrame) -> bool {
        let addr = frame.start_address().as_u64();
        if !self.region_contains(addr) || self.free_list.contains(&addr) {
            return false;
        }
        self.free_list.push(addr);
        self.freed_frames += 1;
        true
    }

    /// Current allocator counters.
    pub fn stats(&self) -> FrameStats {
        FrameStats {
            free_list_frames: self.free_list.len(),
            allocated_frames: self.allocated_frames,
            freed_frames: self.freed_frames,
            reused_frames: self.reused_frames,
        }
    }

    /// Allocate `count` physically contiguous frames. Returns the
    /// physical address of the first frame, or None. Boot-time
    /// only (heap, USB pool): served from the bump cursor, never
    /// from the free list, whose frames are not guaranteed
    /// contiguous.
    pub fn allocate_contiguous(&mut self, count: usize) -> Option<PhysAddr> {
        let bytes = (count as u64) * 4096;
        for i in self.current..self.region_count {
            let (start, end) = self.regions[i];
            let from = if i == self.current { self.next } else { start };
            // Align up to a page.
            let from = from.div_ceil(4096) * 4096;
            if end >= from && end - from >= bytes {
                self.current = i;
                self.next = from + bytes;
                self.allocated_frames += count as u64;
                return Some(PhysAddr::new(from));
            }
        }
        None
    }
}

unsafe impl FrameAllocator<Size4KiB> for BootFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        // Recycled frames first: a program page freed at exit is
        // the next load's page, so load/exit cycles stop consuming
        // fresh physical memory after the first cycle.
        if let Some(addr) = self.free_list.pop() {
            self.allocated_frames += 1;
            self.reused_frames += 1;
            return Some(PhysFrame::containing_address(PhysAddr::new(addr)));
        }
        loop {
            if self.current >= self.region_count {
                return None;
            }
            let (start, end) = self.regions[self.current];
            let _ = start;
            let from = self.next.div_ceil(4096) * 4096;
            if from + 4096 <= end {
                self.next = from + 4096;
                self.allocated_frames += 1;
                return Some(PhysFrame::containing_address(PhysAddr::new(from)));
            }
            // Region exhausted: move to the next one.
            self.current += 1;
            if self.current < self.region_count {
                self.next = self.regions[self.current].0;
            }
        }
    }
}

/// Initialize the kernel heap: allocate `size_bytes` of contiguous
/// physical memory and map it at `phys_mem_offset + phys_addr`.
/// Returns the heap's virtual address.
pub unsafe fn init_heap(
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    size_bytes: usize,
) -> u64 {
    let frames = size_bytes.div_ceil(4096);
    let phys = frame_allocator
        .allocate_contiguous(frames)
        .expect("out of memory for the kernel heap");
    let virt = phys_mem_offset + phys.as_u64();
    ALLOCATOR.lock().init(virt as *mut u8, size_bytes);
    virt
}

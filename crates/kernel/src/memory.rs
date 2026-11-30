//! Physical memory management: a bump frame allocator over the
//! bootloader's usable regions, and the kernel heap.
//!
//! The frame allocator only hands out frames at or above 16 MiB.
//! The bootloader, the kernel image, and legacy low-memory areas all
//! live below 16 MiB, so skipping that range keeps the allocator from
//! ever handing out a frame the bootloader or kernel is using.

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

/// Bump frame allocator over the usable memory regions.
pub struct BootFrameAllocator {
    regions: [(u64, u64); 32],
    region_count: usize,
    current: usize,
    next: u64,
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
        }
    }

    /// Allocate `count` physically contiguous frames. Returns the
    /// physical address of the first frame, or None.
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
                return Some(PhysAddr::new(from));
            }
        }
        None
    }
}

unsafe impl FrameAllocator<Size4KiB> for BootFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        loop {
            if self.current >= self.region_count {
                return None;
            }
            let (start, end) = self.regions[self.current];
            let _ = start;
            let from = self.next.div_ceil(4096) * 4096;
            if from + 4096 <= end {
                self.next = from + 4096;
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

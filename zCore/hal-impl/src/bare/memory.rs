//! Physical frame allocation and heap (global allocator).
//!
//! This module provides the `#[global_allocator]` for bare-metal mode.
//!
//! Every bare-metal architecture uses the same pair: a bitmap
//! physical-frame allocator plus a `buddy_system_allocator` kernel
//! heap. The heap and frame pools are separate; the heap is a static
//! arena (128 MiB on x86_64 for Scudo metadata, 64 MiB on
//! aarch64/riscv64 — a 128 MiB `.bss` on aarch64 shifts the image over
//! the initrd and breaks early page-table setup).

use core::ops::Range;
use hal::PhysAddr;
use lock::IrqLock;

const PAGE_BITS: usize = 12;

// ============================================================
// Bitmap frame allocator + buddy heap allocator (all bare metal)
// ============================================================
mod bitmap {
    use super::*;
    use bitmap_allocator::BitAlloc;
    use buddy_system_allocator::Heap;
    use core::{
        alloc::{GlobalAlloc, Layout},
        ops::Deref,
        ptr::NonNull,
    };

    type FrameAlloc = bitmap_allocator::BitAlloc16M; // max 64G

    /// Global physical frame allocator.
    static FRAME_ALLOCATOR: IrqLock<FrameAlloc> = IrqLock::new(FrameAlloc::DEFAULT);

    /// Physical page reserved for the SMP AP trampoline.
    const SMP_TRAMPOLINE_PAGE: usize = 0x8000 >> PAGE_BITS;

    #[cfg(target_arch = "x86_64")]
    const KERNEL_HEAP_SIZE: usize = 128 * 1024 * 1024; // 128 MB (Scudo maps ~11 GB virtual, needs metadata)
                                                       // aarch64/riscv: keep the boot arena small; grow later if the
                                                       // experiment needs more (the x86 128 MB .bss shifts the aarch64
                                                       // image and broke early page-table init).
    #[cfg(not(target_arch = "x86_64"))]
    const KERNEL_HEAP_SIZE: usize = 64 * 1024 * 1024;
    const ORDER: usize = 32;

    #[global_allocator]
    static HEAP_ALLOCATOR: LockedHeap<ORDER> = LockedHeap::<ORDER>::new();

    pub fn init() {
        const MACHINE_ALIGN: usize = core::mem::size_of::<usize>();
        const HEAP_BLOCK: usize = KERNEL_HEAP_SIZE / MACHINE_ALIGN;
        static mut HEAP: [usize; HEAP_BLOCK] = [0; HEAP_BLOCK];
        // SAFETY: single-threaded boot init — the static heap arena
        // is handed to the global allocator exactly once, before
        // any allocation exists to race it.
        let heap_start = unsafe { HEAP.as_ptr() as usize };
        unsafe {
            HEAP_ALLOCATOR
                .lock()
                .init(heap_start, HEAP_BLOCK * MACHINE_ALIGN);
        }
        log::info!(
            "Heap init end: {:#x?}",
            heap_start..heap_start + KERNEL_HEAP_SIZE
        );
    }

    pub fn insert_regions(regions: &[Range<PhysAddr>]) {
        log::debug!("init_frame_allocator regions: {regions:x?}");
        let mut ba = FRAME_ALLOCATOR.lock();
        for region in regions {
            if region.is_empty() {
                continue;
            }
            let frame_start = region.start.0 >> PAGE_BITS;
            let frame_end = ((region.end.0 - 1) >> PAGE_BITS) + 1;
            if frame_start < frame_end {
                ba.insert(frame_start..frame_end);
                log::trace!(
                    "Frame allocator: add range {:#x?}",
                    (frame_start << PAGE_BITS)..(frame_end << PAGE_BITS),
                );
            }
        }
        // Reserve frame 0 — physical address 0x0 is used as a null
        // sentinel (e.g. ThreadSwitchFuture checks table_phys == 0 to
        // detect torn-down address spaces). Allocating frame 0 would
        // create page tables that look "null" and get skipped.
        ba.remove(0..1);
        // Reserve the SMP trampoline page.
        ba.remove(SMP_TRAMPOLINE_PAGE..SMP_TRAMPOLINE_PAGE + 1);
        log::info!("Frame allocator init end.");
    }

    pub fn frame_alloc(frame_count: usize, align_log2: usize) -> Option<PhysAddr> {
        use bitmap_allocator::BitAlloc;
        let ret = match crate::common::mem::frame_op(frame_count, align_log2) {
            // Single unaligned frame: O(1) first-free-bit path. The
            // contiguous search restarts at bit 0 and holds the frame
            // lock for tens of ms under a fragmented map.
            crate::common::mem::FrameOp::Single => FRAME_ALLOCATOR
                .lock()
                .alloc()
                .map(|idx| PhysAddr::new(idx << PAGE_BITS)),
            crate::common::mem::FrameOp::Contiguous => FRAME_ALLOCATOR
                .lock()
                .alloc_contiguous(None, frame_count, align_log2)
                .map(|idx| PhysAddr::new(idx << PAGE_BITS)),
        };
        log::trace!(
            "frame_alloc_contiguous(): {ret:x?} ~ {end_ret:x?}, align_log2={align_log2}",
            end_ret = ret.map(|x| x.0 + frame_count * (1 << PAGE_BITS)),
        );
        ret
    }

    pub fn frame_dealloc(target: PhysAddr) {
        use bitmap_allocator::BitAlloc;
        log::trace!("frame_dealloc(): {target:x}");
        if !FRAME_ALLOCATOR.lock().dealloc(target.0 >> PAGE_BITS) {
            // #523 corruption hunt: freeing a frame that the bitmap says is
            // already free means it can be handed out twice, aliasing two
            // live users (random corruption anywhere in the kernel).
            lock::early_error_fmt(format_args!("\n[frame-double-free] {:#x}\n", target.0));
        }
    }

    struct LockedHeap<const ORDER: usize>(IrqLock<Heap<ORDER>>);

    impl<const ORDER: usize> LockedHeap<ORDER> {
        pub const fn new() -> Self {
            LockedHeap(IrqLock::new(Heap::<ORDER>::new()))
        }
    }

    impl<const ORDER: usize> Deref for LockedHeap<ORDER> {
        type Target = IrqLock<Heap<ORDER>>;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    unsafe impl<const ORDER: usize> GlobalAlloc for LockedHeap<ORDER> {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            self.0
                .lock()
                .alloc(layout)
                .ok()
                .map_or(core::ptr::null_mut::<u8>(), |allocation| {
                    allocation.as_ptr()
                })
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            self.0.lock().dealloc(NonNull::new_unchecked(ptr), layout)
        }
    }
}

// ============================================================
// Public API (delegates to the arch-specific module)
// ============================================================

pub use bitmap::{frame_alloc, frame_dealloc, init, insert_regions};

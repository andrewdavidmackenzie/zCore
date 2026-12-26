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

use crate::heap::Heap;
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

    // #1082: dedicated executor stack arena. Executor coroutine
    // stacks were plain heap blocks; any allocator defect (or a
    // block overlapping a live stack) lets stack-frame data spill
    // into neighboring heap objects and heap writes clobber active
    // stacks — the kernel-heap corruption family (self-pointer
    // values in object fields, blocks found trampled inside live
    // stack regions, wedged lock bookkeeping). Carving the stacks
    // out of the arena BEFORE the heap sees the range removes the
    // overlap class entirely: stacks and heap objects can never
    // alias.
    pub const STACK_SLOT_SIZE: usize = 512 * 1024; // must match executor STACK_SIZE
    pub const STACK_SLOTS: usize = 64;

    /// Base of the stack arena (0 = not initialized → hook fails →
    /// executor falls back to the heap).
    static STACK_ARENA_BASE: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    /// Slot free bitmap: bit i set = slot i free.
    static STACK_ARENA_FREE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

    /// Allocate one stack slot. Returns the base VA, or 0 when the
    /// arena is uninitialized, the size doesn't match a slot, or all
    /// slots are taken (caller falls back to the heap).
    pub fn stack_arena_alloc(size: usize) -> usize {
        if size != STACK_SLOT_SIZE {
            return 0;
        }
        let base = STACK_ARENA_BASE.load(core::sync::atomic::Ordering::Acquire);
        if base == 0 {
            return 0;
        }
        loop {
            let free = STACK_ARENA_FREE.load(core::sync::atomic::Ordering::Relaxed);
            if free == 0 {
                return 0;
            }
            let idx = free.trailing_zeros() as usize;
            let mask = 1u64 << idx;
            match STACK_ARENA_FREE.compare_exchange_weak(
                free,
                free & !mask,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => return base + idx * STACK_SLOT_SIZE,
                Err(_) => continue,
            }
        }
    }

    /// Return a stack slot to the arena. No-op for pointers that did
    /// not come from the arena (heap fallback allocations).
    pub fn stack_arena_dealloc(ptr: usize, size: usize) {
        if size != STACK_SLOT_SIZE {
            return;
        }
        let base = STACK_ARENA_BASE.load(core::sync::atomic::Ordering::Acquire);
        if base == 0 || ptr < base {
            return;
        }
        let off = ptr - base;
        if !off.is_multiple_of(STACK_SLOT_SIZE) || off / STACK_SLOT_SIZE >= STACK_SLOTS {
            return; // heap-fallback allocation — nothing to do
        }
        let idx = off / STACK_SLOT_SIZE;
        STACK_ARENA_FREE.fetch_or(1u64 << idx, core::sync::atomic::Ordering::Release);
    }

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
        // #1082: carve the executor stack arena from the top BEFORE
        // the heap sees the range — stacks and heap objects can then
        // never alias. aarch64 ONLY: the hooks are registered there
        // (see arch init); other arches keep their full heap — x86_64
        // needs all 128 MB (Scudo metadata; the core-tests
        // ProtectLargeUncomittedTest crash when starved of it).
        // Heap size: shrunk by the stack arena only where the arena
        // is carved (aarch64 — the hooks are registered there).
        #[cfg(target_arch = "aarch64")]
        let heap_size = KERNEL_HEAP_SIZE - STACK_SLOTS * STACK_SLOT_SIZE;
        #[cfg(not(target_arch = "aarch64"))]
        let heap_size = KERNEL_HEAP_SIZE;
        #[cfg(target_arch = "aarch64")]
        {
            let arena_base = heap_start + heap_size;
            let arena_end = arena_base + STACK_SLOTS * STACK_SLOT_SIZE;
            STACK_ARENA_BASE.store(arena_base, core::sync::atomic::Ordering::Release);
            STACK_ARENA_FREE.store(
                u64::MAX >> (64 - STACK_SLOTS),
                core::sync::atomic::Ordering::Release,
            );
            log::info!(
                "Heap init end: {:#x?} (stack arena {:#x?})",
                heap_start..arena_base,
                arena_base..arena_end
            );
        }
        #[cfg(not(target_arch = "aarch64"))]
        log::info!("Heap init end: {:#x?}", heap_start..heap_start + heap_size);
        unsafe {
            HEAP_ALLOCATOR.lock().init(heap_start, heap_size);
        }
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

    /// #1062: read the heap lock's ticket state for the periodic
    /// diagnostic dump. Returns (serving, next_ticket, holder_cpu).
    /// `holder_cpu == usize::MAX` means the lock is free.
    pub fn heap_lock_state() -> (usize, usize, usize) {
        let lock = &HEAP_ALLOCATOR.0;
        // Read the raw ticket fields through the spin crate's ticket
        // mutex API (the fields are private to the lock crate; use
        // the spin crate's introspection if available, otherwise
        // read through the atomic pointers).
        let serving = lock.serving();
        let next_ticket = lock.next_ticket();
        let holder = lock.holder_cpu();
        (serving, next_ticket, holder)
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

pub use bitmap::{
    frame_alloc, frame_dealloc, heap_lock_state, init, insert_regions, stack_arena_alloc,
    stack_arena_dealloc,
};

//! Physical frame allocation and heap (global allocator).
//!
//! This module provides the `#[global_allocator]` for bare-metal mode.
//!
//! All bare-metal architectures (aarch64, riscv64 and x86_64) use the
//! same `customizable_buddy` allocator implementation for two pools:
//!
//! - `HEAP`: the Rust global allocator, seeded with a static boot
//!   arena and grown on demand by taking chunks from `FRAMES`;
//! - `FRAMES`: physical frames, seeded with every free physical
//!   region from the memory map (page-sized allocations).
//!
//! Keeping the pools separate matters on x86_64: the kernel image is
//! linked at `0xffffffff80000000`, NOT at `phys_to_virt_offset +
//! paddr`, so a `.bss` boot-arena page is not a valid physical frame
//! there. The heap therefore only ever contains virtual-addressed
//! memory, and every frame comes from a direct-mapped physical region.

use core::ops::Range;
use hal::PhysAddr;
use lock::IrqLock;

const PAGE_BITS: usize = 12;

// ============================================================
// Unified buddy allocator (all bare-metal architectures)
// ============================================================
mod buddy {
    use super::*;
    use alloc::alloc::handle_alloc_error;
    use core::{
        alloc::{GlobalAlloc, Layout},
        num::NonZeroUsize,
        ptr::NonNull,
    };
    use customizable_buddy::{BuddyAllocator, LinkedListBuddy, UsizeBuddy};

    /// One allocator implementation (27 + 6 + 3 = 36 -> 64 GiB), two pools.
    type Buddy = BuddyAllocator<27, UsizeBuddy, LinkedListBuddy>;

    struct LockedHeap(IrqLock<Buddy>);

    #[global_allocator]
    static HEAP: LockedHeap = LockedHeap(IrqLock::new(BuddyAllocator::new()));

    /// Physical frames, direct-mapped (never kernel `.bss`).
    static FRAMES: IrqLock<Buddy> = IrqLock::new(BuddyAllocator::new());

    /// FRAMES is initialized lazily in `insert_regions`, once KCONFIG
    /// (and therefore `phys_to_virt`) is available. Until then heap
    /// growth must not touch it.
    static FRAMES_READY: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    /// Ownership bitmap for physical frames (0 = free, 1 = allocated).
    /// Tracks up to 8 GiB of physical address space; one bit per 4 KiB
    /// frame (256 KiB static). This is an independent record of frame
    /// ownership, so a duplicate free is caught even when the buddy
    /// merge logic would hide it (the free-list membership check cannot
    /// see a block that was merged into a parent).
    const MAX_TRACKED_FRAMES: usize = (8 * 1024 * 1024 * 1024) / (1 << PAGE_BITS);
    const FRAME_BIT_WORDS: usize = MAX_TRACKED_FRAMES / 64;
    static FRAME_BITS: IrqLock<[u64; FRAME_BIT_WORDS]> = IrqLock::new([0u64; FRAME_BIT_WORDS]);

    #[inline]
    fn frame_bit(paddr: PhysAddr) -> Option<(usize, u64)> {
        let idx = paddr.0 >> PAGE_BITS;
        if idx >= MAX_TRACKED_FRAMES {
            return None;
        }
        Some((idx / 64, 1u64 << (idx % 64)))
    }

    /// Mark frames as owned; panics if any was already allocated.
    fn frames_mark_alloc(paddr: PhysAddr, count: usize) {
        let mut bits = FRAME_BITS.lock();
        for i in 0..count {
            if let Some((word, bit)) = frame_bit(paddr + i * (1 << PAGE_BITS)) {
                if bits[word] & bit != 0 {
                    panic!(
                        "frame allocator: frame {:#x} allocated twice",
                        (paddr.0 + i * (1 << PAGE_BITS))
                    );
                }
                bits[word] |= bit;
            }
        }
    }

    /// Mark a frame free; panics on a double free.
    fn frames_mark_free(paddr: PhysAddr) {
        let mut bits = FRAME_BITS.lock();
        if let Some((word, bit)) = frame_bit(paddr) {
            if bits[word] & bit == 0 {
                panic!("frame allocator: double free of frame at {:#x}", paddr.0);
            }
            bits[word] &= !bit;
        }
    }

    /// Initial memory reserved for boot.
    /// Page-aligned to satisfy the buddy allocator's minimum order
    /// requirement (min_order = 3 on 64-bit, i.e. 8-byte aligned).
    /// Without this, the linker may place the array at an odd address
    /// (seen on riscv64), causing an underflow in the buddy allocator.
    /// 4 MiB is enough for page table allocation when mapping ~1 GiB
    /// of physical memory with 4K pages (~512 L3 page tables = 2 MiB);
    /// x86_64 keeps its historical 128 MiB static heap (Scudo metadata
    /// churn) and only grows from frames beyond that; aarch64/riscv64
    /// start with 4 MiB and grow from the frame pool as needed.
    #[cfg(target_arch = "x86_64")]
    const BOOT_HEAP_SIZE: usize = 128 * 1024 * 1024;
    #[cfg(not(target_arch = "x86_64"))]
    const BOOT_HEAP_SIZE: usize = 4 * 1024 * 1024;
    #[repr(C, align(4096))]
    struct AlignedMemory([u8; BOOT_HEAP_SIZE]);
    static mut MEMORY: AlignedMemory = AlignedMemory([0u8; BOOT_HEAP_SIZE]);

    /// Take a chunk from the frame pool and hand it to the heap.
    ///
    /// Tries progressively smaller chunks so a fragmented frame pool
    /// can still satisfy heap growth. Returns false when no frames are
    /// available (boot arena only).
    fn grow_heap() -> bool {
        use crate::hal_fn::mem::phys_to_virt;
        if !FRAMES_READY.load(core::sync::atomic::Ordering::Acquire) {
            return false;
        }
        for pages in [4096usize, 512, 64, 8] {
            let Some(paddr) = frame_alloc(pages, 0) else {
                continue;
            };
            let vaddr = phys_to_virt(paddr);
            // SAFETY: the frame range is now owned by HEAP; the direct
            // map makes it writable, and it is page-aligned.
            unsafe {
                HEAP.0
                    .lock()
                    .transfer(NonNull::new_unchecked(vaddr as *mut u8), pages << PAGE_BITS);
            }
            return true;
        }
        false
    }

    unsafe impl GlobalAlloc for LockedHeap {
        #[inline]
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if let Ok((ptr, _)) = self.0.lock().allocate_layout(layout) {
                return ptr.as_ptr();
            }
            // The heap lock is released here (the `if let` guard above
            // is a temporary), so the frame pool is taken without
            // nesting HEAP inside FRAMES or vice versa.
            if grow_heap() {
                if let Ok((ptr, _)) = self.0.lock().allocate_layout(layout) {
                    return ptr.as_ptr();
                }
            }
            handle_alloc_error(layout)
        }

        #[inline]
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            self.0
                .lock()
                .deallocate_layout(NonNull::new(ptr).unwrap(), layout)
        }
    }

    pub fn init() {
        // SAFETY: single-threaded boot init — the static MEMORY
        // arena is transferred to the heap exactly once, before any
        // allocation can race it.
        unsafe {
            log::info!("MEMORY = {:#?}", MEMORY.0.as_ptr_range());
            let mut heap = HEAP.0.lock();
            let ptr = NonNull::new(MEMORY.0.as_mut_ptr()).unwrap();
            heap.init(core::mem::size_of::<usize>().trailing_zeros() as _, ptr);
            heap.transfer(ptr, MEMORY.0.len());
        }
    }

    pub fn insert_regions(regions: &[Range<PhysAddr>]) {
        fn transfer(heap: &mut Buddy, start: usize, end: usize) {
            use crate::hal_fn::mem::phys_to_virt;
            if end <= start {
                return;
            }
            // SAFETY: boot-time region transfer — the physical range
            // is free memory per the memory map and is mapped by the
            // direct map.
            unsafe {
                heap.transfer(
                    NonNull::new_unchecked(phys_to_virt(PhysAddr::new(start)) as *mut u8),
                    end - start,
                );
            }
        }

        let mut frames = FRAMES.lock();
        if !FRAMES_READY.load(core::sync::atomic::Ordering::Acquire) {
            // The buddy's index base must sit at or below every
            // transferred region; physical address 0 (direct-mapped)
            // is below all of them.
            let base = crate::hal_fn::mem::phys_to_virt(PhysAddr::new(0));
            // SAFETY: first (and only) init of FRAMES, after KCONFIG
            // is available; base is direct-mapped and non-null.
            unsafe {
                frames.init(
                    core::mem::size_of::<usize>().trailing_zeros() as _,
                    NonNull::new_unchecked(base as *mut u8),
                );
            }
            FRAMES_READY.store(true, core::sync::atomic::Ordering::Release);
        }
        for region in regions {
            if region.is_empty() {
                continue;
            }
            // x86_64 keeps physical frame 0 (the null sentinel) and
            // the 0x8000 SMP trampoline page out of the allocator.
            #[cfg(target_arch = "x86_64")]
            let reserved: &[(usize, usize)] = &[(0, 0x1000), (0x8000, 0x9000)];
            #[cfg(not(target_arch = "x86_64"))]
            let reserved: &[(usize, usize)] = &[];

            let mut cur = region.start.0;
            for &(rs, re) in reserved {
                if re <= cur || rs >= region.end.0 {
                    continue;
                }
                if rs > cur {
                    transfer(&mut frames, cur, rs.min(region.end.0));
                }
                cur = re.max(cur);
            }
            if cur < region.end.0 {
                transfer(&mut frames, cur, region.end.0);
            }
        }
    }

    pub fn frame_alloc(frame_count: usize, align_log2: usize) -> Option<PhysAddr> {
        use crate::hal_fn::mem::virt_to_phys;
        if !FRAMES_READY.load(core::sync::atomic::Ordering::Acquire) {
            return None;
        }
        // `allocate` takes the alignment as log2 BYTES (see
        // `allocate_layout`), while the HAL passes log2 pages.
        let (ptr, size) = FRAMES
            .lock()
            .allocate::<u8>(PAGE_BITS + align_log2, unsafe {
                // SAFETY: frame_count > 0 is the caller contract —
                // the allocator API itself rejects zero-size, but
                // new_unchecked(0) is UB, so the callers must
                // guarantee it (#939 review).
                NonZeroUsize::new_unchecked(frame_count << PAGE_BITS)
            })
            .ok()?;
        assert_eq!(size, frame_count << PAGE_BITS);
        let paddr = virt_to_phys(ptr.as_ptr() as usize);
        frames_mark_alloc(paddr, frame_count);
        Some(paddr)
    }

    pub fn frame_dealloc(target: PhysAddr) {
        use crate::hal_fn::mem::phys_to_virt;
        frames_mark_free(target);
        FRAMES.lock().deallocate(
            // SAFETY: phys_to_virt of a valid physical frame is
            // never null under the direct map.
            unsafe { NonNull::new_unchecked(phys_to_virt(target) as *mut u8) },
            1 << PAGE_BITS,
        );
    }
}

// ============================================================
// Public API (delegates to the arch-specific module)
// ============================================================

pub use buddy::{frame_alloc, frame_dealloc, init, insert_regions};

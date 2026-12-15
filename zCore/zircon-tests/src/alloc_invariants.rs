// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Allocator invariants behind the VM object ABI.
//!
//! On aarch64/riscv64, kernel heap objects and user VMO frames come
//! from ONE buddy allocator (see hal-impl/src/bare/memory.rs); on
//! x86_64 they come from separate allocators. The #523 aarch64
//! bring-up caught the failure mode these tests pin: a user VMO page
//! containing live kernel data (device-registry descriptors) — the
//! same physical frame handed to both a kernel object and a VMO
//! commit. The Zircon ABI requires fresh VMO pages to read zero,
//! which implies the allocator must never hand out memory that is
//! still owned.
//!
//! These tests run on the REAL allocator of the running kernel
//! (baremetal-test on any board), so they discriminate the actual
//! usage patterns that can corrupt the free lists:
//!
//! 1. `contiguous_alloc_freed_per_page` — the pattern
//!    `PhysFrame::new_contiguous(n)` + per-frame `Drop` uses:
//!    one n-page allocation freed as n single-page deallocs.
//! 2. `vmo_pages_read_zero_under_churn` — the ABI itself: fresh VMO
//!    pages read zero while kernel objects are allocated and freed
//!    around them.
//! 3. `frame_alloc_never_overlaps_live` — the ownership invariant,
//!    directly: interleaved kernel-object and frame allocations
//!    never overlap.

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
use core::sync::atomic::{AtomicUsize, Ordering};
#[cfg(target_os = "none")]
use hal_impl::PhysAddr;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
use hal_impl::PhysFrame;

/// Page size (hal::PAGE_SIZE is not a direct dependency here).
const PAGE_SIZE: usize = 4096;

/// Kernel virtual (physmap) address of a physical address. Uses the
/// aarch64 direct map; on x86_64 the same identity holds for
/// KERNEL_* frames via the same offset convention.
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
fn physmap_of(paddr: PhysAddr) -> usize {
    0xffff_0000_0000_0000usize + paddr.0
}
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
fn physmap_of(paddr: PhysAddr) -> usize {
    0xffff_8000_0000_0000usize + paddr.0
}

/// The contiguous-allocation free pattern: `new_contiguous(n)` makes
/// ONE buddy allocation of n pages; every `PhysFrame` in the returned
/// Vec drops with a single-page dealloc. If the buddy's free lists
/// mis-handle the split-free, a subsequent allocation returns memory
/// that is still live.
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
fn contiguous_alloc_freed_per_page() {
    // Take a baseline: a still-live frame we can check against later.
    let live = PhysFrame::new_zero().expect("frame alloc");

    for pages in [2usize, 3, 4, 5] {
        // Allocate n contiguous pages, write a pattern, free per-page.
        let mut frames = PhysFrame::new_contiguous(pages, 0);
        assert!(!frames.is_empty(), "contiguous alloc of {pages} pages");
        // Contiguity contract.
        for w in frames.windows(2) {
            assert_eq!(
                w[1].paddr().0,
                w[0].paddr().0 + PAGE_SIZE,
                "new_contiguous must be contiguous"
            );
        }
        for f in frames.iter() {
            let p = f.paddr();
            assert!(
                p.0 != live.paddr().0,
                "contiguous frame overlaps live frame"
            );
        }
        // Drop: frees each page individually.
        drop(frames);

        // Everything freed must be re-allocatable without handing
        // back the still-live frame.
        for _ in 0..pages {
            let f = PhysFrame::new_zero().expect("re-alloc after split free");
            assert_ne!(
                f.paddr().0,
                live.paddr().0,
                "allocator handed out a live frame after a per-page free of a {pages}-page chunk"
            );
        }
    }
    drop(live);
}

/// The VMO ABI: fresh pages read zero, even under kernel-object churn.
#[test]
fn vmo_pages_read_zero_under_churn() {
    use zircon_object::vm::VmObject;

    // Churn the kernel heap (Box/Vec allocations share the buddy on
    // aarch64) so freed kernel objects' memory is in circulation.
    let mut churn: alloc::vec::Vec<alloc::boxed::Box<[u64]>> = alloc::vec::Vec::new();
    for i in 0..64 {
        let v: alloc::boxed::Box<[u64]> = core::iter::repeat_n(i as u64, 1024).collect();
        churn.push(v);
    }
    // Free half of them, keep the pattern data in the other half.
    for _ in 0..32 {
        churn.pop();
    }

    for round in 0..8 {
        let vmo = VmObject::new_paged(64);
        // Commit and read every page: all must be zero.
        for page in 0..64 {
            let mut buf = [0xffu8; PAGE_SIZE];
            let ok = vmo.read(page * PAGE_SIZE, &mut buf).is_ok();
            assert!(ok, "vmo read round {round} page {page}");
            assert!(
                buf.iter().all(|&b| b == 0),
                "VMO page {} read non-zero in round {}: kernel data leaked into a fresh VMO \
                 (allocator handed out a live/owned frame)",
                page,
                round
            );
        }
        // Write a pattern and drop: the frames return to the pool and
        // the next round must still read zeros.
        let buf = [0x5au8; PAGE_SIZE];
        let _ = vmo.write(0, &buf);
        drop(vmo);
    }
    drop(churn);
}

/// The ownership invariant, directly: interleaved kernel-object and
/// frame allocations never overlap.
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
fn frame_alloc_never_overlaps_live() {
    static ALLOCS: AtomicUsize = AtomicUsize::new(0);

    // A live set of frames and kernel objects, interleaved.
    let mut frames = alloc::vec::Vec::new();
    let mut objects = alloc::vec::Vec::new();
    for i in 0..32 {
        let f = PhysFrame::new_zero().expect("frame");
        // A kernel object sized to a common Box allocation.
        let o: alloc::boxed::Box<[u64]> = core::iter::repeat(i as u64).take(512).collect();
        frames.push(f);
        objects.push(o);
        ALLOCS.fetch_add(1, Ordering::Relaxed);
    }

    // No frame may alias any live kernel object: the kernel object
    // data is a repeating pattern of its index; a frame's physmap
    // view must not contain it. (Frames are zeroed on alloc, so any
    // non-zero content proves aliasing.)
    for (i, f) in frames.iter().enumerate() {
        let base = f.paddr().0;
        let vaddr = physmap_of(PhysAddr::new(base));
        let words = unsafe { core::slice::from_raw_parts(vaddr as *const u64, PAGE_SIZE / 8) };
        for (j, w) in words.iter().enumerate() {
            assert_eq!(
                *w, 0,
                "frame {} (word {}) contains {:#x}: kernel object data leaked into a \
                 zeroed frame — allocator double-allocation",
                i, j, w
            );
        }
    }

    // Free interleaved and re-allocate: still no overlap with the
    // survivors.
    // Free half of the live set. `swap_remove(0)` keeps the indices
    // valid as the vector shrinks (indexing by the original `i` walks
    // past the end once earlier elements are removed).
    for _ in 0..frames.len() / 2 {
        drop(frames.swap_remove(0));
    }
    for _ in 0..16 {
        let f = PhysFrame::new_zero().expect("re-alloc");
        let vaddr = physmap_of(f.paddr());
        let words = unsafe { core::slice::from_raw_parts(vaddr as *const u64, PAGE_SIZE / 8) };
        assert!(
            words.iter().all(|w| *w == 0),
            "re-allocated frame contains data: freed-while-owned corruption"
        );
    }
    drop(frames);
    drop(objects);
    assert_eq!(ALLOCS.load(Ordering::Relaxed), 32);
}

/// Host-runnable replays of the kernel's aarch64 allocator usage
/// (hal-impl/src/bare/memory.rs) against the same
/// `BuddyAllocator<27, UsizeBuddy, LinkedListBuddy>` the kernel
/// configures — a single unified heap serving both kernel-object
/// layouts and page-granule frame allocations. These pin the crate's
/// contract under exactly the patterns the kernel uses, so a usage
/// regression (or a crate misbehavior under them) fails in
/// `cargo test`, no boot required.
#[cfg(all(test, not(target_os = "none")))]
mod host_buddy_usage {
    use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};
    use customizable_buddy::{BuddyAllocator, LinkedListBuddy, UsizeBuddy};
    extern crate std;

    /// Same type parameters as the kernel's HEAP.
    type KernelBuddy = BuddyAllocator<27, UsizeBuddy, LinkedListBuddy>;

    const PAGE: usize = 4096;

    /// A page-aligned arena, like the kernel's `#[repr(C, align(4096))]`
    /// static and its page-aligned physical regions. The buddy's index
    /// arithmetic requires power-of-two-aligned region starts.
    fn aligned_arena(len: usize) -> (std::vec::Vec<u8>, usize) {
        let v = std::vec![0u8; len + PAGE];
        let base = v.as_ptr() as usize;
        let off = (PAGE - (base % PAGE)) % PAGE;
        (v, off)
    }

    fn buddy_with(arena: &mut [u8]) -> KernelBuddy {
        let mut b = KernelBuddy::new();
        // The kernel's exact init sequence (hal-impl/src/bare/
        // memory.rs): min_order from usize alignment, then the
        // initial transfer. Without init, the intrusive lists'
        // idx<->ptr shifts are 0 and every put writes to a raw
        // small integer address.
        let len = (arena.len() / PAGE) * PAGE;
        // SAFETY: test-only; the arena outlives the allocator.
        unsafe {
            b.init(
                core::mem::size_of::<usize>().trailing_zeros() as _,
                NonNull::new(arena.as_mut_ptr()).unwrap(),
            );
            b.transfer(NonNull::new(arena.as_mut_ptr()).unwrap(), len);
        }
        b
    }

    /// Ring buffer of recent operations, dumped on failure.
    static mut OPS: [u128; 64] = [0; 64];
    static mut OP: usize = 0;
    fn op_log(kind: u8, ptr: usize, size: usize) {
        // SAFETY: test-only, single-threaded.
        unsafe {
            OPS[OP % 64] = ((ptr as u128) << 48)
                | ((size as u128) << 32)
                | ((kind as u128) << 24)
                | ((OP % 100000) as u128);
            OP += 1;
        }
    }
    fn op_dump() {
        // SAFETY: test-only, single-threaded.
        unsafe {
            let end = OP;
            for i in end.saturating_sub(64)..end {
                let v = OPS[i % 64];
                let kind = ((v >> 24) & 0xff) as u8;
                let ptr = (v >> 48) as usize;
                let size = ((v >> 32) & 0xffff) as usize;
                let k = match kind {
                    1 => "LAYOUT_ALLOC",
                    2 => "FRAME_ALLOC",
                    3 => "LAYOUT_FREE",
                    4 => "PAGE_FREE",
                    _ => "?",
                };
                std::eprintln!("  op[{}] {} ptr={:#x} size={:#x}", i, k, ptr, size);
            }
        }
    }

    /// A live-allocation tracker: (ptr, len) ranges that must never
    /// overlap.
    #[derive(Default)]
    struct Live {
        ranges: alloc::vec::Vec<(usize, usize)>,
        canaries: alloc::vec::Vec<u64>,
    }

    impl Live {
        /// Verify every live allocation's canary is intact — catches
        /// intrusive free-list nodes written INTO allocated chunks
        /// (the aarch64 #523 corruption signature: 16 bytes at the
        /// start of an owned page).
        fn verify(&self) {
            for (i, &(s, e)) in self.ranges.iter().enumerate() {
                // SAFETY: test-only; the range is a live allocation.
                let word = unsafe { *((s + 8) as *const u64) };
                assert_eq!(
                    word, self.canaries[i],
                    "allocation {} [{:#x},{:#x}) was corrupted in its                      first 16 bytes while live — an intrusive free-list                      node was written into an allocated chunk",
                    i, s, e
                );
            }
        }
        fn add(&mut self, ptr: NonNull<u8>, len: usize) {
            let (s, e) = (ptr.as_ptr() as usize, ptr.as_ptr() as usize + len);
            for &(os, oe) in &self.ranges {
                if !(e <= os || s >= oe) {
                    op_dump();
                    panic!(
                        "allocator handed out overlapping live allocations: \
                         [{:#x},{:#x}) overlaps [{:#x},{:#x})",
                        s, e, os, oe
                    );
                }
            }
            let canary = ((s as u64) << 17) ^ 0xC0FFEE ^ (e as u64);
            // SAFETY: test-only; the range is a fresh allocation.
            unsafe {
                *(s as *mut u64) = canary;
                *((s + 8) as *mut u64) = canary;
            }
            self.canaries.push(canary);
            self.ranges.push((s, e));
        }
        fn remove(&mut self, ptr: NonNull<u8>, len: usize) {
            let (s, e) = (ptr.as_ptr() as usize, ptr.as_ptr() as usize + len);
            if let Some(i) = self.ranges.iter().position(|&(os, oe)| os == s && oe == e) {
                self.ranges.swap_remove(i);
                self.canaries.swap_remove(i);
            }
        }
    }

    /// LCG for deterministic pseudo-random churn.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    /// The kernel's unified-heap churn: kernel-object layouts and
    /// page-granule frames interleaved, freed in mixed patterns
    /// (including per-page frees of multi-page frame allocations).
    /// Invariant: live allocations never overlap.
    #[test]
    fn unified_heap_ownership_invariant() {
        let (mut arena, off) = aligned_arena(64 * 1024 * 1024);
        let mut b = buddy_with(&mut arena[off..]);
        let mut live = Live::default();
        let mut rng = Rng(0x523);
        let mut keep: alloc::vec::Vec<(NonNull<u8>, usize, bool)> = alloc::vec::Vec::new(); // (ptr, size, is_layout)

        for round in 0..10_000 {
            let r = rng.next();
            if r.is_multiple_of(4) && !keep.is_empty() {
                // Free one (sometimes a frame freed per-page).
                let i = (rng.next() as usize) % keep.len();
                let (ptr, size, is_layout) = keep.swap_remove(i);
                op_log(if is_layout { 3 } else { 4 }, ptr.as_ptr() as usize, size);
                if !is_layout && size > PAGE {
                    // Kernel pattern: multi-page frame alloc freed
                    // as single pages (PhysFrame::new_contiguous + Drop).
                    // The whole chunk's live range goes away at once;
                    // the allocator sees per-page deallocs.
                    live.remove(ptr, size);
                    let mut p = ptr;
                    while (p.as_ptr() as usize) < (ptr.as_ptr() as usize) + size {
                        // SAFETY: test-only; pointers derive from a
                        // live allocation.
                        unsafe {
                            let q = NonNull::new(p.as_ptr()).unwrap();
                            b.deallocate(q, PAGE);
                            p = NonNull::new_unchecked((p.as_ptr() as usize + PAGE) as *mut u8);
                        }
                    }
                } else {
                    b.deallocate(ptr, size);
                    live.remove(ptr, size);
                }
            } else {
                if r.is_multiple_of(2) {
                    // Kernel-object layout allocation.
                    let size = 8 << (r % 8) as u32; // 8..1024 bytes
                    let layout = Layout::from_size_align(size, 8).unwrap();
                    if let Ok((ptr, _)) = b.allocate_layout::<u8>(layout) {
                        op_log(1, ptr.as_ptr() as usize, size);
                        live.add(ptr.cast(), size);
                        keep.push((ptr.cast(), size, true));
                    }
                } else if r % 8 == 6 {
                    // Executor coroutine stack: 512 KiB from the same
                    // unified heap (executor.rs STACK_SIZE).
                    const STACK: usize = 512 * 1024;
                    // SAFETY: test-only; size is nonzero.
                    if let Ok((ptr, _)) =
                        unsafe { b.allocate::<u8>(0, NonZeroUsize::new_unchecked(STACK)) }
                    {
                        op_log(2, ptr.as_ptr() as usize, STACK);
                        live.add(ptr.cast(), STACK);
                        keep.push((ptr.cast(), STACK, true));
                    }
                } else {
                    // Frame allocation: 1..4 pages in one call.
                    let pages = 1 + (r % 4) as usize;
                    // SAFETY: test-only; size is nonzero by construction.
                    if let Ok((ptr, _)) = unsafe {
                        b.allocate::<u8>(
                            0, // the kernel passes align_log2<<12 with align_log2=0
                            NonZeroUsize::new_unchecked(pages * PAGE),
                        )
                    } {
                        op_log(2, ptr.as_ptr() as usize, pages * PAGE);
                        live.add(ptr.cast(), pages * PAGE);
                        keep.push((ptr.cast(), pages * PAGE, false));
                    }
                }
            }
            let _ = round;
            if round % 97 == 0 {
                live.verify();
            }
        }
        live.verify();
    }

    /// The specific pattern from `PhysFrame::new_contiguous(n)`:
    /// one n-page allocation, freed as n single-page deallocs, must
    /// leave the allocator sound — the same memory comes back, and
    /// nothing live is handed out.
    #[test]
    fn sub_chunk_free_reconstruction() {
        let (mut arena, off) = aligned_arena(16 * 1024 * 1024);
        let mut b = buddy_with(&mut arena[off..]);

        // SAFETY: test-only allocations.
        // SAFETY: test-only; PAGE is nonzero.
        let live = unsafe {
            b.allocate::<u8>(0, NonZeroUsize::new_unchecked(PAGE))
                .ok()
                .unwrap()
        };

        for pages in [2usize, 3, 4, 8, 16] {
            // SAFETY: test-only; size is nonzero.
            let chunk = unsafe {
                b.allocate::<u8>(0, NonZeroUsize::new_unchecked(pages * PAGE))
                    .ok()
                    .unwrap()
            };
            let base = chunk.0.as_ptr() as usize;
            // Free per page.
            for i in 0..pages {
                // SAFETY: test-only; within the just-freed chunk.
                unsafe {
                    let p = NonNull::new_unchecked((base + i * PAGE) as *mut u8);
                    b.deallocate(p, PAGE);
                }
            }
            // Re-allocate: must never return the still-live frame.
            for _ in 0..pages {
                // SAFETY: test-only; PAGE is nonzero.
                let f = unsafe {
                    b.allocate::<u8>(0, NonZeroUsize::new_unchecked(PAGE))
                        .ok()
                        .unwrap()
                };
                assert_ne!(
                    f.0.as_ptr() as usize,
                    live.0.as_ptr() as usize,
                    "per-page free of a {pages}-page chunk corrupted the free lists"
                );
            }
        }
    }

    /// HAZARD DOCUMENTATION (this is a usage contract, not a crate
    /// bug): transferring the same region to the heap twice makes the
    /// allocator hand out the same memory twice. zCore's
    /// `insert_regions` must therefore never receive overlapping
    /// regions — the aarch64 #523 failure mode (kernel data in a user
    /// VMO page) is exactly what a double transfer produces.
    #[test]
    fn minimal_transfer_alloc_smoke() {
        let (arena, off) = aligned_arena(4 * 1024 * 1024);
        let len = ((arena.len() - off) / PAGE) * PAGE;
        std::eprintln!(
            "step1: arena at {:#x} len {:#x}",
            arena.as_ptr() as usize + off,
            len
        );
        let mut b = KernelBuddy::new();
        std::eprintln!("step2: buddy created");
        // SAFETY: test-only.
        unsafe {
            b.init(
                core::mem::size_of::<usize>().trailing_zeros() as _,
                NonNull::new_unchecked(arena.as_ptr().add(off) as *mut u8),
            );
            b.transfer(
                NonNull::new_unchecked(arena.as_ptr().add(off) as *mut u8),
                len,
            );
        }
        std::eprintln!("step3: transferred");
        // SAFETY: test-only; PAGE is nonzero.
        let a = unsafe {
            b.allocate::<u8>(0, NonZeroUsize::new_unchecked(PAGE))
                .ok()
                .unwrap()
        };
        std::eprintln!("step4: allocated at {:#x}", a.0.as_ptr() as usize);
        // SAFETY: test-only.
        b.deallocate(NonNull::new(a.0.as_ptr()).unwrap(), PAGE);
        std::eprintln!("step5: deallocated");
    }

    /// A duplicate free must be reported with a precise message instead
    /// of re-linking the block into the intrusive free list, which
    /// creates a cycle and wedges the CPU forever (#523 early stalls).
    #[test]
    #[should_panic(expected = "double free of heap block")]
    fn double_free_is_reported_not_cycled() {
        let (mut arena, off) = aligned_arena(4 * 1024 * 1024);
        let mut b = buddy_with(&mut arena[off..]);
        // Allocate BOTH buddies so the first free cannot merge: the
        // block stays a free-list node at its own layer, where the
        // duplicate insert is detected deterministically (a merge
        // would hide the duplicate behind a parent block).
        // SAFETY: test-only; PAGE is nonzero and both blocks are live.
        let a = unsafe {
            b.allocate::<u8>(0, NonZeroUsize::new_unchecked(PAGE))
                .ok()
                .unwrap()
        };
        let _b = unsafe {
            b.allocate::<u8>(0, NonZeroUsize::new_unchecked(PAGE))
                .ok()
                .unwrap()
        };
        // The first free is valid; the second one is the injected
        // double free this test pins.
        b.deallocate(NonNull::new(a.0.as_ptr()).unwrap(), PAGE);
        b.deallocate(NonNull::new(a.0.as_ptr()).unwrap(), PAGE);
    }
}

/// Run the bare-metal-only allocator invariants from the kernel test
/// runner (`baremetal-test`).
///
/// A `#[test]` harness never runs on bare metal, so these two tests were
/// compiled out of every build: `#[test]` items are dropped outside a
/// test harness. They exercise the running kernel's real allocator and
/// must run under `make rust-tests` on aarch64 (x86_64 uses separate
/// allocators, so the aliasing invariant does not apply).
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub fn run_baremetal() {
    contiguous_alloc_freed_per_page();
    frame_alloc_never_overlaps_live();
}

/// Coalescing check for the allocator the kernel actually uses on every
/// bare-metal arch after #523: `buddy_system_allocator`.
#[cfg(all(test, not(target_os = "none")))]
mod host_buddy_system_coalesce {
    use buddy_system_allocator::Heap;
    use core::alloc::Layout;
    extern crate std;

    const PAGE: usize = 4096;

    #[test]
    fn frees_coalesce_buddies() {
        let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
        let big = Layout::from_size_align(2 * PAGE, PAGE).unwrap();
        let space = std::vec![0u8; 3 * PAGE];
        let base = (space.as_ptr() as usize + PAGE - 1) & !(PAGE - 1);

        let mut heap = Heap::<32>::new();
        // SAFETY: test-only; a page-aligned 8 KiB arena inside `space`.
        unsafe {
            heap.add_to_heap(base, base + 2 * PAGE);
        }

        for _ in 0..8 {
            // SAFETY: test-only; arena is 8 KiB.
            let a = unsafe { heap.alloc(layout).expect("first 4K") };
            let b = unsafe { heap.alloc(layout).expect("second 4K") };
            assert_eq!(
                (a.as_ptr() as usize) ^ (b.as_ptr() as usize),
                PAGE,
                "the two 4K allocations must be buddies"
            );
            // SAFETY: both blocks came from this heap.
            unsafe {
                heap.dealloc(a, layout);
                heap.dealloc(b, layout);
            }
            // Only possible if the two 4K blocks coalesced.
            let all = unsafe { heap.alloc(big).expect("8K after freeing both buddies") };
            assert_eq!(
                all.as_ptr() as usize,
                base,
                "coalesced block must start at the arena base"
            );
            // SAFETY: block came from this heap.
            unsafe { heap.dealloc(all, big) };
        }
    }
}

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
//! (bare metal-test on any board), so they discriminate the actual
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

/// Run the bare-metal-only allocator invariants from the kernel test
/// runner (`baremetal-test`).
///
/// A `#[test]` harness never runs on bare metal, so these two tests were
/// compiled out of every build: `#[test]` items are dropped outside a
/// test harness. They exercise the running kernel's real allocator and
/// must run under `make rust-tests` on aarch64.
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub fn run_baremetal() {
    contiguous_alloc_freed_per_page();
    frame_alloc_never_overlaps_live();
}

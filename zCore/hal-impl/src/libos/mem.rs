//! Physical memory operations.

use alloc::vec::Vec;
use core::ops::Range;

use bitmap_allocator::BitAlloc;
use lock::IrqLock;

use super::mock_mem::MockMemory;
use crate::{PhysAddr, VirtAddr, PAGE_SIZE};

type FrameAlloc = bitmap_allocator::BitAlloc1M;

/// Physical memory size = 1GiB
pub(super) const PMEM_SIZE: usize = 0x4000_0000;

use core::sync::atomic::{AtomicUsize, Ordering};

/// Tracks total frames allocated and deallocated for leak detection.
static FRAMES_ALLOCATED: AtomicUsize = AtomicUsize::new(0);
static FRAMES_DEALLOCATED: AtomicUsize = AtomicUsize::new(0);

/// Allocate a single physical frame. Returns the physical address (offset
/// within mock physical memory), or None if no frames available.
/// Exposed for use by ZcoreKernelHandler in libos mode.
pub fn frame_alloc() -> Option<PhysAddr> {
    let result = FRAME_ALLOCATOR
        .lock()
        .alloc()
        .map(|id| PhysAddr::new(id * crate::PAGE_SIZE));
    if result.is_some() {
        FRAMES_ALLOCATED.fetch_add(1, Ordering::Relaxed);
    } else {
        let alloc = FRAMES_ALLOCATED.load(Ordering::Relaxed);
        let dealloc = FRAMES_DEALLOCATED.load(Ordering::Relaxed);
        eprintln!(
            "FRAME EXHAUSTION: allocated={}, deallocated={}, leaked={}",
            alloc,
            dealloc,
            alloc - dealloc
        );
    }
    result
}

/// Allocate contiguous physical frames.
pub fn frame_alloc_contiguous(frame_count: usize, align_log2: usize) -> Option<PhysAddr> {
    let result = FRAME_ALLOCATOR
        .lock()
        .alloc_contiguous(None, frame_count, align_log2)
        .map(|id| PhysAddr::new(id * crate::PAGE_SIZE));
    if result.is_some() {
        FRAMES_ALLOCATED.fetch_add(frame_count, Ordering::Relaxed);
    }
    result
}

/// Deallocate a physical frame by its address.
pub fn frame_dealloc(paddr: PhysAddr) {
    FRAME_ALLOCATOR.lock().dealloc(paddr.0 / crate::PAGE_SIZE);
    FRAMES_DEALLOCATED.fetch_add(1, Ordering::Relaxed);
}

/// Return (allocated, deallocated) frame counts for leak detection.
pub fn frame_stats() -> (usize, usize) {
    (
        FRAMES_ALLOCATED.load(Ordering::Relaxed),
        FRAMES_DEALLOCATED.load(Ordering::Relaxed),
    )
}

pub(super) static FRAME_ALLOCATOR: spin::Lazy<IrqLock<FrameAlloc>> = spin::Lazy::new(|| {
    let mut allocator = FrameAlloc::DEFAULT;
    allocator.insert(1..PMEM_SIZE / PAGE_SIZE);
    IrqLock::new(allocator)
});
pub(crate) static MOCK_PHYS_MEM: spin::Lazy<MockMemory> =
    spin::Lazy::new(|| MockMemory::new(PMEM_SIZE));

hal_fn_impl! {
    impl mod crate::hal_fn::mem {
        fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
            MOCK_PHYS_MEM.phys_to_virt(paddr)
        }

        fn free_pmem_regions() -> Vec<Range<PhysAddr>> {
            let range = PhysAddr::new(PAGE_SIZE)..PhysAddr::new(PMEM_SIZE);
            vec![range]
        }

        fn pmem_read(paddr: PhysAddr, buf: &mut [u8]) {
            trace!("pmem read: paddr={:#x}, len={:#x}", paddr, buf.len());
            assert!(paddr.0 + buf.len() <= PMEM_SIZE);
            // Sync any anonymous user VA writes back to PMEM before reading.
            MOCK_PHYS_MEM.sync_user_to_pmem(paddr, buf.len());
            let src = (*MOCK_PHYS_MEM).as_ptr::<u8>(paddr);
            // SAFETY: the assert above bounds the copy within the
            // mock PMEM; the sync made both views current.
            unsafe { buf.as_mut_ptr().copy_from_nonoverlapping(src, buf.len()) };
        }

        fn pmem_write(paddr: PhysAddr, buf: &[u8]) {
            trace!("pmem write: paddr={:#x}, len={:#x}", paddr, buf.len());
            assert!(paddr.0 + buf.len() <= PMEM_SIZE);
            let dst = (*MOCK_PHYS_MEM).as_mut_ptr::<u8>(paddr);
            // SAFETY: the assert above bounds the copy within the
            // mock PMEM.
            unsafe { dst.copy_from_nonoverlapping(buf.as_ptr(), buf.len()) };
            // Sync the written data to any anonymous user VA pages.
            MOCK_PHYS_MEM.sync_pmem_to_user(paddr, buf.len());
        }

        fn pmem_zero(paddr: PhysAddr, len: usize) {
            trace!("pmem_zero: addr={:#x}, len={:#x}", paddr, len);
            assert!(paddr.0 + len <= PMEM_SIZE);
            // SAFETY: the assert above bounds the zeroing within
            // the mock PMEM.
            unsafe { core::ptr::write_bytes((*MOCK_PHYS_MEM).as_mut_ptr::<u8>(paddr), 0, len) };
            // Sync zeroed data to any anonymous user VA pages.
            MOCK_PHYS_MEM.sync_pmem_to_user(paddr, len);
        }

        fn pmem_copy(dst: PhysAddr, src: PhysAddr, len: usize) {
            trace!("pmem_copy: {:#x} <- {:#x}, len={:#x}", dst, src, len);
            assert!(src.0 + len <= PMEM_SIZE && dst.0 + len <= PMEM_SIZE);
            // Sync source from user VA first.
            MOCK_PHYS_MEM.sync_user_to_pmem(src, len);
            let dst_ptr = (*MOCK_PHYS_MEM).as_mut_ptr::<u8>(dst);
            let src_ptr = (*MOCK_PHYS_MEM).as_ptr::<u8>(src);
            unsafe { dst_ptr.copy_from_nonoverlapping(src_ptr, len) };
            // Sync destination to user VA.
            MOCK_PHYS_MEM.sync_pmem_to_user(dst, len);
        }

        fn frame_flush(_target: PhysAddr) {
            // do nothing
        }
    }
}

/// Change protection of user virtual pages.
/// Used to temporarily make RX pages writable for relocation patching.
/// Returns false (logged in mock_mem) if the host refused the change
/// (#538 (a)) — callers must not proceed with writes that depend on
/// the new protection.
pub fn pmem_mprotect(vaddr: VirtAddr, len: usize, prot: crate::MMUFlags) -> bool {
    MOCK_PHYS_MEM.mprotect(vaddr, len, prot)
}

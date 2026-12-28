use alloc::vec::Vec;

use crate::{PhysAddr, KHANDLER, PAGE_SIZE};

/// Which bitmap operation satisfies a frame request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOp {
    /// One frame, no alignment constraint: take the first free bit.
    Single,
    /// Contiguous run of `frame_count` frames at the requested alignment.
    Contiguous,
}

/// Classify a frame request.
///
/// The bitmap allocator's contiguous search (`find_contiguous`) always
/// restarts at bit 0 and walks sub-bitmap levels; on a fragmented
/// allocation map with a large used prefix that is tens of
/// milliseconds *with the frame lock held and interrupts disabled*
/// (measured: 24 ms for a single frame), stalling every other CPU's
/// allocation and deallocation. Single unaligned frames are the
/// overwhelming case (page faults, page-table pages, VMO commits), so
/// they use the O(1) "first free bit" path instead.
pub const fn frame_op(frame_count: usize, align_log2: usize) -> FrameOp {
    if frame_count == 1 && align_log2 == 0 {
        FrameOp::Single
    } else {
        FrameOp::Contiguous
    }
}

/// A 4K size physical frame.
#[derive(Debug)]
pub struct PhysFrame {
    paddr: PhysAddr,
    allocated: bool,
}

impl PhysFrame {
    /// A non-allocated sentinel frame (paddr 0). Used purely as a
    /// move-out placeholder when transferring ownership out of a
    /// Dropping wrapper (#536 — replaces a transmute_copy); dropping
    /// it is a no-op because `allocated` is false.
    pub fn empty() -> Self {
        Self {
            paddr: PhysAddr::new(0),
            allocated: false,
        }
    }

    /// Allocate one physical frame.
    pub fn new() -> Option<Self> {
        KHANDLER.frame_alloc().map(|paddr| Self {
            paddr,
            allocated: true,
        })
    }

    /// Allocate one physical frame and fill with zero.
    pub fn new_zero() -> Option<Self> {
        Self::new().map(|mut f| {
            f.zero();
            f
        })
    }

    fn alloc_contiguous_base(frame_count: usize, align_log2: usize) -> Option<PhysAddr> {
        KHANDLER.frame_alloc_contiguous(frame_count, align_log2)
    }

    /// Allocate contiguous physical frames.
    pub fn new_contiguous(frame_count: usize, align_log2: usize) -> Vec<Self> {
        Self::alloc_contiguous_base(frame_count, align_log2).map_or(Vec::new(), |base| {
            (0..frame_count)
                .map(|i| Self {
                    paddr: base + i * PAGE_SIZE,
                    allocated: true,
                })
                .collect()
        })
    }

    /// # Safety
    ///
    /// This function is unsafe because the user must ensure that this is an available physical
    /// frame.
    pub unsafe fn from_paddr(paddr: PhysAddr) -> Self {
        assert!(crate::addr::is_aligned(paddr.0));
        Self {
            paddr,
            allocated: false,
        }
    }

    /// Get the start physical address of this frame.
    pub fn paddr(&self) -> PhysAddr {
        self.paddr
    }

    /// convert to raw a pointer.
    pub fn as_ptr(&self) -> *const u8 {
        crate::mem::phys_to_virt(self.paddr) as *const u8
    }

    /// convert to a mutable raw pointer.
    pub fn as_mut_ptr(&self) -> *mut u8 {
        crate::mem::phys_to_virt(self.paddr) as *mut u8
    }

    /// Fill `self` with zero.
    pub fn zero(&mut self) {
        if !self.allocated {
            // #536 review: the `empty()` sentinel (paddr 0, not
            // allocated) must never write to physical memory it does
            // not own — zeroing a placeholder is a no-op.
            return;
        }
        crate::mem::pmem_zero(self.paddr, PAGE_SIZE);
    }
}

impl Drop for PhysFrame {
    fn drop(&mut self) {
        if self.allocated {
            // Clear stale user VA tracking before recycling the frame.
            // Without this, sync_pmem_to_user can write to unmapped
            // addresses when a recycled frame is used by a new VMO (#709).
            #[cfg(not(target_os = "none"))]
            crate::imp::mem::MOCK_PHYS_MEM.clear_paddr_mappings(self.paddr);
            KHANDLER.frame_dealloc(self.paddr)
        }
    }
}

/// The global physical frame contains all zeros.
pub static ZERO_FRAME: spin::Lazy<PhysFrame> =
    spin::Lazy::new(|| PhysFrame::new_zero().expect("failed to alloc zero frame"));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_frame_requests_use_the_constant_time_path() {
        assert_eq!(frame_op(1, 0), FrameOp::Single);
    }

    #[test]
    fn aligned_or_multi_frame_requests_use_the_contiguous_path() {
        assert_eq!(frame_op(2, 0), FrameOp::Contiguous);
        assert_eq!(frame_op(1, 1), FrameOp::Contiguous);
        assert_eq!(frame_op(4, 9), FrameOp::Contiguous);
    }

    /// The fast path relies on the bitmap crate's `alloc()` handing out
    /// distinct free bits and keeping its summary bitmap in sync: a
    /// double-handed frame would be silent memory corruption.
    #[test]
    fn single_frame_alloc_returns_distinct_frames() {
        use alloc::collections::BTreeSet;
        use bitmap_allocator::{BitAlloc, BitAlloc4K};

        // Same cascade implementation as the kernel's BitAlloc16M,
        // small enough for a test thread's stack.
        let mut ba = BitAlloc4K::default();
        ba.insert(0..4096);
        let mut seen = BTreeSet::new();
        for _ in 0..4096 {
            let idx = ba.alloc().expect("frames remain");
            assert!(seen.insert(idx), "frame {idx} handed out twice");
        }
        assert!(ba.alloc().is_none(), "allocator over-allocated");
    }
}

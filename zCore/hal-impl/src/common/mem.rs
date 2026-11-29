use alloc::vec::Vec;

use crate::{PhysAddr, KHANDLER, PAGE_SIZE};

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

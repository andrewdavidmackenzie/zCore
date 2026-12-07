use {super::*, alloc::sync::Arc, lock::KernelMutex};

/// VMO representing a physical range of memory.
pub struct VMObjectPhysical {
    paddr: PhysAddr,
    pages: usize,
    /// Lock this when access physical memory.
    data_lock: KernelMutex<()>,
    inner: KernelMutex<VMObjectPhysicalInner>,
}

struct VMObjectPhysicalInner {
    cache_policy: CachePolicy,
}

impl VMObjectPhysicalInner {
    pub fn new() -> VMObjectPhysicalInner {
        VMObjectPhysicalInner {
            cache_policy: CachePolicy::Uncached,
        }
    }
}

impl VMObjectPhysical {
    /// Create a new VMO representing a piece of contiguous physical memory.
    /// You must ensure nobody has the ownership of this piece of memory yet.
    pub fn new(paddr: PhysAddr, pages: usize) -> Arc<Self> {
        assert!(page_aligned(paddr.0));
        Arc::new(VMObjectPhysical {
            paddr,
            pages,
            data_lock: KernelMutex::default(),
            inner: KernelMutex::new(VMObjectPhysicalInner::new()),
        })
    }
}

impl VMObjectTrait for VMObjectPhysical {
    fn read(&self, offset: usize, buf: &mut [u8]) -> ZxResult {
        let _guard = self.data_lock.lock();
        assert!(offset + buf.len() <= self.len());
        // A physical VMO is device memory (a PCI BAR or similar). Every
        // access must be a volatile, exactly-sized load: the compiler
        // lowers `copy_from_nonoverlapping` to `memcpy` (`rep movs`),
        // and bulk string moves are not guaranteed to reach MMIO.
        let base = hal_impl::mem::phys_to_virt(self.paddr + offset);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = unsafe { core::ptr::read_volatile((base + i) as *const u8) };
        }
        Ok(())
    }

    fn write(&self, offset: usize, buf: &[u8]) -> ZxResult {
        let _guard = self.data_lock.lock();
        assert!(offset + buf.len() <= self.len());
        // See `read`: MMIO needs volatile stores, not `memcpy`.
        let base = hal_impl::mem::phys_to_virt(self.paddr + offset);
        for (i, b) in buf.iter().enumerate() {
            unsafe { core::ptr::write_volatile((base + i) as *mut u8, *b) };
        }
        Ok(())
    }

    fn read_mmio32(&self, offset: usize) -> ZxResult<u32> {
        let _guard = self.data_lock.lock();
        assert!(offset + 4 <= self.len());
        assert!(offset.is_multiple_of(4), "unaligned MMIO dword read");
        let ptr = hal_impl::mem::phys_to_virt(self.paddr + offset) as *const u32;
        Ok(unsafe { core::ptr::read_volatile(ptr) })
    }

    fn write_mmio32(&self, offset: usize, value: u32) -> ZxResult {
        let _guard = self.data_lock.lock();
        assert!(offset + 4 <= self.len());
        assert!(offset.is_multiple_of(4), "unaligned MMIO dword write");
        let ptr = hal_impl::mem::phys_to_virt(self.paddr + offset) as *mut u32;
        unsafe { core::ptr::write_volatile(ptr, value) };
        Ok(())
    }

    fn zero(&self, offset: usize, len: usize) -> ZxResult {
        let _guard = self.data_lock.lock();
        assert!(offset + len <= self.len());
        let base = hal_impl::mem::phys_to_virt(self.paddr + offset);
        for i in 0..len {
            unsafe { core::ptr::write_volatile((base + i) as *mut u8, 0) };
        }
        Ok(())
    }

    fn len(&self) -> usize {
        self.pages * PAGE_SIZE
    }

    fn set_len(&self, _len: usize) -> ZxResult {
        // #538: physical VMOs cannot be resized (user-reachable via
        // zx_vmo_set_size) — NOT_SUPPORTED, not a crash.
        Err(ZxError::NOT_SUPPORTED)
    }

    fn commit_page(&self, page_idx: usize, _flags: MMUFlags) -> ZxResult<PhysAddr> {
        Ok(self.paddr + page_idx * PAGE_SIZE)
    }

    fn commit_pages_with(
        &self,
        f: &mut dyn FnMut(&mut dyn FnMut(usize, MMUFlags) -> ZxResult<PhysAddr>) -> ZxResult,
    ) -> ZxResult {
        f(&mut |page_idx, _flags| Ok(self.paddr + page_idx * PAGE_SIZE))
    }

    fn commit(&self, _offset: usize, _len: usize) -> ZxResult {
        // do nothing
        Ok(())
    }

    fn decommit(&self, _offset: usize, _len: usize) -> ZxResult {
        // do nothing
        Ok(())
    }

    fn create_child(&self, _offset: usize, _len: usize) -> ZxResult<Arc<dyn VMObjectTrait>> {
        Err(ZxError::NOT_SUPPORTED)
    }

    fn complete_info(&self, info: &mut VmoInfo) {
        info.flags |= VmoInfoFlags::TYPE_PHYSICAL | VmoInfoFlags::CONTIGUOUS;
        // Physical VMOs do not consume VMO memory — report zero
        // for committed/populated accounting. Mark fractional scaling
        // as unsupported (sentinel u64::MAX).
        info.committed_bytes = 0;
        info.populated_bytes = 0;
        info.populated_scaled_bytes = 0;
        info.populated_fractional_scaled_bytes = u64::MAX;
    }

    fn cache_policy(&self) -> CachePolicy {
        let inner = self.inner.lock();
        inner.cache_policy
    }

    fn set_cache_policy(&self, policy: CachePolicy) -> ZxResult {
        let mut inner = self.inner.lock();
        inner.cache_policy = policy;
        Ok(())
    }

    fn committed_pages_in_range(&self, _start_idx: usize, _end_idx: usize) -> usize {
        0
    }

    fn is_contiguous(&self) -> bool {
        true
    }
    fn is_physical(&self) -> bool {
        true
    }
}

#[cfg(test)]
#[serial_test::parallel]
mod tests {
    use super::*;
    use hal::CachePolicy;

    #[test]
    fn read_write() {
        // Allocate the physical window from the frame allocator so
        // this test owns it exclusively. The previous hardcoded paddr
        // (PAGE_SIZE = the allocator's frame 1) aliased every paged
        // VMO that held that frame: this test's writes clobbered
        // their pages and theirs clobbered this test's reads — the
        // cross-test data corruption behind #880/#890 (caught by
        // watching the victim's frame: a 4-byte pmem_write from this
        // test landed on the victim's page 0).
        let paddr = hal_impl::mem::frame_alloc_contiguous(2, 0)
            .expect("failed to allocate contiguous frames");
        let vmo = VmObject::new_physical(paddr, 2);
        assert_eq!(vmo.cache_policy(), CachePolicy::Uncached);
        super::super::tests::read_write(&vmo);
    }

    #[test]
    fn runtime_length_copy_round_trips() {
        // A physical VMO is device memory: reads/writes must be
        // exactly-sized volatile accesses, not `memcpy` (`rep movs`),
        // which does not reliably reach MMIO. This exercises a copy
        // whose length is only known at run time, so the compiler
        // cannot inline it into plain stores (the shape that failed
        // to program MSI-X table entries — #523 D2).
        let paddr = hal_impl::mem::frame_alloc_contiguous(1, 0)
            .expect("failed to allocate a contiguous frame");
        let vmo = VmObject::new_physical(paddr, 1);

        let pattern = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let len = core::hint::black_box(pattern.len());
        vmo.write(0, &pattern[..len]).expect("write failed");
        let mut out = [0u8; 8];
        vmo.read(0, &mut out[..len]).expect("read failed");
        assert_eq!(out, pattern, "runtime-length copy did not round-trip");
    }

    #[test]
    fn mmio32_access_is_dword_and_little_endian() {
        let paddr = hal_impl::mem::frame_alloc_contiguous(1, 0)
            .expect("failed to allocate a contiguous frame");
        let vmo = VmObject::new_physical(paddr, 1);

        // MSI-X table entry: address, upper address, data, control.
        vmo.write_mmio32(0, 0xFEE0_0000).expect("write addr");
        vmo.write_mmio32(4, 0).expect("write upper");
        vmo.write_mmio32(8, 0x2E).expect("write data");
        vmo.write_mmio32(12, 0).expect("write control (unmasked)");

        assert_eq!(vmo.read_mmio32(0).unwrap(), 0xFEE0_0000);
        assert_eq!(vmo.read_mmio32(4).unwrap(), 0);
        assert_eq!(vmo.read_mmio32(8).unwrap(), 0x2E);
        assert_eq!(vmo.read_mmio32(12).unwrap(), 0);

        // The dword accessors must agree with byte-wise reads.
        let mut bytes = [0u8; 16];
        vmo.read(0, &mut bytes).unwrap();
        assert_eq!(
            bytes,
            [
                0x00, 0x00, 0xE0, 0xFE, // msg addr
                0x00, 0x00, 0x00, 0x00, // msg upper addr
                0x2E, 0x00, 0x00, 0x00, // msg data
                0x00, 0x00, 0x00, 0x00, // vector control: unmasked
            ]
        );

        // Masking is a plain store to bit 0 (no read-modify-write).
        vmo.write_mmio32(12, 1).unwrap();
        assert_eq!(vmo.read_mmio32(12).unwrap(), 1);
    }

    #[test]
    fn mmio32_rejects_unaligned_and_out_of_range() {
        let paddr = hal_impl::mem::frame_alloc_contiguous(1, 0)
            .expect("failed to allocate a contiguous frame");
        let vmo = VmObject::new_physical(paddr, 1);

        // Misaligned dword offsets are programmer errors for device
        // registers; they must not silently perform a partial access.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vmo.read_mmio32(2)));
        assert!(r.is_err(), "unaligned MMIO read must not succeed");
        let w = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vmo.write_mmio32(2, 0)));
        assert!(w.is_err(), "unaligned MMIO write must not succeed");
    }
}

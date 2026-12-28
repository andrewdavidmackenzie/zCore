//! Physical memory operations.

use alloc::vec::Vec;
use core::ops::Range;

use crate::{PhysAddr, VirtAddr, KCONFIG};

hal_fn_impl! {
    impl mod crate::hal_fn::mem {
        fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
            // Safety net: on x86_64, mask bits 52-63 which are PTE flags
            // (including NX at bit 63). Callers should extract physical
            // addresses properly via PTE_ADDR_MASK, but this prevents
            // non-canonical address faults if they don't.
            #[cfg(target_arch = "x86_64")]
            let paddr = paddr.0 & 0x000F_FFFF_FFFF_FFFF;
            #[cfg(not(target_arch = "x86_64"))]
            let paddr = paddr.0;
            KCONFIG.phys_to_virt_offset + paddr
        }

        fn virt_to_phys(vaddr: VirtAddr) -> PhysAddr {
            PhysAddr::new(vaddr - KCONFIG.phys_to_virt_offset)
        }

        fn free_pmem_regions() -> Vec<Range<PhysAddr>> {
            super::arch::mem::free_pmem_regions()
        }

        fn pmem_read(paddr: PhysAddr, buf: &mut [u8]) {
            trace!("pmem_read: paddr={:#x}, len={:#x}", paddr, buf.len());
            let src = phys_to_virt(paddr) as _;
            unsafe { buf.as_mut_ptr().copy_from_nonoverlapping(src, buf.len()) };
        }

        fn pmem_write(paddr: PhysAddr, buf: &[u8]) {
            let dst = phys_to_virt(paddr) as *mut u8;
            unsafe { dst.copy_from_nonoverlapping(buf.as_ptr(), buf.len()) };
        }

        fn pmem_zero(paddr: PhysAddr, len: usize) {
            unsafe { core::ptr::write_bytes(phys_to_virt(paddr) as *mut u8, 0, len) };
        }

        fn pmem_copy(dst: PhysAddr, src: PhysAddr, len: usize) {
            trace!("pmem_copy: {:#x} <- {:#x}, len={:#x}", dst, src, len);
            let dst = phys_to_virt(dst) as *mut u8;
            unsafe { dst.copy_from_nonoverlapping(phys_to_virt(src) as _, len) };
        }

        // Device (MMIO) access: exactly-sized volatile loads/stores.
        // A physical VMO is device memory, and `memcpy`/`memset`
        // (`rep movs`/`rep stos`) are not guaranteed to reach MMIO —
        // that is what left the MSI-X table entries unprogrammed
        // (#523 D2). The hosted (libos) implementations keep the
        // default `pmem_read`/`pmem_write` so mock memory stays
        // synchronized with its user mapping.
        fn pmem_read_device(paddr: PhysAddr, buf: &mut [u8]) {
            let base = phys_to_virt(paddr);
            for (i, b) in buf.iter_mut().enumerate() {
                *b = unsafe { core::ptr::read_volatile((base + i) as *const u8) };
            }
        }

        fn pmem_write_device(paddr: PhysAddr, buf: &[u8]) {
            let base = phys_to_virt(paddr);
            for (i, b) in buf.iter().enumerate() {
                unsafe { core::ptr::write_volatile((base + i) as *mut u8, *b) };
            }
        }

        fn pmem_zero_device(paddr: PhysAddr, len: usize) {
            let base = phys_to_virt(paddr);
            for i in 0..len {
                unsafe { core::ptr::write_volatile((base + i) as *mut u8, 0) };
            }
        }

        fn pmem_read_device32(paddr: PhysAddr) -> u32 {
            let ptr = phys_to_virt(paddr) as *const u32;
            unsafe { core::ptr::read_volatile(ptr) }
        }

        fn pmem_write_device32(paddr: PhysAddr, value: u32) {
            let ptr = phys_to_virt(paddr) as *mut u32;
            unsafe { core::ptr::write_volatile(ptr, value) };
        }

        fn frame_flush(target: PhysAddr) {
            super::arch::mem::frame_flush(target)
        }
    }
}

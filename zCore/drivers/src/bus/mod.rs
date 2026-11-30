#[cfg(feature = "pci")]
pub mod pci;

pub fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
    unsafe { drivers_phys_to_virt(paddr) }
}

pub fn virt_to_phys(vaddr: VirtAddr) -> PhysAddr {
    unsafe { drivers_virt_to_phys(vaddr) }
}

#[allow(unused)]
extern "C" {
    fn drivers_dma_alloc(pages: usize) -> PhysAddr;
    fn drivers_dma_dealloc(paddr: PhysAddr, pages: usize) -> i32;
    fn drivers_phys_to_virt(paddr: PhysAddr) -> VirtAddr;
    fn drivers_virt_to_phys(vaddr: VirtAddr) -> PhysAddr;
}

pub use hal::{PhysAddr, VirtAddr, PAGE_SIZE};

// The raw `read`/`write` volatile-at-any-address helpers that used to
// live here were removed (#926): they had no callers and let safe
// code touch arbitrary memory — register access goes through
// `io::RegBlock` (bounds- and alignment-checked) instead.

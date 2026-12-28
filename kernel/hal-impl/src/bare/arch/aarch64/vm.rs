use crate::hal_fn::mem::phys_to_virt;
use crate::imp::config::*;
use crate::utils::page_table::{GenericPTE, PageTableImpl, PageTableLevel4};
use crate::MMUFlags;
use crate::{PhysAddr, VirtAddr, KCONFIG};
#[cfg(feature = "gic-400")]
#[cfg(feature = "board-raspi400")]
use ::drivers::irq::gic_400::{GICC_SIZE, GICD_SIZE};
#[cfg(feature = "board-jollac2")]
use ::drivers::irq::gic_v3::{GICD_SIZE, GICR_SIZE as GICC_SIZE};
use core::fmt::{Debug, Formatter, Result};
use cortex_a::registers::*;
use lock::IrqLock;
use tock_registers::interfaces::{Readable, Writeable};

static KERNEL_PT: spin::Lazy<IrqLock<PageTable>> = spin::Lazy::new(|| {
    IrqLock::new(init_kernel_page_table().unwrap_or_else(|e| {
        panic!("init_kernel_page_table failed: {:?}", e);
    }))
});

/// remap kernel ELF segments with 4K page
fn init_kernel_page_table() -> PagingResult<PageTable> {
    extern "C" {
        fn stext();
        fn etext();
        fn srodata();
        fn erodata();
        fn sdata();
        fn edata();
        fn sbss();
        fn ebss();
        fn boot_stack();
        fn boot_stack_top();
    }

    let mut pt = PageTable::new();
    let mut map_range = |start: VirtAddr, end: VirtAddr, flags: MMUFlags| -> PagingResult {
        pt.map_cont(
            crate::addr::align_down(start),
            crate::addr::align_up(end - start),
            PhysAddr::new(start - KCONFIG.phys_to_virt_offset),
            flags,
        )
    };

    map_range(
        stext as *const () as usize,
        etext as *const () as usize,
        MMUFlags::READ | MMUFlags::EXECUTE,
    )?;
    map_range(
        srodata as *const () as usize,
        erodata as *const () as usize,
        MMUFlags::READ,
    )?;
    map_range(
        sdata as *const () as usize,
        edata as *const () as usize,
        MMUFlags::READ | MMUFlags::WRITE,
    )?;
    map_range(
        sbss as *const () as usize,
        ebss as *const () as usize,
        MMUFlags::READ | MMUFlags::WRITE,
    )?;
    // stack
    map_range(
        boot_stack as *const () as usize,
        boot_stack_top as *const () as usize,
        MMUFlags::READ | MMUFlags::WRITE,
    )?;
    // uart
    let uart_base = super::uart_base();
    map_range(
        phys_to_virt(PhysAddr::new(uart_base)),
        phys_to_virt(PhysAddr::new(uart_base)) + UART_SIZE,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
    )?;
    // gic (use the same offsets as drivers.rs)
    let gic_base = super::gic_base();
    #[cfg(all(not(feature = "board-raspi400"), not(feature = "board-jollac2")))]
    {
        // Cover distributor + all redistributors (GICv2 GICC or GICv3
        // GICR) with one device mapping. QEMU virt's GIC region is 1 MiB.
        map_range(
            phys_to_virt(PhysAddr::new(gic_base)),
            phys_to_virt(PhysAddr::new(gic_base)) + 0x10_0000,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
        )?;
    }
    #[cfg(any(feature = "board-raspi400", feature = "board-jollac2"))]
    {
        let gicc_offset = super::drivers::GIC_GICC_OFFSET;
        let gicd_offset = super::drivers::GIC_GICD_OFFSET;
        map_range(
            phys_to_virt(PhysAddr::new(gic_base + gicc_offset)),
            phys_to_virt(PhysAddr::new(gic_base + gicc_offset)) + GICC_SIZE,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
        )?;
        map_range(
            phys_to_virt(PhysAddr::new(gic_base + gicd_offset)),
            phys_to_virt(PhysAddr::new(gic_base + gicd_offset)) + GICD_SIZE,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
        )?;
    }
    // virtio_drivers (skip on boards without VirtIO)
    if VIRTIO_BASE != 0 {
        map_range(
            phys_to_virt(PhysAddr::new(VIRTIO_BASE)),
            phys_to_virt(PhysAddr::new(VIRTIO_BASE)) + VIRTIO_SIZE,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
        )?;
    }
    // Framebuffer (Jolla C2: display controller DMA buffer at 0x9e000000).
    // Map as device memory so writes are visible without cache flushes.
    #[cfg(feature = "board-jollac2")]
    {
        use crate::imp::config::{FB_PHYS, FB_SIZE};
        map_range(
            phys_to_virt(PhysAddr::new(FB_PHYS)),
            phys_to_virt(PhysAddr::new(FB_PHYS)) + FB_SIZE,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
        )?;
    }
    // initrd (if DTB provided initrd location)
    if let Some(initrd) = super::INITRD_REGION.as_ref() {
        map_range(
            phys_to_virt(initrd.start),
            phys_to_virt(initrd.end),
            MMUFlags::READ | MMUFlags::WRITE,
        )?;
    }
    // physical frames
    for r in crate::mem::free_pmem_regions() {
        map_range(
            phys_to_virt(r.start),
            phys_to_virt(r.end),
            MMUFlags::READ | MMUFlags::WRITE,
        )?;
    }

    Ok(pt)
}

pub fn init() {
    let mut pt = KERNEL_PT.lock();
    info!("initialized kernel page table @ {:#x}", pt.table_phys());
    // SAFETY: single-threaded boot init — activates the kernel page
    // table exactly once, before any task runs on it.
    unsafe {
        pt.activate();
        // Switch fb_console to the high virtual mapping BEFORE zeroing
        // TTBR0, because the console currently writes via the identity
        // map which is about to be destroyed.
        #[cfg(feature = "board-jollac2")]
        super::fb_console::remap();
        TTBR0_EL1.set(0);
        flush_tlb_all();
    }
    info!("kernel page table activated, TTBR0 cleared");
    // #523 flake probe: verify the kernel PT maps the whole .bss
    // (heap arena) identity. The ~1-in-3 boot corruption (a spin-lock
    // reading holder_cpu=4 on a cores=1 board; a translation fault
    // writing a redzone header near the arena end) would be explained
    // by wrong/aliased/missing PTEs. Read-only — safe at any time.
    verify_kernel_bss_mapping(&mut pt);
}

/// #523 flake probe: walk the [sbss, ebss) range and verify each page
/// maps to the identity physical frame. Reports the first 16 anomalies
/// plus a total; a clean boot reports 0.
fn verify_kernel_bss_mapping(pt: &mut PageTable) {
    extern "C" {
        fn sbss();
        fn ebss();
    }
    let start = sbss as *const () as usize;
    let end = ebss as *const () as usize;
    let offset = KCONFIG.phys_to_virt_offset;
    let mut bad: usize = 0;
    let mut addr = start;
    while addr < end {
        match pt.query(addr) {
            Ok((paddr, _, _)) => {
                if paddr.0 != addr - offset {
                    if bad < 16 {
                        error!(
                            "[pt-check] {:#x} -> {:#x} (expected {:#x})",
                            addr,
                            paddr.0,
                            addr - offset
                        );
                    }
                    bad += 1;
                }
            }
            Err(e) => {
                if bad < 16 {
                    error!("[pt-check] {:#x} unmapped: {:?}", addr, e);
                }
                bad += 1;
            }
        }
        addr += 0x1000;
    }
    error!(
        "[pt-check] scanned {:#x}..{:#x} ({} pages), {} anomalies",
        start,
        end,
        (end - start) / 0x1000,
        bad
    );
}

pub fn flush_tlb_all() {
    // SAFETY: TLB maintenance sequence (DSB + TLBI VMALLE1IS +
    // DSB + ISB) — no memory operands.
    unsafe {
        core::arch::asm!(
            "dsb ishst
             tlbi vmalle1is
             dsb ish
             isb"
        );
    }
}

hal_fn_impl! {
    impl mod crate::hal_fn::vm {
        fn activate_paging(vmtoken: PhysAddr) {
            let check_if_user = (vmtoken.0 & USER_TABLE_FLAG) != 0;
            let vmtoken = vmtoken.0 & PHYS_ADDR_MASK;
            if check_if_user {
                TTBR0_EL1.set(vmtoken as _);
            } else {
                // Write to UART before switching — after this, the CPU
                // uses the new page tables and if they're wrong, we crash
                // with no output.
                TTBR1_EL1.set(vmtoken as _);
            }
            flush_tlb_all();
        }

        fn current_vmtoken() -> PhysAddr {
            PhysAddr::new(TTBR1_EL1.get() as usize)
        }

        fn flush_tlb(vaddr: Option<VirtAddr>) {
            // Translations used at EL1 for the specified address, for all ASID values,
            // in the Inner Shareable shareability domain.
            if let Some(vaddr) = vaddr {
                // SAFETY: address-specific TLB invalidation — no
                // memory operands.
                unsafe {
                    core::arch::asm!(
                        "dsb ishst
                        tlbi vaae1is, {0}
                        dsb ish
                        isb",
                        in(reg) vaddr >> 12
                    );
                }
            } else {
                flush_tlb_all();
            }
        }

        fn pt_clone_kernel_space(dst_pt_root: PhysAddr, src_pt_root: PhysAddr) {
            let entry_range = 0x100..0x200;  // 0xffff_0000_8000_0000..0xffff_0000_c000_0000
            // SAFETY: a page-table root is exactly 512 PTEs; both
            // roots are frame-allocator pages via the direct map.
            let dst_table = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(dst_pt_root) as *mut AARCH64PTE, 512) };
            let src_table = unsafe { core::slice::from_raw_parts(phys_to_virt(src_pt_root) as *const AARCH64PTE, 512) };
            for i in entry_range {
                dst_table[i] = src_table[i];
                if dst_table[i].is_unused() {
                    dst_table[i].0 |= PTF::NG.bits() as u64;
                }
            }
        }
    }
}

bitflags::bitflags! {
    /// Possible flags for a page table entry.
    struct PTF: usize {
        // Attribute fields in stage 1 VMSAv8-64 Block and Page descriptors:
        /// Whether the descriptor is valid.
        const VALID =       1 << 0;
        /// The descriptor gives the address of the next level of translation table or 4KB page.
        /// (not a 2M, 1G block)
        const NON_BLOCK =   1 << 1;
        /// Memory attributes index field.
        const ATTR_INDX =   0b111 << 2;
        /// Non-secure bit. For memory accesses from Secure state, specifies whether the output
        /// address is in Secure or Non-secure memory.
        const NS =          1 << 5;
        /// Access permission: accessable at EL0.
        const AP_EL0 =      1 << 6;
        /// Access permission: read-only.
        const AP_RO =       1 << 7;
        /// Shareability: Inner Shareable (otherwise Outer Shareable).
        const INNER =       1 << 8;
        /// Shareability: Inner or Outer Shareable (otherwise Non-shareable).
        const SHAREABLE =   1 << 9;
        /// The Access flag.
        const AF =          1 << 10;
        /// The not global bit.
        const NG =          1 << 11;
        /// Indicates that 16 adjacent translation table entries point to contiguous memory regions.
        const CONTIGUOUS =  1 <<  52;
        /// The Privileged execute-never field.
        const PXN =         1 <<  53;
        /// The Execute-never or Unprivileged execute-never field.
        const UXN =         1 <<  54;

        // Next-level attributes in stage 1 VMSAv8-64 Table descriptors:

        /// PXN limit for subsequent levels of lookup.
        const PXN_TABLE =           1 << 59;
        /// XN limit for subsequent levels of lookup.
        const XN_TABLE =            1 << 60;
        /// Access permissions limit for subsequent levels of lookup: access at EL0 not permitted.
        const AP_NO_EL0_TABLE =     1 << 61;
        /// Access permissions limit for subsequent levels of lookup: write access not permitted.
        const AP_NO_WRITE_TABLE =   1 << 62;
        /// For memory accesses from Secure state, specifies the Security state for subsequent
        /// levels of lookup.
        const NS_TABLE =            1 << 63;
    }
}

#[repr(u64)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum MemType {
    #[allow(dead_code)]
    Device = 0,
    Normal = 1,
}

impl PTF {
    const ATTR_INDEX_MASK: u64 = 0b1_1100;

    const fn from_mem_type(mem_type: MemType) -> Self {
        let mut bits = (mem_type as u64) << 2;
        if matches!(mem_type, MemType::Normal) {
            bits |= (Self::INNER.bits() | Self::SHAREABLE.bits()) as u64;
        }
        Self::from_bits_truncate(bits as usize)
    }

    #[allow(dead_code)]
    fn mem_type(&self) -> MemType {
        let idx = (self.bits() as u64 & Self::ATTR_INDEX_MASK) >> 2;
        match idx {
            0 => MemType::Device,
            1 => MemType::Normal,
            // #538: a corrupt PTE attribute maps to Device (the
            // conservative, uncached choice) rather than crashing
            // the page-table walker.
            _ => MemType::Device,
        }
    }
}

impl From<MMUFlags> for PTF {
    fn from(f: MMUFlags) -> Self {
        let mut flags = Self::from_mem_type(if f.contains(MMUFlags::DEVICE) {
            MemType::Device
        } else {
            MemType::Normal
        });
        if f.is_empty() {
            return flags;
        }
        if f.contains(MMUFlags::READ) || f.contains(MMUFlags::EXECUTE) {
            // EXECUTE implies VALID too: aarch64 stage-1 descriptors
            // have no EL0 execute-without-read encoding (AP offers
            // none), so execute-only mappings are expressed as RX —
            // what Fuchsia's aarch64 kernel does for its X-only text
            // segments. Without VALID here, an X-only mapping writes
            // an invalid descriptor and every access translation-
            // faults (#523 aarch64 phase C: userboot's text segment
            // is PF_X only).
            flags |= PTF::VALID;
        }
        if !f.contains(MMUFlags::WRITE) {
            flags |= PTF::AP_RO;
        }
        if f.contains(MMUFlags::USER) {
            flags |= PTF::AP_EL0 | PTF::PXN;
            if !f.contains(MMUFlags::EXECUTE) {
                flags |= PTF::UXN;
            }
        } else {
            flags |= PTF::UXN;
            if !f.contains(MMUFlags::EXECUTE) {
                flags |= PTF::PXN;
            }
        }
        flags
    }
}

impl From<PTF> for MMUFlags {
    fn from(f: PTF) -> Self {
        let mut ret = Self::empty();
        if f.contains(PTF::VALID) {
            ret |= Self::READ;
        }
        if !f.contains(PTF::AP_RO) {
            ret |= Self::WRITE;
        }
        if f.contains(PTF::AP_EL0) {
            ret |= Self::USER;
            if !f.contains(PTF::UXN) {
                ret |= Self::EXECUTE;
            }
        } else if f.intersects(PTF::PXN) {
            ret |= Self::EXECUTE;
        }
        if f.mem_type() == MemType::Device {
            ret |= Self::DEVICE;
        }
        ret
    }
}

/// Page table entry.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct AARCH64PTE(u64);
impl GenericPTE for AARCH64PTE {
    fn addr(&self) -> PhysAddr {
        PhysAddr::new(self.0 as usize & PHYS_ADDR_MASK)
    }
    fn flags(&self) -> MMUFlags {
        PTF::from_bits_truncate(self.0 as usize).into()
    }
    fn is_unused(&self) -> bool {
        self.0 == 0
    }
    fn is_present(&self) -> bool {
        PTF::from_bits_truncate(self.0 as usize).contains(PTF::VALID)
    }
    fn is_leaf(&self) -> bool {
        !PTF::from_bits_truncate(self.0 as usize).intersects(PTF::NON_BLOCK)
    }
    fn set_addr(&mut self, paddr: PhysAddr) {
        self.0 = (paddr.0 & PHYS_ADDR_MASK) as u64;
    }
    fn set_flags(&mut self, flags: MMUFlags, is_huge: bool) {
        let mut flags = PTF::from(flags) | PTF::AF;
        if !is_huge {
            flags |= PTF::NON_BLOCK
        }
        self.0 = (self.0 & PHYS_ADDR_MASK as u64) | flags.bits() as u64;
    }
    fn set_table(&mut self, paddr: PhysAddr) {
        self.0 = ((paddr.0 & PHYS_ADDR_MASK) | PTF::VALID.bits() | PTF::NON_BLOCK.bits()) as u64;
    }
    fn clear(&mut self) {
        self.0 = 0
    }
}

impl Debug for AARCH64PTE {
    fn fmt(&self, f: &mut Formatter) -> Result {
        let mut f = f.debug_struct("AARCH64PTE");
        f.field("raw", &self.0);
        f.field("addr", &self.addr());
        f.field("flags", &self.flags());
        f.finish()
    }
}

/// Sv48: Page-Based 48-bit Virtual-Memory System.
pub type PageTable = PageTableImpl<PageTableLevel4, AARCH64PTE>;

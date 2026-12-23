//! Virtual memory operations.

use core::fmt::{Debug, Formatter, Result};
use core::{convert::TryFrom, slice};

use x86_64::{
    instructions::tlb,
    registers::control::{Cr3, Cr3Flags},
    structures::paging::page_table::PageTableFlags as PTF,
};

use crate::utils::page_table::{GenericPTE, PageTableImpl, PageTableLevel4};
use crate::{mem::phys_to_virt, CachePolicy, MMUFlags, PhysAddr, VirtAddr};

/// The kernel's own page table (CR3 at boot). All user page tables
/// share the kernel's upper-half mappings, so switching to this is
/// always safe. Saved during primary_init.
static KERNEL_PAGE_TABLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Save the kernel page table address. Called once at boot.
pub fn save_kernel_page_table() {
    let current = Cr3::read().0.start_address().as_u64();
    KERNEL_PAGE_TABLE.store(current, core::sync::atomic::Ordering::Relaxed);
    // Tell the executor to use this CR3 for new contexts, not
    // whatever CR3 happens to be active during timer preemption.
    executor::set_kernel_page_table(current as usize);
}

/// Switch this CPU to the kernel page table and clear active tracking.
/// Used when a task finishes polling (no longer needs the user page table).
pub fn switch_to_kernel_page_table() {
    let kernel_pt = KERNEL_PAGE_TABLE.load(core::sync::atomic::Ordering::Relaxed);
    if kernel_pt == 0 {
        // KERNEL_PAGE_TABLE not saved yet (early boot or libos).
        // Just clear tracking without switching CR3 — the current
        // page table's kernel-half mappings are still valid.
        crate::common::vm::clear_active_page_table();
        return;
    }
    let frame =
        x86_64::structures::paging::PhysFrame::containing_address(x86_64::PhysAddr::new(kernel_pt));
    if Cr3::read().0 != frame {
        unsafe { Cr3::write(frame, Cr3Flags::empty()) };
    }
    crate::common::vm::clear_active_page_table();
}

hal_fn_impl! {
    impl mod crate::hal_fn::vm {
        fn activate_paging(vmtoken: PhysAddr) {
            use x86_64::structures::paging::PhysFrame;
            let frame = PhysFrame::containing_address(x86_64::PhysAddr::new(vmtoken.0 as u64));
            // #1086: ALWAYS update the active-table tracking, even
            // when CR3 already holds this table. The old skip left
            // the tracking permanently stale after any path that
            // cleared it without switching CR3
            // (`wait_for_page_table_release`): the CPU then ran a
            // user table while untracked, so every
            // `active_cpus_for_table`-targeted TLB shootdown skipped
            // it — stale translations to freed frames, the
            // reads-as-zeros corruption over scudo heaps and thread
            // stacks (#1086). Setting tracking without a CR3 write is
            // safe: CR3==target means this CPU has been translating
            // through it, so its cached entries already belong to
            // this table; writing the same CR3 again would only
            // needlessly flush.
            crate::common::vm::set_active_page_table(vmtoken);
            if Cr3::read().0 != frame {
                unsafe { Cr3::write(frame, Cr3Flags::empty()) };
                trace!("set page_table @ {:#x}", vmtoken);
            }
        }

        fn current_vmtoken() -> PhysAddr {
            PhysAddr::new(Cr3::read().0.start_address().as_u64() as usize)
        }

        fn flush_tlb(vaddr: Option<VirtAddr>) {
            if let Some(vaddr) = vaddr {
                tlb::flush(x86_64::VirtAddr::new(vaddr as u64))
            } else {
                tlb::flush_all()
            }
        }

        fn pt_clone_kernel_space(dst_pt_root: PhysAddr, src_pt_root: PhysAddr) {
            let entry_range = 0x100..0x200; // 0xFFFF_8000_0000_0000 .. 0xFFFF_FFFF_FFFF_FFFF
            let dst_table = unsafe { slice::from_raw_parts_mut(phys_to_virt(dst_pt_root) as *mut X86PTE, 512) };
            let src_table = unsafe { slice::from_raw_parts(phys_to_virt(src_pt_root) as *const X86PTE, 512) };
            for i in entry_range {
                dst_table[i] = src_table[i];
                if !dst_table[i].is_unused() {
                    dst_table[i].0 |= PTF::GLOBAL.bits();
                }
            }
        }
    }
}

fn mmu_to_ptf(f: MMUFlags) -> PTF {
    if f.is_empty() || !f.intersects(MMUFlags::RXW) {
        // No access permissions — don't set PRESENT.
        // On x86_64, PRESENT implies readable; not setting it is
        // the only way to deny all access for USER-only mappings.
        return PTF::empty();
    }
    let mut flags = PTF::PRESENT;
    if f.contains(MMUFlags::WRITE) {
        flags |= PTF::WRITABLE;
    }
    if !f.contains(MMUFlags::EXECUTE) {
        flags |= PTF::NO_EXECUTE;
    }
    if f.contains(MMUFlags::USER) {
        flags |= PTF::USER_ACCESSIBLE;
    }
    let cache_policy = (f.bits() & 3) as u32; // lowest bits store the cache policy
    match CachePolicy::try_from(cache_policy) {
        Ok(CachePolicy::Cached) => {
            flags.remove(PTF::WRITE_THROUGH);
        }
        Ok(CachePolicy::Uncached) | Ok(CachePolicy::UncachedDevice) => {
            flags |= PTF::NO_CACHE | PTF::WRITE_THROUGH;
        }
        Ok(CachePolicy::WriteCombining) => {
            flags |= PTF::NO_CACHE | PTF::WRITE_THROUGH;
            // At level 1 (large pages), bit 12 (0x1000) is set for PAT,
            // but bitflags does not include this bit. Let the page table manage it directly.
        }
        Err(_) => unreachable!("invalid cache policy"),
    }
    flags
}

fn ptf_to_mmu(f: PTF) -> MMUFlags {
    if f.is_empty() {
        return MMUFlags::empty();
    }
    let mut ret = MMUFlags::READ;
    if f.contains(PTF::WRITABLE) {
        ret |= MMUFlags::WRITE;
    }
    if !f.contains(PTF::NO_EXECUTE) {
        ret |= MMUFlags::EXECUTE;
    }
    if f.contains(PTF::USER_ACCESSIBLE) {
        ret |= MMUFlags::USER;
    }
    if f.contains(PTF::NO_CACHE | PTF::WRITE_THROUGH) {
        ret |= MMUFlags::CACHE_1;
    }
    ret
}

const PHYS_ADDR_MASK: u64 = 0x000f_ffff_ffff_f000; // 12..52

/// Page table entry on x86.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct X86PTE(u64);

impl GenericPTE for X86PTE {
    fn addr(&self) -> PhysAddr {
        PhysAddr::new((self.0 & PHYS_ADDR_MASK) as usize)
    }
    fn flags(&self) -> MMUFlags {
        ptf_to_mmu(PTF::from_bits_truncate(self.0))
    }
    fn is_unused(&self) -> bool {
        self.0 == 0
    }
    fn is_present(&self) -> bool {
        PTF::from_bits_truncate(self.0).contains(PTF::PRESENT)
    }
    fn is_leaf(&self) -> bool {
        PTF::from_bits_truncate(self.0).contains(PTF::HUGE_PAGE)
    }

    fn set_addr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !PHYS_ADDR_MASK) | (paddr.0 as u64 & PHYS_ADDR_MASK);
    }
    fn set_flags(&mut self, flags: MMUFlags, is_huge: bool) {
        let mut flags: PTF = mmu_to_ptf(flags);
        if is_huge {
            flags |= PTF::HUGE_PAGE;
        }
        self.0 = self.addr().0 as u64 | flags.bits();
    }
    fn set_table(&mut self, paddr: PhysAddr) {
        self.0 = (paddr.0 as u64 & PHYS_ADDR_MASK)
            | (PTF::PRESENT | PTF::WRITABLE | PTF::USER_ACCESSIBLE).bits();
    }
    fn clear(&mut self) {
        self.0 = 0
    }
}

impl Debug for X86PTE {
    fn fmt(&self, f: &mut Formatter) -> Result {
        let mut f = f.debug_struct("X86PTE");
        f.field("raw", &self.0);
        f.field("addr", &self.addr());
        f.field("flags", &self.flags());
        f.finish()
    }
}

/// The 4-level page table on x86.
pub type PageTable = PageTableImpl<PageTableLevel4, X86PTE>;

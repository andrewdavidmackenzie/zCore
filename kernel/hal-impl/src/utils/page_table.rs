use crate::{common::vm::*, mem::PhysFrame, MMUFlags, PhysAddr, VirtAddr};
use alloc::vec::Vec;
use core::{fmt::Debug, marker::PhantomData, slice};
use lock::IrqLock;

pub trait PageTableLevel: Sync + Send {
    const LEVEL: usize;
}

pub struct PageTableLevel3;
pub struct PageTableLevel4;

impl PageTableLevel for PageTableLevel3 {
    const LEVEL: usize = 3;
}

impl PageTableLevel for PageTableLevel4 {
    const LEVEL: usize = 4;
}

pub trait GenericPTE: Debug + Clone + Copy + Sync + Send {
    /// Returns the physical address mapped by this entry.
    fn addr(&self) -> PhysAddr;
    /// Returns the flags of this entry.
    fn flags(&self) -> MMUFlags;
    /// Returns whether this entry is zero.
    fn is_unused(&self) -> bool;
    /// Returns whether this entry flag indicates present.
    fn is_present(&self) -> bool;
    /// Returns whether this entry maps to a huge frame (or it's a terminal entry).
    fn is_leaf(&self) -> bool;

    /// Set flags for all types of entries.
    fn set_flags(&mut self, flags: MMUFlags, is_huge: bool);
    /// Set physical address for terminal entries.
    fn set_addr(&mut self, paddr: PhysAddr);
    /// Set physical address and flags for intermediate table entries.
    fn set_table(&mut self, paddr: PhysAddr);
    /// Set this entry to zero.
    fn clear(&mut self);
}

pub struct PageTableImpl<L: PageTableLevel, PTE: GenericPTE> {
    /// Root table frame.
    root: PhysFrame,
    /// Intermediate level table frames.
    intrm_tables: Vec<PhysFrame>,
    /// #1090 (CodeRabbit): true when this wrapper OWNS its root frame
    /// (allocated by `new()`). False for borrowed wrappers
    /// (`from_root`/`from_current`), which wrap a page table that
    /// stays in use by its real owner. Only an owning wrapper's Drop
    /// frees the root, so only an owning wrapper may run the
    /// release protocol: a borrowed wrapper dropping inside e.g.
    /// `VmAddressRegion::new_root` (`from_current().clone_kernel()`,
    /// reached from `sys_process_create` mid-syscall) would otherwise
    /// clear the CURRENT CPU's active-table tracking (leaving it
    /// untracked while it keeps running that table — the #1086
    /// stale-TLB corruption) or, with a CR3 switch there, break the
    /// in-flight syscall outright.
    owns_root: bool,
    /// Phantom data.
    _phantom: PhantomData<(L, PTE)>,
}

/// Ensure no CPU has this page table loaded in CR3/TTBR/SATP before
/// freeing the physical frames. Sends IPIs to any CPU that still has
/// it active, matching Fuchsia's `ArchVmAspace::Destroy` which asserts
/// `active_cpus_.load() == 0`.
impl<L: PageTableLevel, PTE: GenericPTE> Drop for PageTableImpl<L, PTE> {
    fn drop(&mut self) {
        let table_phys = self.root.paddr();
        if self.owns_root && table_phys.0 != 0 {
            // #1103 (hunt-75): transfer the frames to the release
            // path — they must never be freed while a CPU still has
            // the table loaded in CR3. The old code spun 1000
            // iterations and freed anyway: the recycled zero-filled
            // root made every kernel-half walk on the straggler CPU
            // fault, corrupting kernel state mid-teardown. The
            // release path waits under a deadline, then quarantines
            // the frames for the executor drain hook to release.
            let intrm_tables = core::mem::take(&mut self.intrm_tables);
            let root = core::mem::replace(&mut self.root, PhysFrame::empty());
            crate::common::vm::release_page_table(table_phys, root, intrm_tables);
        }
        // (For a borrowed wrapper the root is now the `empty()`
        // sentinel — not allocated — so its drop is a no-op and the
        // real owner keeps the frame.)
    }
}

/// Private implementation.
impl<L: PageTableLevel, PTE: GenericPTE> PageTableImpl<L, PTE> {
    unsafe fn from_root(root_paddr: PhysAddr) -> Self {
        Self {
            root: PhysFrame::from_paddr(root_paddr),
            intrm_tables: Vec::new(),
            owns_root: false,
            _phantom: PhantomData,
        }
    }

    fn alloc_intrm_table(&mut self) -> Option<PhysAddr> {
        let frame = PhysFrame::new_zero()?;
        let paddr = frame.paddr();
        self.intrm_tables.push(frame);
        Some(paddr)
    }

    fn get_entry_mut(&self, vaddr: VirtAddr) -> PagingResult<(&mut PTE, PageSize)> {
        let p3 = if L::LEVEL == 3 {
            table_of_mut::<PTE>(self.table_phys())
        } else if L::LEVEL == 4 {
            let p4 = table_of_mut::<PTE>(self.table_phys());
            let p4e = &mut p4[p4_index(vaddr)];
            next_table_mut(p4e)?
        } else {
            unreachable!()
        };

        let p3e = &mut p3[p3_index(vaddr)];
        if p3e.is_leaf() {
            return Ok((p3e, PageSize::Size1G));
        }

        let p2 = next_table_mut(p3e)?;
        let p2e = &mut p2[p2_index(vaddr)];
        if p2e.is_leaf() {
            return Ok((p2e, PageSize::Size2M));
        }

        let p1 = next_table_mut(p2e)?;
        let p1e = &mut p1[p1_index(vaddr)];
        Ok((p1e, PageSize::Size4K))
    }

    fn get_entry_mut_or_create(&mut self, page: Page) -> PagingResult<&mut PTE> {
        let vaddr = page.vaddr;
        let p3 = if L::LEVEL == 3 {
            table_of_mut::<PTE>(self.table_phys())
        } else if L::LEVEL == 4 {
            let p4 = table_of_mut::<PTE>(self.table_phys());
            let p4e = &mut p4[p4_index(vaddr)];
            next_table_mut_or_create(p4e, || self.alloc_intrm_table())?
        } else {
            unreachable!()
        };

        let p3e = &mut p3[p3_index(vaddr)];
        if page.size == PageSize::Size1G {
            return Ok(p3e);
        }

        let p2 = next_table_mut_or_create(p3e, || self.alloc_intrm_table())?;
        let p2e = &mut p2[p2_index(vaddr)];
        if page.size == PageSize::Size2M {
            return Ok(p2e);
        }

        let p1 = next_table_mut_or_create(p2e, || self.alloc_intrm_table())?;
        let p1e = &mut p1[p1_index(vaddr)];
        Ok(p1e)
    }

    fn walk(
        &self,
        table: &[PTE],
        level: usize,
        start_vaddr: usize,
        limit: usize,
        func: &impl Fn(usize, usize, usize, &PTE),
    ) {
        let mut n = 0;
        for (i, entry) in table.iter().enumerate() {
            let vaddr = start_vaddr + (i << (12 + (3 - level) * 9));
            if entry.is_present() {
                func(level, i, vaddr, entry);
                if level < 3 && !entry.is_leaf() {
                    let table_entry = next_table_mut(entry).unwrap();
                    self.walk(table_entry, level + 1, vaddr, limit, func);
                }
                n += 1;
                if n >= limit {
                    break;
                }
            }
        }
    }

    #[allow(unused)]
    fn dump(&self, limit: usize, print_fn: impl Fn(core::fmt::Arguments)) {
        static LOCK: IrqLock<()> = IrqLock::new(());
        let _lock = LOCK.lock();

        print_fn(format_args!("Root: {:x?}\n", self.table_phys()));
        self.walk(
            table_of(self.table_phys()),
            0,
            0,
            limit,
            &|level: usize, idx: usize, vaddr: usize, entry: &PTE| {
                for _ in 0..level {
                    print_fn(format_args!("  "));
                }
                print_fn(format_args!(
                    "[{} - {:x}], {:08x?}: {:x?}\n",
                    level, idx, vaddr, entry
                ));
            },
        );
    }

    #[cfg(not(target_arch = "x86_64"))]
    pub(crate) unsafe fn activate(&mut self) {
        crate::vm::activate_paging(self.table_phys());
    }
}

/// Public implementation.
impl<L: PageTableLevel, PTE: GenericPTE> PageTableImpl<L, PTE> {
    pub fn new() -> Self {
        let root = PhysFrame::new_zero().expect("failed to alloc frame");
        Self {
            root,
            intrm_tables: Vec::new(),
            owns_root: true,
            _phantom: PhantomData,
        }
    }

    /// Create a new `PageTable` from current VM token. (e.g. CR3, SATP, ...)
    pub fn from_current() -> Self {
        unsafe { Self::from_root(crate::vm::current_vmtoken()) }
    }

    pub fn clone_kernel(&self) -> Self {
        let pt = Self::new();
        crate::vm::pt_clone_kernel_space(pt.table_phys(), self.table_phys());
        pt
    }
}

impl<L: PageTableLevel, PTE: GenericPTE> Default for PageTableImpl<L, PTE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<L: PageTableLevel, PTE: GenericPTE> PageTableImpl<L, PTE> {
    /// Clear the entry for `vaddr` and flush the LOCAL TLB only — no
    /// cross-CPU shootdown. The shootdown is the caller's choice:
    /// per-page ([`GenericPageTable::unmap`]) or batched
    /// ([`GenericPageTable::unmap_cont`]).
    fn unmap_local(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        let r = self.unmap_local_noflush(vaddr)?;
        crate::vm::flush_tlb(Some(vaddr));
        Ok(r)
    }

    /// Clear one PTE without the local TLB flush; the caller owns the
    /// flush (used by the batched range unmap).
    fn unmap_local_noflush(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        let (entry, size) = self.get_entry_mut(vaddr)?;
        if entry.is_unused() {
            return Err(PagingError::NotMapped);
        }
        let paddr = entry.addr();
        entry.clear();
        Ok((paddr, size))
    }
}

impl<L: PageTableLevel, PTE: GenericPTE> GenericPageTable for PageTableImpl<L, PTE> {
    fn table_phys(&self) -> PhysAddr {
        self.root.paddr()
    }

    fn map(&mut self, page: Page, paddr: PhysAddr, flags: MMUFlags) -> PagingResult {
        let entry = self.get_entry_mut_or_create(page)?;
        if !entry.is_unused() {
            return Err(PagingError::AlreadyMapped);
        }
        entry.set_addr(PhysAddr::new(page.size.align_down(paddr.0)));
        entry.set_flags(flags, page.size.is_huge());
        // Installing a PTE where none existed needs no local
        // invalidation on x86_64: `get_entry_mut_or_create` above
        // errors on an existing entry, so no leaf translation for
        // `vaddr` can be cached. A stale *paging-structure* cache entry
        // for a newly created intermediate table yields a spurious
        // fault that resolves on retry. Skipping it removes one INVPG
        // per page from the eager-map path (thousands per large
        // mapping, expensive under TCG). Other arches may cache
        // translation faults and must invalidate.
        #[cfg(not(target_arch = "x86_64"))]
        crate::vm::flush_tlb(Some(page.vaddr));
        trace!(
            "PageTable map: {:x?} -> {:x?}, flags={:?} in {:#x?}",
            page,
            paddr,
            flags,
            self.table_phys()
        );
        Ok(())
    }

    fn unmap(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        let r = self.unmap_local(vaddr)?;
        // #967: remote CPUs with this table loaded may hold a stale
        // translation to the page being unmapped — shoot it down
        // before the caller can release the frame. (map needs no
        // shootdown: a freshly-mapped vaddr has no stale entry — any
        // prior translation was shot down at its unmap.)
        crate::common::vm::tlb_shootdown(self.table_phys(), Some(vaddr));
        trace!("PageTable unmap: {:x?} in {:#x?}", vaddr, self.table_phys());
        Ok(r)
    }

    fn update(
        &mut self,
        vaddr: VirtAddr,
        paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        let (entry, size) = self.get_entry_mut(vaddr)?;
        if let Some(paddr) = paddr {
            entry.set_addr(paddr);
        }
        if let Some(flags) = flags {
            entry.set_flags(flags, size.is_huge());
        }
        crate::vm::flush_tlb(Some(vaddr));
        // #967: protection/permission changes must reach every CPU
        // with this table loaded (a stale permission is as wrong as a
        // stale mapping).
        crate::common::vm::tlb_shootdown(self.table_phys(), Some(vaddr));
        trace!(
            "PageTable update: {:x?}, flags={:?} in {:#x?}",
            vaddr,
            flags,
            self.table_phys()
        );
        Ok(size)
    }

    fn query(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
        let (entry, size) = self.get_entry_mut(vaddr)?;
        if entry.is_unused() {
            return Err(PagingError::NotMapped);
        }
        let off = size.page_offset(vaddr);
        let ret = (entry.addr() + off, entry.flags(), size);
        trace!("PageTable query: {:x?} => {:x?}", vaddr, ret);
        Ok(ret)
    }

    /// #967: batched range unmap — clear each entry with only the
    /// LOCAL flush, then ONE cross-CPU shootdown for the whole range
    /// (per-page shootdowns would multiply the IPI rounds by the page
    /// count; a full-mapping unmap can be thousands of pages).
    fn unmap_cont(&mut self, start_vaddr: VirtAddr, size: usize) -> PagingResult {
        // A whole-TLB flush costs more than a few page invalidations,
        // so only batch the local flush for large ranges.
        const BATCH_LOCAL_FLUSH_PAGES: usize = 64;
        const GRANULE: usize = 4096; // smallest page size on every arch
        let batch_local = size / GRANULE > BATCH_LOCAL_FLUSH_PAGES;
        let mut vaddr = start_vaddr;
        let end_vaddr = vaddr + size;
        while vaddr < end_vaddr {
            let unmapped = if batch_local {
                self.unmap_local_noflush(vaddr)
            } else {
                self.unmap_local(vaddr)
            };
            let page_size = match unmapped {
                Ok((_, s)) => {
                    assert!(s.is_aligned(vaddr));
                    s as usize
                }
                Err(PagingError::NotMapped) => PageSize::Size4K as usize,
                Err(e) => return Err(e),
            };
            vaddr += page_size;
            assert!(vaddr <= end_vaddr);
        }
        // One local flush for a large range. `tlb_shootdown_range`
        // reaches the OTHER CPUs only (the sender is excluded), so the
        // local TLB must be flushed here; the per-page flush cost one
        // INVPG per page for every unmapped range.
        if batch_local {
            crate::vm::flush_tlb(None);
        }
        crate::common::vm::tlb_shootdown_range(self.table_phys(), start_vaddr, size);
        Ok(())
    }
}

const ENTRY_COUNT: usize = 512;

const fn p4_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 27)) & (ENTRY_COUNT - 1)
}

const fn p3_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 18)) & (ENTRY_COUNT - 1)
}

const fn p2_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 9)) & (ENTRY_COUNT - 1)
}

const fn p1_index(vaddr: usize) -> usize {
    (vaddr >> 12) & (ENTRY_COUNT - 1)
}

fn table_of<'a, E>(paddr: PhysAddr) -> &'a [E] {
    let ptr = crate::mem::phys_to_virt(paddr) as *const E;
    unsafe { slice::from_raw_parts(ptr, ENTRY_COUNT) }
}

fn table_of_mut<'a, E>(paddr: PhysAddr) -> &'a mut [E] {
    let ptr = crate::mem::phys_to_virt(paddr) as *mut E;
    unsafe { slice::from_raw_parts_mut(ptr, ENTRY_COUNT) }
}

fn next_table_mut<'a, E: GenericPTE>(entry: &E) -> PagingResult<&'a mut [E]> {
    if !entry.is_present() {
        Err(PagingError::NotMapped)
    } else {
        debug_assert!(!entry.is_leaf());
        Ok(table_of_mut(entry.addr()))
    }
}

fn next_table_mut_or_create<'a, E: GenericPTE>(
    entry: &mut E,
    mut allocator: impl FnMut() -> Option<PhysAddr>,
) -> PagingResult<&'a mut [E]> {
    if entry.is_unused() {
        let paddr = allocator().ok_or(PagingError::NoMemory)?;
        entry.set_table(paddr);
        Ok(table_of_mut(paddr))
    } else {
        next_table_mut(entry)
    }
}

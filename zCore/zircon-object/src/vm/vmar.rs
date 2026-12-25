use {
    super::*,
    crate::object::*,
    alloc::{collections::BTreeMap, sync::Arc, vec, vec::Vec},
    bitflags::bitflags,
    hal::vm::{GenericPageTable, IgnoreNotMappedErr, Page, PageSize, PagingError, PagingResult},
    hal_impl::vm::PageTable,
    lock::KernelMutex,
};

/// Operations for `vmar_op_range`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum VmarOpType {
    /// Commit memory pages (allocate physical frames) for mapped VMOs.
    Commit = 1,
    /// Decommit memory pages (release physical frames) for mapped VMOs.
    Decommit = 2,
    /// Populate page table entries for committed pages (performance hint).
    MapRange = 3,
    /// Zero mapped pages (write zeroes to the VMO range).
    Zero = 10,
    /// Hint: pages not needed soon (may be reclaimed).
    DontNeed = 12,
    /// Hint: pages will be needed soon (prefetch).
    AlwaysNeed = 13,
    /// Prefetch pages into memory (performance hint).
    Prefetch = 14,
}

impl VmarOpType {
    /// Convert from raw u32 op code to `VmarOpType`.
    pub fn try_from_raw(op: u32) -> ZxResult<Self> {
        match op {
            1 => Ok(Self::Commit),
            2 => Ok(Self::Decommit),
            3 => Ok(Self::MapRange),
            10 => Ok(Self::Zero),
            12 => Ok(Self::DontNeed),
            13 => Ok(Self::AlwaysNeed),
            14 => Ok(Self::Prefetch),
            _ => Err(ZxError::INVALID_ARGS),
        }
    }
}

bitflags! {
    /// Creation flags for VmAddressRegion.
    pub struct VmarFlags: u32 {
        #[allow(clippy::identity_op)]
        /// When randomly allocating subregions, reduce sprawl by placing allocations
        /// near each other.
        const COMPACT               = 1 << 0;
        /// Request that the new region be at the specified offset in its parent region.
        const SPECIFIC              = 1 << 1;
        /// Like SPECIFIC, but permits overwriting existing mappings.  This
        /// flag will not overwrite through a subregion.
        const SPECIFIC_OVERWRITE    = 1 << 2;
        /// Allow VmMappings to be created inside the new region with the SPECIFIC or
        /// OFFSET_IS_UPPER_LIMIT flag.
        const CAN_MAP_SPECIFIC      = 1 << 3;
        /// Allow VmMappings to be created inside the region with read permissions.
        const CAN_MAP_READ          = 1 << 4;
        /// Allow VmMappings to be created inside the region with write permissions.
        const CAN_MAP_WRITE         = 1 << 5;
        /// Allow VmMappings to be created inside the region with execute permissions.
        const CAN_MAP_EXECUTE       = 1 << 6;
        /// Require that VMO backing the mapping is non-resizable.
        const REQUIRE_NON_RESIZABLE = 1 << 7;
        /// Treat the offset as an upper limit when allocating a VMO or child VMAR.
        const ALLOW_FAULTS          = 1 << 8;

        /// Allow VmMappings to be created inside the region with read, write and execute permissions.
        const CAN_MAP_RXW           = Self::CAN_MAP_READ.bits | Self::CAN_MAP_EXECUTE.bits | Self::CAN_MAP_WRITE.bits;
        /// Creation flags for root VmAddressRegion
        const ROOT_FLAGS            = Self::CAN_MAP_RXW.bits | Self::CAN_MAP_SPECIFIC.bits;
    }
}

/// Virtual Memory Address Regions
pub struct VmAddressRegion {
    flags: VmarFlags,
    base: KObjectBase,
    _counter: CountHelper,
    addr: VirtAddr,
    size: usize,
    parent: Option<Arc<VmAddressRegion>>,
    pub(super) page_table: Arc<KernelMutex<dyn GenericPageTable>>,
    /// If inner is None, this region is destroyed, all operations are invalid.
    pub(super) inner: KernelMutex<Option<VmarInner>>,
    /// Memory priority for this VMAR. When HIGH, pager-backed pages
    /// in this region are not eligible for reclamation.
    /// Matches Fuchsia's `VmAddressRegionOrMapping::memory_priority_`.
    memory_priority: core::sync::atomic::AtomicBool,
}

impl_kobject!(VmAddressRegion);
define_count_helper!(VmAddressRegion);

impl Drop for VmAddressRegion {
    fn drop(&mut self) {
        // Clean up host memory mappings before recycling the address
        // space ID.  Without this, stale host mmaps persist and the
        // next process that gets the same aspace ID can SIGSEGV when
        // mapping over them.
        if let Some(inner) = self.inner.lock().as_mut() {
            // Drop all mappings (triggers VmMapping::Drop → munmap).
            inner.mappings.clear();
            // Recursively clean up children.
            inner.children.clear();
        }
        // #947 review (CodeRabbit major): a pending deferred entry or
        // a parked orphan can hold the last strong reference to one of
        // this root's mappings, keeping its host mappings installed
        // past the aspace-ID recycle below — the next root to reuse
        // the ID would find its host mappings corrupted when that
        // reference finally drops. Retire everything belonging to this
        // root (apply its pending entries, release its orphans — both
        // run VmMapping::Drop → host munmap, in this VMO-lock-free
        // Drop context) BEFORE freeing the ID.
        retire_root_mappings(&self.page_table);
        self.free_aspace_id();
    }
}

/// Apply and release every deferred entry and orphaned mapping
/// belonging to `root_pt` (a root VMAR's page table; every mapping in
/// its subtree holds a reference to the same object — sub-VMARs clone
/// it at create_child), ahead of that root's aspace-ID recycle.
///
/// Deadlock-safety: runs from `VmAddressRegion::drop` (a VMO-lock-free
/// context — mapping drops never run under their own VMO's lock, and
/// the drain parks rather than drops references). Entries are taken
/// under the queue lock with DRAINING held so the queue-empty
/// frame-release rule cannot observe a false-empty window.
fn retire_root_mappings(root_pt: &Arc<KernelMutex<dyn GenericPageTable>>) {
    retire_root_mappings_with(root_pt, None)
}
/// `retire_root_mappings` with a test hook invoked inside the
/// take→append windows where a concurrent producer (defer_range_change
/// / drain park) can enqueue — see the regression test for the
/// clobber race this function must not have (#947 review). The hook's
/// argument is true during the orphan-sweep window (after the queue
/// loop has exited — the queue state is final there).
fn retire_root_mappings_with(
    root_pt: &Arc<KernelMutex<dyn GenericPageTable>>,
    mid_window: Option<&dyn Fn(bool)>,
) {
    // Serialize against drains. RETIRE_PENDING makes new drains skip
    // (#947 review: without it, continuous drain traffic — every
    // range_change tops with a drain, and the executor hook drains
    // every loop iteration on every CPU — keeps DRAINING hot enough
    // that this wait starves; observed as a livelock under parallel
    // test execution). The wait is therefore bounded by ONE in-flight
    // drain. Unbounded beyond that single drain: proceeding without
    // owning DRAINING, then clearing it at the end, would break the
    // flag protocol — a later drain could observe a false-empty queue
    // and release held frames under unapplied invalidations. A drain
    // stuck long enough to matter is already a kernel bug, and
    // hanging teardown VISIBLY on it is strictly better than
    // corrupting memory. This Drop context never runs ON the draining
    // thread (the drain parks references instead of dropping them, so
    // it cannot reach a VMAR drop), so the wait cannot self-deadlock.
    RETIRE_PENDING.store(true, core::sync::atomic::Ordering::SeqCst);
    // Exception safety (the test hook can panic on its assertions):
    // clear the flags on any exit path so shared state stays sane for
    // whoever runs next.
    struct ClearRetireFlagsOnDrop;
    impl Drop for ClearRetireFlagsOnDrop {
        fn drop(&mut self) {
            RETIRE_PENDING.store(false, core::sync::atomic::Ordering::SeqCst);
        }
    }
    let _pending_guard = ClearRetireFlagsOnDrop;
    let mut spins = 0u32;
    while DRAINING.swap(true, core::sync::atomic::Ordering::SeqCst) {
        spins += 1;
        if spins.is_multiple_of(RETIRE_DRAIN_WAIT_SPINS) {
            error!(
                "[retire] drain still in flight after {} spins — waiting",
                spins
            );
        }
        core::hint::spin_loop();
    }
    struct ClearDrainingOnDrop;
    impl Drop for ClearDrainingOnDrop {
        fn drop(&mut self) {
            DRAINING.store(false, core::sync::atomic::Ordering::SeqCst);
        }
    }
    let _draining_guard = ClearDrainingOnDrop;
    loop {
        let pending = core::mem::take(&mut DEFERRED_INVALIDATIONS.lock().range_changes);
        let mut remaining = alloc::vec::Vec::new();
        let mut ours = 0usize;
        for entry in pending {
            if Arc::ptr_eq(&entry.mapping.page_table, root_pt) {
                ours += 1;
                // Apply (a still-contended entry re-defers into the
                // queue and the loop below picks it up). The entry's
                // reference then drops HERE — VMO-lock-free — running
                // VmMapping::Drop → host munmap before the ID recycle.
                entry
                    .mapping
                    .range_change(entry.offset, entry.len, entry.op);
            } else {
                remaining.push(entry);
            }
        }
        if let Some(f) = mid_window {
            // Test hook: a concurrent producer may enqueue in this
            // exact window (a re-defer from the applies above, or a
            // foreign defer_range_change — producers do not take
            // DRAINING). The survivors must be APPENDED back, never
            // assigned over the queue, or those entries are dropped
            // — losing invalidations over held frames (#941) and
            // potentially running the final mapping Drop under the
            // IRQ lock.
            f(false);
        }
        // APPEND (not assign): the queue may have gained entries
        // while it was taken — re-deferred ours (picked up by the
        // next loop iteration) and concurrently-enqueued foreign
        // ones. Assigning would drop them under the lock.
        DEFERRED_INVALIDATIONS
            .lock()
            .range_changes
            .append(&mut remaining);
        if ours == 0 {
            break;
        }
    }
    // DRAINING stays held through the orphan sweep below: it makes
    // the take exclusive against release_orphaned_mappings (which
    // gates on the same flag), so this root's orphans cannot be
    // taken-and-dropped asynchronously past the ID recycle.
    // Release this root's parked orphans: their final reference's Drop
    // runs here (VMO-lock-free), removing the host mappings before
    // the ID recycles. Other roots' orphans are kept for their own
    // release points.
    let parked = core::mem::take(&mut *ORPHANED_MAPPINGS.lock());
    let mut kept = alloc::vec::Vec::new();
    for mapping in parked {
        if Arc::ptr_eq(&mapping.page_table, root_pt) {
            drop(mapping);
        } else {
            kept.push(mapping);
        }
    }
    if let Some(f) = mid_window {
        // Orphan-sweep window: the queue loop has exited, so the
        // deferred queue's state is final for this retire.
        f(true);
    }
    // APPEND (not assign): a concurrent producer may have parked a
    // reference while the list was taken.
    ORPHANED_MAPPINGS.lock().append(&mut kept);
    // Flags clear via the drop guards (including on panic paths).
}

/// Log cadence for the (normally impossible) case of a drain staying
/// in flight across a root-VMAR teardown's wait — see
/// retire_root_mappings.
const RETIRE_DRAIN_WAIT_SPINS: u32 = 10_000_000;

impl VmAddressRegion {
    /// Free the address space ID if this is a root VMAR created by
    /// `new_root()`. Idempotent — safe to call from both
    /// `destroy_internal()` and `Drop`.
    fn free_aspace_id(&self) {
        #[cfg(feature = "aspace-separate")]
        if let Some(id) = self.aspace_id() {
            // aspace_id::free inserts into a BTreeSet — idempotent
            // (inserting the same ID twice is a no-op).
            aspace_id::free(id);
        }
    }

    /// The address-space ID this root VMAR was allocated by
    /// `new_root()`, if any (`aspace-separate` roots only). In-module
    /// tests use it to observe ID recycling.
    #[cfg_attr(not(test), allow(dead_code))]
    fn aspace_id(&self) -> Option<usize> {
        #[cfg(feature = "aspace-separate")]
        if self.parent.is_none() {
            const ASPACE_STRIDE: usize = 0x4000_0000; // must match new_root()
            #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
            let base = 0x9_0000_0000usize; // must match new_root()
            #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
            let base = 0x2_0000_0000usize;
            if self.addr >= base {
                return Some((self.addr - base) / ASPACE_STRIDE);
            }
        }
        #[allow(unreachable_code)]
        None
    }
}

/// The mutable part of `VmAddressRegion`.
#[derive(Default)]
pub struct VmarInner {
    children: Vec<Arc<VmAddressRegion>>,
    mappings: Vec<Arc<VmMapping>>,
}

/// Address space ID allocator for `aspace-separate` mode.
///
/// Each root VMAR gets a unique ID that determines its base address.
/// IDs are recycled when root VMARs are dropped, preventing address
/// space exhaustion in long-running test suites.
#[cfg(feature = "aspace-separate")]
mod aspace_id {
    use alloc::collections::BTreeSet;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use lock::KernelMutex;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    static FREE_IDS: KernelMutex<BTreeSet<usize>> = KernelMutex::new(BTreeSet::new());

    /// Allocate an address space ID, preferring recycled IDs.
    pub fn alloc() -> usize {
        let mut free = FREE_IDS.lock();
        if let Some(&id) = free.iter().next() {
            free.remove(&id);
            id
        } else {
            NEXT_ID.fetch_add(1, Ordering::SeqCst)
        }
    }

    /// Return an address space ID for reuse.
    pub fn free(id: usize) {
        FREE_IDS.lock().insert(id);
    }

    /// Whether an address space ID is currently in the recycled free
    /// set (i.e. freed and available for reuse by the next root).
    /// Test-only observer for ID-recycle ordering.
    #[cfg(test)]
    pub fn is_free(id: usize) -> bool {
        FREE_IDS.lock().contains(&id)
    }
}

impl VmAddressRegion {
    /// Create a new root VMAR.
    pub fn new_root() -> Arc<Self> {
        #[cfg(feature = "aspace-separate")]
        let (addr, size) = {
            let i = aspace_id::alloc();
            // On aarch64 macOS, mmap MAP_FIXED fails below 0x400000000.
            // Use a higher base address for separate address spaces.
            // Each address space gets ASPACE_SIZE bytes of usable virtual
            // address space, allocated at ASPACE_STRIDE intervals.
            // 1 GB per process with 1 GB stride gives 128K+ processes
            // within the 47-bit user VA limit (~128 TB).
            const ASPACE_STRIDE: usize = 0x4000_0000; // 1 GB
            const ASPACE_SIZE: usize = ASPACE_STRIDE;
            // On aarch64 macOS: must be above both the macOS MAP_FIXED
            // minimum (0x4_0000_0000) and the PMEM mapping region
            // (0x8_0000_0000..0x8_4000_0000). macOS also limits
            // MAP_FIXED to ~60GB, so the base + max_stride must fit.
            // Using 0x9_0000_0000 (36 GB) leaves room for ~24 IDs
            // at 1GB stride before hitting the ~60GB limit.
            #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
            let base = 0x9_0000_0000usize;
            #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
            let base = 0x2_0000_0000usize; // 8 GB
            (base + ASPACE_STRIDE * i, ASPACE_SIZE)
        };
        #[cfg(not(feature = "aspace-separate"))]
        let (addr, size) = (USER_ASPACE_BASE as usize, USER_ASPACE_SIZE as usize);
        Arc::new(VmAddressRegion {
            flags: VmarFlags::ROOT_FLAGS,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr,
            size,
            parent: None,
            page_table: Arc::new(KernelMutex::new(PageTable::from_current().clone_kernel())), //hal PageTable
            inner: KernelMutex::new(Some(VmarInner::default())),
            memory_priority: core::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Create a root VMAR with a custom base address and size.
    ///
    /// Used by the Linux process spawner to create an address space
    /// starting at 0 (required for non-PIE ELF binaries).
    pub fn new_root_at(addr: usize, size: usize) -> Arc<Self> {
        Arc::new(VmAddressRegion {
            flags: VmarFlags::ROOT_FLAGS,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr,
            size,
            parent: None,
            page_table: Arc::new(KernelMutex::new(PageTable::from_current().clone_kernel())),
            inner: KernelMutex::new(Some(VmarInner::default())),
            memory_priority: core::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Create a kernel root VMAR.
    pub fn new_kernel() -> Arc<Self> {
        let kernel_vmar_base = KERNEL_ASPACE_BASE as usize; // Sorry i hard code because i'm lazy
        let kernel_vmar_size = KERNEL_ASPACE_SIZE as usize;
        Arc::new(VmAddressRegion {
            flags: VmarFlags::ROOT_FLAGS,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr: kernel_vmar_base,
            size: kernel_vmar_size,
            parent: None,
            page_table: Arc::new(KernelMutex::new(PageTable::from_current().clone_kernel())),
            inner: KernelMutex::new(Some(VmarInner::default())),
            memory_priority: core::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Create a VMAR for guest physical memory.
    #[cfg(feature = "hypervisor")]
    pub fn new_guest() -> Arc<Self> {
        let guest_vmar_base = crate::hypervisor::GUEST_PHYSICAL_ASPACE_BASE as usize;
        let guest_vmar_size = crate::hypervisor::GUEST_PHYSICAL_ASPACE_SIZE as usize;
        Arc::new(VmAddressRegion {
            flags: VmarFlags::ROOT_FLAGS,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr: guest_vmar_base,
            size: guest_vmar_size,
            parent: None,
            page_table: Arc::new(KernelMutex::new(crate::hypervisor::VmmPageTable::new())),
            inner: KernelMutex::new(Some(VmarInner::default())),
            memory_priority: core::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Create a child VMAR at the `offset`.
    pub fn allocate_at(
        self: &Arc<Self>,
        offset: usize,
        len: usize,
        flags: VmarFlags,
        align: usize,
    ) -> ZxResult<Arc<Self>> {
        self.allocate(Some(offset), len, flags, align)
    }

    /// Create a child VMAR with optional `offset`.
    pub fn allocate(
        self: &Arc<Self>,
        offset: Option<usize>,
        len: usize,
        flags: VmarFlags,
        align: usize,
    ) -> ZxResult<Arc<Self>> {
        self.allocate_with_upper_limit(offset, len, flags, align, None)
    }

    /// Allocate a new child VMAR with an optional upper limit.
    pub fn allocate_with_upper_limit(
        self: &Arc<Self>,
        offset: Option<usize>,
        len: usize,
        flags: VmarFlags,
        align: usize,
        upper_limit: Option<usize>,
    ) -> ZxResult<Arc<Self>> {
        // A child VMAR cannot have CAN_MAP privileges the parent lacks.
        let child_can_map = flags & VmarFlags::CAN_MAP_RXW;
        let parent_can_map = self.flags & VmarFlags::CAN_MAP_RXW;
        if child_can_map & !parent_can_map != VmarFlags::empty() {
            return Err(ZxError::ACCESS_DENIED);
        }
        // SPECIFIC requires CAN_MAP_SPECIFIC on the parent.
        if flags.contains(VmarFlags::SPECIFIC) && !self.flags.contains(VmarFlags::CAN_MAP_SPECIFIC)
        {
            return Err(ZxError::ACCESS_DENIED);
        }
        let mut guard = self.inner.lock();
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        let offset = if let Some(limit) = upper_limit {
            self.determine_offset_with_limit(inner, len, align, limit)?
        } else {
            self.determine_offset(inner, offset, len, align)?
        };
        // NOTE: no page-table walk over the allocated range here.
        // test_map (via determine_offset) proved the range overlaps
        // no live child VMAR or mapping, and every mapping-removal
        // path (unmap_inner, VmMapping unmap/decommit) already clears
        // its page-table entries — so there is nothing stale to
        // clear. Walking 0x3fffffeff000 bytes (fuchsia_runtime's
        // per-process address space) took minutes and made
        // zx_vmar_allocate appear to hang.
        let alloc_addr = self.addr + offset;
        let child = Arc::new(VmAddressRegion {
            flags,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr: alloc_addr,
            size: len,
            parent: Some(self.clone()),
            page_table: self.page_table.clone(),
            inner: KernelMutex::new(Some(VmarInner::default())),
            memory_priority: core::sync::atomic::AtomicBool::new(false),
        });
        inner.children.push(child.clone());
        Ok(child)
    }

    /// Map the `vmo` into this VMAR at given `offset`.
    pub fn map_at(
        &self,
        vmar_offset: usize,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        flags: MMUFlags,
    ) -> ZxResult<VirtAddr> {
        self.map(Some(vmar_offset), vmo, vmo_offset, len, flags)
    }

    /// Map the `vmo` into this VMAR.
    pub fn map(
        &self,
        vmar_offset: Option<usize>,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        flags: MMUFlags,
    ) -> ZxResult<VirtAddr> {
        self.map_ext(
            vmar_offset,
            vmo,
            vmo_offset,
            len,
            MMUFlags::RXW,
            flags,
            false,
            true,
            false,
        )
    }

    /// Map the `vmo` into this VMAR.
    #[allow(clippy::too_many_arguments)]
    pub fn map_ext(
        &self,
        vmar_offset: Option<usize>,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        permissions: MMUFlags,
        flags: MMUFlags,
        overwrite: bool,
        map_range: bool,
        fault_beyond_stream_size: bool,
    ) -> ZxResult<VirtAddr> {
        self.map_ext_with_limit(
            vmar_offset,
            vmo,
            vmo_offset,
            len,
            permissions,
            flags,
            overwrite,
            map_range,
            fault_beyond_stream_size,
            None,
            PAGE_SIZE,
        )
    }

    /// Map the `vmo` into this VMAR with an optional upper limit and
    /// alignment.  `align` must be a power of 2 and at least
    /// `PAGE_SIZE`; the returned address will be a multiple of `align`.
    #[allow(clippy::too_many_arguments)]
    pub fn map_ext_with_limit(
        &self,
        vmar_offset: Option<usize>,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        permissions: MMUFlags,
        flags: MMUFlags,
        overwrite: bool,
        map_range: bool,
        fault_beyond_stream_size: bool,
        upper_limit: Option<usize>,
        align: usize,
    ) -> ZxResult<VirtAddr> {
        if !page_aligned(vmo_offset) || !page_aligned(len) {
            return Err(ZxError::INVALID_ARGS);
        }
        if vmo_offset.overflowing_add(len).1 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Discardable VMOs can only be mapped with lazy commit (ALLOW_FAULTS).
        // Eager commit (map_range=true) on a discardable VMO is NOT_SUPPORTED.
        if vmo.is_discardable() && map_range {
            return Err(ZxError::NOT_SUPPORTED);
        }
        if !permissions.contains(flags & MMUFlags::RXW) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // Check the VMAR's own CAN_MAP flags permit the requested permissions.
        if flags.contains(MMUFlags::READ) && !self.flags.contains(VmarFlags::CAN_MAP_READ) {
            return Err(ZxError::ACCESS_DENIED);
        }
        if flags.contains(MMUFlags::WRITE) && !self.flags.contains(VmarFlags::CAN_MAP_WRITE) {
            return Err(ZxError::ACCESS_DENIED);
        }
        if flags.contains(MMUFlags::EXECUTE) && !self.flags.contains(VmarFlags::CAN_MAP_EXECUTE) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // Note: CAN_MAP_SPECIFIC is checked at the syscall layer (sys_vmar_map),
        // not here, because internal callers (ELF loader, etc.) need to use
        // specific offsets on VMARs without CAN_MAP_SPECIFIC.
        // When map_range is set but the mapping extends past the VMO,
        // fall back to lazy mapping to avoid committing non-existent pages.
        // The explicit MAP_RANGE validation (returning OUT_OF_RANGE for
        // non-resizable VMOs) is done at the syscall layer in sys_vmar_map.
        let map_range = if map_range && (vmo_offset > vmo.len() || len > vmo.len() - vmo_offset) {
            false
        } else {
            map_range
        };
        // 5E-2: graph-checked VMAR acquisition. Everything below —
        // determine_offset (reads inner state), test_map (reads
        // mappings), page_table.lock().unmap_cont (PT), VmMapping
        // creation and push — is at or downstream of the VMAR level.
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut guard = locked.lock_and::<super::lock_order::VmarInnerLock>().0;
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        let offset = if overwrite {
            // SPECIFIC_OVERWRITE: skip test_map, overlaps will be unmapped below
            match vmar_offset {
                Some(off) if check_aligned(off, align) => off,
                Some(_) => return Err(ZxError::INVALID_ARGS),
                None => return Err(ZxError::INVALID_ARGS),
            }
        } else {
            // For SPECIFIC maps, reject out-of-range offsets early to
            // avoid overflow in determine_offset → test_map → self.addr + offset.
            if let Some(off) = vmar_offset {
                if off.checked_add(len).is_none_or(|end| end > self.size) {
                    return Err(ZxError::INVALID_ARGS);
                }
            }
            if let Some(limit) = upper_limit {
                self.determine_offset_with_limit(inner, len, align, limit)
            } else {
                self.determine_offset(inner, vmar_offset, len, align)
            }
            .map_err(|e| {
                // For SPECIFIC maps (offset is Some), convert overlap errors
                // to ALREADY_EXISTS per Fuchsia's zx_vmar_map semantics.
                if e == ZxError::INVALID_ARGS && vmar_offset.is_some() {
                    if let Some(off) = vmar_offset {
                        if check_aligned(off, align) && !self.test_map(inner, off, len, align) {
                            return ZxError::ALREADY_EXISTS;
                        }
                    }
                }
                e
            })?
        };
        let addr = self.addr + offset;
        let mut flags = flags;
        // if vmo != 0
        {
            flags |= MMUFlags::from_bits_truncate(vmo.cache_policy() as usize);
        }
        // align = 1K? 2K? 4K? 8K? ...
        if !self.test_map(inner, offset, len, PAGE_SIZE) {
            if overwrite {
                // SPECIFIC_OVERWRITE must not span child sub-VMARs.
                let end_addr = addr + len;
                if inner
                    .children
                    .iter()
                    .any(|child| child.end_addr() > addr && child.addr() < end_addr)
                {
                    return Err(ZxError::INVALID_ARGS);
                }
                self.unmap_inner(addr, len, inner)?;
            } else {
                return Err(ZxError::NO_MEMORY);
            }
        }
        let mapping = VmMapping::new(
            addr,
            len,
            vmo,
            vmo_offset,
            permissions,
            flags,
            self.page_table.clone(),
            fault_beyond_stream_size,
        );
        // #1083: defer the pager-backed stale-PTE clear OUTSIDE the
        // VmarInnerLock. The old inline `page_table.lock().unmap_cont`
        // was the cited blocking site for the VmarInnerLock →
        // PageTableLock graph edge: a spinlock→KernelMutex nesting
        // window (PT holder preempted mid-op → VMAR holder blocks on
        // the PT spinlock → the #829/#862 tripwire family). The clear
        // is belt-and-suspenders — cut's collect-then-act unmap already
        // removed the old mapping's PTEs; this catches allocator-placed
        // ranges covered by a SIBLING's eager PTEs. Collected here,
        // applied after the guard drops.
        let mut deferred_pt_unmap: Option<(usize, usize)> = None;
        if map_range {
            if mapping.vmo.is_pager_backed() || mapping.vmo.is_in_pager_tree() {
                // Pager-backed VMOs must be lazy — pages come from the
                // pager via supply_pages, not from eager commit. Clear
                // any stale PTEs at the new mapping's address range so
                // that accesses fault and trigger the pager demand-page
                // path. The VMAR allocator may place the mapping at an
                // address covered by a sibling's eagerly-committed PTEs
                // (e.g., within the ELF binary's code segment).
                deferred_pt_unmap = Some((addr, len));
            } else {
                mapping.map()?;
            }
        }
        inner.mappings.push(mapping);
        drop(guard);
        // `locked` is a compile-time lockgraph context (no Drop, no
        // runtime lock — clippy::drop_non_drop) — nothing to release.
        // The deferred unmap below runs OUTSIDE the VmarInnerLock:
        // `guard` is already dropped above.
        if let Some((a, l)) = deferred_pt_unmap {
            let _ = self.page_table.lock().unmap_cont(a, l).ignore();
        }
        Ok(addr)
    }

    /// Unmaps all VMO mappings and destroys all sub-regions within the absolute range
    /// including `addr` and ending before exclusively at `addr + len`.
    /// Check if any child VMARs overlap with the given address range.
    pub fn has_children_in_range(&self, addr: VirtAddr, len: usize) -> bool {
        let end_addr = addr + len;
        let guard = self.inner.lock();
        if let Some(inner) = guard.as_ref() {
            inner
                .children
                .iter()
                .any(|child| child.end_addr() > addr && child.addr() < end_addr)
        } else {
            false
        }
    }

    /// Any sub-region that is in the range must be fully in the range
    /// (i.e. partial overlaps are an error).
    /// If a mapping is only partially in the range, the mapping is split and the requested
    /// portion is unmapped.
    pub fn unmap(&self, addr: VirtAddr, len: usize) -> ZxResult {
        check_untagged_addr(addr)?;
        if !page_aligned(addr) || !page_aligned(len) || len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // 5E-2: graph-checked VMAR acquisition. unmap_inner's nested
        // acquisitions (map.cut → mapping, append_mapping → VMO,
        // destroy_internal → child VMAR/PT) are all downstream of the
        // VMAR level — the declared edges.
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut inner = locked.lock_and::<super::lock_order::VmarInnerLock>().0;
        let inner = inner.as_mut().ok_or(ZxError::BAD_STATE)?;
        self.unmap_inner(addr, len, inner)
    }

    /// Must hold self.inner.lock() before calling.
    fn unmap_inner(&self, addr: VirtAddr, len: usize, inner: &mut VmarInner) -> ZxResult {
        if !page_aligned(addr) || !page_aligned(len) || len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }

        let begin = addr;
        let end = addr + len;
        // check partial overlapped sub-regions
        for vmar in inner.children.iter() {
            if vmar.partial_overlap(begin, end) {
                return Err(ZxError::INVALID_ARGS);
            }
        }
        let mut new_maps = Vec::new();
        for map in core::mem::take(&mut inner.mappings) {
            if let Some(new) = map.cut(begin, end) {
                // Register the split-off mapping with the VMO so that
                // range_change (resize, COW fork, decommit) can
                // invalidate its PTEs. Without this, the VMO's mapping
                // list doesn't know about the second half of a split
                // and PTE invalidation is silently skipped. (#711)
                new.vmo.append_mapping(Arc::downgrade(&new));
                new_maps.push(new);
            }
            if map.size() > 0 {
                inner.mappings.push(map);
            }
        }
        inner.mappings.extend(new_maps);
        for vmar in core::mem::take(&mut inner.children) {
            if vmar.within(begin, end) {
                vmar.destroy_internal()?;
            } else {
                inner.children.push(vmar);
            }
        }
        Ok(())
    }

    /// Change protections on a subset of the region of memory in the containing
    /// address space.  If the requested range overlaps with a subregion,
    /// protect() will fail.
    /// Set protection on a range of virtual addresses (simple interface).
    pub fn protect(&self, addr: usize, len: usize, flags: MMUFlags) -> ZxResult {
        check_untagged_addr(addr)?;
        self.protect_ext(addr, len, flags, true, false)
    }

    /// Set protection on a range of virtual addresses (extended interface).
    ///
    /// `op_children`: if false, return INVALID_ARGS when the range spans children.
    /// `from_parent`: if true, cannot escalate permissions on child mappings.
    pub fn protect_ext(
        &self,
        addr: usize,
        len: usize,
        flags: MMUFlags,
        op_children: bool,
        from_parent: bool,
    ) -> ZxResult {
        if !page_aligned(addr) || !page_aligned(len) {
            return Err(ZxError::INVALID_ARGS);
        }
        // 5E-2: graph-checked VMAR acquisition. The mapping operations
        // below (protect on each overlapping mapping — mapping inner
        // then page table) are downstream of the VMAR level.
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut guard = locked.lock_and::<super::lock_order::VmarInnerLock>().0;
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        let end_addr = addr + len;

        // Calculate coverage from mappings at this level.
        let mapping_coverage: usize = inner
            .mappings
            .iter()
            .filter_map(|map| {
                if map.end_addr() > addr && map.addr() < end_addr {
                    Some(end_addr.min(map.end_addr()) - addr.max(map.addr()))
                } else {
                    None
                }
            })
            .sum();

        // Calculate coverage from child VMARs.
        let child_coverage: usize = inner
            .children
            .iter()
            .filter_map(|child| {
                if child.end_addr() > addr && child.addr() < end_addr {
                    Some(end_addr.min(child.end_addr()) - addr.max(child.addr()))
                } else {
                    None
                }
            })
            .sum();

        if mapping_coverage + child_coverage != len {
            return Err(ZxError::NOT_FOUND);
        }

        // Check if protect flags are valid for mappings at this level.
        if inner
            .mappings
            .iter()
            .filter(|map| map.end_addr() > addr && map.addr() < end_addr)
            .any(|map| !map.is_valid_mapping_flags(flags))
        {
            return Err(ZxError::ACCESS_DENIED);
        }

        // When protecting from a parent VMAR, cannot escalate permissions
        // beyond what each page currently has.
        if from_parent {
            for map in inner
                .mappings
                .iter()
                .filter(|map| map.end_addr() > addr && map.addr() < end_addr)
            {
                let start_index = pages(addr.max(map.addr()) - map.addr());
                let end_index = pages(end_addr.min(map.end_addr()) - map.addr());
                let inner_lock = map.inner.lock();
                for idx in start_index..end_index {
                    let current = inner_lock.page_flags(idx);
                    // New flags must be a subset of current flags.
                    if flags & !current != MMUFlags::empty() {
                        return Err(ZxError::ACCESS_DENIED);
                    }
                }
            }
        }

        // Check child overlap BEFORE modifying any mappings.
        let has_child_overlap = inner
            .children
            .iter()
            .any(|child| child.end_addr() > addr && child.addr() < end_addr);
        if has_child_overlap && !op_children {
            return Err(ZxError::INVALID_ARGS);
        }

        // Apply to mappings at this level.
        inner
            .mappings
            .iter()
            .filter(|map| map.end_addr() > addr && map.addr() < end_addr)
            .for_each(|map| {
                let start_index = pages(addr.max(map.addr()) - map.addr());
                let end_index = pages(end_addr.min(map.end_addr()) - map.addr());
                map.protect(flags, start_index, end_index);
            });

        // Recurse into child VMARs.
        for child in inner.children.iter() {
            if child.end_addr() <= addr || child.addr() >= end_addr {
                continue;
            }
            let child_start = addr.max(child.addr());
            let child_end = end_addr.min(child.end_addr());
            // When recursing from parent, set from_parent=true to prevent escalation.
            child.protect_ext(child_start, child_end - child_start, flags, true, true)?;
        }
        Ok(())
    }

    /// Check whether all pages in [addr, addr+len) are covered by mappings
    /// whose permissions include `required_flags`.
    ///
    /// Used by `copy_from_user` to verify the user buffer is readable
    /// at the VMAR mapping level (since x86_64 hardware page tables
    /// don't have a read-disable bit).
    ///
    /// Returns:
    /// - `Ok(())` if the entire range is covered and has the required permissions.
    /// - `Err(NOT_FOUND)` if part of the range is not covered by any mapping.
    /// - `Err(ACCESS_DENIED)` if a mapping exists but lacks the required permissions.
    pub fn check_user_access(&self, addr: usize, len: usize, required_flags: MMUFlags) -> ZxResult {
        if len == 0 {
            return Ok(());
        }
        let guard = self.inner.lock();
        let inner = match guard.as_ref() {
            Some(inner) => inner,
            None => return Err(ZxError::NOT_FOUND),
        };
        let end_addr = match addr.checked_add(len) {
            Some(end) => end,
            None => return Err(ZxError::NOT_FOUND),
        };
        // Check each mapping that overlaps the range.
        let mut covered = 0usize;
        for map in inner.mappings.iter() {
            if map.addr() >= end_addr || map.end_addr() <= addr {
                continue;
            }
            // Check that the mapping's per-page flags include the required flags.
            let overlap_start = addr.max(map.addr());
            let overlap_end = end_addr.min(map.end_addr());
            if !map.check_access(overlap_start, overlap_end, required_flags) {
                return Err(ZxError::ACCESS_DENIED);
            }
            covered += overlap_end - overlap_start;
        }
        // Also recurse into child VMARs.
        for child in inner.children.iter() {
            if child.addr() >= end_addr || child.end_addr() <= addr {
                continue;
            }
            let overlap_start = addr.max(child.addr());
            let overlap_end = end_addr.min(child.end_addr());
            let overlap_len = overlap_end - overlap_start;
            child.check_user_access(overlap_start, overlap_len, required_flags)?;
            covered += overlap_len;
        }
        if covered >= len {
            Ok(())
        } else {
            Err(ZxError::NOT_FOUND)
        }
    }

    /// Perform an operation on VMOs mapped within the given address range.
    ///
    /// Supported operations:
    /// - `Commit`: commit pages (allocate physical memory)
    /// - `Decommit`: decommit pages (release physical memory)
    /// - `MapRange`: populate page table entries for committed pages
    pub fn op_range(&self, op: VmarOpType, addr: usize, len: usize) -> ZxResult {
        check_untagged_addr(addr)?;
        if !page_aligned(addr) || len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let len = len
            .checked_add(PAGE_SIZE - 1)
            .ok_or(ZxError::OUT_OF_RANGE)?
            & !(PAGE_SIZE - 1);
        let guard = self.inner.lock();
        let inner = guard.as_ref().ok_or(ZxError::BAD_STATE)?;
        let end_addr = addr.checked_add(len).ok_or(ZxError::OUT_OF_RANGE)?;
        if addr < self.addr || end_addr > self.end_addr() {
            return Err(ZxError::OUT_OF_RANGE);
        }

        // Check if child VMARs overlap the range.
        let children_overlap = inner
            .children
            .iter()
            .any(|child| child.end_addr() > addr && child.addr() < end_addr);

        // Calculate coverage from mappings at this VMAR level.
        let mapping_coverage: usize = inner
            .mappings
            .iter()
            .filter_map(|map| {
                if map.end_addr() > addr && map.addr() < end_addr {
                    Some(end_addr.min(map.end_addr()) - addr.max(map.addr()))
                } else {
                    None
                }
            })
            .sum();

        // Calculate coverage from child VMARs.
        let child_coverage: usize = inner
            .children
            .iter()
            .filter_map(|child| {
                if child.end_addr() > addr && child.addr() < end_addr {
                    Some(end_addr.min(child.end_addr()) - addr.max(child.addr()))
                } else {
                    None
                }
            })
            .sum();

        // Gap detection: the entire range must be covered by mappings
        // and/or child VMARs. Any unmapped hole is BAD_STATE.
        // This check fires BEFORE the sub-VMAR check below, matching
        // Fuchsia where gaps take priority over INVALID_ARGS.
        if mapping_coverage + child_coverage != len {
            return Err(ZxError::BAD_STATE);
        }

        // COMMIT, DECOMMIT, ZERO, and PREFETCH cannot operate through
        // sub-VMARs — the mappings must be directly owned by this VMAR.
        // Fuchsia checks `mapping->parent_locked() != this` per-mapping
        // and returns INVALID_ARGS. Since we've already verified full
        // coverage above, any child_coverage > 0 means the range spans
        // sub-VMARs.
        if children_overlap
            && matches!(
                op,
                VmarOpType::Commit | VmarOpType::Decommit | VmarOpType::Zero | VmarOpType::Prefetch
            )
        {
            return Err(ZxError::INVALID_ARGS);
        }

        // Apply the operation to each overlapping mapping's VMO
        for map in inner.mappings.iter() {
            if map.end_addr() <= addr || map.addr() >= end_addr {
                continue;
            }
            let map_start = addr.max(map.addr());
            let map_end = end_addr.min(map.end_addr());
            let (vmo_offset, op_len, fault_beyond) = {
                let map_inner = map.inner.lock();
                (
                    map_inner.vmo_offset + (map_start - map_inner.addr),
                    map_end - map_start,
                    map_inner.fault_beyond_stream_size,
                )
            };
            // For FAULT_BEYOND_STREAM_SIZE mappings, reject operations
            // that extend past the page-aligned stream_size (content_size).
            // Matches Fuchsia's check before the op switch.
            if fault_beyond {
                let cs = map.vmo.content_size();
                let vmo_size = map.vmo.len();
                let stream_size = ((cs + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)).min(vmo_size);
                if vmo_offset > stream_size || op_len > stream_size - vmo_offset {
                    return Err(ZxError::OUT_OF_RANGE);
                }
            }
            match op {
                VmarOpType::Commit => {
                    // COMMIT requires the mapping to have WRITE permission,
                    // matching Fuchsia's vmar_op_range_commit behaviour.
                    if !map.is_valid_mapping_flags(MMUFlags::WRITE) {
                        return Err(ZxError::ACCESS_DENIED);
                    }
                    map.vmo.commit(vmo_offset, op_len)?;
                }
                VmarOpType::Decommit => {
                    if !map.is_valid_mapping_flags(MMUFlags::WRITE) {
                        return Err(ZxError::ACCESS_DENIED);
                    }
                    map.vmo.decommit(vmo_offset, op_len)?;
                }
                VmarOpType::MapRange => {
                    // Populate page table entries for committed pages.
                    // This is a hint to the kernel to pre-populate PTEs.
                    // For simplicity, commit the pages (which maps them).
                    map.vmo.commit(vmo_offset, op_len)?;
                }
                VmarOpType::Zero => {
                    if !map.is_valid_mapping_flags(MMUFlags::WRITE) {
                        return Err(ZxError::ACCESS_DENIED);
                    }
                    map.vmo.zero(vmo_offset, op_len)?;
                }
                VmarOpType::DontNeed | VmarOpType::AlwaysNeed => {
                    // Hint only — no-op for now.
                    // stream_size check already handled above.
                }
                VmarOpType::Prefetch => {
                    // Performance hint — no-op for now.
                }
            }
        }

        // Recurse into child VMARs for operations that support it.
        // (COMMIT/DECOMMIT/ZERO already returned INVALID_ARGS above.)
        for child in inner.children.iter() {
            if child.end_addr() <= addr || child.addr() >= end_addr {
                continue;
            }
            let child_start = addr.max(child.addr());
            let child_end = end_addr.min(child.end_addr());
            child.op_range(op, child_start, child_end - child_start)?;
        }
        Ok(())
    }

    /// Unmap all mappings within the VMAR, and destroy all sub-regions of the region.
    pub fn destroy(self: &Arc<Self>) -> ZxResult {
        self.destroy_internal()?;
        // remove from parent
        if let Some(parent) = &self.parent {
            let mut guard = parent.inner.lock();
            if let Some(inner) = guard.as_mut() {
                inner.children.retain(|vmar| !Arc::ptr_eq(self, vmar));
            }
        }
        Ok(())
    }

    /// Destroy but do not remove self from parent.
    fn destroy_internal(&self) -> ZxResult {
        // 5E-2: graph-checked acquisition (enters from Unlocked at the
        // top level; from a parent VMAR context when called from
        // unmap_inner's recursion — same-type VMAR-tree nesting, the
        // documented parent-before-child discipline, not
        // graph-expressible).
        // Collect under the lock, then tear down with it released.
        //
        // Dropping a `VmMapping`/`VmAddressRegion` Arc runs VMO teardown
        // (`on_zero_handles`, pager state, frame release) and taking the
        // page-table lock — all of which can BLOCK (KernelMutex yields
        // after ~150us of contention). Blocking while holding
        // `VmarInnerLock` leaves a parked holder: the next page fault on
        // this CPU then finds the VMAR lock un-releasable and, with
        // interrupts disabled (aarch64 polls under an IrqLock), panics
        // with "KernelMutex ... non-releasing holder". Fuchsia never
        // blocks while holding the aspace lock.
        //
        // `mapping.unmap()` still runs here, under the lock: the range
        // becomes allocatable the moment the mapping leaves `inner`, so
        // deferring the page-table invalidation to a stale Drop could
        // unmap whatever new mapping took the range (unmap is idempotent,
        // so the eventual Drop's unmap is a no-op).
        let (children, mappings) = {
            let mut locked = lock::lockgraph::Locked::new(self);
            let mut guard = locked.lock_and::<super::lock_order::VmarInnerLock>().0;
            let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
            let children = core::mem::take(&mut inner.children);
            let mut mappings = alloc::vec::Vec::with_capacity(inner.mappings.len());
            for mapping in core::mem::take(&mut inner.mappings) {
                mapping.unmap();
                mappings.push(mapping);
            }
            *guard = None;
            (children, mappings)
        };
        for vmar in children {
            vmar.destroy_internal()?;
        }
        // Arc drops happen here, with the VMAR lock released.
        drop(mappings);
        // Eagerly recycle the address space ID for root VMARs so that
        // the host VA range is available for reuse immediately, without
        // waiting for the Arc<VmAddressRegion> to be fully dropped.
        self.free_aspace_id();
        Ok(())
    }

    /// Unmap all mappings and destroy all sub-regions of VMAR.
    pub fn clear(&self) -> ZxResult {
        // 5E-2: graph-checked VMAR acquisition.
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut guard = locked.lock_and::<super::lock_order::VmarInnerLock>().0;
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        for vmar in inner.children.drain(..) {
            vmar.destroy_internal()?;
        }
        // Same removal-time PT invalidation as destroy_internal: the
        // mappings leave `inner` here, making their ranges
        // allocatable, but external Arc holders can delay Drop (and
        // its unmap) past a new allocation into the same range.
        for mapping in inner.mappings.drain(..) {
            mapping.unmap();
        }
        Ok(())
    }

    /// Get physical address of the underlying page table.
    pub fn table_phys(&self) -> PhysAddr {
        self.page_table.lock().table_phys()
    }

    /// Get start address of this VMAR.
    pub fn addr(&self) -> usize {
        self.addr
    }

    /// Set the memory priority for this VMAR and all existing children.
    /// When `high` is true, pager-backed pages in this region are not
    /// eligible for reclamation. Propagates to all existing sub-VMARs,
    /// matching Fuchsia's SetMemoryPriority which applies to the
    /// entire subtree (RFC-0209).
    pub fn set_memory_priority(&self, high: bool) {
        self.memory_priority
            .store(high, core::sync::atomic::Ordering::Relaxed);
        // Propagate to all existing child VMARs.
        let guard = self.inner.lock();
        if let Some(inner) = guard.as_ref() {
            for child in &inner.children {
                child.set_memory_priority(high);
            }
        }
    }

    /// Whether this VMAR has high memory priority.
    pub fn is_high_memory_priority(&self) -> bool {
        self.memory_priority
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Count pager-backed committed pages in this VMAR tree that
    /// have high memory priority (reclaim disabled). Traverses all
    /// children regardless of the parent's priority, since a child
    /// may have HIGH priority independently.
    /// Deduplicates by VMO koid to avoid counting shared pages twice.
    pub fn reclaim_disabled_page_count(&self) -> usize {
        // Dedup by (koid, vmo_offset, size) to handle multiple mappings
        // of the same VMO at different offsets correctly.
        let mut seen = alloc::collections::BTreeSet::new();
        self.reclaim_disabled_inner(&mut seen)
    }

    fn reclaim_disabled_inner(
        &self,
        seen: &mut alloc::collections::BTreeSet<(KoID, usize, usize)>,
    ) -> usize {
        let guard = self.inner.lock();
        let inner = match guard.as_ref() {
            Some(inner) => inner,
            None => return 0,
        };
        let mut count = 0;
        // Count pages from mappings in this VMAR if HIGH priority.
        if self.is_high_memory_priority() {
            for mapping in &inner.mappings {
                if mapping.vmo.is_pager_backed() || mapping.vmo.is_in_pager_tree() {
                    let mi = mapping.inner.lock();
                    let start = mi.vmo_offset / PAGE_SIZE;
                    let end = start + mi.size / PAGE_SIZE;
                    let key = (mapping.vmo.id(), start, end);
                    drop(mi);
                    if seen.insert(key) {
                        count += mapping.vmo.committed_pages_in_range(start, end);
                    }
                }
            }
        }
        // Always recurse into children — a child may have HIGH
        // priority even if this VMAR is DEFAULT.
        for child in &inner.children {
            count += child.reclaim_disabled_inner(seen);
        }
        count
    }

    /// Get this VMAR's creation flags (CAN_MAP_*, SPECIFIC, etc.)
    pub fn flags(&self) -> VmarFlags {
        self.flags
    }

    /// Whether this VMAR is dead.
    pub fn is_dead(&self) -> bool {
        self.inner.lock().is_none()
    }

    /// Whether this VMAR is alive.
    pub fn is_alive(&self) -> bool {
        !self.is_dead()
    }

    /// Get flags of vaddr
    pub fn get_vaddr_flags(&self, vaddr: usize) -> PagingResult<MMUFlags> {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return Err(PagingError::NotMapped);
        };
        if !self.contains(vaddr) {
            return Err(PagingError::NotMapped);
        }
        if let Some(child) = inner.children.iter().find(|ch| ch.contains(vaddr)) {
            return child.get_vaddr_flags(vaddr);
        }
        if let Some(mapping) = inner.mappings.iter().find(|map| map.contains(vaddr)) {
            return mapping.query_vaddr(vaddr).map(|(_, flags, _)| flags);
        }
        Err(PagingError::NoMemory)
    }

    /// Determine final address with given input `offset` and `len`.
    fn determine_offset(
        &self,
        inner: &VmarInner,
        offset: Option<usize>,
        len: usize,
        align: usize,
    ) -> ZxResult<VirtAddr> {
        // Fuchsia only requires the start address to be aligned to `align`.
        // The length only needs to be page-aligned.
        if !check_aligned(len, PAGE_SIZE) {
            return Err(ZxError::INVALID_ARGS);
        }
        if let Some(offset) = offset {
            if !check_aligned(offset, align) {
                return Err(ZxError::INVALID_ARGS);
            }
            // Check if the range is within bounds.
            let begin = self.addr + offset;
            let end = begin + len;
            if end > self.addr + self.size {
                return Err(ZxError::INVALID_ARGS);
            }
            // Check for overlapping children — Fuchsia returns
            // ALREADY_EXISTS for SPECIFIC allocations that overlap.
            for vmar in inner.children.iter() {
                if vmar.overlap(begin, end) {
                    return Err(ZxError::ALREADY_EXISTS);
                }
            }
            for mapping in inner.mappings.iter() {
                if mapping.overlap(begin, end) {
                    return Err(ZxError::ALREADY_EXISTS);
                }
            }
            Ok(offset)
        } else if len > self.size {
            if len > 0x1_0000_0000 {
                hal_impl::console::console_write_fmt(format_args!(
                    "determine_offset: len={:#x} > vmar.size={:#x}\n",
                    len, self.size
                ));
            }
            Err(ZxError::INVALID_ARGS)
        } else {
            match self.find_free_area(inner, 0, len, align) {
                Some(offset) => Ok(offset),
                None => Err(ZxError::NO_RESOURCES),
            }
        }
    }

    /// Like `determine_offset` but with an upper limit: the allocation
    /// must be placed at an offset below `upper_limit`.
    fn determine_offset_with_limit(
        &self,
        inner: &VmarInner,
        len: usize,
        align: usize,
        upper_limit: usize,
    ) -> ZxResult<VirtAddr> {
        if len > self.size || len > upper_limit {
            return Err(ZxError::INVALID_ARGS);
        }
        match self.find_free_area_with_limit(inner, 0, len, align, upper_limit) {
            Some(offset) => Ok(offset),
            None => Err(ZxError::NO_RESOURCES),
        }
    }

    /// Test if can create a new mapping at `offset` with `len`.
    fn test_map(&self, inner: &VmarInner, offset: usize, len: usize, align: usize) -> bool {
        debug_assert!(check_aligned(offset, align));
        // len only needs page-alignment, not alignment to `align`.
        let begin = self.addr + offset;
        let end = begin + len;
        if end > self.addr + self.size {
            return false;
        }
        // brute force
        for vmar in inner.children.iter() {
            if vmar.overlap(begin, end) {
                return false;
            }
        }
        for map in inner.mappings.iter() {
            if map.overlap(begin, end) {
                return false;
            }
        }
        true
    }

    /// Find a free area with `len`.
    fn find_free_area(
        &self,
        inner: &VmarInner,
        offset_hint: usize,
        len: usize,
        align: usize,
    ) -> Option<usize> {
        self.find_free_area_with_limit(inner, offset_hint, len, align, self.size)
    }

    /// Find a free area with `len`, constrained to offsets where
    /// `offset + len <= upper_limit`.
    fn find_free_area_with_limit(
        &self,
        inner: &VmarInner,
        offset_hint: usize,
        len: usize,
        align: usize,
        upper_limit: usize,
    ) -> Option<usize> {
        // Collect all occupied region boundaries (start, end) sorted by start.
        let mut regions: alloc::vec::Vec<(usize, usize)> = inner
            .children
            .iter()
            .map(|c| (c.addr() - self.addr, c.end_addr() - self.addr))
            .chain(
                inner
                    .mappings
                    .iter()
                    .map(|m| (m.addr() - self.addr, m.end_addr() - self.addr)),
            )
            .collect();
        regions.sort_by_key(|&(start, _)| start);

        // Build candidate offsets: the hint, end of each region, and
        // aligned starts within each gap.
        let mut candidates: alloc::vec::Vec<usize> =
            alloc::vec::Vec::with_capacity(regions.len() + 2);
        candidates.push(offset_hint);

        // Try end of each occupied region (the start of the next gap).
        for &(_, end) in &regions {
            candidates.push(end);
        }

        candidates.into_iter().find_map(|offset| {
            let aligned = if align > 0 {
                let mask = align - 1;
                let abs = self.addr + offset;
                let aligned_abs = (abs + mask) & !mask;
                aligned_abs - self.addr
            } else {
                offset
            };
            // Check upper limit: offset + len must not exceed it.
            if aligned + len > upper_limit {
                return None;
            }
            if self.test_map(inner, aligned, len, align) {
                Some(aligned)
            } else {
                None
            }
        })
    }

    fn end_addr(&self) -> VirtAddr {
        self.addr + self.size
    }

    fn overlap(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        !(self.addr >= end || self.end_addr() <= begin)
    }

    fn within(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        begin <= self.addr && self.end_addr() <= end
    }

    fn partial_overlap(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        self.overlap(begin, end) && !self.within(begin, end)
    }

    /// return true if vmar contains vaddr, or return false.
    pub fn contains(&self, vaddr: VirtAddr) -> bool {
        self.addr <= vaddr && vaddr < self.end_addr()
    }

    /// Get information of this VmAddressRegion
    pub fn get_info(&self) -> VmarInfo {
        // pub fn get_info(&self, va: usize) -> VmarInfo {
        // let _r = self.page_table.lock().query(va);
        VmarInfo {
            base: self.addr(),
            len: self.size,
            // pg_token: self.page_table.lock().table_phys(),
        }
    }

    /// Get VmarFlags of this VMAR.
    pub fn get_flags(&self) -> VmarFlags {
        self.flags
    }

    /// Collect all VMOs mapped in this VMAR and its children.
    /// Returns a list of (VMO Arc, num_mappings) pairs, deduplicated by KoID.
    pub fn collect_mapped_vmos(&self) -> alloc::vec::Vec<(Arc<VmObject>, usize)> {
        use alloc::collections::BTreeMap;
        let mut vmo_map: BTreeMap<KoID, (Arc<VmObject>, usize)> = BTreeMap::new();
        self.collect_mapped_vmos_inner(&mut vmo_map);
        vmo_map.into_values().collect()
    }

    /// Collect ALL mapped VMOs, one per mapping (no deduplication).
    /// Matches Fuchsia's AspaceVmoEnumerator which calls OnVmMapping
    /// once per VmMapping, producing duplicate entries for VMOs
    /// mapped at multiple locations.
    pub fn collect_all_mapped_vmos(&self) -> alloc::vec::Vec<Arc<VmObject>> {
        let mut vmos = alloc::vec::Vec::new();
        self.collect_all_mapped_vmos_inner(&mut vmos);
        vmos
    }

    fn collect_all_mapped_vmos_inner(&self, vmos: &mut alloc::vec::Vec<Arc<VmObject>>) {
        let guard = self.inner.lock();
        if let Some(inner) = guard.as_ref() {
            for mapping in &inner.mappings {
                vmos.push(mapping.vmo.clone());
            }
            for child in &inner.children {
                child.collect_all_mapped_vmos_inner(vmos);
            }
        }
    }

    fn collect_mapped_vmos_inner(
        &self,
        vmo_map: &mut alloc::collections::BTreeMap<KoID, (Arc<VmObject>, usize)>,
    ) {
        let guard = self.inner.lock();
        if let Some(inner) = guard.as_ref() {
            for mapping in &inner.mappings {
                let koid = mapping.vmo.id();
                vmo_map
                    .entry(koid)
                    .and_modify(|(_, count)| *count += 1)
                    .or_insert_with(|| (mapping.vmo.clone(), 1));
            }
            for child in &inner.children {
                child.collect_mapped_vmos_inner(vmo_map);
            }
        }
    }

    /// Describe the mapping containing `vaddr`: (start, size, vmo
    /// name). Used by the user page-fault dump to name the module the
    /// faulting instruction pointer belongs to.
    pub fn mapping_info_at(
        &self,
        vaddr: VirtAddr,
    ) -> Option<(usize, usize, alloc::string::String)> {
        // Direct mappings first; guards drop at scope exit (after the
        // return value is computed — no explicit drops to fight NLL).
        if let Some(info) = {
            let guard = self.inner.lock();
            let inner = guard.as_ref()?;
            let mut found = None;
            for map in inner.mappings.iter() {
                let m = map.inner.lock();
                if m.addr <= vaddr && vaddr < m.addr + m.size {
                    let (start, size) = (m.addr, m.size);
                    drop(m);
                    found = Some((start, size, map.vmo.name()));
                    break;
                }
            }
            found
        } {
            return Some(info);
        }
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        for child in inner.children.iter() {
            if child.contains(vaddr) {
                return child.mapping_info_at(vaddr);
            }
        }
        None
    }

    /// Get the mapping flags for a virtual address, searching all mappings.
    pub fn get_mapping_flags(&self, vaddr: VirtAddr) -> ZxResult<MMUFlags> {
        let guard = self.inner.lock();
        let inner = guard.as_ref().ok_or(ZxError::BAD_STATE)?;
        for map in inner.mappings.iter() {
            if map.contains(vaddr) {
                return map.get_flags(vaddr);
            }
        }
        for child in inner.children.iter() {
            if child.contains(vaddr) {
                return child.get_mapping_flags(vaddr);
            }
        }
        Err(ZxError::NOT_FOUND)
    }

    /// Dump all mappings recursively.
    pub fn dump(&self) {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return;
        };
        for map in inner.mappings.iter() {
            debug!("{:#x?}", map);
        }
        for child in inner.children.iter() {
            child.dump();
        }
    }

    /// Get base address of vdso.
    pub fn vdso_base_addr(&self) -> Option<usize> {
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        for map in inner.mappings.iter() {
            if map.vmo.name().starts_with("vdso") && map.inner.lock().vmo_offset == 0 {
                return Some(map.addr());
            }
        }
        for vmar in inner.children.iter() {
            if let Some(addr) = vmar.vdso_base_addr() {
                return Some(addr);
            }
        }
        None
    }

    /// Handle page fault happened on this VMAR.
    ///
    /// The fault virtual address is `vaddr` and the reason is in `flags`.
    ///
    /// #1083: takes `self: &Arc<Self>` so every recursion level pins
    /// its parent VMAR for the duration of the child's fault handling.
    /// The old `&self` form cloned the child Arc but held no reference
    /// to the PARENT — once the guard dropped and the child fault was
    /// in flight, a concurrent destroy on another CPU could free the
    /// parent's mutex storage (its last Arc in the grandparent's
    /// children list removed under the grandparent's lock), leaving
    /// the recursion frame borrowing freed memory — the garbled-holder
    /// `VmarInnerLock contended` panic (holder `1074274236`, cpu 0).
    pub fn handle_page_fault(self: &Arc<Self>, vaddr: VirtAddr, flags: MMUFlags) -> ZxResult {
        // Find the child VMAR or mapping containing the faulting address.
        // Drop the VMAR lock before calling into the mapping's fault
        // handler to avoid deadlocks when the COW copy triggers
        // range_change operations that re-enter the VMAR.
        let guard = self.inner.lock();
        let inner = match guard.as_ref() {
            Some(inner) => inner,
            // VMAR destroyed (process killed/exited). Return BAD_STATE
            // so the fault handler delivers a fatal page fault exception
            // instead of crashing the kernel.
            None => return Err(ZxError::BAD_STATE),
        };
        if !self.contains(vaddr) {
            return Err(ZxError::NOT_FOUND);
        }
        if let Some(child) = inner.children.iter().find(|ch| ch.contains(vaddr)) {
            let child = child.clone();
            drop(guard);
            // `self: &Arc<Self>` keeps THIS level's VMAR alive across
            // the child's fault handling (see the signature doc).
            return child.handle_page_fault(vaddr, flags);
        }
        if let Some(mapping) = inner.mappings.iter().find(|map| map.contains(vaddr)) {
            let mapping = mapping.clone();
            drop(guard);
            return mapping.handle_page_fault(vaddr, flags);
        }
        Err(ZxError::NOT_FOUND)
    }

    /// Find the pager-backed VMO that maps `vaddr`, if any.
    pub fn find_pager_vmo(&self, vaddr: VirtAddr) -> Option<Arc<VmObject>> {
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        if !self.contains(vaddr) {
            return None;
        }
        for child in inner.children.iter() {
            if let Some(vmo) = child.find_pager_vmo(vaddr) {
                return Some(vmo);
            }
        }
        for mapping in inner.mappings.iter() {
            if mapping.contains(vaddr) && mapping.vmo.is_pager_backed() {
                return Some(mapping.vmo.clone());
            }
        }
        None
    }

    /// Find all pager-backed VMO mappings overlapping [addr, addr+len).
    /// Returns (VMO, vmo_offset, page_count) for each.
    pub fn find_pager_vmos_in_range(
        &self,
        addr: usize,
        len: usize,
    ) -> alloc::vec::Vec<(Arc<VmObject>, usize, usize)> {
        let mut result = alloc::vec::Vec::new();
        let guard = self.inner.lock();
        let inner = match guard.as_ref() {
            Some(i) => i,
            None => return result,
        };
        let range_end = (addr + len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        for child in inner.children.iter() {
            result.extend(child.find_pager_vmos_in_range(addr, len));
        }
        for mapping in inner.mappings.iter() {
            // Include direct pager VMOs and clones in pager trees.
            let pager_vmo = if mapping.vmo.is_pager_backed() {
                mapping.vmo.clone()
            } else if mapping.vmo.is_in_pager_tree() {
                match mapping.vmo.find_root_pager_vmo() {
                    Some(root) => root,
                    None => continue,
                }
            } else {
                continue;
            };
            let mi = mapping.inner.lock();
            let map_start = mi.addr;
            let map_end = map_start + mi.size;
            if map_start >= range_end || map_end <= addr {
                continue;
            }
            let overlap_start = addr.max(map_start);
            let overlap_end = range_end.min(map_end);
            let vmo_off = mi.vmo_offset + (overlap_start - map_start);
            let pages = (overlap_end - overlap_start) / PAGE_SIZE;
            if pages > 0 {
                result.push((pager_vmo, vmo_off, pages));
            }
        }
        result
    }

    /// Convert a virtual address to the VMO offset in the mapping.
    pub fn vaddr_to_vmo_offset(&self, vaddr: VirtAddr) -> Option<usize> {
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        if !self.contains(vaddr) {
            return None;
        }
        for child in inner.children.iter() {
            if let Some(off) = child.vaddr_to_vmo_offset(vaddr) {
                return Some(off);
            }
        }
        for mapping in inner.mappings.iter() {
            if mapping.contains(vaddr) {
                let map_inner = mapping.inner.lock();
                return Some(map_inner.vmo_offset + (vaddr - map_inner.addr));
            }
        }
        None
    }

    fn for_each_mapping(&self, f: &mut impl FnMut(&Arc<VmMapping>)) {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return;
        };
        for map in inner.mappings.iter() {
            f(map);
        }
        for child in inner.children.iter() {
            child.for_each_mapping(f);
        }
    }

    /// Clone the entire address space and VMOs from source VMAR. (For Linux fork)
    pub fn fork_from(&self, src: &Arc<Self>) -> ZxResult {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return Err(ZxError::BAD_STATE);
        };
        inner.fork_from(src, &self.page_table)
    }

    /// Returns statistics about memory used by a task.
    pub fn get_task_stats(&self) -> TaskStatsInfo {
        let mut task_stats = TaskStatsInfo::default();
        self.for_each_mapping(&mut |map| map.fill_in_task_status(&mut task_stats));
        task_stats
    }

    /// Walk the VMAR tree producing `InfoMapsEntry` records for
    /// ZX_INFO_PROCESS_MAPS / ZX_INFO_VMAR_MAPS.
    ///
    /// Produces a depth-first pre-order walk:
    /// - depth 0: the VMAR itself
    /// - depth 1+: child VMARs and mappings
    ///
    /// Returns `BAD_STATE` if the VMAR is destroyed. Use
    /// `get_info_maps_or_empty` when calling from `ZX_INFO_PROCESS_MAPS`
    /// which must succeed even after the root VMAR is destroyed.
    pub fn get_info_maps(&self, base_depth: usize) -> ZxResult<Vec<InfoMapsEntry>> {
        if self.inner.lock().is_none() {
            return Err(ZxError::BAD_STATE);
        }
        let mut result = Vec::new();
        self.walk_info_maps(base_depth, &mut result);
        Ok(result)
    }

    /// Like `get_info_maps` but returns an empty list instead of
    /// `BAD_STATE` for destroyed VMARs. Used by `ZX_INFO_PROCESS_MAPS`
    /// which must succeed even when the root VMAR is destroyed
    /// (ProcessTest.ForbidDestroyRootVmar).
    pub fn get_info_maps_or_empty(&self, base_depth: usize) -> Vec<InfoMapsEntry> {
        if self.inner.lock().is_none() {
            return Vec::new();
        }
        let mut result = Vec::new();
        self.walk_info_maps(base_depth, &mut result);
        result
    }

    fn walk_info_maps(&self, depth: usize, out: &mut Vec<InfoMapsEntry>) {
        // Emit an entry for this VMAR.
        let mut name_buf = [0u8; 32];
        let vmar_name = self.name();
        let name_bytes = vmar_name.as_bytes();
        let copy_len = name_bytes.len().min(31);
        name_buf[..copy_len].copy_from_slice(&name_bytes[..copy_len]);

        out.push(InfoMapsEntry {
            name: name_buf,
            base: self.addr() as u64,
            size: self.size as u64,
            depth: depth as u64,
            r#type: 2, // ZX_INFO_MAPS_TYPE_VMAR
            padding: 0,
            mapping: InfoMapsMapping::default(),
        });

        // Snapshot children and mappings under the lock, then release
        // before recursing into children (avoids holding the lock
        // across recursive calls).
        enum Item {
            Child(Arc<VmAddressRegion>, usize),
            Mapping(InfoMapsEntry),
        }

        let items: Vec<Item> = {
            let guard = self.inner.lock();
            let inner = match guard.as_ref() {
                Some(inner) => inner,
                None => return, // destroyed VMAR
            };
            let mut items = Vec::new();
            for child in &inner.children {
                items.push(Item::Child(child.clone(), child.addr()));
            }
            for mapping in &inner.mappings {
                let m_inner = mapping.inner.lock();
                let mut m_name_buf = [0u8; 32];
                let vmo_name = mapping.vmo.name();
                let vmo_name_bytes = vmo_name.as_bytes();
                let m_copy_len = vmo_name_bytes.len().min(31);
                m_name_buf[..m_copy_len].copy_from_slice(&vmo_name_bytes[..m_copy_len]);
                let vmo_koid = mapping.vmo_koid();
                let page_count = m_inner.size / PAGE_SIZE;

                // Build a list of (start_page, flags) boundaries for
                // protection regions. For eager mappings (per-page flags
                // vec), iterate pages. For lazy mappings, use the
                // protection_overrides BTreeMap directly (O(regions)
                // instead of O(pages)).
                let mut emit_entry = |start_page: usize, end_page: usize, perms: MMUFlags| {
                    let mut mmu_flags: u32 = 0;
                    if perms.contains(MMUFlags::READ) {
                        mmu_flags |= 1; // ZX_VM_PERM_READ
                    }
                    if perms.contains(MMUFlags::WRITE) {
                        mmu_flags |= 2; // ZX_VM_PERM_WRITE
                    }
                    if perms.contains(MMUFlags::EXECUTE) {
                        mmu_flags |= 4; // ZX_VM_PERM_EXECUTE
                    }
                    let byte_start = start_page * PAGE_SIZE;
                    let byte_len = (end_page - start_page) * PAGE_SIZE;
                    items.push(Item::Mapping(InfoMapsEntry {
                        name: m_name_buf,
                        base: (m_inner.addr + byte_start) as u64,
                        size: byte_len as u64,
                        depth: (depth + 1) as u64,
                        r#type: 3, // ZX_INFO_MAPS_TYPE_MAPPING
                        padding: 0,
                        mapping: InfoMapsMapping {
                            mmu_flags,
                            padding1: 0,
                            vmo_koid,
                            vmo_offset: (m_inner.vmo_offset + byte_start) as u64,
                            committed_bytes: 0, // TODO
                            populated_bytes: 0, // TODO
                            ..Default::default()
                        },
                    }));
                };

                if m_inner.flags.is_empty() {
                    // Lazy mapping: use protection_overrides directly.
                    if m_inner.protection_overrides.is_empty() {
                        // Single region covering the whole mapping.
                        emit_entry(0, page_count, m_inner.default_flags);
                    } else {
                        // Iterate override boundaries.
                        let mut prev_page = 0usize;
                        let mut prev_flags = m_inner.default_flags;
                        for (&page, &flags) in &m_inner.protection_overrides {
                            if page > prev_page && page <= page_count {
                                emit_entry(prev_page, page.min(page_count), prev_flags);
                            }
                            prev_page = page.min(page_count);
                            prev_flags = flags;
                        }
                        if prev_page < page_count {
                            emit_entry(prev_page, page_count, prev_flags);
                        }
                    }
                } else {
                    // Eager mapping: iterate per-page flags.
                    let mut region_start = 0usize;
                    let mut region_flags = m_inner.page_flags(0);
                    for page_idx in 1..=page_count {
                        let cur_flags = if page_idx < page_count {
                            m_inner.page_flags(page_idx)
                        } else {
                            // Sentinel: force flush of the last region
                            MMUFlags::from_bits_truncate(!region_flags.bits())
                        };
                        if cur_flags != region_flags {
                            emit_entry(region_start, page_idx, region_flags);
                            region_start = page_idx;
                            region_flags = cur_flags;
                        }
                    }
                }
            }
            // Sort by address for deterministic output.
            items.sort_by_key(|item| match item {
                Item::Child(_, addr) => *addr,
                Item::Mapping(entry) => entry.base as usize,
            });
            items
        };

        // Process items — lock is released, safe to recurse.
        for item in items {
            match item {
                Item::Child(child, _) => child.walk_info_maps(depth + 1, out),
                Item::Mapping(entry) => out.push(entry),
            }
        }
    }

    /// Describe the mapping that contains `addr`, for the userspace
    /// exception dump: `(base, size, vmo_offset, vmo_koid, vmo_name)`.
    ///
    /// With this, a crash backtrace can be symbolized: the file offset
    /// into the module is `vmo_offset + (pc - base)`. Querying the VMO
    /// name/koid happens after the mapping lock is dropped (mapping →
    /// VMO is the reverse of the declared lock order).
    /// Explain the mapping that contains `addr`, descending into child
    /// VMARs.
    ///
    /// A Fuchsia process maps its modules into *sub-VMARs* (the loader
    /// creates one per module / reservation), so searching only this
    /// region's direct mappings reported every real PC as `<unmapped>`
    /// — which is what made the #1015 `component_manager` crash dumps
    /// unsymbolizable.
    pub fn describe_mapping_at(
        &self,
        addr: usize,
    ) -> Option<(usize, usize, usize, KoID, alloc::string::String)> {
        // Snapshot the children under the lock, then release it: the
        // VMAR tree's documented order is parent-before-child, but
        // there is no need to hold a parent guard across a child's
        // lock just to look a mapping up. This runs on the crash dump
        // path only.
        let children = {
            let guard = self.inner.lock();
            let inner = guard.as_ref()?;
            for map in inner.mappings.iter() {
                let (base, size, offset, vmo) = {
                    let m = map.inner.lock();
                    (m.addr, m.size, m.vmo_offset, map.vmo.clone())
                };
                if addr >= base && addr < base.saturating_add(size) {
                    return Some((base, size, offset, vmo.id(), vmo.name()));
                }
            }
            inner.children.clone()
        };
        for child in children {
            if let Some(found) = child.describe_mapping_at(addr) {
                return Some(found);
            }
        }
        None
    }

    /// Read from address space.
    ///
    /// Return the actual number of bytes read.
    pub fn read_memory(&self, vaddr: usize, buf: &mut [u8]) -> ZxResult<usize> {
        // TODO: support multiple VMOs
        let map = self.find_mapping(vaddr).ok_or(ZxError::NOT_FOUND)?;
        let map_inner = map.inner.lock();
        let vmo_offset = vaddr - map_inner.addr + map_inner.vmo_offset;
        let size_limit = map_inner.addr + map_inner.size - vaddr;
        let mut actual_size = buf.len().min(size_limit);
        // Clamp to the VMO's actual size — a mapping may be larger
        // than the VMO (e.g., resizable VMO that was shrunk).
        let vmo_remaining = map.vmo.len().saturating_sub(vmo_offset);
        actual_size = actual_size.min(vmo_remaining);
        if actual_size == 0 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        map.vmo.read(vmo_offset, &mut buf[0..actual_size])?;
        Ok(actual_size)
    }

    /// Write to address space.
    ///
    /// Return the actual number of bytes written.
    pub fn write_memory(&self, vaddr: usize, buf: &[u8]) -> ZxResult<usize> {
        // TODO: support multiple VMOs
        let map = self.find_mapping(vaddr).ok_or(ZxError::NOT_FOUND)?;
        let map_inner = map.inner.lock();
        // write_memory is a debug API that bypasses mapping permissions
        // (it writes directly to the underlying VMO).  The only
        // restriction is the vDSO, which is immutable — Fuchsia returns
        // ACCESS_DENIED for writes to vDSO-mapped addresses.
        if map.vmo.name().starts_with("vdso") {
            return Err(ZxError::ACCESS_DENIED);
        }
        let vmo_offset = vaddr - map_inner.addr + map_inner.vmo_offset;
        let size_limit = map_inner.addr + map_inner.size - vaddr;
        let mut actual_size = buf.len().min(size_limit);
        // Clamp to the VMO's actual size.
        let vmo_remaining = map.vmo.len().saturating_sub(vmo_offset);
        actual_size = actual_size.min(vmo_remaining);
        if actual_size == 0 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        map.vmo.write(vmo_offset, &buf[0..actual_size])?;

        // In libos mode, also write directly to the user virtual address.
        // On hosts with page size > 4K (e.g., 16K on aarch64 macOS),
        // user pages are MAP_ANON and disconnected from the PMEM backing
        // store. The VMO write above updates PMEM but not user pages.
        // Even on 4K hosts, this direct write is harmless (the page is
        // MAP_SHARED from the same backing store).
        // On hosted platforms where user pages are disconnected from
        // the VMO backing store, also write directly to the user VA.
        // This block is compile-time gated because pmem_mprotect and
        // the icache flush are only available on hosted (non-bare-metal)
        // builds. The runtime check via needs_user_write_flush() ensures
        // it only executes on platforms that actually need it.
        #[cfg(not(target_os = "none"))]
        if hal_impl::platform::needs_user_write_flush() {
            let page_idx = (vaddr - map_inner.addr) / PAGE_SIZE;
            let current_flags = map_inner.page_flags(page_idx);
            let is_exec = current_flags.contains(MMUFlags::EXECUTE);
            let is_writable = current_flags.contains(MMUFlags::WRITE);
            // write_memory is a debug API that bypasses mapping permissions.
            // If the page isn't currently writable at the host OS level,
            // temporarily mprotect it to RW so the write doesn't SIGBUS.
            let needs_unlock = !is_writable || is_exec;
            if needs_unlock {
                // #538 (a): if the host refused the unlock, the raw
                // writes below would SIGBUS — abort the write instead
                // of killing the host process.
                if !hal_impl::mem::pmem_mprotect(
                    vaddr,
                    actual_size,
                    MMUFlags::READ | MMUFlags::WRITE,
                ) {
                    return Err(ZxError::INTERNAL);
                }
            }
            for (i, &byte) in buf[..actual_size].iter().enumerate() {
                // SAFETY: the mapping was made writable above (and
                // its original protection is restored below); the
                // range is this VMAR's own mapped user region.
                unsafe {
                    core::ptr::write_volatile((vaddr + i) as *mut u8, byte);
                }
            }
            if needs_unlock {
                // Restore the original protection.
                let restore = if is_exec {
                    MMUFlags::READ | MMUFlags::EXECUTE
                } else {
                    current_flags
                };
                // #538 (a): a failed restore after a successful write
                // leaves the page writable (logged) — degraded, but
                // the write itself succeeded so report success.
                if !hal_impl::mem::pmem_mprotect(vaddr, actual_size, restore) {
                    error!("[vmar] write_memory: failed to restore page protection");
                }
                #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
                if is_exec {
                    unsafe {
                        extern "C" {
                            fn sys_icache_invalidate(start: *mut core::ffi::c_void, size: usize);
                        }
                        sys_icache_invalidate(vaddr as *mut _, actual_size);
                    }
                }
            }
        }

        Ok(actual_size)
    }

    /// True if `vaddr` lies within a mapping of the vDSO. Used by the
    /// aarch64 breakpoint path to distinguish the vDSO's post-syscall
    /// `brk #0` markers from real breakpoints in user code.
    pub fn is_vdso_address(&self, vaddr: usize) -> bool {
        match self.find_mapping(vaddr) {
            Some(map) => map.vmo.name().starts_with("vdso"),
            None => false,
        }
    }

    /// Find mapping of vaddr
    pub fn find_mapping(&self, vaddr: usize) -> Option<Arc<VmMapping>> {
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        if let Some(mapping) = inner.mappings.iter().find(|map| map.contains(vaddr)) {
            return Some(mapping.clone());
        }
        if let Some(child) = inner.children.iter().find(|ch| ch.contains(vaddr)) {
            return child.find_mapping(vaddr);
        }
        None
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return 0;
        };
        inner.mappings.len() + inner.children.len()
    }

    #[cfg(test)]
    fn used_size(&self) -> usize {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return 0;
        };
        let map_size: usize = inner.mappings.iter().map(|map| map.size()).sum();
        let vmar_size: usize = inner.children.iter().map(|vmar| vmar.size).sum();
        map_size + vmar_size
    }
}

impl VmarInner {
    /// Clone the entire address space and VMOs from source VMAR. (For Linux fork)
    fn fork_from(
        &mut self,
        src: &Arc<VmAddressRegion>,
        page_table: &Arc<KernelMutex<dyn GenericPageTable>>,
    ) -> ZxResult {
        let src_guard = src.inner.lock();
        let Some(src_inner) = src_guard.as_ref() else {
            return Err(ZxError::BAD_STATE);
        };
        for child in src_inner.children.iter() {
            self.fork_from(child, page_table)?;
        }
        for map in src_inner.mappings.iter() {
            let mapping = map.clone_map(page_table.clone())?;
            mapping.map_cow()?;
            self.mappings.push(mapping);
        }
        Ok(())
    }
}

/// Information of a VmAddressRegion.
#[repr(C)]
#[derive(Debug)]
pub struct VmarInfo {
    /// Base address of the VMAR.
    pub base: usize,
    /// Length of the VMAR in bytes.
    pub len: usize,
    // pg_token: usize,
}

/// Virtual Memory Mapping
pub struct VmMapping {
    /// The permission limitation of the vmar
    permissions: MMUFlags,
    /// The VMO backing this mapping.
    pub vmo: Arc<VmObject>,
    pub(super) page_table: Arc<KernelMutex<dyn GenericPageTable>>,
    pub(super) inner: KernelMutex<VmMappingInner>,
    /// True while THIS mapping's eager-map commit callback (see `map`)
    /// holds `inner` up-stack. Set BEFORE the callback acquires `inner`
    /// and cleared (by a drop guard) AFTER it releases it, so the
    /// flag's lifetime is exactly the inner-lock hold. `range_change`
    /// uses it — under `inner` contention — to recognize the
    /// callback's own invalidations (superseded: the callback maps the
    /// page under the permissions it just computed) and skip them.
    ///
    /// #940: the flag must NOT span `commit_pages_with`'s VMO-guard
    /// release. The old placement (set before the call, cleared after)
    /// left two windows — before the VMO lock is taken and after it is
    /// released — where a foreign decommit/resize (which holds the VMO
    /// lock and therefore cannot run *during* the callback) observed
    /// the flag set, hit the skip, and freed a frame whose stale PTE
    /// stayed installed: the reads-as-zeros / cross-thread corruption
    /// family behind the #523/#943 mode-C crash.
    callback_active: core::sync::atomic::AtomicBool,
}

/// One path's observation for [`VmMapping::fault_page_bytes`]:
/// `(valid_length, buffer)` — the caller compares only the first
/// `valid_length` bytes.
pub type FaultBytes = (usize, [u8; 32]);

impl VmMapping {
    /// #967/#943 mode-C diagnostics: read the faulting page's bytes
    /// through BOTH paths — the page table (what the user actually
    /// executed) and the VMO page cache (what the mapping should
    /// serve) — so an unhandled-exception dump can distinguish:
    ///
    /// - **PTE != VMO**: the two observations differ — either the
    ///   mapping serves a wrong frame (the freed-frame-under-live-PTE
    ///   family, #940/#941/#971 residual) or, benignly, a concurrent
    ///   write through an alias landed between the two reads (the
    ///   mapping's lock does not exclude writes through other
    ///   mappings of the same VMO). Follow-up (frame identity via
    ///   `query`'s paddr across repeats) distinguishes them.
    /// - **PTE == VMO**: both agree; the fault is either genuine
    ///   userspace state (a corrupted data structure read as
    ///   null/empty) or VMO-level page-cache corruption.
    ///
    /// Both reads are bounded to the same byte range — `min(32, bytes
    /// left in the page, bytes left in the VMO)` — so a short-tail
    /// dump neither crosses into the next physical frame (which can
    /// legitimately differ per virtual page) nor runs past a physical
    /// VMO's asserted bounds. The PTE is captured BEFORE the VMO read
    /// (a materializing pager-backed read can unmap the very PTE this
    /// diagnostic exists to observe), and the page-table query uses
    /// the page-aligned address with the in-page offset applied to
    /// the returned physical frame.
    ///
    /// Returns `(pte, vmo)` where each is `Some((len, bytes))` — `len`
    /// is the number of valid bytes in the buffer (callers compare
    /// only the overlapping prefix).
    pub fn fault_page_bytes(&self, vaddr: usize) -> (Option<FaultBytes>, Option<FaultBytes>) {
        const N: usize = 32;
        let inner = self.inner.lock();
        let off = vaddr.saturating_sub(inner.addr);
        let vmo_off = inner.vmo_offset + off;
        // Bound the dump to a single page and to the VMO's bounds so
        // the two reads cover the SAME byte range:
        // - the PTE copy must not cross the page end into the next
        //   physical frame (the next virtual page can legitimately
        //   reference a different one — a cross-frame read would make
        //   two correct PTEs look like a wrong frame);
        // - the VMO read must not run past the VMO's end (a physical
        //   VMO's read asserts its bounds — a short tail would PANIC
        //   inside the diagnostic instead of reaching Process::exit).
        let page_left = PAGE_SIZE - (vaddr & (PAGE_SIZE - 1));
        let vmo_left = self.vmo.len().saturating_sub(vmo_off);
        let want = page_left.min(vmo_left).min(N);
        if want == 0 {
            return (None, None);
        }
        // PTE path FIRST: query the page table for the frame the
        // user's mapping actually references. A materializing VMO
        // read (pager-backed, `supplying`) can commit a zero frame
        // and unmap this mapping — reading the VMO first would hide
        // the stale mapping this diagnostic exists to show. The
        // query takes the PAGE-ALIGNED address (implementations
        // key on page bases); the in-page offset is added to the
        // returned physical frame.
        let mut pte_buf = [0u8; N];
        let pte = match self.page_table.lock().query(vaddr & !(PAGE_SIZE - 1)) {
            Ok((paddr, _, _)) => {
                let src =
                    hal_impl::mem::phys_to_virt(paddr + (vaddr & (PAGE_SIZE - 1))) as *const u8;
                // SAFETY: diagnostic read of `want` (≤ page_left)
                // bytes at the frame the PTE references. The frame is
                // live (query succeeded) and the read stays within it.
                unsafe { core::ptr::copy_nonoverlapping(src, pte_buf.as_mut_ptr(), want) };
                Some((want, pte_buf))
            }
            Err(_) => None,
        };
        // VMO (page-cache) path — after the PTE capture (see above).
        // `read` fills the whole requested slice or errors, so the
        // valid length is `want` on success.
        let mut vmo_buf = [0u8; N];
        let vmo = match self.vmo.read(vmo_off, &mut vmo_buf[..want]) {
            Ok(()) => Some((want, vmo_buf)),
            Err(_) => None,
        };
        (pte, vmo)
    }
}

/// Clears `flag` when dropped. Used by the eager-map callback so the
/// `callback_active` clear cannot be skipped by an early error return
/// (`?` inside the page loop) — a stale-true flag would permanently
/// misclassify every later foreign `range_change` as the callback's
/// own.
struct ClearCallbackFlagOnDrop<'a>(&'a core::sync::atomic::AtomicBool);

impl Drop for ClearCallbackFlagOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, core::sync::atomic::Ordering::Release);
    }
}

#[derive(Debug, Clone)]
pub struct VmMappingInner {
    /// The actual flags used in the mapping of each page.
    /// Empty for large lazy mappings (>256 MB) — use `default_flags` instead.
    flags: Vec<MMUFlags>,
    /// Default flags for pages when per-page tracking isn't available.
    default_flags: MMUFlags,
    /// Protection overrides for large lazy mappings (empty `flags` vec).
    /// Maps a page index to the flags that apply from that index up to
    /// (but not including) the next entry's index (or end of mapping).
    /// Empty when per-page `flags` are tracked or no overrides have been set.
    protection_overrides: BTreeMap<usize, MMUFlags>,
    addr: VirtAddr,
    size: usize,
    vmo_offset: usize,
    /// If true, accesses past the VMO's content_size fault instead of
    /// returning zeroes. Set by ZX_VM_FAULT_BEYOND_STREAM_SIZE.
    fault_beyond_stream_size: bool,
}

/// `zx_info_task_stats_t` — 4 fields, 32 bytes.
/// Matches the current Fuchsia ABI (topic 12, version 1).
#[repr(C)]
#[derive(Default)]
pub struct TaskStatsInfo {
    /// Total mapped memory in bytes.
    pub mapped_bytes: u64,
    /// Private (not shared) committed memory in bytes.
    pub private_bytes: u64,
    /// Shared committed memory in bytes.
    pub shared_bytes: u64,
    /// Scaled shared memory (1/share_factor for each shared byte).
    pub scaled_shared_bytes: u64,
}

/// `zx_info_maps_t` — 152 bytes per entry.
/// Represents one node in the address space tree (aspace, VMAR, or mapping).
#[repr(C)]
#[derive(Clone, Default)]
pub struct InfoMapsEntry {
    /// Name of the entry (null-terminated, 32 bytes).
    pub name: [u8; 32],
    /// Base virtual address.
    pub base: u64,
    /// Size in bytes.
    pub size: u64,
    /// Depth in the tree (0 = root aspace).
    pub depth: u64,
    /// Type: 0=none, 1=aspace, 2=vmar, 3=mapping.
    pub r#type: u32,
    /// Padding for alignment.
    pub padding: u32,
    /// Union: mapping details (only valid when type == 3).
    pub mapping: InfoMapsMapping,
}

/// Mapping-specific fields within `zx_info_maps_t`.
#[repr(C)]
#[derive(Clone, Default)]
pub struct InfoMapsMapping {
    /// MMU flags (ZX_VM_PERM_READ, etc.).
    pub mmu_flags: u32,
    pub padding1: u32,
    /// KoID of the mapped VMO.
    pub vmo_koid: u64,
    /// Offset into the VMO.
    pub vmo_offset: u64,
    /// Committed bytes in this mapping's range.
    pub committed_bytes: u64,
    /// Populated bytes.
    pub populated_bytes: u64,
    // Remaining attribution fields (zeroed for now).
    pub committed_private_bytes: u64,
    pub populated_private_bytes: u64,
    pub committed_scaled_bytes: u64,
    pub populated_scaled_bytes: u64,
    pub committed_fractional_scaled_bytes: u64,
    pub populated_fractional_scaled_bytes: u64,
}

impl core::fmt::Debug for VmMapping {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("VmMapping")
            .field("addr", &inner.addr)
            .field("size", &inner.size)
            .field("permissions", &self.permissions)
            // .field("flags", &inner.flags)
            .field("vmo_id", &self.vmo.id())
            .field("vmo_offset", &inner.vmo_offset)
            .finish()
    }
}

impl VmMapping {
    #[allow(clippy::too_many_arguments)]
    fn new(
        addr: VirtAddr,
        size: usize,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        permissions: MMUFlags,
        flags: MMUFlags,
        page_table: Arc<KernelMutex<dyn GenericPageTable>>,
        fault_beyond_stream_size: bool,
    ) -> Arc<Self> {
        // For large lazy mappings (e.g., Scudo's 11 GB arena), don't
        // allocate per-page flags upfront. Use an empty vec and fall
        // back to the mapping-level flags when per-page flags aren't set.
        let page_count = pages(size);
        let per_page_flags = if page_count > 65536 {
            // Large mapping: defer per-page tracking to avoid OOM.
            // 65536 pages = 256 MB threshold.
            Vec::new()
        } else {
            vec![flags; page_count]
        };
        let mapping = Arc::new(VmMapping {
            callback_active: core::sync::atomic::AtomicBool::new(false),
            inner: KernelMutex::new(VmMappingInner {
                flags: per_page_flags,
                default_flags: flags,
                protection_overrides: BTreeMap::new(),
                addr,
                size,
                vmo_offset,
                fault_beyond_stream_size,
            }),
            permissions,
            page_table,
            vmo: vmo.clone(),
        });
        vmo.append_mapping(Arc::downgrade(&mapping));
        mapping
    }

    /// Map range and commit.
    /// Commit pages to vmo, and map those to frames in page_table.
    /// Temporarily used for development. A standard procedure for
    /// vmo is: create_vmo, op_range(commit), map
    fn map(self: &Arc<Self>) -> ZxResult {
        let vmo_pages = self.vmo.len() / PAGE_SIZE;
        // Build a set of committed pages BEFORE acquiring the VMO lock
        // (committed_pages_in_range acquires the VMO's internal lock,
        // which would deadlock inside commit_pages_with).
        let (page_num, vmo_offset) = {
            let mut locked = lock::lockgraph::Locked::new(self.as_ref());
            let inner = locked.lock_and::<super::lock_order::VmMappingInnerLock>().0;
            (inner.size / PAGE_SIZE, inner.vmo_offset / PAGE_SIZE)
        };
        // On bare-metal, COW VMOs skip uncommitted pages during map —
        // they will be demand-faulted on first access. This matches
        // Fuchsia's MapRange(commit=false) which only installs PTEs
        // for existing pages and never allocates. Without this,
        // eagerly committing all pages creates private zero-fill
        // copies that inflate populated_bytes.
        //
        // In libos (hosted) mode, keep eager commit because the host
        // process cannot demand-fault into Zircon's page-fault path.
        //
        // Uses has_cow_parent() (inner COW tree parent) rather than
        // has_parent() (outer Zircon object parent) because after
        // create_child(SNAPSHOT) the original VMO is reparented under
        // a hidden node but has no outer parent.
        // Large lazy mappings (flags.is_empty() == pages>65536) also
        // skip uncommitted pages: Fuchsia's MapRange(commit=false)
        // only populates PTEs for already-committed pages. Without
        // this, a plain large paged VMO (no COW parent) eagerly allocates
        // a zero frame per page — 1 GiB = 262k frames → OOM.
        let is_large_lazy = page_num > 65536;
        let skip_uncommitted =
            cfg!(target_os = "none") && (self.vmo.has_cow_parent() || is_large_lazy);
        let mut is_committed =
            alloc::vec![true; page_num.min(vmo_pages.saturating_sub(vmo_offset))];
        if skip_uncommitted {
            for (i, c) in is_committed.iter_mut().enumerate() {
                *c = self
                    .vmo
                    .committed_pages_in_range(vmo_offset + i, vmo_offset + i + 1)
                    > 0;
            }
        }
        let is_cow = self.vmo.has_cow_parent();
        let map_result = self.vmo.commit_pages_with(&mut |commit| {
            // 5E-2: the callback runs under the VMO lock (held by
            // commit_pages_with — 5E-3 converts that side). The
            // mapping and page-table acquisitions here go through the
            // graph from a fresh context: Mapping → PageTable is a
            // declared edge. The VMO → Mapping order (callback under
            // the VMO lock) is the declared eager-map edge — it will
            // be graph-checked end-to-end when commit_pages_with
            // threads its context (5E-3).
            //
            // #940: mark "the callback holds inner" BEFORE acquiring
            // it; the drop guard clears it after the (automatic)
            // releases, including on early error returns. Bracketing
            // the inner hold — not the whole commit_pages_with call —
            // is what lets range_change's own-vs-foreign
            // discrimination be exact: every frame-freeing
            // range_change caller (decommit/resize) needs the VMO
            // lock, so it can only observe the flag set while the
            // callback genuinely holds inner (its own, superseded
            // invalidation) — never in a post-guard-release window.
            self.callback_active
                .store(true, core::sync::atomic::Ordering::Release);
            let _flag_guard = ClearCallbackFlagOnDrop(&self.callback_active);
            let mut locked = lock::lockgraph::Locked::new(self.as_ref());
            let inner = locked.lock_and::<super::lock_order::VmMappingInnerLock>().0;
            let mut page_table = self.page_table.lock();
            for i in 0..page_num {
                if vmo_offset + i >= vmo_pages {
                    break;
                }
                // Only map pages that are already committed. Uncommitted
                // pages will be demand-faulted on first access. This
                // matches Fuchsia's MapRange(commit=false) which only
                // populates PTEs for existing pages.
                if i < is_committed.len() && !is_committed[i] {
                    continue;
                }
                let flags = inner.page_flags(i);
                let commit_flags = if is_cow {
                    flags - MMUFlags::WRITE
                } else {
                    flags
                };
                let paddr = commit(vmo_offset + i, commit_flags)?;
                page_table
                    .map(
                        Page::new_aligned(inner.addr + i * PAGE_SIZE, PageSize::default_page()),
                        paddr,
                        commit_flags,
                    )
                    .map_err(|_| ZxError::NO_MEMORY)?;
            }
            Ok(())
        });
        map_result
    }

    fn unmap(&self) {
        // 5E-2: graph-checked acquisition. VmMapping implements LockFor
        // for its levels (5E-1); the page table is taken downstream of
        // the mapping lock (Mapping → PageTable — the declared edge).
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut inner = locked.lock_and::<super::lock_order::VmMappingInnerLock>().0;
        // Retire the mapping BEFORE the range becomes reusable: a
        // caller may hold an Arc from find_mapping(), delaying Drop
        // past the VMAR's destruction — and past a new mapping
        // allocating the same range. Zeroing addr/size makes the
        // eventual Drop's unmap a true no-op instead of clearing the
        // NEW mapping's page table entries (#523 review).
        let addr = inner.addr;
        let size = inner.size;
        inner.addr = 0;
        inner.size = 0;
        if size == 0 {
            return;
        }
        self.page_table
            .lock()
            .unmap_cont(addr, size)
            .expect("failed to unmap")
    }

    /// Invalidate all page table entries for this mapping.
    /// Called when a REFERENCE child VMO is destroyed, to ensure
    /// mapped pages become inaccessible.
    pub fn unmap_all_pages(&self) {
        // 5E-2: same order as unmap — Mapping → PageTable.
        let mut locked = lock::lockgraph::Locked::new(self);
        let inner = locked.lock_and::<super::lock_order::VmMappingInnerLock>().0;
        // #967: the batched range unmap — one cross-CPU TLB shootdown
        // for the whole mapping instead of one per page.
        let size = inner.size;
        let addr = inner.addr;
        let mut pg_table = self.page_table.lock();
        let _ = pg_table.unmap_cont(addr, size);
    }

    fn fill_in_task_status(&self, task_stats: &mut TaskStatsInfo) {
        let (start_idx, end_idx, map_size) = {
            let inner = self.inner.lock();
            let start_idx = inner.vmo_offset / PAGE_SIZE;
            (start_idx, start_idx + inner.size / PAGE_SIZE, inner.size)
        };
        task_stats.mapped_bytes += map_size as u64;
        // Use per-VMO attribution which respects COW share_count.
        // This gives us total_bytes (raw committed), private_bytes
        // (COW-private), and scaled_bytes (fractional attribution).
        // Matches Fuchsia's VmCounter::OnVmMapping in diagnostics.cc.
        let counts = self.vmo.get_attribution(start_idx, end_idx);
        let share_count = self.vmo.share_count();
        if share_count <= 1 {
            // VMO mapped in one aspace: COW-private pages are process-private,
            // COW-shared pages are process-shared.
            task_stats.private_bytes += counts.private_bytes;
            task_stats.shared_bytes += counts.total_bytes - counts.private_bytes;
            // Scaled: subtract private (already counted as private_bytes),
            // then divide by aspace share_count.
            let shared_scaled = counts.scaled_bytes.saturating_sub(counts.private_bytes);
            task_stats.scaled_shared_bytes += shared_scaled;
        } else {
            // VMO mapped in multiple aspaces: all pages are process-shared.
            task_stats.shared_bytes += counts.total_bytes;
            task_stats.scaled_shared_bytes += counts.scaled_bytes / share_count as u64;
        }
    }

    /// Cut and unmap regions in `[begin, end)`.
    ///
    /// If it will be split, return another one.
    fn cut(&self, begin: VirtAddr, end: VirtAddr) -> Option<Arc<Self>> {
        if !self.overlap(begin, end) {
            return None;
        }
        // Avoid holding VmarInnerLock across PageTableLock (can block and
        // park holder, then panic on aarch64 when IRQs disabled). Collect
        // unmap ranges first, drop lock, then unmap.
        let (res, unmaps): (Option<Arc<Self>>, alloc::vec::Vec<(usize, usize)>) = {
            let mut inner = self.inner.lock();
            if inner.addr >= begin && inner.end_addr() <= end {
                // subset: [xxxxxxxxxx]
                let r = (inner.addr, inner.size);
                inner.size = 0;
                inner.flags.clear();
                inner.protection_overrides.clear();
                (None, alloc::vec![r])
            } else if inner.addr >= begin && inner.addr < end {
                // prefix: [xxxx------]
                let cut_len = end - inner.addr;
                let r = (inner.addr, cut_len);
                inner.addr = end;
                inner.size -= cut_len;
                inner.vmo_offset += cut_len;
                if !inner.flags.is_empty() {
                    inner.flags.drain(0..pages(cut_len));
                }
                // Shift protection_overrides: drop prefix, re-key remainder.
                let cut_pages = pages(cut_len);
                // #1093 (CodeRabbit): an override covering the cut
                // region may extend into the remainder — capture the
                // effective flags at the new first page and pin them,
                // or the remainder silently reverts to default_flags.
                let effective_at_new_start = inner.page_flags(cut_pages);
                let new_overrides: BTreeMap<usize, MMUFlags> = inner
                    .protection_overrides
                    .iter()
                    .filter_map(|(&k, &v)| {
                        if k < cut_pages {
                            None
                        } else {
                            Some((k - cut_pages, v))
                        }
                    })
                    .collect();
                inner.protection_overrides = new_overrides;
                if effective_at_new_start != inner.default_flags {
                    inner
                        .protection_overrides
                        .entry(0)
                        .or_insert(effective_at_new_start);
                }
                (None, alloc::vec![r])
            } else if inner.end_addr() <= end && inner.end_addr() > begin {
                // postfix: [------xxxx]
                let cut_len = inner.end_addr() - begin;
                let new_len = begin - inner.addr;
                let r = (begin, cut_len);
                inner.size = new_len;
                inner.flags.truncate(new_len);
                // Drop protection_overrides that were in the removed postfix.
                let keep_pages = pages(new_len);
                inner.protection_overrides.retain(|&k, _| k < keep_pages);
                (None, alloc::vec![r])
            } else {
                // superset: [---xxxx---]
                let cut_len = end - begin;
                let new_len1 = begin - inner.addr;
                let new_len2 = inner.end_addr() - end;
                let r = (begin, cut_len);
                // For large lazy mappings with deferred per-page flags (empty vec),
                // drain returns empty and the new mapping also gets empty flags.
                let new_flags_range = if inner.flags.is_empty() {
                    0..0 // empty range for empty flags vec
                } else {
                    (pages(inner.size) - pages(new_len2))..pages(inner.size)
                };
                // #1093 (CodeRabbit): rebase the tail's protection
                // overrides — the old code handed the tail an EMPTY
                // map, silently reverting it to default_flags (RW)
                // after a protect. Keys at/after the cut re-base to
                // tail-relative indices; an override covering the cut
                // extends into the tail, so also pin the effective
                // flags at the tail's first page.
                let cut_end_page = pages(end - inner.addr);
                let effective_at_tail_start = inner.page_flags(cut_end_page);
                let mut tail_overrides: BTreeMap<usize, MMUFlags> = inner
                    .protection_overrides
                    .iter()
                    .filter_map(|(&k, &v)| {
                        if k >= cut_end_page {
                            Some((k - cut_end_page, v))
                        } else {
                            None
                        }
                    })
                    .collect();
                if effective_at_tail_start != inner.default_flags {
                    tail_overrides.entry(0).or_insert(effective_at_tail_start);
                }
                let new_mapping = Arc::new(VmMapping {
                    permissions: self.permissions,
                    callback_active: core::sync::atomic::AtomicBool::new(false),
                    vmo: self.vmo.clone(),
                    page_table: self.page_table.clone(),
                    inner: KernelMutex::new(VmMappingInner {
                        flags: inner.flags.drain(new_flags_range).collect(),
                        default_flags: inner.default_flags,
                        protection_overrides: tail_overrides,
                        addr: end,
                        size: new_len2,
                        vmo_offset: inner.vmo_offset + (end - inner.addr),
                        fault_beyond_stream_size: inner.fault_beyond_stream_size,
                    }),
                });
                inner.size = new_len1;
                inner.flags.truncate(new_len1);
                (Some(new_mapping), alloc::vec![r])
            }
        };
        for (a, l) in unmaps {
            self.page_table
                .lock()
                .unmap_cont(a, l)
                .expect("failed to unmap");
        }
        res
    }

    fn overlap(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        let inner = self.inner.lock();
        !(inner.addr >= end || inner.end_addr() <= begin)
    }

    fn contains(&self, vaddr: VirtAddr) -> bool {
        let inner = self.inner.lock();
        inner.addr <= vaddr && vaddr < inner.end_addr()
    }

    fn is_valid_mapping_flags(&self, flags: MMUFlags) -> bool {
        self.permissions.contains(flags & MMUFlags::RXW)
    }

    /// Check that per-page flags in [start, end) include `required`.
    fn check_access(&self, start: usize, end: usize, required: MMUFlags) -> bool {
        let inner = self.inner.lock();
        let base = inner.addr;
        let start_idx = (start - base) / PAGE_SIZE;
        let end_idx = (end - base).div_ceil(PAGE_SIZE);
        // Fast path for large lazy mappings with no per-page tracking.
        if inner.flags.is_empty() {
            if inner.protection_overrides.is_empty() {
                // No overrides — every page has `default_flags`.
                return inner.default_flags.contains(required);
            }
            // Check overrides: for each page in [start_idx, end_idx),
            // determine the effective flags from the override map.
            return inner.check_access_with_overrides(start_idx, end_idx, required);
        }
        for i in start_idx..end_idx {
            let flags = inner.page_flags(i);
            if !flags.contains(required) {
                return false;
            }
        }
        true
    }

    fn protect(&self, flags: MMUFlags, start_index: usize, end_index: usize) {
        // Avoid holding VmMappingInner across PageTableLock (can block and
        // park holder, then panic with IrqLock held). Collect page-table
        // ops under the mapping lock, release, then apply.
        #[allow(dead_code)]
        enum PtOp {
            Unmap(usize),
            Update(usize, MMUFlags),
        }
        let ops: alloc::vec::Vec<PtOp> = {
            let mut inner = self.inner.lock();
            let mut ops = alloc::vec::Vec::new();
            // #1092/#1093: bookkeeping first. Large lazy mappings
            // (empty per-page `flags`, >256 MB) track protections as
            // interval boundaries in `protection_overrides` — the old
            // code called set_page_flags (a silent no-op here) and
            // then materialized `vec![default_flags; n]`, wiping the
            // just-recorded state and baking in the stale RW
            // defaults, so zx_vmar_protect was a bookkeeping no-op.
            // Whole-range protect rewrites default_flags; partial
            // protect records the range and a boundary sentinel
            // restoring the effective flags at end_index (CodeRabbit
            // review: without the sentinel, page_flags beyond the
            // range inherits the new flags).
            {
                let total_pages = inner.size / PAGE_SIZE;
                if inner.flags.is_empty() {
                    if start_index == 0 && end_index >= total_pages {
                        let mut new_default = inner.default_flags;
                        new_default.remove(MMUFlags::RXW);
                        new_default.insert(flags & MMUFlags::RXW);
                        inner.default_flags = new_default;
                        inner.protection_overrides.clear();
                    } else {
                        let mut base = inner.page_flags(start_index);
                        base.remove(MMUFlags::RXW);
                        base.insert(flags & MMUFlags::RXW);
                        // Capture the effective flags at `end_index`
                        // BEFORE dropping interior boundaries — one of
                        // them may currently supply them.
                        let prev_end = inner.page_flags(end_index);
                        // Drop boundaries strictly inside the replaced
                        // interval: they describe sub-ranges this protect
                        // overwrites, and if left in place they shadow
                        // the new flags in `page_flags` (CodeRabbit
                        // review: a stale RW boundary would let a later
                        // write fault re-grant WRITE even though the
                        // PTEs were set RO). A pre-existing boundary at
                        // exactly `end_index` holds the same value as
                        // `prev_end`, so re-inserting unconditionally is
                        // equivalent to the old `or_insert`.
                        let stale: alloc::vec::Vec<usize> = inner
                            .protection_overrides
                            .range((start_index + 1)..end_index)
                            .map(|(&k, _)| k)
                            .collect();
                        for k in stale {
                            inner.protection_overrides.remove(&k);
                        }
                        inner.protection_overrides.insert(start_index, base);
                        if end_index < total_pages {
                            inner.protection_overrides.insert(end_index, prev_end);
                        }
                    }
                }
            }
            for i in start_index..end_index {
                let mut new_flags = inner.page_flags(i);
                new_flags.remove(MMUFlags::RXW);
                new_flags.insert(flags & MMUFlags::RXW);
                // Large lazy mappings already recorded this via the
                // interval update above; per-page writes only apply
                // when the per-page vector exists (and would otherwise
                // insert one override entry PER PAGE — 256 K entries
                // for a 1 GB protect).
                if !inner.flags.is_empty() {
                    inner.set_page_flags(i, new_flags);
                }
                let vaddr = inner.addr + i * PAGE_SIZE;
                if !new_flags.intersects(MMUFlags::RXW) {
                    #[cfg(target_os = "none")]
                    ops.push(PtOp::Unmap(vaddr));
                } else {
                    let pte_flags = if new_flags.contains(MMUFlags::WRITE)
                        && self.vmo.has_parent()
                        && self.vmo.is_cow_child()
                    {
                        let page_idx = inner.vmo_offset / PAGE_SIZE + i;
                        if self.vmo.page_is_shared(page_idx) {
                            new_flags & !MMUFlags::WRITE
                        } else {
                            new_flags
                        }
                    } else if new_flags.contains(MMUFlags::WRITE)
                        && (self.vmo.is_pager_backed() || self.vmo.is_slice_vmo())
                    {
                        new_flags & !MMUFlags::WRITE
                    } else {
                        new_flags
                    };
                    ops.push(PtOp::Update(vaddr, pte_flags));
                }
            }
            ops
        };
        let mut pg_table = self.page_table.lock();
        for op in ops {
            match op {
                PtOp::Unmap(_vaddr) => {
                    #[cfg(target_os = "none")]
                    pg_table.unmap(_vaddr).ignore().unwrap();
                }
                PtOp::Update(vaddr, pte_flags) => {
                    pg_table
                        .update(vaddr, None, Some(pte_flags))
                        .ignore()
                        .unwrap();
                }
            }
        }
    }

    fn size(&self) -> usize {
        self.inner.lock().size
    }

    fn addr(&self) -> VirtAddr {
        self.inner.lock().addr
    }

    fn end_addr(&self) -> VirtAddr {
        self.inner.lock().end_addr()
    }

    /// Get the KoID of the VMO backing this mapping.
    pub fn vmo_koid(&self) -> KoID {
        self.vmo.id()
    }

    /// Get the offset into the VMO where this mapping starts.
    pub fn vmo_offset(&self) -> usize {
        self.inner.lock().vmo_offset
    }

    /// Check if the given address range is fully within this mapping.
    pub fn covers_range(&self, addr: usize, end: usize) -> bool {
        let inner = self.inner.lock();
        addr >= inner.addr && end <= inner.end_addr()
    }

    /// Get the mapping's permission flags (from the VMAR map call).
    pub fn permissions(&self) -> MMUFlags {
        self.permissions
    }

    /// Get MMUFlags of this VmMapping.
    pub fn get_flags(&self, vaddr: usize) -> ZxResult<MMUFlags> {
        if self.contains(vaddr) {
            let page_id = (vaddr - self.addr()) / PAGE_SIZE;
            Ok(self.inner.lock().page_flags(page_id))
        } else {
            Err(ZxError::NO_MEMORY)
        }
    }

    /// query vaddr's PhysAddr, PhysAddr, PageSize.
    pub fn query_vaddr(&self, vaddr: usize) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
        self.page_table.lock().query(vaddr)
    }

    /// Apply a range change (Unmap or RemoveWrite) to this mapping's PTEs.
    ///
    /// Uses `try_lock` instead of `lock` to avoid deadlocking with
    /// the page fault handler, which holds VmMapping.inner and then
    /// acquires the VMO lock. Since `range_change` is called while the
    /// VMO lock is held (lock order: VMO → VmMapping), a blocking
    /// lock would create an ABBA deadlock.
    ///
    /// **Known limitation:** If `try_lock` fails, the PTE invalidation
    /// is silently skipped, leaving stale PTEs. This can cause reads
    /// or writes to succeed when they should fault (Unmap case) or
    /// writes to bypass dirty tracking (RemoveWrite case). Fixing
    /// this requires either changing the lock ordering or implementing
    /// a deferred retry mechanism. See #711.
    #[track_caller]
    pub(super) fn range_change(
        self: &Arc<Self>,
        offset: usize,
        len: usize,
        op: RangeChangeOp,
    ) -> bool {
        // #967: the real caller, for the foreign-skip tripwire below.
        let rc_caller = core::panic::Location::caller();
        // The mapping inner lock cannot always be acquired blocking:
        // RemoveWrite is called from commit_page_internal DURING
        // VmMapping::map's commit callback, which itself holds the
        // mapping inner lock — a blocking acquisition self-deadlocks
        // (the aarch64 rust-tests freeze: cpu 0 spun in a retry loop
        // waiting for its own caller). Skipping is correct in that
        // case: the callback maps the page under the very permissions
        // it just computed.
        //
        // Unmap is different — it comes from the resize/decommit
        // paths, which hold the VMO lock but NEVER the mapping lock.
        // Every mapping.inner holder that could contend either never
        // takes the VMO lock (fault paths drop it first; unmap/cut
        // never take it) or is an eager-map callback serialized
        // behind us on the VMO lock we already hold. Skipping Unmap
        // leaves stale PTEs after a truncate: racing writes then
        // corrupt memory through mappings of freed pages — the
        // StreamTestCase.ReadWriteShrinkRace glibc abort (ud2 in
        // pthread_create threads), the FaultBeyondStreamSizeResize-
        // DownRace failure, and the PthreadTls CI crash class. Block
        // until acquired.
        // Drain previously-deferred invalidations before taking a new
        // one: keeps the queue bounded and lands deferred work at the
        // earliest task-context point.
        drain_deferred_range_changes();
        // Try `inner` first: the lock being FREE is itself the
        // own-vs-foreign discriminator for the eager-map callback
        // (#940). The callback holds `inner` up-stack for its whole
        // duration (acquired before the first PTE install, released
        // after the last), with `callback_active` bracketing exactly
        // that hold — so contention + flag set can only be the
        // callback's own invalidation, while a FREE lock (flag stale
        // or absent) is always a foreign caller taking the normal
        // path.
        let inner = match self.inner.try_lock() {
            Some(guard) => guard,
            None => {
                if self
                    .callback_active
                    .load(core::sync::atomic::Ordering::Acquire)
                {
                    // #967 tripwire: this skip is designed for the
                    // eager-map callback's OWN invalidation (caller in
                    // paged.rs). A FOREIGN unmap (resize/decommit —
                    // any other caller) landing here would be LOST —
                    // the PTE stays installed and later accesses slip
                    // through. That has not been observed (the
                    // callback's callers hold the paged tree lock,
                    // which serializes the fault-path callbacks), but
                    // if a foreign path ever reaches here it is a bug:
                    // name it.
                    if !rc_caller.file().contains("paged.rs") {
                        log::error!(
                            "[skip-rc-FOREIGN] mapping={:#x} offset={} len={} op={} SKIPPED \
                             while callback active: caller {}:{}:{} — UNMAP LOST",
                            self as *const _ as usize,
                            offset,
                            len,
                            match op {
                                RangeChangeOp::Unmap => "Unmap",
                                RangeChangeOp::RemoveWrite => "RemoveWrite",
                            },
                            rc_caller.file(),
                            rc_caller.line(),
                            rc_caller.column()
                        );
                    }
                    // Our own eager-map commit callback holds `inner`
                    // up-stack (range_change ← commit_page_internal ←
                    // the callback) — waiting would self-deadlock.
                    // Skipping is CORRECT here: the callback maps the
                    // page under the permissions it just computed, so
                    // the invalidation it would perform is superseded.
                    // This MUST skip for BOTH operations: the
                    // callback's own post-insert Unmap (paged.rs
                    // commit_page_internal) targets the very PTE the
                    // callback is about to install — deferring it
                    // (CodeRabbit #924 suggestion) unmaps the fresh
                    // mapping on drain and hangs the Rust zircon-tests
                    // memory_mapping suite (verified).
                    //
                    // #940 (why this is now exact): every
                    // frame-freeing range_change caller — decommit,
                    // resize — runs under the VMO lock, which the
                    // callback's commit_pages_with also holds for its
                    // entire duration. A foreign caller can therefore
                    // only reach this point while the callback is NOT
                    // executing, in which case `inner` is free and the
                    // match arm above already took the normal path.
                    // Contention here + the flag set is precisely the
                    // callback's own invalidation.
                    //
                    // Returns false (not deferred): the decommit/resize
                    // paths may free the removed frame — this path
                    // cannot overlap them (both run under the VMO
                    // lock).
                    return false;
                }
                // Foreign contention (a fault path or unmap/cut on
                // another CPU — short critical sections that never
                // take the VMO lock). Skipping outright would lose
                // the invalidation: stale PTEs after a truncate let
                // racing writes corrupt memory through freed pages
                // (the ReadWriteShrinkRace glibc abort). Bounded
                // spin, then DEFER — the deferred queue drains
                // before any task dispatch (the executor loop's
                // drain hook), so userspace never observes a stale
                // mapping after the deferring operation returns.
                let mut spins = 0u32;
                loop {
                    if let Some(guard) = self.inner.try_lock() {
                        break guard;
                    }
                    spins += 1;
                    if spins >= DEFERRED_RANGE_CHANGE_SPINS {
                        // #967 tripwire: a deferred invalidation
                        // leaves its PTE installed until the drain
                        // applies it — rare, and applied before the
                        // next task dispatch, but worth a line when it
                        // happens.
                        log::error!(
                            "[defer-rc] mapping={:#x} offset={} len={} op={} deferred \
                             after {} spins (caller {}:{}:{})",
                            self as *const _ as usize,
                            offset,
                            len,
                            match op {
                                RangeChangeOp::Unmap => "Unmap",
                                RangeChangeOp::RemoveWrite => "RemoveWrite",
                            },
                            spins,
                            rc_caller.file(),
                            rc_caller.line(),
                            rc_caller.column()
                        );
                        defer_range_change(self, offset, len, op);
                        // Deferred: the caller must NOT free any
                        // physical frame whose stale PTE this
                        // unmap would have invalidated — the PTE
                        // stays installed until the drain applies
                        // this entry (#523 sandbox-race root cause:
                        // freed frames re-allocated zeroed under
                        // stale PTEs → userspace reads-as-zeros).
                        return true;
                    }
                    core::hint::spin_loop();
                }
            }
        };
        {
            // offset and len are in page units; convert vmo_offset (bytes) to pages.
            // Translate by the mapping's cumulative slice offset: slice
            // mappings register on the OWNER VMO (append_mapping walks
            // up the slice chain) but store `vmo_offset` relative to
            // the slice. Intersecting owner-coordinate ranges against
            // slice-relative offsets missed slice mappings entirely —
            // decommit/resize/writeback then freed frames under their
            // live PTEs (reads-as-garbage corruption; e.g. the ZBI
            // parser's decommit killing flyweights-backed dictionary
            // data in component_manager). vaddr math below uses
            // `start - vmo_offset_pages`, which lands back in
            // mapping-local coordinates.
            let slice_off_pages = self.vmo.cumulative_slice_offset() / PAGE_SIZE;
            let vmo_offset_pages = slice_off_pages + inner.vmo_offset / PAGE_SIZE;
            let start = offset.max(vmo_offset_pages);
            let end = (vmo_offset_pages + inner.size / PAGE_SIZE).min(offset + len);
            if !(start..end).is_empty() {
                // Never block on the page-table mutex from this path: it
                // runs during VMO commit, which on aarch64/riscv may be
                // inside the ThreadSwitchFuture poll's IrqLock (an
                // interrupt-disabled critical section). A contended
                // KernelMutex there is the #862 nested-spin panic
                // (irq_lock site task/thread.rs:1966). Deferring is
                // safe: the queue drains before task dispatch and the
                // `true` return makes the caller hold any removed
                // frames until then.
                let mut pg_table = match self.page_table.try_lock() {
                    Some(guard) => guard,
                    None => {
                        defer_range_change(self, offset, len, op);
                        return true;
                    }
                };
                if matches!(op, RangeChangeOp::Unmap) {
                    // One batched range unmap: clears every PTE with only
                    // local flushes and issues ONE cross-CPU shootdown for
                    // the range. Per-page `unmap` here sent an IPI round
                    // per page, so decommitting 8-32 MB took 0.5-1.0 s
                    // (#523 D2). Unmapped pages in the range are skipped.
                    let first = start - vmo_offset_pages;
                    let count = end - start;
                    pg_table
                        .unmap_cont(inner.addr + first * PAGE_SIZE, count * PAGE_SIZE)
                        .ignore()
                        .unwrap();
                }
                for i in (start - vmo_offset_pages)..(end - vmo_offset_pages) {
                    match op {
                        RangeChangeOp::RemoveWrite => {
                            // Only update the PTE if the page is actually
                            // mapped. On lazy mappings, PTEs for unfaulted
                            // pages are all-zeros (unused). Calling update()
                            // on an unused PTE sets the flags but leaves the
                            // address as 0, creating a spurious mapping to
                            // physical address 0.
                            let vaddr_i = inner.addr + i * PAGE_SIZE;
                            if pg_table.query(vaddr_i).is_ok() {
                                let mut new_flag = inner.page_flags(i);
                                new_flag.remove(MMUFlags::WRITE);
                                pg_table
                                    .update(vaddr_i, None, Some(new_flag))
                                    .ignore()
                                    .unwrap();
                            }
                        }
                        // Unmap was applied for the whole range above.
                        RangeChangeOp::Unmap => {}
                    };
                }
            }
        }
        // Applied (or nothing to apply): any frame the caller removes
        // for this range is no longer referenced by PTEs — safe to
        // free.
        false
    }

    /// Handle page fault happened on this VmMapping.
    pub(crate) fn handle_page_fault(&self, vaddr: VirtAddr, access_flags: MMUFlags) -> ZxResult {
        let vaddr = round_down_pages(vaddr);
        let (vmo_offset, mut flags, fault_beyond) = {
            let inner = self.inner.lock();
            let offset = vaddr - inner.addr;
            let page_idx = offset / PAGE_SIZE;
            let pf = inner.page_flags(page_idx);
            // For lazy mappings where no protect() has been called,
            // page_flags returns USER (initial state). In that case,
            // use the mapping's permissions. But if the page was
            // explicitly protected (eager mapping with per-page flags,
            // or lazy mapping with protection_overrides), use the
            // actual flags — don't fall back to self.permissions.
            let is_lazy_initial = pf == MMUFlags::USER
                && page_idx >= inner.flags.len()
                && inner.protection_overrides.is_empty()
                && inner.default_flags.intersects(MMUFlags::RXW);
            let effective = if is_lazy_initial {
                self.permissions | MMUFlags::USER
            } else {
                pf
            };
            (
                offset + inner.vmo_offset,
                effective,
                inner.fault_beyond_stream_size,
            )
        };
        if !flags.contains(access_flags) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // When a page fault occurs and only read access was requested,
        // grant only read permission even if the mapping is writable.
        // COW (copy-on-write) clears the write flag so that a subsequent
        // write triggers a new page fault; granting write here would
        // bypass that mechanism.
        if !access_flags.contains(MMUFlags::WRITE) {
            flags.remove(MMUFlags::WRITE);
        }
        // For TRAP_DIRTY VMOs (or slices of TRAP_DIRTY parents),
        // strip WRITE for clean pages so that writes trigger a new
        // page fault → dirty request to pager.
        // Also strip WRITE for PAGE_ZERO_DIRTY pages (zero markers
        // from resize) — these need a DIRTY request to allocate a
        // committed frame, even though is_page_dirty returns true.
        if self.vmo.is_trap_dirty() {
            let page_idx = vmo_offset / PAGE_SIZE;
            if !self.vmo.is_page_dirty(page_idx)
                || (self.vmo.has_zero_marker(page_idx)
                    && self.vmo.committed_pages_in_range(page_idx, page_idx + 1) == 0)
            {
                flags.remove(MMUFlags::WRITE);
            }
        } else if self.vmo.is_slice_vmo() {
            if let Some(parent) = self.vmo.find_root_pager_vmo() {
                if parent.is_trap_dirty() {
                    let parent_page = (vmo_offset + self.vmo.get_slice_offset()) / PAGE_SIZE;
                    if !parent.is_page_dirty(parent_page) {
                        flags.remove(MMUFlags::WRITE);
                    }
                }
            }
        }
        // Note: dirty/modified tracking for WRITE faults is done
        // AFTER the successful map (see below), not here. We must
        // not set modified before the write actually succeeds.
        // If ZX_VM_FAULT_BEYOND_STREAM_SIZE is set, fault on accesses
        // past the page containing the VMO's content_size instead of
        // returning zeroes.  Match Fuchsia's saturating_stream_size:
        // page-align the content_size upward, capped at VMO size.
        if fault_beyond {
            let cs = self.vmo.content_size();
            let vmo_size = self.vmo.len();
            let stream_size = ((cs + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)).min(vmo_size);
            if vmo_offset >= stream_size {
                return Err(ZxError::OUT_OF_RANGE);
            }
        }
        // For detached pager VMOs: pages that were decommitted on
        // detach (clean pages with zero markers) should fault with
        // BAD_STATE — the pager is gone and can't re-supply them.
        // Dirty pages (still committed) are still readable.
        let page_idx = vmo_offset / PAGE_SIZE;
        if self.vmo.was_pager_backed()
            && !self.vmo.has_pager()
            && self.vmo.committed_pages_in_range(page_idx, page_idx + 1) == 0
            && !self.vmo.has_zero_marker(page_idx)
        {
            return Err(ZxError::BAD_STATE);
        }
        // For pager-backed VMOs (or clones in a pager tree), check if
        // the page is committed or has a zero marker before attempting
        // commit_page. Zero markers mean the page is already logically
        // present (all zeros) and commit_page can handle them directly.
        // Only send a pager request for truly unsupplied pages.
        if self.vmo.is_pager_backed()
            && self.vmo.committed_pages_in_range(page_idx, page_idx + 1) == 0
            && !self.vmo.has_zero_marker(page_idx)
        {
            return self.vmo.request_pages(page_idx * PAGE_SIZE, PAGE_SIZE);
        }
        // Clone of a pager VMO: the clone itself is not pager-backed,
        // but its root ancestor has a pager. Route the request there
        // with proper offset translation through the clone hierarchy.
        if !self.vmo.is_pager_backed()
            && self.vmo.is_in_pager_tree()
            && self.vmo.committed_pages_in_range(page_idx, page_idx + 1) == 0
            && !self.vmo.has_zero_marker(page_idx)
        {
            if let Some((root, clone_offset)) = self.vmo.find_root_pager_vmo_with_offset() {
                let root_offset = vmo_offset + clone_offset;
                let root_page = root_offset / PAGE_SIZE;
                if root_page < root.len() / PAGE_SIZE
                    && root.committed_pages_in_range(root_page, root_page + 1) == 0
                    && !root.has_zero_marker(root_page)
                {
                    return root.request_pages(root_page * PAGE_SIZE, PAGE_SIZE);
                }
            } else {
                // The clone is in a pager tree but the root pager VMO's
                // pager has been detached (pager_port cleared). Unsupplied
                // pages in detached clones should fail with BAD_STATE —
                // the pager is gone and cannot supply them.
                return Err(ZxError::BAD_STATE);
            }
        }
        let paddr = self.vmo.commit_page(page_idx, access_flags)?;
        // For TRAP_DIRTY VMOs: if a WRITE fault on a page that needs
        // dirty approval, send a DIRTY request and return SHOULD_WAIT.
        // Check AFTER commit so the page has a frame (prevents infinite
        // page fault loops from the trap handler). The PTE is mapped
        // READ-only (WRITE stripped above for clean/zero-dirty pages),
        // so the user write retries with a protection fault, which
        // handler_user_trap handles by waiting for dirty approval.
        //
        // needs_dirty: true for clean pages (!is_page_dirty) and for
        // pages that are ZERO_DIRTY or AWAITING_CLEAN. These states
        // mean the pager hasn't approved a write yet, even though
        // the page may have a committed frame from commit_page.
        if access_flags.contains(MMUFlags::WRITE) && self.vmo.is_trap_dirty() {
            // needs_dirty: true unless the page is in the PAGE_DIRTY
            // state (pager has approved a write). ZERO_DIRTY and
            // AWAITING_CLEAN both need fresh approval.
            let needs_dirty =
                !self.vmo.is_page_dirty(page_idx) || self.vmo.is_page_zero_dirty(page_idx);
            if needs_dirty {
                return self.vmo.request_dirty(vmo_offset, PAGE_SIZE);
            }
        }
        // Slice of TRAP_DIRTY parent: request dirty on the parent.
        if access_flags.contains(MMUFlags::WRITE) && self.vmo.is_slice_vmo() {
            if let Some(parent) = self.vmo.find_root_pager_vmo() {
                let parent_offset = vmo_offset + self.vmo.get_slice_offset();
                let parent_page = parent_offset / PAGE_SIZE;
                if parent.is_trap_dirty()
                    && parent.is_pager_backed()
                    && !parent.is_page_dirty(parent_page)
                {
                    return parent.request_dirty(parent_offset, PAGE_SIZE);
                }
            }
        }
        {
            let mut pg_table = self.page_table.lock();
            let mut res = pg_table.map(
                Page::new_aligned(vaddr, PageSize::default_page()),
                paddr,
                flags,
            );
            if let Err(PagingError::AlreadyMapped) = res {
                res = pg_table.update(vaddr, Some(paddr), Some(flags)).map(|_| ());
            }
            res.map_err(|_| ZxError::ACCESS_DENIED)?;
            // pg_table lock (L4) is released here before acquiring VMO
            // inner lock (L1) below. This prevents an ABBA deadlock:
            //   handle_page_fault:       L4 → L1
            //   invalidate_mappings:     L1 → L4 (via range_change)
            // See #711.
        }
        // #967: re-check FAULT_BEYOND_STREAM_SIZE AFTER the install.
        // The entry check races a concurrent set_stream_size shrink:
        // this path's commit serializes on the paged tree lock while
        // the shrink's content_size store and its range_change unmap
        // run under the VMO node lock — they do not serialize. When
        // the shrink's unmap passes BETWEEN our entry check and this
        // install, the install lands on a page the shrink already
        // invalidated — a live PTE beyond the new stream size, and
        // later reads serve instead of faulting. That is exactly the
        // StreamTestCase.FaultBeyondStreamSizeResizeDownRace CI flake
        // (its fault thread read through the stale PTE and exited
        // without crashing, ~25% of master's own core-tests runs).
        // Undo the install and fault.
        if fault_beyond {
            let cs = self.vmo.content_size();
            let vmo_size = self.vmo.len();
            let stream_size = ((cs + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)).min(vmo_size);
            if vmo_offset >= stream_size {
                log::error!(
                    "[fbss-recheck] vaddr={:#x} vmo_offset={} cs={} — stream shrank \
                     past the install; unmapping and faulting OUT_OF_RANGE",
                    vaddr,
                    vmo_offset,
                    cs
                );
                // Guard the rollback under `inner` (which retirement
                // also takes before clearing the mapping's range): if
                // this mapping was retired between our install and the
                // recheck and a DIFFERENT mapping now occupies vaddr,
                // an unguarded unmap would remove the replacement's
                // PTE. Lock order: mapping inner → page table (the
                // documented direction; the install's page-table lock
                // was already released above).
                let inner = self.inner.lock();
                if inner.size != 0 && vaddr >= inner.addr && vaddr < inner.addr + inner.size {
                    self.page_table.lock().unmap(vaddr).ignore().unwrap();
                }
                return Err(ZxError::OUT_OF_RANGE);
            }
        }
        // After successful WRITE mapping on a pager-backed VMO (or a
        // slice of one), update dirty tracking and modified flag.
        // The page_table lock is NOT held here — only VMO metadata
        // locks are acquired.
        if access_flags.contains(MMUFlags::WRITE) {
            if self.vmo.is_pager_backed() {
                if self.vmo.is_trap_dirty() {
                    self.vmo.set_modified();
                } else {
                    self.vmo.auto_mark_dirty(vmo_offset / PAGE_SIZE);
                }
            } else if self.vmo.is_slice_vmo() {
                // Slice: propagate dirty/modified to the parent pager VMO.
                if let Some(parent) = self.vmo.find_root_pager_vmo() {
                    let parent_page = (vmo_offset + self.vmo.get_slice_offset()) / PAGE_SIZE;
                    if parent.is_trap_dirty() {
                        parent.set_modified();
                    } else {
                        parent.auto_mark_dirty(parent_page);
                    }
                }
            }
        }
        Ok(())
    }

    /// Clone VMO and map it to a new page table. (For Linux fork)
    ///
    /// Creates a COW child VMO and a mapping for it.  The per-page
    /// `flags` vector retains WRITE so that `handle_page_fault` knows
    /// the mapping is writable and performs COW.  However the initial
    /// page-table entries are mapped WITHOUT WRITE (see `map_cow`),
    /// so that the first write triggers a fault and the COW copy.
    fn clone_map(&self, page_table: Arc<KernelMutex<dyn GenericPageTable>>) -> ZxResult<Arc<Self>> {
        let new_vmo = self.vmo.create_child(false, 0, self.vmo.len())?;
        let mapping = Arc::new(VmMapping {
            inner: KernelMutex::new(self.inner.lock().clone()),
            permissions: self.permissions,
            callback_active: core::sync::atomic::AtomicBool::new(false),
            page_table,
            vmo: new_vmo.clone(),
        });
        new_vmo.append_mapping(Arc::downgrade(&mapping));
        Ok(mapping)
    }

    /// Map pages with WRITE removed from page-table entries (for COW).
    ///
    /// The per-page `flags` vector still contains WRITE so that
    /// `handle_page_fault` knows write access is permitted and will
    /// do a COW copy.  Only the hardware PTE entries lack WRITE,
    /// ensuring the first write triggers a page fault.
    fn map_cow(self: &Arc<Self>) -> ZxResult {
        self.vmo.commit_pages_with(&mut |commit| {
            let inner = self.inner.lock();
            let mut page_table = self.page_table.lock();
            let page_num = inner.size / PAGE_SIZE;
            let vmo_offset = inner.vmo_offset / PAGE_SIZE;
            for i in 0..page_num {
                // Remove WRITE from the PTE flags so writes trigger COW faults.
                let mut pte_flags = inner.page_flags(i);
                pte_flags.remove(MMUFlags::WRITE);
                let paddr = commit(vmo_offset + i, pte_flags)?;
                page_table
                    .map(
                        Page::new_aligned(inner.addr + i * PAGE_SIZE, PageSize::default_page()),
                        paddr,
                        pte_flags,
                    )
                    .expect("failed to map");
            }
            Ok(())
        })
    }
}

impl VmMappingInner {
    fn end_addr(&self) -> VirtAddr {
        self.addr + self.size
    }

    /// Get the flags for a page at the given index.
    /// For large lazy mappings where per-page flags aren't allocated,
    /// checks protection overrides first, then falls back to `default_flags`.
    fn page_flags(&self, index: usize) -> MMUFlags {
        if index < self.flags.len() {
            self.flags[index]
        } else if !self.protection_overrides.is_empty() {
            // Find the override that covers this index: the entry with the
            // largest key <= index.
            if let Some((_start, &flags)) = self.protection_overrides.range(..=index).next_back() {
                flags
            } else {
                self.default_flags
            }
        } else {
            self.default_flags
        }
    }

    /// Set the flags for a page at the given index.
    /// For large lazy mappings, this is a no-op — protection changes are
    /// tracked via `protection_overrides` in `VmMapping::protect`.
    fn set_page_flags(&mut self, index: usize, flags: MMUFlags) {
        if index < self.flags.len() {
            self.flags[index] = flags;
        } else {
            // #1092: large lazy mapping (per-page `flags` empty,
            // >256 MB) — record the change as a protection override.
            // Silently dropping it made zx_vmar_protect a no-op for
            // the bookkeeping: the write probes then faulted,
            // handle_page_fault read the stale RW flags, granted the
            // write, and Vmar.ProtectLargeUncomittedTest failed
            // (every probe ZX_OK instead of ACCESS_DENIED).
            self.protection_overrides.insert(index, flags);
        }
    }

    /// Check access for large lazy mappings using protection overrides.
    /// Returns true if every page in [start_idx, end_idx) has `required` flags.
    fn check_access_with_overrides(
        &self,
        start_idx: usize,
        end_idx: usize,
        required: MMUFlags,
    ) -> bool {
        // Walk through override ranges that overlap [start_idx, end_idx).
        // The effective flags for a page at index `i` are determined by the
        // override entry with the largest key <= i (or default_flags if none).
        let mut cursor = start_idx;

        // Find the effective flags at start_idx: look for the largest key <= start_idx.
        let initial_flags = self
            .protection_overrides
            .range(..=start_idx)
            .next_back()
            .map(|(_, &f)| f)
            .unwrap_or(self.default_flags);

        if !initial_flags.contains(required) {
            return false;
        }

        // Walk through overrides that start within (start_idx, end_idx).
        for (&override_start, &override_flags) in
            self.protection_overrides.range((start_idx + 1)..end_idx)
        {
            let _ = cursor; // previous segment was OK
            if !override_flags.contains(required) {
                return false;
            }
            cursor = override_start;
        }

        true
    }
}

impl Drop for VmMapping {
    fn drop(&mut self) {
        self.unmap();
        // Clean up expired weak refs from the VMO's mappings list.
        self.vmo.cleanup_stale_mappings();
    }
}

/// The base of kernel address space
/// In x86 fuchsia this is 0xffff_ff80_0000_0000 instead
/// Reject a virtual address that is not canonical for either half of the
/// address space — on aarch64 that is a pointer carrying a top-byte
/// (TBI) tag.
///
/// VMAR *address arguments* (protect / unmap / decommit / op_range) are
/// not user pointers whose tags the hardware may ignore: Fuchsia returns
/// INVALID_ARGS for a tagged address, and its `VmarTaggedAddress` test
/// pins that at this layer too (it calls the VMAR methods directly).
/// Both halves are accepted here so that in-kernel tests, whose VMARs
/// live in the kernel half, stay valid; the syscall layer additionally
/// restricts the argument to the user half.
fn check_untagged_addr(addr: usize) -> ZxResult {
    #[cfg(target_arch = "aarch64")]
    {
        // 48-bit VA: bits 63:48 must be all zero (user) or all ones
        // (kernel). A tag byte lands in bits 63:56, making the top
        // half-word neither.
        let top = (addr as u64) >> 48;
        if top != 0 && top != 0xffff {
            return Err(ZxError::INVALID_ARGS);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = addr;
    }
    Ok(())
}

/// The base address of the kernel address space.
pub const KERNEL_ASPACE_BASE: u64 = 0xffff_ff02_0000_0000;
/// The size of kernel address space
pub const KERNEL_ASPACE_SIZE: u64 = 0x0000_0080_0000_0000;
// On aarch64 macOS (libos mode), mmap MAP_FIXED fails below 0x400000000
// due to macOS ARM64 virtual address space restrictions. Use a higher base.
cfg_if::cfg_if! {
    if #[cfg(all(target_arch = "aarch64", target_os = "macos"))] {
        /// The base of user address space (raised on aarch64 macOS
        /// because mmap MAP_FIXED fails below ~0x200000000).
        pub const USER_ASPACE_BASE: u64 = 0x4_0000_0000; // 16 GB
    } else {
        /// The base of user address space.
        /// Non-zero to match Fuchsia's convention — Scudo asserts base != 0.
        /// Linux non-PIE binaries are handled by the ELF loader subtracting
        /// this offset from the child VMAR allocation to place segments at
        /// their intended absolute virtual addresses.
        pub const USER_ASPACE_BASE: u64 = 0x20_0000; // 2 MB (matches Fuchsia x86_64)
    }
}
/// The size of user address space
pub const USER_ASPACE_SIZE: u64 = (1u64 << 47) - PAGE_SIZE as u64 - USER_ASPACE_BASE;
/// The default number of user stack pages
pub const USER_STACK_PAGES: usize = 128;

// ── Libos COW fault handling ────────────────────────────────────

// Host-only COW fault handling infrastructure.
// On bare-metal, page faults go through the hardware trap handler.
#[cfg(not(target_os = "none"))]
mod cow_host {
    use super::*;

    /// Global list of root VMARs for COW fault lookup.
    static COW_VMARS: lock::KernelMutex<Vec<alloc::sync::Weak<VmAddressRegion>>> =
        lock::KernelMutex::new(Vec::new());

    /// Register a root VMAR for COW fault handling.
    pub fn register_cow_vmar(vmar: &Arc<VmAddressRegion>) {
        let mut list = COW_VMARS.lock();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(vmar));
    }

    /// Handle a COW write fault. Called from the host signal handler.
    pub fn cow_fault_callback(vaddr: usize) -> bool {
        let list = COW_VMARS.lock();
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        let candidates: Vec<_> = list
            .iter()
            .filter_map(|w| w.upgrade())
            .filter(|vmar| vmar.contains(vaddr))
            .collect();
        drop(list);
        for vmar in candidates {
            if vmar.handle_page_fault(vaddr, flags).is_ok() {
                return true;
            }
        }
        false
    }
}

#[cfg(not(target_os = "none"))]
pub use cow_host::{cow_fault_callback, register_cow_vmar};

#[cfg(test)]
#[serial_test::parallel]
mod tests {
    use super::*;

    #[test]
    fn create_child() {
        let root_vmar = VmAddressRegion::new_root();
        let child = root_vmar
            .allocate_at(0, 2 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .expect("failed to create child VMAR");

        // test invalid argument
        assert_eq!(
            root_vmar
                .allocate_at(
                    2 * PAGE_SIZE + 1,
                    PAGE_SIZE,
                    VmarFlags::CAN_MAP_RXW,
                    PAGE_SIZE
                )
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            root_vmar
                .allocate_at(2 * PAGE_SIZE, 1, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        // Overlapping SPECIFIC allocation returns ALREADY_EXISTS
        // (matching Fuchsia semantics).
        assert_eq!(
            root_vmar
                .allocate_at(0, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::ALREADY_EXISTS)
        );
        assert_eq!(
            child
                .allocate_at(PAGE_SIZE, 2 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
    }

    /// The exception dump resolves each userspace PC through
    /// `describe_mapping_at`; a wrong answer there names the wrong
    /// module (or none), which is exactly what made crash dumps
    /// unsymbolizable (#1015).
    #[test]
    fn describe_mapping_at_names_the_containing_vmo() {
        let vmar = VmAddressRegion::new_root();
        // Two pages, mapping the second: the reported `vmo_offset`
        // must be the mapping's, so the module file offset
        // (`vmo_offset + pc - base`) is right.
        let vmo = VmObject::new_paged(2);
        vmo.set_name("module.elf");
        let mapped = vmar
            .map_at(0, vmo.clone(), PAGE_SIZE, PAGE_SIZE, MMUFlags::READ)
            .expect("map_at");
        let (base, size, offset, koid, name) = vmar
            .describe_mapping_at(mapped + 0x10)
            .expect("address inside the mapping must resolve");
        assert_eq!(base, mapped);
        assert_eq!(size, PAGE_SIZE);
        assert_eq!(offset, PAGE_SIZE);
        assert_eq!(koid, vmo.id());
        assert_eq!(name, "module.elf");
        assert!(
            vmar.describe_mapping_at(mapped + 0x10 * PAGE_SIZE)
                .is_none(),
            "an address outside every mapping must not resolve"
        );
    }

    /// A Fuchsia process maps its modules into child VMARs, so a lookup
    /// that only walks the root's direct mappings reports valid PCs as
    /// `<unmapped>` (#1015 crash dumps).
    #[test]
    fn describe_mapping_at_descends_into_child_vmars() {
        let vmar = VmAddressRegion::new_root();
        let child = vmar
            .allocate(
                Some(0x10 * PAGE_SIZE),
                4 * PAGE_SIZE,
                VmarFlags::CAN_MAP_RXW,
                PAGE_SIZE,
            )
            .expect("allocate child vmar");
        let vmo = VmObject::new_paged(1);
        vmo.set_name("libc.so");
        let mapped = child
            .map_at(PAGE_SIZE, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
            .expect("map_at in child");
        let (base, size, offset, koid, name) = vmar
            .describe_mapping_at(mapped + 0x10)
            .expect("a PC inside a child VMAR must resolve");
        assert_eq!(base, mapped);
        assert_eq!(size, PAGE_SIZE);
        assert_eq!(offset, 0);
        assert_eq!(koid, vmo.id());
        assert_eq!(name, "libc.so");
        // Tearing the child VMAR down drops the last VmMapping
        // reference, which parks it for lock-free release (#1014).
        // Release it so this test leaves no process-wide parked state
        // behind — `last_mapping_reference_is_parked_for_lock_free_release`
        // asserts on the global list's size.
        drop(vmar);
        release_orphaned_mappings();
    }

    /// Regression (#1014): a mapping reference upgraded from a VMO's
    /// weak mapping list must be *parked*, not dropped, when it is the
    /// last reference.
    ///
    /// Dropping it runs `VmMapping::drop` -> its `Arc<VmObject>` ->
    /// `VMObjectPaged::drop`, which takes the clone-tree lock. The
    /// invalidate loops in `zero`/`decommit`/`commit_page_internal`
    /// upgrade these weaks while holding that same lock, so the drop
    /// re-enters it: a permanent self-deadlock (observed as
    /// `VmoTransferDataTestCase.RacyDropParent` wedging the executor
    /// with `num=0xcb` for minutes).
    #[test]
    #[serial_test::serial]
    fn last_mapping_reference_is_parked_for_lock_free_release() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(1);
        vmar.map_at(0, vmo.clone(), PAGE_SIZE, PAGE_SIZE, MMUFlags::READ)
            .expect("map_at");
        // Take the VMAR's strong reference out, leaving the reference
        // the helper upgrades as the last one (the racing-teardown
        // shape).
        let sole: Arc<VmMapping> = {
            let mut guard = vmar.inner.lock();
            let inner = guard.as_mut().expect("vmar alive");
            assert_eq!(inner.mappings.len(), 1);
            inner.mappings.remove(0)
        };
        let weaks = [Arc::downgrade(&sole)];
        let before = ORPHANED_MAPPINGS.lock().len();
        let mut visited = 0;
        for_each_live_mapping(&weaks, |_| visited += 1);
        assert_eq!(visited, 1, "the live mapping must be visited");
        assert_eq!(
            ORPHANED_MAPPINGS.lock().len(),
            before + 1,
            "the upgraded reference must be parked instead of dropped"
        );
        // Released in a lock-free context (the executor drain hook).
        drop(sole);
        release_orphaned_mappings();
        // Drain clears the whole list, so the postcondition is empty;
        // `before` can be non-zero when an earlier operation parked a
        // baseline entry (map_at does on macOS), which made the test
        // platform/order dependent.
        assert_eq!(
            ORPHANED_MAPPINGS.lock().len(),
            0,
            "parked mappings must be released"
        );
    }

    /// Magic value for aliased mapping tests.
    #[cfg(not(target_os = "macos"))]
    const MAGIC: usize = 0xdead_beaf;

    #[test]
    fn map() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(4);
        let flags = MMUFlags::READ | MMUFlags::WRITE;

        // Fuchsia allows mapping beyond VMO size (pages fault on access).
        // At the kernel object level, map_range silently downgrades to lazy
        // mapping. The explicit MAP_RANGE check is in the syscall layer.
        let a1 = vmar
            .map_at(0, vmo.clone(), 4 * PAGE_SIZE, PAGE_SIZE, flags)
            .unwrap();
        vmar.unmap(a1, PAGE_SIZE).unwrap();
        let a2 = vmar
            .map_at(0, vmo.clone(), 0, 5 * PAGE_SIZE, flags)
            .unwrap();
        vmar.unmap(a2, 5 * PAGE_SIZE).unwrap();
        assert_eq!(
            vmar.map_at(0, vmo.clone(), PAGE_SIZE, 1, flags),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            vmar.map_at(0, vmo.clone(), 1, PAGE_SIZE, flags),
            Err(ZxError::INVALID_ARGS)
        );

        vmar.map_at(0, vmo.clone(), 0, 4 * PAGE_SIZE, flags)
            .unwrap();
        vmar.map_at(18 * PAGE_SIZE, vmo.clone(), 2 * PAGE_SIZE, PAGE_SIZE, flags)
            .unwrap();

        // Aliased mapping test: write through one virtual address,
        // read through another mapping of the same VMO page.
        // On macOS aarch64 (16K host pages) the mock memory backend
        // uses anonymous mappings that don't support aliasing, so
        // this is only tested on Linux hosts.
        #[cfg(not(target_os = "macos"))]
        // SAFETY: test probe through this test's own mapping (the
        // aliasing it exercises is unsupported on macOS hosts).
        unsafe {
            ((vmar.addr() + 2 * PAGE_SIZE) as *mut usize).write(MAGIC);
            assert_eq!(
                ((vmar.addr() + 18 * PAGE_SIZE) as *const usize).read(),
                MAGIC
            );
        }
    }

    /// ```text
    /// +--------+--------+--------+--------+
    /// |           root              ....  |
    /// +--------+--------+--------+--------+
    /// |      child1     | child2 |
    /// +--------+--------+--------+
    /// | g-son1 | g-son2 |
    /// +--------+--------+
    /// ```
    struct Sample {
        root: Arc<VmAddressRegion>,
        child1: Arc<VmAddressRegion>,
        child2: Arc<VmAddressRegion>,
        grandson1: Arc<VmAddressRegion>,
        grandson2: Arc<VmAddressRegion>,
    }

    impl Sample {
        fn new() -> Self {
            let root = VmAddressRegion::new_root();
            let child1 = root
                .allocate_at(0, 2 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            let child2 = root
                .allocate_at(2 * PAGE_SIZE, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            let grandson1 = child1
                .allocate_at(0, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            let grandson2 = child1
                .allocate_at(PAGE_SIZE, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            Sample {
                root,
                child1,
                child2,
                grandson1,
                grandson2,
            }
        }
    }

    #[test]
    fn unmap_vmar() {
        let s = Sample::new();
        let base = s.root.addr();
        s.child1.unmap(base, PAGE_SIZE).unwrap();
        assert!(s.grandson1.is_dead());
        assert!(s.grandson2.is_alive());

        // partial overlap sub-region should fail.
        let s = Sample::new();
        let base = s.root.addr();
        assert_eq!(
            s.root.unmap(base + PAGE_SIZE, 2 * PAGE_SIZE),
            Err(ZxError::INVALID_ARGS)
        );

        // unmap nothing should success.
        let s = Sample::new();
        let base = s.root.addr();
        s.child1.unmap(base + 8 * PAGE_SIZE, PAGE_SIZE).unwrap();
    }

    #[test]
    fn destroy() {
        let s = Sample::new();
        s.child1.destroy().unwrap();
        assert!(s.child1.is_dead());
        assert!(s.grandson1.is_dead());
        assert!(s.grandson2.is_dead());
        assert!(s.child2.is_alive());
        // address space should be released
        assert!(s
            .root
            .allocate_at(0, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .is_ok());
    }

    #[test]
    fn unmap_mapping() {
        //   +--------+--------+--------+--------+--------+
        // 1 [--------------------------|xxxxxxxx|--------]
        // 2 [xxxxxxxx|-----------------]
        // 3          [--------|xxxxxxxx]
        // 4          [xxxxxxxx]
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(5);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, vmo, 0, 5 * PAGE_SIZE, flags).unwrap();
        assert_eq!(vmar.count(), 1);
        assert_eq!(vmar.used_size(), 5 * PAGE_SIZE);

        // 0. unmap none.
        vmar.unmap(base + 5 * PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(vmar.count(), 1);
        assert_eq!(vmar.used_size(), 5 * PAGE_SIZE);

        // 1. unmap middle.
        vmar.unmap(base + 3 * PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(vmar.count(), 2);
        assert_eq!(vmar.used_size(), 4 * PAGE_SIZE);

        // 2. unmap prefix.
        vmar.unmap(base, PAGE_SIZE).unwrap();
        assert_eq!(vmar.count(), 2);
        assert_eq!(vmar.used_size(), 3 * PAGE_SIZE);

        // 3. unmap postfix.
        vmar.unmap(base + 2 * PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(vmar.count(), 2);
        assert_eq!(vmar.used_size(), 2 * PAGE_SIZE);

        // 4. unmap all.
        vmar.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(vmar.count(), 1);
        assert_eq!(vmar.used_size(), PAGE_SIZE);
    }

    #[test]
    fn copy_on_write_update_mapping() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(1);
        vmo.test_write(0, 1);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        let child_vmo = vmo.create_child(false, 0, PAGE_SIZE).unwrap();
        // The clone was created after the map, so the two vmo share pages.
        assert_eq!(
            vmo.commit_page(0, MMUFlags::READ),
            child_vmo.commit_page(0, MMUFlags::READ)
        );
        assert_eq!(vmo.test_read(0), 1);
        assert_eq!(child_vmo.test_read(0), 1);
        unsafe {
            assert_eq!((vmar.addr() as *const u8).read(), 1);
        }
        vmo.test_write(0, 2);
        // Here, since the page was copied on write, the actual page used in the vmo should be changed.
        assert_ne!(
            vmo.commit_page(0, MMUFlags::READ),
            child_vmo.commit_page(0, MMUFlags::READ)
        );
        assert_eq!(vmo.test_read(0), 2);
        assert_eq!(child_vmo.test_read(0), 1);
        // The mapping should update to reflect this change.
        // Since we do not have page fault handler in the libOS,
        // so manually simulate the page fault before read to it
        vmar.handle_page_fault(vmar.addr(), MMUFlags::READ).unwrap();
        unsafe {
            assert_eq!((vmar.addr() as *const u8).read(), 2);
        }
    }

    #[test]
    fn protect_invalid_args() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let flags = MMUFlags::READ;

        // Non-page-aligned addr should return INVALID_ARGS.
        assert_eq!(
            vmar.protect(base + 1, PAGE_SIZE, flags),
            Err(ZxError::INVALID_ARGS)
        );

        // Non-page-aligned len should return INVALID_ARGS.
        assert_eq!(
            vmar.protect(base, PAGE_SIZE + 1, flags),
            Err(ZxError::INVALID_ARGS)
        );

        // Both non-aligned should return INVALID_ARGS.
        assert_eq!(
            vmar.protect(base + 1, PAGE_SIZE + 1, flags),
            Err(ZxError::INVALID_ARGS)
        );
    }

    #[test]
    fn protect_not_found() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let flags = MMUFlags::READ;

        // No mappings at all — should return NOT_FOUND.
        assert_eq!(
            vmar.protect(base, PAGE_SIZE, flags),
            Err(ZxError::NOT_FOUND)
        );
    }

    #[test]
    fn protect_valid_mapping() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(1);
        let map_flags = MMUFlags::READ | MMUFlags::WRITE;

        // Create a mapping.
        vmar.map_at(0, vmo, 0, PAGE_SIZE, map_flags).unwrap();

        let base = vmar.addr();

        // Protect with a subset of the original permissions should succeed.
        assert!(vmar.protect(base, PAGE_SIZE, MMUFlags::READ).is_ok());
    }

    #[test]
    fn protect_large_lazy_replaces_interior_overrides() {
        // CodeRabbit review on #1089: protecting an interval must drop
        // stale interior `protection_overrides` boundaries — otherwise
        // `page_flags` reports the old flags for pages whose PTEs this
        // protect just rewrote, and a later WRITE fault re-grants WRITE.
        // Construct the mapping directly (not via `map_at`) so the test
        // does not eagerly commit 256 MB in hosted mode; `protect` only
        // touches bookkeeping and (no-op) page-table ops here.
        let vmar = VmAddressRegion::new_root();
        let rw = MMUFlags::READ | MMUFlags::WRITE;
        let page_count = 65537usize; // > 65536 → large lazy mapping
        let vmo = VmObject::new_paged(page_count);
        let mapping = VmMapping::new(
            vmar.addr(),
            page_count * PAGE_SIZE,
            vmo,
            0,
            rw,
            rw,
            vmar.page_table.clone(),
            false,
        );
        {
            let inner = mapping.inner.lock();
            assert!(
                inner.flags.is_empty(),
                "expected a large lazy mapping without per-page flags"
            );
            let base = inner.addr;
            let size = inner.size;
            drop(inner);
            // Install host-side PTEs for the pages the protects below
            // touch — `protect` applies PtOp::Update to them, and the
            // hosted mock page table can only mprotect mapped pages.
            let mut pt = vmar.page_table.lock();
            for i in 0..4usize {
                pt.map(
                    Page::new_aligned(base + i * PAGE_SIZE, PageSize::default_page()),
                    PhysAddr::new(i * PAGE_SIZE),
                    rw,
                )
                .unwrap();
            }
            assert_eq!(size, page_count * PAGE_SIZE);
        }

        // Interior protect [1,2) as RW — records boundaries at 1 and 2.
        mapping.protect(rw, 1, 2);
        // Superset protect [0,3) as READ — must fully govern pages 0..3.
        mapping.protect(MMUFlags::READ, 0, 3);

        let inner = mapping.inner.lock();
        for i in 0..3 {
            assert_eq!(
                inner.page_flags(i),
                MMUFlags::READ,
                "stale interior boundary survived the superset protect"
            );
        }
        // Beyond the protected range the original RW flags survive.
        assert_eq!(inner.page_flags(3), rw);
        assert_eq!(inner.page_flags(page_count - 1), rw);
    }

    #[test]
    fn read_write_memory() {
        let root_vmar = VmAddressRegion::new_root();
        let child_vmar = root_vmar
            .allocate(None, 4 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .expect("failed to create child VMAR");

        let vmo = VmObject::new_paged(1);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        let addr = child_vmar.map(None, vmo, 0, PAGE_SIZE, flags).unwrap();

        // Write to the mapped region via write_memory
        let test_data = b"Hello, cross-process memory!";
        let written = root_vmar.write_memory(addr, test_data).unwrap();
        assert_eq!(written, test_data.len());

        // Read it back via read_memory
        let mut buf = [0u8; 64];
        let read = root_vmar
            .read_memory(addr, &mut buf[..test_data.len()])
            .unwrap();
        assert_eq!(read, test_data.len());
        assert_eq!(&buf[..test_data.len()], test_data);

        // Read from unmapped address should fail
        let bad_addr = addr + 0x10000;
        let mut bad_buf = [0u8; 4];
        assert!(root_vmar.read_memory(bad_addr, &mut bad_buf).is_err());
    }

    #[test]
    fn op_range_validation() {
        let vmar = VmAddressRegion::new_root();

        // Zero size should fail with INVALID_ARGS
        assert_eq!(
            vmar.op_range(VmarOpType::Commit, vmar.addr(), 0),
            Err(ZxError::INVALID_ARGS)
        );

        // Unaligned address should fail with INVALID_ARGS
        assert_eq!(
            vmar.op_range(VmarOpType::Commit, vmar.addr() + 1, PAGE_SIZE),
            Err(ZxError::INVALID_ARGS)
        );

        // Op on unmapped range should fail with BAD_STATE
        assert_eq!(
            vmar.op_range(VmarOpType::Commit, vmar.addr(), PAGE_SIZE),
            Err(ZxError::BAD_STATE)
        );
    }

    #[test]
    fn op_range_commit_decommit() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(4);
        let flags = MMUFlags::READ | MMUFlags::WRITE;

        // Map VMO at offset 0 (same pattern as the existing `map` test)
        vmar.map_at(0, vmo, 0, PAGE_SIZE * 4, flags)
            .expect("failed to map");
        let mapped_addr = vmar.addr();

        // Commit should succeed
        assert!(vmar
            .op_range(VmarOpType::Commit, mapped_addr, PAGE_SIZE * 2)
            .is_ok());

        // Decommit should succeed
        assert!(vmar
            .op_range(VmarOpType::Decommit, mapped_addr, PAGE_SIZE * 2)
            .is_ok());

        // MapRange should succeed
        assert!(vmar
            .op_range(VmarOpType::MapRange, mapped_addr, PAGE_SIZE)
            .is_ok());
    }
}

/// Bounded spin before deferring a contended range_change. Covers
/// foreign fault/unmap critical sections (microseconds); the residual
/// contended case is our own commit callback, which never releases
/// until we return — deferring is the only correct move there.
const DEFERRED_RANGE_CHANGE_SPINS: u32 = 10_000;

/// A deferred range-change invalidation: the mapping (weak, so a
/// dropped mapping does not keep the queue alive), the byte range,
/// and the operation to apply.
/// A deferred range-change invalidation: the mapping (weak, so a
/// dropped mapping does not keep the queue alive), the byte range,
/// and the operation to apply. (Held inside
/// `DeferredInvalidations::range_changes`.)
/// One deferred invalidation.
///
/// #941: the entry holds a STRONG `Arc<VmMapping>`, not a `Weak`. A
/// failed upgrade used to discard the entry and let the drain release
/// the held frames — while the mapping's `Drop` body had not yet
/// cleared its PTEs (last `Arc` gone ≠ `Drop` finished), so a
/// reallocated (zeroed) frame could still be read through the stale
/// PTE: the #523/#943 mode-C component_manager FatalPageFault. With a
/// strong reference the mapping — and with it the page table the
/// invalidation must edit — cannot die while the entry is pending:
/// the upgrade cannot fail, the invalidation always applies, and the
/// queue-empty release rule ("every stale PTE over the held frames is
/// gone") holds by construction. The mapping's `Drop` merely runs one
/// drain cycle later, when the applied entry releases it — bounded,
/// so no PMM starvation (the reverted #924 attempt gated the GLOBAL
/// release on any dying mapping and starved; this changes neither the
/// release rule nor adds parking).
struct DeferredRangeChangeEntry {
    mapping: alloc::sync::Arc<VmMapping>,
    offset: usize,
    len: usize,
    op: RangeChangeOp,
}

type DeferredRangeChange = DeferredRangeChangeEntry;

/// Deferred range-change invalidations plus the physical frames held
/// until they apply — one structure under one lock so the drain's
/// emptiness check and frame capture are atomic (CodeRabbit #924:
/// separate queues let a frame be released while its unmap was still
/// queued or in flight in another drain's local buffer).
struct DeferredInvalidations {
    /// The invalidations: the mapping (a STRONG reference, #941 — a
    /// pending entry keeps the mapping and its page table alive until
    /// the invalidation applies; see `DeferredRangeChange`), the byte
    /// range, and the operation.
    range_changes: alloc::vec::Vec<DeferredRangeChange>,
    /// Physical frames whose release is held until every deferred
    /// unmap has applied (#523 sandbox-race fix): a frame removed by
    /// decommit/zero/resize while its mapping's unmap deferred still
    /// has a stale PTE pointing at it — freeing it to the PMM lets
    /// the next allocation reuse (and zero) it under that PTE, which
    /// userspace observes as memory reads-as-zeros (the
    /// component_manager sandbox_construction corruption family).
    ///
    /// Ordering invariant: producers enqueue the deferred unmap
    /// BEFORE holding the frame (range_change's deferral pushes the
    /// unmap, then the caller holds the frame). A drain that sees an
    /// empty range_changes therefore knows every held frame's unmap
    /// has applied — a frame being held right now always has its
    /// unmap queued (keeping the queue non-empty) or already applied.
    held_frames: alloc::vec::Vec<hal_impl::mem::PhysFrame>,
}

static DEFERRED_INVALIDATIONS: lock::IrqLock<DeferredInvalidations> =
    lock::IrqLock::new(DeferredInvalidations {
        range_changes: alloc::vec::Vec::new(),
        held_frames: alloc::vec::Vec::new(),
    });

/// Re-entrancy/liveness flag for the deferred-invalidation drain and
/// the root-teardown retire (see both). While set, no other drain
/// takes entries, and the release-batch emptiness check below cannot
/// be fooled by an in-flight drain's locally-held entries.
static DRAINING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Set while a root-VMAR teardown is waiting to retire. New drains
/// skip themselves when set (their entries stay queued — the retire
/// or a later drain applies them), so the retire's wait for DRAINING
/// is bounded by ONE in-flight drain instead of starving behind
/// continuous drain traffic (#947 review: observed as a livelock —
/// parallel test threads draining via every range_change kept
/// DRAINING hot enough that the retire's swap never won).
static RETIRE_PENDING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Applied deferred entries' strong mapping references, parked for
/// release OUTSIDE the drain (#947 review, CodeRabbit major): dropping
/// the last reference runs `VmMapping::Drop` → `unmap` +
/// `cleanup_stale_mappings`, which takes the mapping's VMO inner lock
/// — a lock the drain's caller (`range_change` from the unmap/decommit
/// paths) may already hold. The kernel's VMO lock is non-reentrant:
/// dropping the reference inline self-deadlocks and leaves DRAINING
/// set forever, wedging every later drain and the held-frame release.
///
/// The parked entries' invalidations have already applied, so a parked
/// mapping holds no PTEs over held frames — releasing it only runs
/// its Drop. Releases happen from two VMO-lock-free contexts: the
/// executor drain hook (every loop iteration, no VM locks held) and
/// root-VMAR teardown (before the aspace ID is recycled — a parked
/// orphan keeping a mapping alive past that recycle would leave its
/// host mappings installed for the ID's next owner, #947 review).
static ORPHANED_MAPPINGS: lock::IrqLock<alloc::vec::Vec<alloc::sync::Arc<VmMapping>>> =
    lock::IrqLock::new(alloc::vec::Vec::new());

/// Release parked mapping references. MUST NOT be called while any
/// VMO inner lock is held: the final reference's Drop takes its
/// mapping's VMO lock (`cleanup_stale_mappings`).
///
/// Gates on RETIRE_PENDING (a pending root teardown skips — its
/// sweep handles everything) and holds DRAINING THROUGH the drops
/// (#947 review): clearing before dropping let a concurrent teardown
/// pass its own DRAINING wait, sweep a false-empty orphan list, and
/// recycle the aspace ID while a taken-but-not-yet-dropped reference
/// still held a mapping whose late `VmMapping::Drop` would unmap the
/// ID's next owner. Holding the flag through the drops is safe — it
/// is an atomic bool, not a lock, and the Drops only take VMO locks
/// (free here) — and it makes "release completed" observably
/// precede "teardown may proceed". A missed release runs on the
/// hook's next iteration.
pub fn release_orphaned_mappings() {
    release_orphaned_mappings_with(None)
}

/// Park a mapping reference for release in a lock-free context.
///
/// Dropping the *last* `Arc<VmMapping>` runs `VmMapping::drop`, which
/// drops its `Arc<VmObject>`; when that is the VMO's last reference,
/// `VMObjectPaged::drop` takes the clone-tree lock. A caller that
/// upgraded the weak reference from `mappings` while holding that same
/// lock (the decommit/zero/commit invalidate loops) would re-enter it:
/// a permanent self-deadlock (`[mutex-stuck] ... reentrant=true`, the
/// `VmoTransferDataTestCase.RacyDropParent` hang, #1014). Parking the
/// reference defers the drop to `release_orphaned_mappings`.
pub fn park_orphaned_mapping(mapping: alloc::sync::Arc<VmMapping>) {
    ORPHANED_MAPPINGS.lock().push(mapping);
}

/// Visit every live mapping of `mappings`, always deferring the
/// release of the upgraded reference instead of dropping it under the
/// caller's VMO lock (see `park_orphaned_mapping`).
///
/// The reference is parked unconditionally: a concurrent VMAR teardown
/// can drop its own strong reference between the upgrade and our drop,
/// making ours the last one. A `strong_count` check at upgrade time
/// cannot observe that race.
pub(super) fn for_each_live_mapping(
    mappings: &[alloc::sync::Weak<VmMapping>],
    mut f: impl FnMut(&alloc::sync::Arc<VmMapping>),
) {
    for weak in mappings {
        if let Some(map) = weak.upgrade() {
            f(&map);
            park_orphaned_mapping(map);
        }
    }
}

/// `release_orphaned_mappings` with a test hook invoked at the two
/// points that bracket the batch drops — immediately before them and
/// immediately after them (both while DRAINING is held; the guard
/// clears only at scope end). The after-drops firing is what makes a
/// clear-before-drops regression deterministically visible: with the
/// correct ordering the flag is still set there; a regression that
/// cleared it before the drops leaves it unset.
fn release_orphaned_mappings_with(mid_drop: Option<&dyn Fn(bool)>) {
    if RETIRE_PENDING.load(core::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if DRAINING.swap(true, core::sync::atomic::Ordering::SeqCst) {
        return;
    }
    struct ClearDrainingOnDrop;
    impl Drop for ClearDrainingOnDrop {
        fn drop(&mut self) {
            DRAINING.store(false, core::sync::atomic::Ordering::SeqCst);
        }
    }
    let _draining_guard = ClearDrainingOnDrop;
    let parked = core::mem::take(&mut *ORPHANED_MAPPINGS.lock());
    if let Some(f) = mid_drop {
        // Phase 1: paused before the drops.
        f(false);
    }
    // DRAINING stays set through the drops (the guard clears it):
    // the final references' Drops take VMO locks — free in this task
    // context — and a concurrent root teardown must not observe the
    // orphan list empty until they have finished.
    drop(parked);
    if let Some(f) = mid_drop {
        // Phase 2: after the drops, still under the flag (the guard
        // has not cleared it yet) — the point where a
        // clear-before-drops regression is deterministically visible.
        f(true);
    }
}

fn defer_range_change(mapping: &Arc<VmMapping>, offset: usize, len: usize, op: RangeChangeOp) {
    DEFERRED_INVALIDATIONS
        .lock()
        .range_changes
        .push(DeferredRangeChange {
            mapping: Arc::clone(mapping),
            offset,
            len,
            op,
        });
}

/// Hold a frame until all deferred range-change invalidations have
/// applied. Callers use this when a frame-removal path (decommit,
/// zero, resize) saw any of its unmaps defer. Must be called AFTER
/// the deferred unmap was enqueued (i.e. after `range_change`
/// returned true) — see the ordering invariant on
/// `DeferredInvalidations::held_frames`.
pub fn hold_frame_for_deferred_unmaps(frame: hal_impl::mem::PhysFrame) {
    DEFERRED_INVALIDATIONS.lock().held_frames.push(frame);
}

/// Drain deferred range-change invalidations. Called from the
/// executor loop's drain hook (before task dispatch) and at the top
/// of range_change: guarantees a contended invalidation lands before
/// any subsequent task-context execution observes the mapping.
pub fn drain_deferred_range_changes() {
    // Re-entrancy guard: the drain itself calls range_change, whose
    // top-of-call drain would recurse forever on re-deferring entries.
    // The flag is held through the frame-release capture below: an
    // empty shared queue must not hide another drain's locally-held
    // in-flight entries (CodeRabbit #924) — while DRAINING is set, no
    // other drain can be between taking entries and applying them.
    if RETIRE_PENDING.load(core::sync::atomic::Ordering::SeqCst) {
        // A root teardown is retiring: it applies our entries itself
        // (or a later drain does once it clears). Skipping keeps its
        // DRAINING wait bounded — see RETIRE_PENDING.
        return;
    }
    if DRAINING.swap(true, core::sync::atomic::Ordering::SeqCst) {
        return;
    }
    // Panic-path safety (#947 review): range_change below can panic
    // (asserts) — the flag must clear on unwind too, or every later
    // drain and teardown wedges on a stale DRAINING.
    struct ClearDrainingOnDrop;
    impl Drop for ClearDrainingOnDrop {
        fn drop(&mut self) {
            DRAINING.store(false, core::sync::atomic::Ordering::SeqCst);
        }
    }
    let _draining_guard = ClearDrainingOnDrop;
    let pending: Vec<_> = core::mem::take(&mut DEFERRED_INVALIDATIONS.lock().range_changes);

    for entry in pending {
        // Retry with a fresh bounded spin; a still-contended entry
        // re-defers (a later drain picks it up). #941: the strong
        // reference means the mapping — and the page table this
        // invalidation must edit — cannot be destroyed while the entry
        // is pending, so the old failed-upgrade discard path is gone:
        // the invalidation always eventually applies.
        entry
            .mapping
            .range_change(entry.offset, entry.len, entry.op);
        // Park the reference instead of dropping it here (#947
        // review): this drain may run under the caller's VMO inner
        // lock, and the final reference's Drop takes that same lock
        // (cleanup_stale_mappings) — non-reentrant, self-deadlock.
        // release_orphaned_mappings (executor drain hook / root
        // teardown) drops it in a VMO-lock-free context.
        ORPHANED_MAPPINGS.lock().push(entry.mapping);
    }
    // Atomically decide and capture the release batch (single lock
    // acquisition — the emptiness check and the frame take cannot be
    // split by a producer). With DRAINING still set, no other drain
    // holds taken entries, so an empty queue means every deferred
    // unmap has applied; if entries re-deferred, the frames stay held
    // for a later drain.
    let release = {
        let mut d = DEFERRED_INVALIDATIONS.lock();
        if d.range_changes.is_empty() {
            core::mem::take(&mut d.held_frames)
        } else {
            alloc::vec::Vec::new()
        }
    };
    // DRAINING clears via the drop guard (panic-safe); the held
    // frames release after it, which is fine — the queue-empty check
    // above already decided this batch under the flag.
    drop(release);
}

#[cfg(test)]
mod retire_tests {
    use super::*;

    /// Regression (#947 review): entries enqueued while
    /// `retire_root_mappings` holds the taken queue — a re-deferred
    /// entry from its own applies, or a concurrent producer, since
    /// `defer_range_change` does not take DRAINING — must survive the
    /// retire. The old implementation ASSIGNED the survivors back
    /// over the queue, dropping everything enqueued in the window
    /// (lost invalidations over held frames, and final mapping
    /// references dropped under the IRQ lock). The same property
    /// holds for references parked into ORPHANED_MAPPINGS during the
    /// orphan sweep window.
    ///
    /// Deterministic via `retire_root_mappings_with`'s mid-window
    /// hook: a producer enqueueing a foreign entry exactly inside
    /// both windows.
    /// #[serial]: this test orchestrates the shared
    /// DRAINING/RETIRE_PENDING flags and the deferred queues with
    /// injected producer hooks, and allocates VMOs (the global
    /// page-counter assertions in vmo::paged::tests are serial).
    #[test]
    #[serial_test::serial]
    fn retire_preserves_concurrent_enqueues() {
        let root_a = VmAddressRegion::new_root();
        let root_b = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(2);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        let addr_a = root_a.map_at(0, vmo.clone(), 0, PAGE_SIZE, flags).unwrap();
        let addr_b = root_b.map_at(0, vmo.clone(), 0, PAGE_SIZE, flags).unwrap();
        let mapping_a = root_a.find_mapping(addr_a).unwrap();
        let mapping_b = root_b.find_mapping(addr_b).unwrap();
        let pt_a = mapping_a.page_table.clone();
        let pt_b = mapping_b.page_table.clone();

        // Hold A's mapping inner lock so the retire's first apply
        // CONTENDS and re-defers — exercising the retry loop. The
        // mid-window hook releases it on its first firing.
        let held_inner: core::cell::RefCell<Option<lock::mutex::KernelMutexGuard<VmMappingInner>>> =
            core::cell::RefCell::new(Some(mapping_a.inner.lock()));

        // Pre-queue one entry per root (the in-module producer).
        defer_range_change(&mapping_a, 0, 1, RangeChangeOp::Unmap);
        defer_range_change(&mapping_b, 0, 1, RangeChangeOp::Unmap);

        // All assertions run in the orphan-sweep firing of the hook:
        // the retire holds DRAINING there and the queue loop has
        // exited, so the deferred queue's state is final and
        // deterministic — exactly the state the clobber race
        // corrupted. (Earlier firings only inject producer traffic:
        // mid-iteration the retire holds the taken entries locally,
        // so the shared queue is not yet meaningful.)
        let firings = core::cell::Cell::new(0usize);
        let draining_seen = core::cell::Cell::new(true);
        let produce_foreign = |in_sweep: bool| {
            if !DRAINING.load(core::sync::atomic::Ordering::SeqCst) {
                draining_seen.set(false);
            }
            let n = firings.get();
            if in_sweep {
                // Final state: every foreign entry — the pre-queued
                // one AND every one injected in-window across all
                // queue iterations — survived (the assignment version
                // dropped the in-window ones); A's entry is fully
                // applied.
                let queued_b = DEFERRED_INVALIDATIONS
                    .lock()
                    .range_changes
                    .iter()
                    .filter(|e| Arc::ptr_eq(&e.mapping.page_table, &pt_b))
                    .count();
                let queued_a = DEFERRED_INVALIDATIONS
                    .lock()
                    .range_changes
                    .iter()
                    .filter(|e| Arc::ptr_eq(&e.mapping.page_table, &pt_a))
                    .count();
                assert!(
                    queued_b >= 2,
                    "in-window foreign entries were dropped: queued_b={} (pre-queued + at least one in-window expected)",
                    queued_b
                );
                assert_eq!(
                    queued_a, 0,
                    "an entry for the retired root survived the retire"
                );
                assert!(n >= 2, "the retry loop never re-deferred");
            }
            // A concurrent producer: a foreign entry inside the
            // take→append window, and a foreign reference parked into
            // the orphan list inside the sweep window.
            defer_range_change(&mapping_b, 1, 1, RangeChangeOp::Unmap);
            ORPHANED_MAPPINGS.lock().push(mapping_b.clone());
            // First firing: release A's inner so the re-deferred entry
            // applies on the retry iteration.
            let _ = held_inner.borrow_mut().take();
            firings.set(n + 1);
        };

        retire_root_mappings_with(&mapping_a.page_table, Some(&produce_foreign));

        assert!(
            draining_seen.get(),
            "retire did not hold DRAINING across its windows"
        );
        // Clean up: apply the remaining entries (ours and any other
        // tests') so the shared statics are empty.
        drain_deferred_range_changes();
        release_orphaned_mappings();
    }
}

#[cfg(test)]
mod retire_release_tests {
    use super::*;

    /// Regression (#947 review, round 4): an in-flight
    /// `release_orphaned_mappings` that has TAKEN the orphan batch but
    /// not yet dropped it must block a concurrent root teardown — the
    /// teardown's sweep would otherwise observe a false-empty orphan
    /// list and recycle the aspace ID while the release's local
    /// reference still holds a mapping whose late Drop unmaps the ID's
    /// next owner. The fix holds DRAINING through the release's drops;
    /// this test simulates exactly that in-flight state and verifies
    /// the teardown cannot reach its sweep (the mid-window hook) until
    /// the release's drops have completed and the flag cleared.
    /// #[serial]: as retire_preserves_concurrent_enqueues — paused
    /// threads holding the shared flags, VMO allocation.
    #[test]
    #[serial_test::serial]
    fn retire_waits_for_in_flight_release() {
        let root_a = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(1);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        let addr_a = root_a.map_at(0, vmo, 0, PAGE_SIZE, flags).unwrap();
        let mapping_a = root_a.find_mapping(addr_a).unwrap();
        let pt_a = mapping_a.page_table.clone();

        // Park A's mapping as an orphan (an applied deferred entry's
        // parked reference — the state an in-flight release takes).
        ORPHANED_MAPPINGS.lock().push(mapping_a.clone());

        // Simulate the in-flight release: it owns DRAINING and has
        // taken the batch, and is about to drop it. (Taken BEFORE the
        // teardown starts — the interleaving the review described.)
        // Retry the acquisition: a concurrent test's transient drain
        // may hold the flag.
        let mut spins = 0u32;
        while DRAINING.swap(true, core::sync::atomic::Ordering::SeqCst) {
            spins += 1;
            assert!(spins < 100_000_000, "DRAINING never became free");
            core::hint::spin_loop();
        }
        // Panic-safety (#947 review): a failing assertion below must
        // not leave DRAINING set — the unwind drops root_a, whose
        // VmAddressRegion::drop → retire spins on the flag forever,
        // hanging the test run instead of reporting the failure.
        struct ClearDrainingOnDrop;
        impl Drop for ClearDrainingOnDrop {
            fn drop(&mut self) {
                DRAINING.store(false, core::sync::atomic::Ordering::SeqCst);
            }
        }
        let _draining_guard = ClearDrainingOnDrop;
        let batch = core::mem::take(&mut *ORPHANED_MAPPINGS.lock());
        // Tolerant under parallel test load: other tests' deferred
        // entries may have parked references here; ours must be among
        // them.
        assert!(
            batch
                .iter()
                .any(|m| Arc::ptr_eq(&m.page_table, &mapping_a.page_table)),
            "our parked mapping was not in the taken batch"
        );

        let hook_reached = std::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let flag = hook_reached.clone();
        let handle = std::thread::spawn(move || {
            retire_root_mappings_with(
                &pt_a,
                Some(&|_in_sweep| {
                    flag.store(true, core::sync::atomic::Ordering::SeqCst);
                }),
            );
        });

        // Wait for the teardown to announce itself, then verify it is
        // blocked: it set RETIRE_PENDING but cannot pass the DRAINING
        // wait while the simulated release holds the flag, so its
        // hook (past the queue loop) cannot have fired.
        let mut spins = 0u32;
        while !RETIRE_PENDING.load(core::sync::atomic::Ordering::SeqCst) {
            spins += 1;
            assert!(spins < 100_000_000, "teardown never started");
            core::hint::spin_loop();
        }
        assert!(
            !hook_reached.load(core::sync::atomic::Ordering::SeqCst),
            "teardown passed its DRAINING wait while the release held the flag"
        );

        // Complete the in-flight release exactly as the fixed
        // release_orphaned_mappings does: the drops (final
        // VmMapping::Drop → unmap) happen WHILE the flag is still
        // held, then the flag clears — the guard's scope ends here,
        // after the batch, before the join (the teardown thread spins
        // on the flag until then; on a panic above, the guard clears
        // it during unwind instead of hanging the run).
        drop(batch);
        drop(_draining_guard);

        handle.join().unwrap();
        assert!(
            hook_reached.load(core::sync::atomic::Ordering::SeqCst),
            "teardown did not complete after the release finished"
        );
        // Shared statics are clean for other tests.
        drain_deferred_range_changes();
        release_orphaned_mappings();
    }
}

#[cfg(all(test, feature = "aspace-separate"))]
mod release_id_reuse_tests {
    use super::*;

    /// Regression (#947 review, round 5): exercise the REAL
    /// `release_orphaned_mappings` paused immediately before its
    /// batch drops, against a REAL root-VMAR teardown (the Drop
    /// path), with the release's batch holding the mapping's LAST
    /// strong reference — so `drop(batch)` runs the final
    /// `VmMapping::Drop → unmap`, and the teardown's aspace-ID recycle
    /// must not happen until that Drop completes.
    ///
    /// The mid-drop hook pauses the release exactly where the
    /// regression (clearing DRAINING before the drops) would let the
    /// teardown proceed: with the fix, the teardown is provably
    /// blocked while the release is paused (its ID is still
    /// allocated), and recycles only after the release's drops
    /// finish.
    #[test]
    #[serial_test::serial]
    fn real_release_pauses_teardown_until_drops_complete() {
        let root_a = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(1);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        let addr_a = root_a.map_at(0, vmo, 0, PAGE_SIZE, flags).unwrap();
        let mapping_a = root_a.find_mapping(addr_a).unwrap();
        let id_a = root_a.aspace_id().expect("root has an aspace ID");

        // Park the mapping's Arc — the reference the release takes.
        ORPHANED_MAPPINGS.lock().push(mapping_a.clone());
        // Drop the test's reference; root_a's mappings list still
        // holds one, released when the teardown thread's Drop runs
        // `inner.mappings.clear()` — after which the release's batch
        // holds the LAST strong reference.
        drop(mapping_a);
        assert!(!aspace_id_is_free(id_a));

        // The real release, paused at both hook phases via the test
        // hook: before the drops (the release holds the mapping's
        // last reference) and after them (still under the flag).
        // Retry until an attempt actually pauses: a concurrent
        // test's transient drain or teardown can make the release
        // skip (correct behavior — the flags are contended), which
        // surfaces as the paused channel closing without a send.
        let (release_handle, continue_tx, paused_rx) = loop {
            let (paused_tx, paused_rx) = std::sync::mpsc::channel::<bool>();
            let (continue_tx, continue_rx) = std::sync::mpsc::channel::<()>();
            let paused_rx = std::sync::Arc::new(std::sync::Mutex::new(paused_rx));
            let handle = std::thread::spawn(move || {
                release_orphaned_mappings_with(Some(&|after_drops: bool| {
                    paused_tx.send(after_drops).unwrap();
                    continue_rx.recv().unwrap();
                }));
            });
            let received = paused_rx.lock().unwrap().recv();
            match received {
                Ok(false) => break (handle, continue_tx, paused_rx),
                Ok(true) => panic!("release paused after drops before pausing before them"),
                Err(_) => {
                    handle.join().unwrap();
                    continue; // skipped under flag contention — retry
                }
            }
        };
        assert!(
            DRAINING.load(core::sync::atomic::Ordering::SeqCst),
            "release does not hold DRAINING across its batch"
        );

        // The real teardown: dropping the last root reference runs
        // VmAddressRegion::drop → mappings.clear() (the batch becomes
        // the mapping's last reference) → retire_root_mappings →
        // blocked on DRAINING.
        let teardown_handle = std::thread::spawn(move || {
            drop(root_a);
        });
        let mut spins = 0u32;
        while !RETIRE_PENDING.load(core::sync::atomic::Ordering::SeqCst) {
            spins += 1;
            assert!(spins < 100_000_000, "teardown never started");
            core::hint::spin_loop();
        }

        // THE ORDERING ASSERTION: while the real release is paused
        // before its drops (holding the mapping's last reference),
        // the teardown cannot recycle the aspace ID.
        assert!(
            !aspace_id_is_free(id_a),
            "teardown recycled the aspace ID while the release still held the mapping"
        );

        // Let the drops run — the FINAL VmMapping::Drop (unmap +
        // cleanup) executes here, under the flag — and pause again
        // after them.
        continue_tx.send(()).unwrap();
        assert!(paused_rx
            .lock()
            .unwrap()
            .recv()
            .expect("release paused after drops"));
        // Phase 2 — the deterministic regression catch: the drops
        // have completed and the flag must STILL be held (the guard
        // clears only after this hook returns). A clear-before-drops
        // regression leaves it unset here.
        assert!(
            DRAINING.load(core::sync::atomic::Ordering::SeqCst),
            "release cleared DRAINING before its batch drops completed"
        );
        assert!(
            !aspace_id_is_free(id_a),
            "teardown recycled the aspace ID before the release finished"
        );

        // Release the hook: the guard clears the flag, the release
        // returns, and the teardown proceeds to recycle the ID.
        continue_tx.send(()).unwrap();
        release_handle.join().unwrap();
        teardown_handle.join().unwrap();
        // Tolerant under parallel load: a concurrent test's new_root
        // may momentarily allocate the just-freed ID; it returns to
        // the free set on that root's teardown.
        let mut spins = 0u32;
        while !aspace_id_is_free(id_a) {
            spins += 1;
            assert!(
                spins < 100_000_000,
                "teardown did not recycle the aspace ID"
            );
            core::hint::spin_loop();
        }
        // Shared statics are clean for other tests.
        drain_deferred_range_changes();
        release_orphaned_mappings();
    }

    /// Whether `id` currently sits in the recycled-ID free set.
    fn aspace_id_is_free(id: usize) -> bool {
        aspace_id::is_free(id)
    }
}

use {
    super::*,
    crate::util::block_range::BlockIter,
    alloc::collections::BTreeMap,
    alloc::collections::BTreeSet,
    alloc::collections::VecDeque,
    alloc::sync::{Arc, Weak},
    alloc::vec::Vec,
    core::ops::Range,
    core::sync::atomic::*,
    hal_impl::{
        mem::{phys_to_virt, PhysFrame},
        PAGE_SIZE,
    },
};

use crate::mutex::{YieldingMutex, YieldingMutexGuard};

/// Arcs whose drop may trigger cascading `VMObjectPaged::drop` calls.
/// Must be dropped OUTSIDE the clone-tree lock to avoid deadlock.
type DeferredDrops = Vec<Arc<VMObjectPaged>>;

enum VMOType {
    /// The original node.
    Origin,
    /// A snapshot of the parent node (bidirectional COW clone).
    Snapshot,
    /// A unidirectional clone: hangs directly under the parent
    /// without a hidden node. Unmodified pages read through to
    /// the parent; only pages the child writes are COW-forked.
    /// Used for SNAPSHOT_MODIFIED on a pager root VMO.
    UnidirectionalChild,
    /// Internal non-leaf node for snapshot.
    ///
    /// ```text
    ///    v---create_child
    ///    O       H <--- hidden node
    ///   /   =>  / \
    ///  S       O   S
    /// ```
    Hidden {
        /// The left child.
        left: WeakRef,
        /// The right child.
        right: WeakRef,
    },
}

impl VMOType {
    fn get_tag_and_other(&self, child: &WeakRef) -> (PageStateTag, WeakRef) {
        match self {
            VMOType::Hidden { left, right, .. } => {
                if left.ptr_eq(child) {
                    (PageStateTag::LeftSplit, right.clone())
                } else if right.ptr_eq(child) {
                    (PageStateTag::RightSplit, left.clone())
                } else {
                    (PageStateTag::Owned, Weak::new())
                }
            }
            _ => (PageStateTag::Owned, Weak::new()),
        }
    }

    fn is_hidden(&self) -> bool {
        matches!(self, VMOType::Hidden { .. })
    }

    fn is_unidirectional(&self) -> bool {
        matches!(self, VMOType::UnidirectionalChild)
    }
}

/// The main VM object type, holding a list of pages.
pub struct VMObjectPaged {
    /// The lock that protected the `inner`
    /// This lock is shared between objects in the same clone tree to avoid deadlock
    lock: Arc<YieldingMutex<()>>,
    /// Interior mutability via UnsafeCell. Safety: the shared `lock` Mutex
    /// must be held whenever accessing the inner data. We use UnsafeCell
    /// instead of RefCell because RefCell's runtime borrow checking causes
    /// panics on SMP when the same clone tree is accessed concurrently —
    /// even though the Mutex correctly serializes access, RefCell's
    /// non-atomic borrow counter can observe stale state across cores.
    inner: core::cell::UnsafeCell<VMObjectPagedInner>,
}

/// #872: the paged VMO's internal lock is at the same level as
/// `VmObjectInnerLock` — both are VMO-level locks that precede
/// Mapping in the declared order. `YieldingMutex` is a type alias
/// for `KernelMutex`, so the primitive is already correct; the
/// `Arc<Mutex<()>> + UnsafeCell` pattern exists for COW-tree lock
/// sharing (cloned VMOs share the parent's lock).
///
/// NOTE: this impl declares the lock's graph level but does NOT
/// route the paged VMO's internal access paths (`get_inner`,
/// `get_inner_mut`, `read`, `write`) through graph contexts —
/// those still use raw `self.lock.lock()` calls. The internal
/// paths are correctly ordered by the COW-tree collect-then-act
/// discipline and the outer `VmObjectInnerLock` graph edge, but
/// they are not compiler-checked end-to-end. Full graph routing
/// of the internal paths is future work (would require threading
/// contexts through the COW tree's shared lock).
impl lock::lockgraph::LockFor<crate::vm::lock_order::VmObjectInnerLock> for VMObjectPaged {
    type Data = ();
    type Guard<'l> = lock::KernelMutexGuard<'l, ()>;
    fn lock(&self) -> Self::Guard<'_> {
        self.lock.lock()
    }
}

/// SAFETY: all access to `inner` is protected by the shared `lock` Mutex.
unsafe impl Sync for VMObjectPaged {}

type WeakRef = Weak<VMObjectPaged>;

/// The mutable part of `VMObjectPaged`.
struct VMObjectPagedInner {
    /// Owner identifier.
    owner: u64,
    type_: VMOType,
    /// Parent node.
    parent: Option<Arc<VMObjectPaged>>,
    /// The offset from parent.
    parent_offset: usize,
    /// The range limit from parent.
    parent_limit: usize,
    /// The size in bytes.
    size: usize,
    /// Physical frames of this VMO.
    frames: BTreeMap<usize, PageState>,
    /// Zero markers: page indices that have been explicitly zeroed and
    /// decommitted.  Reading a page with a zero marker returns zeros
    /// instead of falling through to the parent chain.  This is a
    /// lightweight substitute for Fuchsia's `VmPageOrMarker::Marker`.
    zero_markers: BTreeSet<usize>,
    /// All mappings to this VMO.
    mappings: Vec<Weak<VmMapping>>,
    /// Cache Policy
    cache_policy: CachePolicy,
    /// Is contiguous
    contiguous: bool,
    /// True if this VMO is backed by a pager. Pages must only be
    /// committed via `supply_pages`, not auto-allocated by `commit_page`.
    pager_backed: bool,
    /// True if any ancestor in this COW tree is pager-backed.
    in_pager_tree: bool,
    /// For unbounded VMOs: the content boundary in pages (stream_size
    /// rounded up). Pages at or beyond this index return zeros without
    /// pager requests on READ. Set to usize::MAX for regular VMOs.
    content_boundary_pages: usize,
    /// Temporarily set to true during `supply_pages` to allow
    /// `commit_page` to allocate frames on a pager-backed VMO.
    supplying: bool,
    /// A weak reference to myself.
    self_ref: WeakRef,
    /// Sum of pin_count
    pin_count: usize,
}

/// Page state in VMO.
struct PageState {
    frame: PhysFrame,
    tag: PageStateTag,
    pin_count: u8,
    /// Number of additional VMOs that share this page beyond one.
    /// share_count=0 means 1 viewer (private), share_count=N means N+1 viewers.
    share_count: u32,
}

/// The owner tag of pages in the node.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum PageStateTag {
    /// If the node is hidden, the page is shared by its 2 children.
    /// Otherwise, the page is owned by the node.
    Owned,
    /// The page is split to the left child and now owned by the right child.
    LeftSplit,
    /// The page is split to the right child and now owned by the left child.
    RightSplit,
}

impl PageStateTag {
    fn negate(self) -> Self {
        match self {
            PageStateTag::LeftSplit => PageStateTag::RightSplit,
            PageStateTag::RightSplit => PageStateTag::LeftSplit,
            // #538: negate() is only called on split tags by the COW
            // merge logic. If an Owned tag ever reaches here, the
            // conservative fallback (identity) keeps the merge logic
            // treating the page as "not the surviving side" — the
            // page is kept, never dropped — instead of freezing.
            PageStateTag::Owned => {
                debug_assert!(false, "negate() on Owned page tag");
                PageStateTag::Owned
            }
        }
    }
    fn is_split(self) -> bool {
        self != PageStateTag::Owned
    }
}

/// Result of per-page fractional attribution computation.
///
/// Tracks both raw bytes (full PAGE_SIZE per page) and scaled bytes
/// (PAGE_SIZE / share_count), matching Fuchsia's `AttributionCounts`.
#[derive(Default)]
pub struct Attribution {
    /// Total raw bytes (PAGE_SIZE per owned page, regardless of sharing).
    pub total_bytes: u64,
    /// Private bytes (PAGE_SIZE only for pages with share_count==0).
    pub private_bytes: u64,
    /// Sum of `PAGE_SIZE / sharing_count` for each page (integer part).
    pub scaled_bytes: u64,
    /// 63-bit fixed-point fractional remainder from the division.
    pub fractional_scaled_bytes: u64,
}

impl Attribution {
    /// Add one page with the given sharing count to the attribution.
    ///
    /// `sharing_count` is share_count+1 (number of VMOs that can see this page).
    /// For private pages (share_count==0), sharing_count==1.
    fn add_page(&mut self, sharing_count: u64) {
        if sharing_count == 0 {
            return;
        }
        let page_size = PAGE_SIZE as u64;
        self.total_bytes += page_size;
        if sharing_count == 1 {
            self.private_bytes += page_size;
        }
        // Integer part
        self.scaled_bytes += page_size / sharing_count;
        // Fractional part: (PAGE_SIZE % sharing_count) << 63 / sharing_count
        let remainder = page_size % sharing_count;
        if remainder > 0 {
            // Use 128-bit arithmetic to avoid overflow:
            // fractional = (remainder << 63) / sharing_count
            let numer = (remainder as u128) << 63;
            self.fractional_scaled_bytes += (numer / sharing_count as u128) as u64;
            // Handle carry: if fractional overflows 63 bits, add 1 to integer.
            if self.fractional_scaled_bytes >= (1u64 << 63) {
                self.scaled_bytes += 1;
                self.fractional_scaled_bytes -= 1u64 << 63;
            }
        }
    }
}

impl PageState {
    fn new(frame: PhysFrame) -> Self {
        VMO_PAGE_ALLOC.add(1);
        PageState {
            frame,
            tag: PageStateTag::Owned,
            pin_count: 0,
            share_count: 0,
        }
    }
    fn take(mut self) -> PhysFrame {
        VMO_PAGE_DEALLOC.add(1);
        // #536: safe move-out — replace the frame with the
        // non-allocated sentinel, then forget the shell. `forget` is
        // safe; it only skips Drop's counter, which we just added
        // ourselves above (the transmute_copy was skipping exactly
        // the same thing).
        let frame = core::mem::replace(&mut self.frame, PhysFrame::empty());
        core::mem::forget(self);
        frame
    }
    fn swap(&mut self, t: &mut Self) {
        core::mem::swap(&mut self.frame, &mut t.frame);
        core::mem::swap(&mut self.pin_count, &mut t.pin_count);
    }
}

impl Drop for PageState {
    fn drop(&mut self) {
        VMO_PAGE_DEALLOC.add(1);
    }
}

impl VMObjectPaged {
    /// Create a new VMO backing on physical memory allocated in pages.
    pub fn new(pages: usize) -> Arc<Self> {
        VMObjectPaged::wrap(
            VMObjectPagedInner {
                owner: new_owner_id(),
                type_: VMOType::Origin,
                parent: None,
                parent_offset: 0usize,
                parent_limit: 0usize,
                size: pages * PAGE_SIZE,
                frames: BTreeMap::new(),
                zero_markers: BTreeSet::new(),
                mappings: Vec::new(),
                cache_policy: CachePolicy::Cached,
                contiguous: false,
                pager_backed: false,
                in_pager_tree: false,
                content_boundary_pages: usize::MAX,
                supplying: false,
                self_ref: Default::default(),
                pin_count: 0,
            },
            None,
        )
    }

    /// Create a new VMO backing on contiguous pages.
    pub fn new_contiguous(pages: usize, align_log2: usize) -> ZxResult<Arc<Self>> {
        if pages == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let vmo = Self::new(pages);
        let mut frames =
            PhysFrame::new_contiguous(pages, align_log2.saturating_sub(PAGE_SIZE_LOG2));
        if frames.is_empty() {
            return Err(ZxError::NO_MEMORY);
        }
        {
            let (_guard, inner) = vmo.get_inner_mut();
            inner.contiguous = true;
            for (i, f) in frames.drain(0..).enumerate() {
                hal_impl::mem::pmem_zero(f.paddr(), PAGE_SIZE);
                let mut state = PageState::new(f);
                state.pin_count += 1;
                inner.frames.insert(i, state);
            }
        }
        Ok(vmo)
    }

    /// Internal: Wrap an inner struct to object.
    fn wrap(inner: VMObjectPagedInner, lock_ref: Option<Arc<YieldingMutex<()>>>) -> Arc<Self> {
        let obj = Arc::new(VMObjectPaged {
            lock: lock_ref.unwrap_or_else(|| Arc::new(YieldingMutex::new(()))),
            inner: core::cell::UnsafeCell::new(inner),
        });
        // SAFETY: obj is not yet shared — we're the only holder of the Arc.
        unsafe {
            (*obj.inner.get()).self_ref = Arc::downgrade(&obj);
        }
        obj
    }

    /// Get a shared reference to inner, holding the clone-tree lock.
    ///
    /// Safety: the returned reference borrows `self`, so the MutexGuard
    /// (which is returned alongside) keeps the lock held for the
    /// reference's lifetime.
    fn get_inner(&self) -> (YieldingMutexGuard<'_, ()>, &VMObjectPagedInner) {
        let guard = self.lock.lock();
        // SAFETY: lock is held, guaranteeing exclusive access. The
        // returned reference borrows `self`, not the guard — the
        // caller must keep the guard alive for every use of it.
        let inner = unsafe { &*self.inner.get() };
        (guard, inner)
    }

    /// Get a mutable reference to inner, holding the clone-tree lock.
    #[allow(clippy::mut_from_ref)]
    fn get_inner_mut(&self) -> (YieldingMutexGuard<'_, ()>, &mut VMObjectPagedInner) {
        let guard = self.lock.lock();
        // SAFETY: lock is held, guaranteeing exclusive access. The
        // returned `&mut` borrows `self`, not the guard — the caller
        // must keep the guard alive for as long as the reference is
        // used, or the access escapes the lock.
        let inner = unsafe { &mut *self.inner.get() };
        (guard, inner)
    }

    /// Borrow another node's inner immutably.
    ///
    /// SAFETY: caller must hold the clone-tree lock (which is shared
    /// across all nodes in the tree).
    #[inline(always)]
    fn borrow_inner(&self) -> &VMObjectPagedInner {
        unsafe { &*self.inner.get() }
    }

    /// Borrow another node's inner mutably.
    ///
    /// Safety: caller must hold the clone-tree lock.
    #[allow(unsafe_code, clippy::mut_from_ref)]
    #[inline(always)]
    fn borrow_inner_mut(&self) -> &mut VMObjectPagedInner {
        unsafe { &mut *self.inner.get() }
    }
}

impl VMObjectTrait for VMObjectPaged {
    fn read(&self, offset: usize, buf: &mut [u8]) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        if inner.cache_policy != CachePolicy::Cached {
            return Err(ZxError::BAD_STATE);
        }
        // Bounds check: the entire read range must be within the VMO.
        let end = offset.checked_add(buf.len()).ok_or(ZxError::OUT_OF_RANGE)?;
        if end > inner.size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Read each page, filling with zeros for uncommitted pages
        // in root VMOs without allocating (matches Fuchsia's zero-page
        // optimization where ReadWriteInternal returns vm_get_zero_page()
        // for ContentZero pages without committing memory).
        let iter = BlockIter {
            begin: offset,
            end: offset + buf.len(),
            block_size_log2: PAGE_SIZE_LOG2 as u8,
        };
        for block in iter {
            let buf_range = block.origin_begin() - offset..block.origin_end() - offset;
            // Try to read from a committed page first.
            if let Some(frame) = inner.frames.get(&block.block) {
                hal_impl::mem::pmem_read(frame.frame.paddr() + block.begin, &mut buf[buf_range]);
                continue;
            }
            // For uncommitted pages in root VMOs (no parent, not
            // pager-backed), return zeros without allocating.
            if inner.parent.is_none() && !inner.pager_backed && !inner.type_.is_hidden() {
                // Check if there's a zero marker — also returns zeros.
                buf[buf_range].fill(0);
                continue;
            }
            // For child VMOs or pager-backed VMOs, use commit_page
            // to walk up the parent chain or request from pager.
            let paddr = inner.commit_page(block.block, MMUFlags::READ)?;
            hal_impl::mem::pmem_read(paddr + block.begin, &mut buf[buf_range]);
        }
        Ok(())
    }

    fn write(&self, offset: usize, buf: &[u8]) -> ZxResult {
        trace!("VMO write: offset={:#x}, len={}", offset, buf.len());
        let (_guard, inner) = self.get_inner_mut();
        trace!("VMO write: lock acquired, cache={:?}", inner.cache_policy);
        if inner.cache_policy != CachePolicy::Cached {
            return Err(ZxError::BAD_STATE);
        }
        // Bounds check: the entire write range must be within the VMO.
        let end = offset.checked_add(buf.len()).ok_or(ZxError::OUT_OF_RANGE)?;
        if end > inner.size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        trace!("VMO write: calling for_each_page");
        let result = inner.for_each_page(offset, buf.len(), MMUFlags::WRITE, |paddr, buf_range| {
            hal_impl::mem::pmem_write(paddr, &buf[buf_range]);
        });
        trace!("VMO write: done, result={:?}", result);
        result
    }

    fn zero(&self, offset: usize, len: usize) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        if offset + len > inner.size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let iter = BlockIter {
            begin: offset,
            end: offset + len,
            block_size_log2: PAGE_SIZE_LOG2 as u8,
        };
        let mut unwanted = VecDeque::new();
        // Pages whose PTEs must be invalidated, as contiguous
        // (start_page, page_count) runs. Collected and applied once
        // after the loop: unmapping one page at a time issued a
        // cross-CPU TLB shootdown per page, so ZERO of 8-32 MB cost
        // 0.5-1.0 s (#523 D2).
        let mut unmap_runs: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::new();
        let mut removed_frames: alloc::vec::Vec<PageState> = alloc::vec::Vec::new();
        // CodeRabbit #1080 review: an error mid-loop must NOT skip the
        // batched invalidation — captured here and propagated after the
        // invalidation has applied.
        let mut loop_err: Option<ZxError> = None;
        let push_unmap =
            |page: usize, runs: &mut alloc::vec::Vec<(usize, usize)>| match runs.last_mut() {
                Some((start, count)) if *start + *count == page => *count += 1,
                _ => runs.push((page, 1)),
            };
        for block in iter {
            //let paddr = self.commit_page(block.block, MMUFlags::READ)?;
            if block.len() == PAGE_SIZE && !inner.is_contiguous() {
                // For COW clones or pager-backed VMOs: if the page has
                // no local frame and no zero marker, we can just insert
                // a zero marker directly. This avoids an unnecessary
                // COW fork (commit_page(WRITE)) that would allocate a
                // frame in the parent's hidden node, inflate
                // committed_bytes, and then immediately decommit.
                // Fuchsia's zero path does the same: for full-page zeros
                // on a clone, insert a zero marker without committing.
                let has_local_frame = inner.frames.contains_key(&block.block);
                if !has_local_frame && (inner.parent.is_some() || inner.pager_backed) {
                    // No local frame: just insert zero marker.
                    // This blocks parent look-through, so reads return zero.
                    inner.zero_markers.insert(block.block);
                    // Decrement share_count on the parent's page to
                    // reflect that this VMO no longer references it.
                    // Walk up to find the hidden node that owns the page.
                    inner.decrement_parent_share_counts(block.block, block.block + 1);
                    // Unmap so subsequent accesses see the zero marker
                    // (batched below).
                    push_unmap(block.block, &mut unmap_runs);
                    continue;
                }
                // Page has a local frame — need to handle it.
                if !has_local_frame {
                    // No parent and not pager-backed: commit a zero page.
                    match inner.commit_page(block.block, MMUFlags::WRITE) {
                        Ok(_) => {}
                        Err(ZxError::SHOULD_WAIT) => {
                            inner.zero_markers.insert(block.block);
                            continue;
                        }
                        Err(e) => {
                            // CodeRabbit #1080 review: capture the error
                            // and break — the loop-exit invalidation below
                            // MUST run (or the removed_frames drop with
                            // their PTEs still live: free-under-live-PTE,
                            // the corruption family in #1066/#1075).
                            loop_err = Some(e);
                            break;
                        }
                    }
                }
                let pinned = inner
                    .frames
                    .get(&block.block)
                    .is_some_and(|f| f.pin_count > 0);
                if pinned {
                    // Can't decommit pinned pages — zero in place.
                    if let Some(frame) = inner.frames.get(&block.block) {
                        hal_impl::mem::pmem_zero(frame.frame.paddr(), PAGE_SIZE);
                    }
                } else {
                    // Decommit the page and insert zero marker if needed.
                    if inner.parent.is_some() || inner.pager_backed {
                        inner.zero_markers.insert(block.block);
                    }
                    unwanted.push_back(block.block + inner.parent_offset / PAGE_SIZE);
                    if let Some(state) = inner.frames.remove(&block.block) {
                        removed_frames.push(state);
                    }
                    push_unmap(block.block, &mut unmap_runs);
                }
            } else if inner.committed_pages_in_range(block.block, block.block + 1) != 0 {
                // check whether this page is initialized, otherwise nothing should be done
                match inner.commit_page(block.block, MMUFlags::WRITE) {
                    Ok(paddr) => {
                        hal_impl::mem::pmem_zero(paddr + block.begin, block.len());
                    }
                    Err(e) => {
                        // Same as above: run the invalidation before
                        // returning the error.
                        loop_err = Some(e);
                        break;
                    }
                }
            }
        }
        // Apply the batched PTEs invalidation: one range_change per
        // contiguous run and mapping.
        if !unmap_runs.is_empty() {
            let mut deferred = false;
            for (start, count) in &unmap_runs {
                crate::vm::vmar::for_each_live_mapping(&inner.mappings, |map| {
                    if map.range_change(*start, *count, RangeChangeOp::Unmap) {
                        deferred = true;
                    }
                });
            }
            // #523: hold every removed frame if any unmap deferred —
            // a stale PTE must not outlive the frame's ownership.
            if deferred {
                for state in removed_frames.drain(..) {
                    crate::vm::hold_frame_for_deferred_unmaps(state.take());
                }
            }
        }
        inner.release_unwanted_pages_in_parent(unwanted);
        match loop_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn len(&self) -> usize {
        self.get_inner().1.size
    }

    fn set_len(&self, len: usize) -> ZxResult {
        assert!(page_aligned(len));
        let (old_parent, old_size, resize_deferred, removed_frames, unmap_deferred) = {
            let (_guard, inner) = self.get_inner_mut();
            if inner.pin_count > 0 {
                // Pager-backed VMOs can grow with pinned pages.
                // Shrinking that would remove pinned pages is rejected.
                if !inner.pager_backed || len < inner.size {
                    return Err(ZxError::BAD_STATE);
                }
            }
            // Check for overflow: the new size plus accumulated parent
            // offsets must not overflow 64-bit.
            if len > inner.size {
                let mut total = inner.parent_offset.checked_add(len);
                let mut cur = inner.parent.clone();
                while let (Some(t), Some(vmop)) = (total, cur) {
                    let p = vmop.borrow_inner();
                    total = t.checked_add(p.parent_offset);
                    cur = p.parent.clone();
                }
                if total.is_none() {
                    return Err(ZxError::INVALID_ARGS);
                }
            }
            let old_size = inner.size;
            let (old_parent, resize_deferred, removed_frames) = inner.resize(len);
            // For pager-backed VMOs growing beyond old size, insert
            // zero markers for the extended pages so reads return
            // zeros without triggering pager requests.
            if inner.pager_backed && len > old_size {
                let start = old_size / PAGE_SIZE;
                let end = len / PAGE_SIZE;
                for idx in start..end {
                    inner.zero_markers.insert(idx);
                }
            }
            // Unmap pages in mappings for the removed range. This
            // invalidates hardware page table entries so accesses to
            // the truncated region fault correctly.
            let mut unmap_deferred = false;
            if len < old_size {
                let start_page = len / PAGE_SIZE;
                let removed_pages = (old_size - len) / PAGE_SIZE;
                for map_weak in inner.mappings.iter() {
                    if let Some(map) = map_weak.upgrade() {
                        if map.range_change(start_page, removed_pages, RangeChangeOp::Unmap) {
                            // The invalidation applies at the deferred
                            // drain; the frames must outlive it.
                            unmap_deferred = true;
                        }
                    }
                }
            }
            (
                old_parent,
                old_size,
                resize_deferred,
                removed_frames,
                unmap_deferred,
            )
        };
        // Drop old_parent and deferred Arcs after tree lock is released.
        drop(old_parent);
        drop(resize_deferred);
        // Release the truncated frames only now that the mappings have
        // been invalidated. If any unmap deferred, hand the frames to
        // the deferred-unmap holder so the drain cannot apply the
        // invalidation after the frames were recycled.
        if unmap_deferred {
            for state in removed_frames {
                crate::vm::hold_frame_for_deferred_unmaps(state.take());
            }
        } else {
            drop(removed_frames);
        }
        let _ = old_size; // suppress unused warning
        Ok(())
    }

    fn commit_page(&self, page_idx: usize, flags: MMUFlags) -> ZxResult<PhysAddr> {
        self.get_inner_mut().1.commit_page(page_idx, flags)
    }

    fn commit_pages_with(
        &self,
        f: &mut dyn FnMut(&mut dyn FnMut(usize, MMUFlags) -> ZxResult<PhysAddr>) -> ZxResult,
    ) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        f(&mut |page_idx, flags| inner.commit_page(page_idx, flags))
    }

    fn commit(&self, offset: usize, len: usize) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        // Trim the range to the current size, matching Fuchsia's
        // CommitRangeInternal TrimRange: the syscall layer validates
        // against the size it observes, but a concurrent shrink can
        // land between that check and this commit — the remainder
        // within the (new) size is committed and the rest is a no-op
        // (review finding on #893).
        let end = offset.saturating_add(len).min(inner.size);
        if end <= offset {
            return Ok(());
        }
        // INV-VMO-2: the committed range stays within the VMO
        // (zx_vmo_op_range: OUT_OF_RANGE for invalid ranges; the trim
        // above enforces it against the current size).
        inv!(end <= inner.size);
        let start_page = offset / PAGE_SIZE;
        // Use div_ceil to commit partial pages — a sub-page write
        // still needs the containing page committed.
        let end_page = end.div_ceil(PAGE_SIZE);
        for page in start_page..end_page {
            inner.commit_page(page, MMUFlags::WRITE)?;
        }
        Ok(())
    }

    fn decommit(&self, offset: usize, len: usize) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        // Fuchsia rejects decommit on:
        //   - Contiguous VMOs (pages must stay physically contiguous)
        //   - Snapshot children (has parent)
        //   - Parent VMOs with children (reparented under hidden node,
        //     so parent.is_some() after first create_child)
        // Matches C++ VmoCloneTestCase::Decommit and Pager::DecommitTest.
        if inner.is_contiguous() || inner.parent.is_some() {
            return Err(ZxError::NOT_SUPPORTED);
        }
        // Validate range.
        let end = offset.checked_add(len).ok_or(ZxError::OUT_OF_RANGE)?;
        if end > inner.size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // INV-VMO-2: decommit ranges stay within the VMO.
        inv!(end <= inner.size);
        // Cannot decommit pinned pages.
        if inner.pin_count > 0 {
            let start_page = offset / PAGE_SIZE;
            let end_page = pages(end);
            for i in start_page..end_page {
                if let Some(frame) = inner.frames.get(&i) {
                    if frame.pin_count > 0 {
                        return Err(ZxError::BAD_STATE);
                    }
                }
            }
        }
        let start_page = offset / PAGE_SIZE;
        let page_count = len / PAGE_SIZE;
        // Collect removed frames instead of dropping them inside
        // `decommit` — their release must wait until the unmaps below
        // actually apply (any deferred unmap leaves a stale PTE over
        // the frame; freeing it lets the PMM reuse and zero it under
        // that PTE — #523 sandbox-race reads-as-zeros).
        let mut removed: alloc::vec::Vec<PageState> = alloc::vec::Vec::new();
        for i in 0..page_count {
            if let Some(state) = inner.decommit(start_page + i) {
                removed.push(state);
            }
        }
        // Unmap the whole decommitted range from every mapping so
        // stale PTEs don't return the old physical page data. One
        // range_change per mapping, not one per page: each per-page
        // unmap did its own cross-CPU TLB shootdown (an IPI round plus
        // an ack wait), so decommitting 8-32 MB cost 0.5-1.0 s in
        // ZX_VMO_OP_RANGE (#523 D2). The next access faults and either
        // re-commits or returns zeros.
        let mut deferred = false;
        if page_count > 0 {
            crate::vm::vmar::for_each_live_mapping(&inner.mappings, |map| {
                if map.range_change(start_page, page_count, RangeChangeOp::Unmap) {
                    deferred = true;
                }
            });
        }
        if deferred {
            for state in removed {
                crate::vm::hold_frame_for_deferred_unmaps(state.take());
            }
        }
        // else: `removed` drops here — every PTE invalidated, safe.
        Ok(())
    }

    fn create_child(&self, offset: usize, len: usize) -> ZxResult<Arc<dyn VMObjectTrait>> {
        assert!(page_aligned(offset));
        assert!(page_aligned(len));
        // Reject offset+len overflow.
        if offset.checked_add(len).is_none() {
            return Err(ZxError::INVALID_ARGS);
        }
        let (_guard, inner) = self.get_inner_mut();
        let child = inner.create_child(offset, len, &self.lock)?;
        Ok(child)
    }

    fn create_child_unidirectional(
        &self,
        offset: usize,
        len: usize,
    ) -> ZxResult<Arc<dyn VMObjectTrait>> {
        assert!(page_aligned(offset));
        assert!(page_aligned(len));
        if offset.checked_add(len).is_none() {
            return Err(ZxError::INVALID_ARGS);
        }
        let (_guard, inner) = self.get_inner_mut();
        let child = inner.create_child_unidirectional(offset, len, &self.lock)?;
        Ok(child)
    }

    fn append_mapping(&self, mapping: Weak<VmMapping>) {
        self.get_inner_mut().1.mappings.push(mapping);
    }

    fn remove_mapping(&self, mapping: Weak<VmMapping>) {
        let inner = &mut self.get_inner_mut().1;
        let mappings = core::mem::take(&mut inner.mappings);
        for x in mappings {
            if x.strong_count() > 0 && !Weak::ptr_eq(&x, &mapping) {
                inner.mappings.push(x);
            }
        }
    }

    fn complete_info(&self, info: &mut VmoInfo) {
        let (_guard, inner) = self.get_inner();
        info.flags |= VmoInfoFlags::TYPE_PAGED;
        inner.complete_info(info);
    }

    fn cache_policy(&self) -> CachePolicy {
        let (_guard, inner) = self.get_inner();
        inner.cache_policy
    }

    fn set_cache_policy(&self, policy: CachePolicy) -> ZxResult {
        // conditions for allowing the cache policy to be set:
        // 1) vmo either has no pages committed currently or is transitioning from being cached
        // 2) vmo has no pinned pages
        // 3) vmo has no mappings
        // 4) vmo has no children (TODO)
        // 5) vmo is not a child
        let (_guard, inner) = self.get_inner_mut();
        if !inner.frames.is_empty()
            && inner.cache_policy != CachePolicy::Cached
            && policy != CachePolicy::Cached
        {
            return Err(ZxError::BAD_STATE);
        }
        inner.clear_invalild_mappings();
        if !inner.mappings.is_empty() {
            return Err(ZxError::BAD_STATE);
        }
        if inner.parent.is_some() {
            return Err(ZxError::BAD_STATE);
        }
        if inner.pin_count != 0 {
            return Err(ZxError::BAD_STATE);
        }
        if inner.cache_policy == CachePolicy::Cached && policy != CachePolicy::Cached {
            for value in inner.frames.values() {
                hal_impl::mem::frame_flush(value.frame.paddr());
            }
        }
        inner.cache_policy = policy;
        Ok(())
    }

    fn committed_pages_in_range(&self, start_idx: usize, end_idx: usize) -> usize {
        let (_guard, inner) = self.get_inner();
        inner.committed_pages_in_range(start_idx, end_idx)
    }

    fn commit_and_pin(&self, offset: usize, len: usize) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        if offset + len > inner.size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        if len == 0 {
            return Ok(());
        }
        let start_page = offset / PAGE_SIZE;
        let end_page = (offset + len).div_ceil(PAGE_SIZE);
        // Commit all pages under the lock.
        for page in start_page..end_page {
            inner.commit_page(page, MMUFlags::WRITE)?;
        }
        // Pin all pages under the same lock — no window for
        // concurrent decommit to remove the just-committed frames.
        for i in start_page..end_page {
            let frame = match inner.frames.get(&i) {
                Some(f) => f,
                None => return Err(ZxError::NOT_FOUND),
            };
            if frame.pin_count == VM_PAGE_OBJECT_MAX_PIN_COUNT {
                return Err(ZxError::UNAVAILABLE);
            }
        }
        for i in start_page..end_page {
            if let Some(frame) = inner.frames.get_mut(&i) {
                frame.pin_count += 1;
            } else {
                return Err(ZxError::NOT_FOUND);
            }
            inner.pin_count += 1;
        }
        Ok(())
    }

    fn pin(&self, offset: usize, len: usize) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        if offset + len > inner.size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        if len == 0 {
            return Ok(());
        }
        let start_page = offset / PAGE_SIZE;
        let end_page = pages(offset + len);
        for i in start_page..end_page {
            let frame = match inner.frames.get(&i) {
                Some(f) => f,
                None => return Err(ZxError::NOT_FOUND),
            };
            if frame.pin_count == VM_PAGE_OBJECT_MAX_PIN_COUNT {
                return Err(ZxError::UNAVAILABLE);
            }
        }
        for i in start_page..end_page {
            if let Some(frame) = inner.frames.get_mut(&i) {
                frame.pin_count += 1;
            } else {
                return Err(ZxError::NOT_FOUND);
            }
            inner.pin_count += 1;
        }
        Ok(())
    }

    fn has_pinned_pages(&self, offset: usize, len: usize) -> bool {
        let (_guard, inner) = self.get_inner();
        if len == 0 || offset + len > inner.size {
            return false;
        }
        let start_page = offset / PAGE_SIZE;
        let end_page = pages(offset + len);
        for i in start_page..end_page {
            if let Some(frame) = inner.frames.get(&i) {
                if frame.pin_count > 0 {
                    return true;
                }
            }
        }
        false
    }

    fn unpin(&self, offset: usize, len: usize) -> ZxResult {
        let (_guard, inner) = self.get_inner_mut();
        let end = offset.checked_add(len).ok_or(ZxError::OUT_OF_RANGE)?;
        if end > inner.size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        if len == 0 {
            return Ok(());
        }
        let start_page = offset / PAGE_SIZE;
        let end_page = pages(offset + len);
        for i in start_page..end_page {
            let frame = match inner.frames.get(&i) {
                Some(f) => f,
                None => return Err(ZxError::UNAVAILABLE),
            };
            if frame.pin_count == 0 {
                return Err(ZxError::UNAVAILABLE);
            }
        }
        if inner.pin_count == 0 {
            return Err(ZxError::UNAVAILABLE);
        }
        for i in start_page..end_page {
            if let Some(frame) = inner.frames.get_mut(&i) {
                frame.pin_count -= 1;
                inner.pin_count -= 1;
            }
        }
        Ok(())
    }

    fn is_contiguous(&self) -> bool {
        self.get_inner().1.is_contiguous()
    }

    fn is_paged(&self) -> bool {
        true
    }

    fn set_pager_backed(&self) {
        self.get_inner_mut().1.pager_backed = true;
    }

    fn is_cow_child(&self) -> bool {
        let (_guard, inner) = self.get_inner();
        matches!(inner.type_, VMOType::Snapshot)
    }

    fn has_cow_parent(&self) -> bool {
        let (_guard, inner) = self.get_inner();
        inner.parent.is_some()
    }

    fn get_attribution(&self, start_idx: usize, end_idx: usize) -> Attribution {
        let (_guard, inner) = self.get_inner();
        inner.compute_attribution(start_idx, end_idx)
    }

    fn page_is_shared(&self, page_idx: usize) -> bool {
        let (_guard, inner) = self.get_inner();
        // A page is shared if the child doesn't have its own copy.
        // If the page is not in the child's frame table, it comes
        // from the parent (shared).
        !inner.frames.contains_key(&page_idx)
    }

    fn is_pager_backed(&self) -> bool {
        self.get_inner().1.pager_backed
    }

    fn cow_parent_offset(&self) -> usize {
        self.get_inner().1.parent_offset
    }

    fn set_supplying(&self, v: bool) {
        self.get_inner_mut().1.supplying = v;
    }

    fn insert_zero_marker(&self, page_idx: usize) {
        let (_guard, inner) = self.get_inner_mut();
        // Only insert zero marker if the page has no committed frame.
        // Dropping a committed frame without invalidating PTEs would
        // leave dangling mappings pointing at freed physical memory.
        if !inner.frames.contains_key(&page_idx) {
            inner.zero_markers.insert(page_idx);
        }
    }

    fn has_zero_marker(&self, page_idx: usize) -> bool {
        let (_guard, inner) = self.get_inner();
        inner.zero_markers.contains(&page_idx)
    }

    fn range_change_unmap(&self, page_idx: usize, count: usize) {
        let (_guard, inner) = self.get_inner();
        crate::vm::vmar::for_each_live_mapping(&inner.mappings, |map| {
            map.range_change(page_idx, count, RangeChangeOp::Unmap);
        });
    }

    fn range_change_remove_write(&self, page_idx: usize, count: usize) {
        let (_guard, inner) = self.get_inner();
        crate::vm::vmar::for_each_live_mapping(&inner.mappings, |map| {
            map.range_change(page_idx, count, RangeChangeOp::RemoveWrite);
        });
    }

    fn is_page_pinned(&self, page_idx: usize) -> bool {
        let (_guard, inner) = self.get_inner();
        inner.frames.get(&page_idx).is_some_and(|f| f.pin_count > 0)
    }

    fn remove_zero_marker(&self, page_idx: usize) {
        let (_guard, inner) = self.get_inner_mut();
        inner.zero_markers.remove(&page_idx);
    }

    fn decommit_page(&self, page_idx: usize) {
        let (_guard, inner) = self.get_inner_mut();
        if let Some(state) = inner.frames.remove(&page_idx) {
            // Don't decommit pinned pages.
            if state.pin_count > 0 {
                inner.frames.insert(page_idx, state);
                return;
            }
            // Insert a zero marker so reads return zeros without
            // re-requesting from the pager.
            inner.zero_markers.insert(page_idx);
            // Unmap from all mappings. If ANY unmap deferred (mapping
            // lock contended), the frame must be HELD until the
            // deferred drain applies it — freeing it now would leave
            // a stale PTE over a PMM-reusable (re-zeroed) frame
            // (#523 sandbox-race: userspace reads-as-zeros).
            let mut deferred = false;
            crate::vm::vmar::for_each_live_mapping(&inner.mappings, |map| {
                if map.range_change(page_idx, 1, RangeChangeOp::Unmap) {
                    deferred = true;
                }
            });
            if deferred {
                crate::vm::hold_frame_for_deferred_unmaps(state.take());
            }
            // else: `state` drops here — every PTE over the frame is
            // invalidated, safe to free.
        }
    }

    fn clear_pager_backed(&self) {
        // Don't clear pager_backed — the VMO was pager-backed and
        // detached. Unsupplied pages should return errors (BAD_STATE)
        // instead of silently allocating zero frames. The pager_port
        // is already cleared so request_pages returns BAD_STATE.
        // Also clear the supplying flag.
        let (_guard, inner) = self.get_inner_mut();
        inner.supplying = false;
    }

    fn unmap_mappings(&self, start_page: usize, page_count: usize) {
        let (_guard, inner) = self.get_inner();
        crate::vm::vmar::for_each_live_mapping(&inner.mappings, |map| {
            map.range_change(start_page, page_count, RangeChangeOp::Unmap);
        });
    }

    fn shrink_parent_limit(&self, new_parent_size: usize) {
        let (_guard, inner) = self.get_inner_mut();
        // Only update parent_limit for unidirectional children.
        // Bidirectional (SNAPSHOT) children go through a hidden node
        // which manages page ownership independently.
        if !inner.type_.is_unidirectional() {
            return;
        }
        let new_limit = inner.parent_offset.saturating_add(new_parent_size);
        if new_limit < inner.parent_limit {
            inner.parent_limit = new_limit;
        }
    }

    fn set_content_boundary(&self, pages: usize) {
        let (_guard, inner) = self.get_inner_mut();
        inner.content_boundary_pages = pages;
    }

    fn as_mut_buf(&self) -> ZxResult<(YieldingMutexGuard<'_, ()>, &mut [u8])> {
        let (guard, inner) = self.get_inner_mut();
        inner.as_mut_buf().map(|(addr, size)| {
            (guard, unsafe {
                core::slice::from_raw_parts_mut(addr as *mut u8, size)
            })
        })
    }

    fn unset_contiguous(&self) {
        let (_guard, inner) = self.get_inner_mut();
        if inner.contiguous {
            inner.contiguous = false;
            for frame in inner.frames.values_mut() {
                frame.pin_count -= 1;
            }
        }
    }

    fn can_unidirectional_clone(&self) -> bool {
        let (_guard, inner) = self.get_inner();
        // Walk up the cow_pages parent chain to check:
        // 1. The root must be pager-backed.
        // 2. The immediate parent (if any) must not be hidden.
        //
        // Matches Fuchsia's VmCowPages::can_unidirectional_clone_locked:
        //   if (!is_root_source_user_pager_backed()) return false;
        //   if (parent_ && is_parent_hidden_locked()) return false;
        //   return true;

        // Check condition 2: immediate parent must not be hidden.
        if let Some(parent) = &inner.parent {
            let parent_inner = parent.borrow_inner();
            if parent_inner.type_.is_hidden() {
                return false;
            }
        }

        // Check condition 1: the root of the tree must be pager-backed.
        // Walk up the cow_pages parent chain to find the root.
        let mut root_is_pager = inner.pager_backed;
        let mut cur = inner.parent.clone();
        while let Some(vmop) = cur {
            let p = vmop.borrow_inner();
            if p.pager_backed {
                root_is_pager = true;
            }
            cur = p.parent.clone();
        }

        root_is_pager
    }
}

enum CommitResult {
    /// A reference to existing page.
    Ref(PhysAddr),
    /// A new page copied-on-write.
    /// the bool value indicate should we unmap the page after the copy
    CopyOnWrite(PhysFrame, bool),
    /// A new zero page.
    NewPage(PhysFrame),
}

impl VMObjectPagedInner {
    /// Helper function to split range into sub-ranges within pages.
    ///
    /// All covered pages will be committed implicitly.
    ///
    /// ```text
    /// VMO range:
    /// |----|----|----|----|----|
    ///
    /// buf:
    ///            [====len====]
    /// |--offset--|
    ///
    /// sub-ranges:
    ///            [===]
    ///                [====]
    ///                     [==]
    /// ```
    ///
    /// `f` is a function to process in-page ranges.
    /// It takes 2 arguments:
    /// * `paddr`: the start physical address of the in-page range.
    /// * `buf_range`: the range in view of the input buffer.
    fn for_each_page(
        &mut self,
        offset: usize,
        buf_len: usize,
        flags: MMUFlags,
        mut f: impl FnMut(PhysAddr, Range<usize>),
    ) -> ZxResult {
        let iter = BlockIter {
            begin: offset,
            end: offset + buf_len,
            block_size_log2: PAGE_SIZE_LOG2 as u8,
        };
        for block in iter {
            let paddr = self.commit_page(block.block, flags)?;
            let buf_range = block.origin_begin() - offset..block.origin_end() - offset;
            f(paddr + block.begin, buf_range);
        }
        Ok(())
    }

    fn commit_page(&mut self, page_idx: usize, flags: MMUFlags) -> ZxResult<PhysAddr> {
        let ret = match self.commit_page_internal(page_idx, flags, &Weak::new())? {
            CommitResult::Ref(paddr) => Ok(paddr),
            // #538: NewPage/CopyOnWrite are only produced for hidden
            // COW intermediates — a direct commit on such a node is a
            // tree-structure violation. Return an error (the fault
            // propagates to the accessing process) instead of
            // freezing. The transient frames must NOT be mapped.
            _ => Err(ZxError::BAD_STATE),
        };
        // force check conntiguous on each leaf node
        assert!(self.check_contig());
        ret
    }

    /// #1046/#1075: log (throttled) and signal the frames-map
    /// invariant break in `commit_page_internal`. The four unwrap
    /// sites there assume a frame exists at `page_idx` that the map
    /// lookup then fails to find — either a transient COW-tree
    /// inconsistency or map corruption. Panicking spins the CPU
    /// forever holding the tree lock (the bare-metal panic handler
    /// never returns), wedging every later tree user and cascading
    /// into the deferred-drain `Arc<VmMapping>` UAF ktraps (#1075).
    /// Returning `BAD_STATE` confines the damage: the faulting
    /// syscall fails, the offending process dies, the system lives,
    /// and this log fires every time it happens.
    fn log_frames_invariant_break(
        &self,
        site: &'static str,
        page_idx: usize,
        flags: MMUFlags,
    ) -> ZxError {
        static LOGGED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        if LOGGED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
            log::error!(
                "[frames-inv-break] site={} page_idx={} flags={:?} hidden={} pager={} has_parent={} map_len={} contains={}",
                site,
                page_idx,
                flags,
                self.type_.is_hidden(),
                self.pager_backed,
                self.parent.is_some(),
                self.frames.len(),
                self.frames.contains_key(&page_idx),
            );
        }
        ZxError::BAD_STATE
    }

    /// Commit a page recursively.
    fn commit_page_internal(
        &mut self,
        page_idx: usize,
        flags: MMUFlags,
        child: &WeakRef,
    ) -> ZxResult<CommitResult> {
        let no_parent = self.parent.is_none();
        let no_frame = !self.frames.contains_key(&page_idx);
        let out_of_range = if self.type_.is_hidden() {
            // For hidden nodes, check both size and parent_limit.
            // A page beyond parent_limit has no parent backing — it
            // should be treated as zero (not walked up to the parent).
            let beyond_size = page_idx >= self.size / PAGE_SIZE;
            let beyond_parent = self.parent.is_some()
                && self.parent_limit > 0
                && (self.parent_offset + page_idx * PAGE_SIZE) >= self.parent_limit;
            beyond_size || beyond_parent
        } else if self.parent.is_none() {
            // For merged Snapshot VMOs (no parent but parent_limit
            // retained from merge), check against parent_limit too.
            let beyond_size = page_idx >= self.size / PAGE_SIZE;
            let beyond_parent = self.parent_limit > 0
                && (self.parent_offset + page_idx * PAGE_SIZE) >= self.parent_limit;
            beyond_size || beyond_parent
        } else {
            (self.parent_offset + page_idx * PAGE_SIZE) >= self.parent_limit
        };
        let mut need_unmap = false;
        // Zero markers block parent fall-through: a zeroed-then-decommitted
        // page reads as zero without walking up to the parent chain.
        let has_zero_marker = no_frame && self.zero_markers.contains(&page_idx);
        if no_frame {
            if out_of_range || no_parent || has_zero_marker {
                // COW children reading beyond parent_limit: return
                // shared zero page without allocating. This covers:
                // - Active COW children (has parent, out of range)
                // - Merged COW children (parent=None after merge, but
                //   parent_limit still set from the merge)
                let is_cow_out_of_range = out_of_range
                    && !flags.contains(MMUFlags::WRITE)
                    && !self.type_.is_hidden()
                    && (self.parent.is_some() || matches!(self.type_, VMOType::Snapshot));
                if is_cow_out_of_range {
                    static ZERO_PAGE: spin::Lazy<Option<PhysFrame>> =
                        spin::Lazy::new(PhysFrame::new_zero);
                    return match ZERO_PAGE.as_ref() {
                        Some(zp) => Ok(CommitResult::Ref(zp.paddr())),
                        None => Err(ZxError::NO_MEMORY),
                    };
                }
                // For root VMOs (no parent, not a COW child), accessing
                // beyond the VMO size is OUT_OF_RANGE — don't allocate
                // zero pages past the end.
                if out_of_range && no_parent && !self.type_.is_hidden() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                // Pager-backed VMOs: don't auto-allocate zero frames for
                // uncommitted pages. Return SHOULD_WAIT so the caller
                // can send a page request to the pager and wait for
                // supply_pages. Without this, the pager demand-paging
                // mechanism is bypassed and tests hang because the port
                // never receives a page request.
                // Pager-backed VMOs: don't auto-allocate zero frames for
                // unsupplied pages on READ. Return SHOULD_WAIT so the
                // caller can request pages from the pager. WRITE is
                // allowed — it allocates frames normally (the pager
                // tracks dirty state separately).
                // Zero markers: return zero page reference for reads
                // without allocating a frame. The zero marker stays in
                // place so the page continues to count as "zero" for
                // attribution. Only writes allocate a real frame.
                if has_zero_marker && !flags.contains(MMUFlags::WRITE) {
                    static ZERO_PAGE_ZM: spin::Lazy<Option<PhysFrame>> =
                        spin::Lazy::new(PhysFrame::new_zero);
                    return match ZERO_PAGE_ZM.as_ref() {
                        Some(zp) => Ok(CommitResult::Ref(zp.paddr())),
                        None => Err(ZxError::NO_MEMORY),
                    };
                }
                // Unbounded VMOs: pages beyond the content boundary
                // (stream_size) return zeros without pager requests.
                // Matches Fuchsia where pages beyond stream_size on an
                // unbounded VMO are implicitly zero (untracked).
                if page_idx >= self.content_boundary_pages && !flags.contains(MMUFlags::WRITE) {
                    static ZERO_PAGE_UNTRACKED: spin::Lazy<Option<PhysFrame>> =
                        spin::Lazy::new(PhysFrame::new_zero);
                    return match ZERO_PAGE_UNTRACKED.as_ref() {
                        Some(zp) => Ok(CommitResult::Ref(zp.paddr())),
                        None => Err(ZxError::NO_MEMORY),
                    };
                }
                if self.pager_backed
                    && !self.supplying
                    && !has_zero_marker
                    && !flags.contains(MMUFlags::WRITE)
                {
                    return Err(ZxError::SHOULD_WAIT);
                }
                let target_frame = PhysFrame::new_zero().ok_or(ZxError::NO_MEMORY)?;
                if self.type_.is_hidden() {
                    // Hidden nodes return a temporary zero page without
                    // storing a frame. Keep the zero marker so the
                    // sibling child also sees zero at this offset.
                    return Ok(CommitResult::NewPage(target_frame));
                }
                // Leaf node: the zero marker is replaced by a real
                // (zero-filled) frame in the local frames map.
                if has_zero_marker {
                    self.zero_markers.remove(&page_idx);
                }
                self.frames.insert(page_idx, PageState::new(target_frame));
                crate::vm::vmar::for_each_live_mapping(&self.mappings, |map| {
                    map.range_change(page_idx, 1, RangeChangeOp::Unmap);
                });
            } else {
                // Walk up to parent to find or allocate the page.
                let parent = self.parent.as_ref().unwrap().borrow_inner_mut();
                let parent_idx = page_idx + self.parent_offset / PAGE_SIZE;
                let parent_flags = flags;
                match parent.commit_page_internal(parent_idx, parent_flags, &self.self_ref)? {
                    CommitResult::NewPage(frame) if !self.type_.is_hidden() => {
                        if !flags.contains(MMUFlags::WRITE) {
                            // Before returning zeros, check if the sibling
                            // child of our hidden parent has a committed
                            // page. This handles pager VMOs where
                            // supply_pages wrote to the root after clone.
                            // Only check sibling pages for pager-backed
                            // trees. For regular COW clones, siblings must
                            // NOT share pages (COW isolation).
                            if parent.type_.is_hidden() {
                                let (_, sibling_weak) =
                                    parent.type_.get_tag_and_other(&self.self_ref);
                                if let Some(sibling_arc) = sibling_weak.upgrade() {
                                    {
                                        let sib = sibling_arc.borrow_inner();
                                        if sib.pager_backed {
                                            let sib_off = sib.parent_offset / PAGE_SIZE;
                                            if parent_idx >= sib_off {
                                                let sib_idx = parent_idx - sib_off;
                                                if sib_idx < sib.size / PAGE_SIZE {
                                                    if let Some(page) = sib.frames.get(&sib_idx) {
                                                        drop(frame);
                                                        return Ok(CommitResult::Ref(
                                                            page.frame.paddr(),
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            drop(frame);
                            static ZERO_PAGE_NP: spin::Lazy<Option<PhysFrame>> =
                                spin::Lazy::new(PhysFrame::new_zero);
                            return match ZERO_PAGE_NP.as_ref() {
                                Some(zp) => Ok(CommitResult::Ref(zp.paddr())),
                                None => Err(ZxError::NO_MEMORY),
                            };
                        }
                        // For WRITE in a pager tree: if the sibling
                        // (root pager VMO) has the page committed,
                        // copy its data into the new frame before
                        // storing. This ensures COW fork gets real
                        // pager data instead of zeros for pages
                        // supplied after clone creation.
                        if self.in_pager_tree && parent.type_.is_hidden() {
                            let (_, sibling_weak) = parent.type_.get_tag_and_other(&self.self_ref);
                            if let Some(sibling_arc) = sibling_weak.upgrade() {
                                let sib = sibling_arc.borrow_inner();
                                if sib.pager_backed {
                                    let sib_off = sib.parent_offset / PAGE_SIZE;
                                    if parent_idx >= sib_off {
                                        let sib_idx = parent_idx - sib_off;
                                        if sib_idx < sib.size / PAGE_SIZE {
                                            if let Some(sib_page) = sib.frames.get(&sib_idx) {
                                                // Copy sibling's data to our new frame.
                                                hal_impl::mem::pmem_copy(
                                                    frame.paddr(),
                                                    sib_page.frame.paddr(),
                                                    PAGE_SIZE,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        self.frames.insert(page_idx, PageState::new(frame));
                    }
                    CommitResult::CopyOnWrite(frame, unmap) => {
                        // Hidden nodes pass CopyOnWrite through without
                        // inserting — no intermediate copies. The frame
                        // goes directly to the requesting leaf.
                        if self.type_.is_hidden() && !self.contiguous {
                            return Ok(CommitResult::CopyOnWrite(frame, unmap));
                        }
                        let mut new_frame = PageState::new(frame);
                        if self.contiguous {
                            if let Some(par_frame) = parent.frames.get_mut(&parent_idx) {
                                par_frame.swap(&mut new_frame);
                            }
                            let sibling = parent.type_.get_tag_and_other(&self.self_ref).1;
                            if let Some(arc_sibling) = sibling.upgrade() {
                                {
                                    let sibling_inner = arc_sibling.borrow_inner();
                                    sibling_inner.range_change(
                                        parent_idx * PAGE_SIZE,
                                        (parent_idx + 1) * PAGE_SIZE,
                                        RangeChangeOp::Unmap,
                                    );
                                }
                            }
                        } else {
                            // Always unmap when inserting a new frame via
                            // CopyOnWrite. Even if the parent's unmap flag
                            // is false (page was migrated, not copied), this
                            // leaf may have existing PTEs (from a prior Ref
                            // mapping or slice sharing) that point to the
                            // old physical page. Without unmapping, those
                            // PTEs become stale.
                            need_unmap = true;
                        }
                        self.frames.insert(page_idx, new_frame);
                    }
                    CommitResult::Ref(paddr)
                        if self.type_.is_unidirectional()
                            && flags.contains(MMUFlags::WRITE)
                            && child.strong_count() > 0 =>
                    {
                        // A child is walking through this unidirectional
                        // node to reach the root. Don't fork here — pass
                        // the Ref through so the requesting leaf does the
                        // COW fork. Without this, every intermediate
                        // unidirectional node in the chain would fork a
                        // local copy, inflating populated_bytes.
                        return Ok(CommitResult::Ref(paddr));
                    }
                    CommitResult::Ref(paddr)
                        if self.type_.is_unidirectional() && flags.contains(MMUFlags::WRITE) =>
                    {
                        // Unidirectional child writing to a parent page:
                        // COW-fork into a local copy. This is the leaf
                        // node (child is Weak::new from commit_page).
                        let new_frame = PhysFrame::new().ok_or(ZxError::NO_MEMORY)?;
                        hal_impl::mem::pmem_copy(new_frame.paddr(), paddr, PAGE_SIZE);
                        self.frames.insert(page_idx, PageState::new(new_frame));
                    }
                    CommitResult::Ref(paddr) if flags.contains(MMUFlags::WRITE) => {
                        // A COW participant (hidden node or snapshot child)
                        // received a Ref from a non-hidden parent (e.g.,
                        // pager root). For WRITE access, we must copy the
                        // page locally to maintain COW isolation — writing
                        // through the Ref would corrupt the parent's page
                        // and violate snapshot semantics.
                        //
                        // Hidden nodes: the copy goes into self.frames so
                        // the COW fork logic below (line ~1088) can handle
                        // distribution to the requesting child.
                        //
                        // Snapshot children: the copy becomes a private
                        // page owned by this VMO.
                        let new_frame = PhysFrame::new().ok_or(ZxError::NO_MEMORY)?;
                        hal_impl::mem::pmem_copy(new_frame.paddr(), paddr, PAGE_SIZE);
                        self.frames.insert(page_idx, PageState::new(new_frame));
                    }
                    r => return Ok(r),
                }
            }
        }
        // Now the page must hit on this VMO.
        let (_child_tag, other_child) = self.type_.get_tag_and_other(child);
        if self.type_.is_hidden() {
            let arc_other = other_child.upgrade();
            let in_range = arc_other.as_ref().is_some_and(|o| {
                let other_inner = o.borrow_inner();
                let start = other_inner.parent_offset / PAGE_SIZE;
                let end = other_inner.parent_limit / PAGE_SIZE;
                page_idx >= start && page_idx < end
            });
            if !in_range {
                if flags.contains(MMUFlags::WRITE) {
                    // The other child can't see this page.  Check whether
                    // the requesting child's subtree has multiple viewers
                    // (share_count > 0).  If so, copy instead of migrate
                    // so that other nodes in the subtree still find the
                    // original page here.
                    let Some(frame) = self.frames.get_mut(&page_idx) else {
                        return Err(self.log_frames_invariant_break(
                            "hidden-exclusive-write",
                            page_idx,
                            flags,
                        ));
                    };
                    if frame.share_count == 0 {
                        // Truly exclusive — migrate the frame out.
                        let Some(target_state) = self.frames.remove(&page_idx) else {
                            return Err(self.log_frames_invariant_break(
                                "hidden-exclusive-write-remove",
                                page_idx,
                                flags,
                            ));
                        };
                        return Ok(CommitResult::CopyOnWrite(target_state.take(), need_unmap));
                    }
                    // Shared within requesting subtree — copy, keep original.
                    let target = PhysFrame::new().ok_or(ZxError::NO_MEMORY)?;
                    hal_impl::mem::pmem_copy(target.paddr(), frame.frame.paddr(), PAGE_SIZE);
                    frame.share_count -= 1;
                    return Ok(CommitResult::CopyOnWrite(target, true));
                }
                // READ: return reference, don't migrate.
                let Some(frame) = self.frames.get(&page_idx) else {
                    return Err(self.log_frames_invariant_break(
                        "hidden-exclusive-read",
                        page_idx,
                        flags,
                    ));
                };
                return Ok(CommitResult::Ref(frame.frame.paddr()));
            } else if need_unmap {
                if let Some(ref arc_other) = arc_other {
                    arc_other.borrow_inner().range_change(
                        page_idx * PAGE_SIZE,
                        (1 + page_idx) * PAGE_SIZE,
                        RangeChangeOp::Unmap,
                    );
                }
            }
        }
        if need_unmap {
            crate::vm::vmar::for_each_live_mapping(&self.mappings, |map| {
                map.range_change(page_idx, 1, RangeChangeOp::Unmap);
            });
        }
        let Some(frame) = self.frames.get_mut(&page_idx) else {
            // #1046: the entry snapshot said this page was present
            // (no_frame == false), yet the map no longer finds it —
            // observed under KVM parallelism as the boot-killing
            // `frames.get_mut(..).unwrap()` panic. Return instead of
            // panicking: see log_frames_invariant_break.
            return Err(self.log_frames_invariant_break("main", page_idx, flags));
        };
        // COW fork: when a child writes to a shared page in a hidden node,
        // create a private copy for the writer and tag the original so
        // the other child exclusively owns it.
        if self.type_.is_hidden() && flags.contains(MMUFlags::WRITE) {
            let (_child_tag, _) = self.type_.get_tag_and_other(child);
            if frame.share_count == 0 {
                // Last viewer — migrate the frame out.
                let Some(target_state) = self.frames.remove(&page_idx) else {
                    return Err(self.log_frames_invariant_break(
                        "cow-fork-migrate",
                        page_idx,
                        flags,
                    ));
                };
                return Ok(CommitResult::CopyOnWrite(target_state.take(), need_unmap));
            }
            // Shared — create a copy for the writer, keep original.
            let target_frame = PhysFrame::new().ok_or(ZxError::NO_MEMORY)?;
            hal_impl::mem::pmem_copy(target_frame.paddr(), frame.frame.paddr(), PAGE_SIZE);
            frame.share_count -= 1;
            return Ok(CommitResult::CopyOnWrite(target_frame, true));
        }
        // Read access or non-hidden: return reference.
        Ok(CommitResult::Ref(frame.frame.paddr()))
    }

    /// Decommit a page: remove its frame (returned to the caller —
    /// the caller is responsible for releasing it only after the
    /// mappings' unmaps have applied) and insert a zero marker for
    /// pager-backed VMOs so reads return zeros instead of triggering
    /// SHOULD_WAIT. The marker is inserted even when no frame exists
    /// (the page may already have been removed by a detach's
    /// clean-page decommit) — matching the pre-refactor semantics
    /// (Rust Pager.DecommitOnDetachTestVmo).
    fn decommit(&mut self, page_idx: usize) -> Option<PageState> {
        let state = self.frames.remove(&page_idx);
        if self.pager_backed {
            self.zero_markers.insert(page_idx);
        }
        state
    }

    fn range_change(&self, parent_offset: usize, parent_limit: usize, op: RangeChangeOp) {
        let mut start = self.parent_offset.max(parent_offset);
        let mut end = self.parent_limit.min(parent_limit);
        if start >= end {
            return;
        }
        start -= self.parent_offset;
        end -= self.parent_offset;
        crate::vm::vmar::for_each_live_mapping(&self.mappings, |map| {
            map.range_change(pages(start), pages(end) - pages(start), op);
        });
        if let VMOType::Hidden { left, right, .. } = &self.type_ {
            for child in &[left, right] {
                let child = child.upgrade().unwrap();
                child.borrow_inner().range_change(start, end, op);
            }
        }
    }

    /// Count committed pages of the VMO.
    fn committed_pages_in_range(&self, start_idx: usize, end_idx: usize) -> usize {
        let pages = self.size / PAGE_SIZE;
        // Clamp range to VMO bounds instead of panicking — callers may
        // pass stale sizes when VMO has been resized or is zero-length.
        if pages == 0 || start_idx >= pages {
            return 0;
        }
        let end_idx = end_idx.min(pages);
        // Fast path: with no parent there is nothing to fall through
        // to, so the answer is exactly the number of committed frames
        // in the range. Walking every page index made this O(VMO size):
        // a 1 GiB mostly-empty VMO cost ~1.3 s per call under TCG, and
        // ZX_INFO_PROCESS_VMOS / attribution queries call it for every
        // VMO of a process (#523 D2 multi-second stalls).
        if self.parent.is_none() {
            return self.frames.range(start_idx..end_idx).count();
        }
        let mut count = 0;
        for i in start_idx..end_idx {
            if self.frames.contains_key(&i) {
                count += 1;
                continue;
            }
            // Zero markers represent decommitted-but-zeroed pages:
            // they use no memory and block parent fall-through.
            if self.zero_markers.contains(&i) {
                continue;
            }
            if self.parent_limit <= i * PAGE_SIZE {
                continue;
            }
            // Walk up the parent chain using parent_limit-based
            // termination (matching Fuchsia's walk semantics).
            let mut current = self.parent.clone();
            let mut current_idx = i + self.parent_offset / PAGE_SIZE;
            while let Some(vmop) = current {
                let inner = vmop.borrow_inner();
                // Zero markers in ancestors also block the walk.
                if inner.zero_markers.contains(&current_idx) {
                    break;
                }
                if inner.frames.contains_key(&current_idx) {
                    count += 1;
                    break;
                }
                if inner.parent_limit == 0 {
                    break;
                }
                let next = current_idx + inner.parent_offset / PAGE_SIZE;
                if next * PAGE_SIZE >= inner.parent_limit {
                    break;
                }
                current_idx = next;
                current = inner.parent.clone();
            }
        }
        count
    }

    /// Returns `true` if any ancestor in the parent chain has a
    /// committed page at `page_idx` (translated through parent_offset).
    /// This is used by the zero operation to decide whether decommitting
    /// a page would expose non-zero parent content.
    #[allow(dead_code)]
    fn parent_has_page(&self, page_idx: usize) -> bool {
        if self.parent.is_none() {
            return false;
        }
        if page_idx * PAGE_SIZE + self.parent_offset >= self.parent_limit {
            return false;
        }
        let mut current = self.parent.clone();
        let mut current_idx = page_idx + self.parent_offset / PAGE_SIZE;
        while let Some(vmop) = current {
            let inner = vmop.borrow_inner();
            // Zero markers in ancestors block the walk — the ancestor
            // zeroed this page, so no non-zero content is visible.
            if inner.zero_markers.contains(&current_idx) {
                return false;
            }
            if inner.frames.contains_key(&current_idx) {
                return true;
            }
            if inner.parent_limit == 0 {
                return false;
            }
            let next = current_idx + inner.parent_offset / PAGE_SIZE;
            if next * PAGE_SIZE >= inner.parent_limit {
                return false;
            }
            current_idx = next;
            current = inner.parent.clone();
        }
        false
    }

    /// Remove one child and contract hidden node.
    ///
    /// ```text
    ///    |         |
    ///    H         |
    ///   / \    =>  |
    ///  A   B       B
    ///  ^remove
    /// ```
    /// Remove a dying child from this hidden node, merging frames to
    /// the surviving sibling.
    ///
    /// Returns Arcs that must be dropped AFTER the caller releases the
    /// clone-tree lock. Dropping them while the lock is held would
    /// trigger cascading `VMObjectPaged::drop` calls that try to
    /// re-acquire the same non-reentrant lock → deadlock.
    fn remove_child(&mut self, child: &WeakRef) -> DeferredDrops {
        // a child slice do not have to belong to a hidden parent
        if !self.type_.is_hidden() {
            return DeferredDrops::default();
        }
        let (tag, other_child) = self.type_.get_tag_and_other(child);
        // If the other child is already dropped (concurrent destruction
        // race), there's no surviving child to merge into. Just let the
        // hidden node's frames be freed when it's dropped.
        let Some(arc_child) = other_child.upgrade() else {
            return DeferredDrops::default();
        };
        let surviving = arc_child.borrow_inner_mut();
        let start = surviving.parent_offset / PAGE_SIZE;
        let end = surviving.parent_limit / PAGE_SIZE;

        // Merge frames to the surviving child.
        for (key, mut value) in core::mem::take(&mut self.frames) {
            if key < start || key >= end {
                continue;
            }
            if self.contiguous && !surviving.contiguous && value.pin_count >= 1 {
                value.pin_count -= 1;
            }
            let idx = key - start;
            // Don't merge a frame into a slot that has a zero marker —
            // the zero marker takes precedence (the child zeroed that page).
            if surviving.zero_markers.contains(&idx) {
                continue;
            }
            if !surviving.frames.contains_key(&idx) && value.tag != tag.negate() {
                value.tag = PageStateTag::Owned;
                // After merge, set share_count based on whether the page
                // is visible to multiple children of the surviving node.
                // If the surviving node is a hidden node, check if both
                // children's ranges include this page index. If so,
                // share_count = 1 (shared by 2); otherwise 0 (private).
                // For leaf nodes, share_count = 0 (no descendants).
                value.share_count = if let VMOType::Hidden { left, right, .. } = &surviving.type_ {
                    let in_left = left.upgrade().is_some_and(|l| {
                        let li = l.borrow_inner();
                        let ls = li.parent_offset / PAGE_SIZE;
                        let le = li.parent_limit / PAGE_SIZE;
                        idx >= ls && idx < le && !li.frames.contains_key(&(idx - ls))
                    });
                    let in_right = right.upgrade().is_some_and(|r| {
                        let ri = r.borrow_inner();
                        let rs = ri.parent_offset / PAGE_SIZE;
                        let re = ri.parent_limit / PAGE_SIZE;
                        idx >= rs && idx < re && !ri.frames.contains_key(&(idx - rs))
                    });
                    if in_left && in_right {
                        1
                    } else {
                        0
                    }
                } else {
                    0
                };
                surviving.frames.insert(idx, value);
            }
        }

        // Transfer zero markers from the hidden node to the surviving
        // child.  A marker in the hidden node means the dying child (or
        // the hidden node itself) zeroed that page; the surviving child
        // must inherit the marker so it doesn't see stale ancestor data.
        for marker_key in core::mem::take(&mut self.zero_markers) {
            if marker_key < start || marker_key >= end {
                continue;
            }
            let idx = marker_key - start;
            // Only transfer if the surviving child doesn't already have
            // a committed frame there (a frame takes precedence).
            if !surviving.frames.contains_key(&idx) {
                surviving.zero_markers.insert(idx);
            }
        }

        // Connect surviving child to my parent.
        surviving.parent_offset += self.parent_offset;
        surviving.parent_limit += self.parent_offset;
        let surviving_offset = surviving.parent_offset;
        let surviving_limit = surviving.parent_limit;

        // #943: upgraded child Arcs must NOT drop inside the locked
        // region. A concurrent teardown on another CPU can make an
        // upgrade the child's last reference — dropping it here would
        // run the child's VMObjectPaged::drop → get_inner_mut on the
        // tree lock this call chain already holds: a re-entrant
        // deadlock (observed as [mutex-stuck] held-by-own-cpu with
        // the executor frozen mid-poll, ~7/8 fuchsia-bringup boots).
        // Collect every upgrade for deferred drop after unlock.
        let mut deferred_upgrades: DeferredDrops = Vec::new();
        if let Some(parent) = &self.parent {
            let parent_inner = parent.borrow_inner_mut();
            // Only call replace_child on hidden parents — non-hidden
            // parents (e.g., pager root for unidirectional children)
            // don't track children via left/right.
            if parent_inner.type_.is_hidden() {
                parent_inner.replace_child(
                    &self.self_ref,
                    self.owner,
                    other_child,
                    Some((surviving_offset, surviving_limit)),
                    &mut deferred_upgrades,
                );
            }
            // After replacing the child, clean up stale intermediate COW
            // copies in the parent (grandparent of the dying child).
            if parent_inner.type_.is_hidden() {
                Self::cleanup_stale_cow_copies(parent_inner, &mut deferred_upgrades);
            }
        }
        // Re-borrow to set parent.
        let surviving = arc_child.borrow_inner_mut();
        // Take the old parent Arc from the surviving child before
        // overwriting. It will be dropped after the lock is released.
        let old_parent = surviving.parent.take();
        surviving.parent = self.parent.take();

        // If the surviving child now has no parent, zero markers are
        // unnecessary — there's no ancestor content to block.
        if surviving.parent.is_none() {
            surviving.zero_markers.clear();
        }

        // Return Arcs for deferred drop outside the lock scope.
        // `arc_child` keeps the surviving child alive while we borrow
        // its inner. If the surviving child's handle was already closed
        // on another CPU, dropping `arc_child` would trigger its
        // VMObjectPaged::drop which needs the tree lock — deadlock.
        let mut deferred = Vec::with_capacity(2);
        deferred.push(arc_child);
        if let Some(p) = old_parent {
            deferred.push(p);
        }
        deferred.extend(deferred_upgrades);
        deferred
    }

    /// Remove intermediate COW copies whose split tags point to a child
    /// that can no longer see them (out of range). For each such frame,
    /// remove it from this node and reset the parent's corresponding
    /// frame tag to Owned (if the parent has one with the opposite tag).
    ///
    /// #943: `deferred` collects the upgraded child Arcs so they drop
    /// after the tree lock is released — dropping an upgrade inline can
    /// run the child's Drop on this call chain and re-enter the lock.
    fn cleanup_stale_cow_copies(inner: &mut VMObjectPagedInner, deferred: &mut DeferredDrops) {
        if !inner.type_.is_hidden() {
            return;
        }
        let (left_start, left_end, right_start, right_end) = {
            if let VMOType::Hidden { left, right, .. } = &inner.type_ {
                let ls = left
                    .upgrade()
                    .map(|a| {
                        let c = a.borrow_inner();
                        let r = (c.parent_offset / PAGE_SIZE, c.parent_limit / PAGE_SIZE);
                        deferred.push(a);
                        r
                    })
                    .unwrap_or((0, 0));
                let rs = right
                    .upgrade()
                    .map(|a| {
                        let c = a.borrow_inner();
                        let r = (c.parent_offset / PAGE_SIZE, c.parent_limit / PAGE_SIZE);
                        deferred.push(a);
                        r
                    })
                    .unwrap_or((0, 0));
                (ls.0, ls.1, rs.0, rs.1)
            } else {
                return;
            }
        };
        // Collect indices of stale frames to remove.
        let mut to_remove = alloc::vec::Vec::new();
        for (&idx, frame) in inner.frames.iter() {
            match frame.tag {
                PageStateTag::LeftSplit => {
                    // Split to left child. If left child can't see this
                    // page (out of range), the split is stale.
                    if idx < left_start || idx >= left_end {
                        to_remove.push(idx);
                    }
                }
                PageStateTag::RightSplit => {
                    // Split to right child. If right child can't see
                    // this page, the split is stale.
                    if idx < right_start || idx >= right_end {
                        to_remove.push(idx);
                    }
                }
                PageStateTag::Owned => {}
            }
        }
        // Remove stale frames and un-tag parent frames.
        for idx in to_remove {
            let _removed = inner.frames.remove(&idx);
            // Try to un-tag the corresponding parent frame.
            if let Some(ref parent) = inner.parent {
                let parent_idx = idx + inner.parent_offset / PAGE_SIZE;
                let p = parent.borrow_inner_mut();
                if let Some(parent_frame) = p.frames.get_mut(&parent_idx) {
                    // The parent frame should have the opposite split
                    // tag. Reset it to Owned so both children of the
                    // parent can see it again.
                    if parent_frame.tag.is_split() {
                        parent_frame.tag = PageStateTag::Owned;
                    }
                }
            }
        }
    }

    /// Create a snapshot child VMO.
    fn create_child(
        &mut self,
        offset: usize,
        len: usize,
        lock_ref: &Arc<YieldingMutex<()>>,
    ) -> ZxResult<Arc<VMObjectPaged>> {
        // clone contiguous vmo is no longer permitted
        // https://fuchsia.googlesource.com/fuchsia/+/e6b4c6751bbdc9ed2795e81b8211ea294f139a45
        if self.is_contiguous() {
            return Err(ZxError::INVALID_ARGS);
        }
        if self.cache_policy != CachePolicy::Cached || self.pin_count != 0 {
            return Err(ZxError::BAD_STATE);
        }
        // Check for overflow in accumulated parent offsets.
        // Walk up the parent chain to compute the total offset from
        // the root VMO. If adding this child's offset overflows,
        // reject with INVALID_ARGS.
        {
            let mut total = offset.checked_add(self.parent_offset);
            let mut cur = self.parent.clone();
            while let (Some(t), Some(vmop)) = (total, cur) {
                let inner = vmop.borrow_inner();
                total = t.checked_add(inner.parent_offset);
                cur = inner.parent.clone();
            }
            if total.is_none() {
                return Err(ZxError::INVALID_ARGS);
            }
        }
        // #538 + review: validate parent membership BEFORE constructing
        // the child/hidden VMOs and before moving frames/zero_markers
        // out of self. Returning an error after construction would drop
        // the temporaries, whose Drop re-acquires this tree's
        // already-held, non-reentrant lock — a self-deadlock instead of
        // BAD_STATE — and self's page state would already be moved out.
        if let Some(parent) = self.parent.as_ref() {
            let parent_inner = parent.borrow_inner_mut();
            if let VMOType::Hidden { left, right, .. } = &parent_inner.type_ {
                if !left.ptr_eq(&self.self_ref) && !right.ptr_eq(&self.self_ref) {
                    // The parent does not list this VMO as a child —
                    // the COW tree is already inconsistent.
                    return Err(ZxError::BAD_STATE);
                }
            }
            // Non-hidden parents (e.g. pager roots with unidirectional
            // children) don't track children via left/right — allowed.
        }
        // Track whether this clone tree is pager-backed.
        let is_pager_tree = self.pager_backed || self.in_pager_tree;
        // create child VMO
        let child = VMObjectPaged::wrap(
            VMObjectPagedInner {
                owner: new_owner_id(),
                type_: VMOType::Snapshot,
                parent: None, // set later
                parent_offset: offset,
                parent_limit: offset.saturating_add(len).min(self.size),
                size: len,
                frames: BTreeMap::new(),
                zero_markers: BTreeSet::new(),
                mappings: Vec::new(),
                cache_policy: CachePolicy::Cached,
                contiguous: false,
                pager_backed: false,
                in_pager_tree: is_pager_tree,
                content_boundary_pages: usize::MAX,
                supplying: false,
                self_ref: Default::default(),
                pin_count: 0,
            },
            Some(lock_ref.clone()),
        );
        // construct a hidden VMO as shared parent
        let hidden = VMObjectPaged::wrap(
            VMObjectPagedInner {
                owner: self.owner,
                type_: VMOType::Hidden {
                    left: self.self_ref.clone(),
                    right: Arc::downgrade(&child),
                },
                parent: self.parent.clone(),
                parent_offset: self.parent_offset,
                parent_limit: self.parent_limit,
                size: self.size,
                frames: core::mem::take(&mut self.frames),
                zero_markers: core::mem::take(&mut self.zero_markers),
                mappings: Vec::new(),
                cache_policy: CachePolicy::Cached,
                contiguous: self.contiguous,
                pager_backed: false,
                in_pager_tree: is_pager_tree,
                content_boundary_pages: usize::MAX,
                supplying: false,
                self_ref: Default::default(),
                pin_count: self.pin_count,
            },
            Some(lock_ref.clone()),
        );
        // update parent's child reference (hidden parents only)
        if let Some(parent) = self.parent.take() {
            let parent_inner = parent.borrow_inner_mut();
            if let VMOType::Hidden { left, right, .. } = &mut parent_inner.type_ {
                if left.ptr_eq(&self.self_ref) {
                    *left = Arc::downgrade(&hidden);
                } else if right.ptr_eq(&self.self_ref) {
                    *right = Arc::downgrade(&hidden);
                } else {
                    // Unreachable after the upfront membership
                    // validation above — kept as a logged skip rather
                    // than an error return: returning here would drop
                    // the hidden/child temporaries while the tree lock
                    // is held (self-deadlock). The stale Weak fails to
                    // upgrade later, degrading instead of freezing.
                    error!("[vmo] create_child: parent does not list the child after validation");
                }
            }
            // Non-hidden parents (e.g., pager root for unidirectional
            // children) don't track children via left/right — skip.
        }
        // update children's parent
        self.parent = Some(hidden.clone());
        self.parent_offset = 0;
        self.parent_limit = self.size;
        child.borrow_inner_mut().parent = Some(hidden.clone());
        // Increment share_count for pages visible to the new child.
        {
            let child_start = offset / PAGE_SIZE;
            let child_end = (offset + len).min(self.size) / PAGE_SIZE;
            let h = hidden.borrow_inner_mut();
            for idx in child_start..child_end {
                if let Some(page) = h.frames.get_mut(&idx) {
                    page.share_count += 1;
                }
            }
            // Also walk up ancestors for pages NOT in the hidden node.
            // For each page in the child's range that doesn't have a
            // local frame in `h`, walk up the parent chain to find the
            // ancestor that owns the page and increment its share_count
            // there. This mirrors decrement_parent_share_counts.
            //
            // Stop at non-hidden parents — they don't participate in
            // bidirectional COW share_count tracking.
            if h.parent.is_some() {
                let h_off = h.parent_offset / PAGE_SIZE;
                for idx in child_start..child_end {
                    // Skip pages with local frames in the hidden node —
                    // those shadow any ancestor version.
                    if h.frames.contains_key(&idx) {
                        continue;
                    }
                    // Skip pages blocked by zero markers. Zero markers
                    // from `self` were moved into the hidden node `h`
                    // via core::mem::take. A zero marker means neither
                    // `self` nor the new child can see the ancestor page,
                    // so no additional viewer is added.
                    if h.zero_markers.contains(&idx) {
                        continue;
                    }
                    let mut cur = h.parent.clone();
                    let mut cur_idx = idx + h_off;
                    while let Some(vmop) = cur {
                        let inner = vmop.borrow_inner_mut();
                        if !inner.type_.is_hidden() {
                            break;
                        }
                        if let Some(page) = inner.frames.get_mut(&cur_idx) {
                            page.share_count += 1;
                            break;
                        }
                        if inner.parent_limit == 0 || inner.parent.is_none() {
                            break;
                        }
                        let next = cur_idx + inner.parent_offset / PAGE_SIZE;
                        if next * PAGE_SIZE >= inner.parent_limit {
                            break;
                        }
                        cur_idx = next;
                        cur = inner.parent.clone();
                    }
                }
            }
        }
        // update mappings, for COW, remove write flags in PageTable
        crate::vm::vmar::for_each_live_mapping(&self.mappings, |map| {
            map.range_change(pages(offset), pages(len), RangeChangeOp::RemoveWrite);
        });
        Ok(child)
    }

    /// Create a unidirectional clone (SNAPSHOT_MODIFIED on pager root).
    ///
    /// The child hangs directly under the parent — no hidden node is
    /// created. Unmodified pages read through to the parent; only
    /// pages the child writes are COW-forked into the child's frames.
    ///
    /// The parent keeps all its pages and mappings (no RemoveWrite).
    /// This matches Fuchsia's unidirectional clone path in
    /// `CreateCloneLocked` / `CloneChildLocked`, including the
    /// `FindParentAndRangeForCloneLocked` walk-up that hangs the
    /// new child as high as possible in the tree.
    fn create_child_unidirectional(
        &mut self,
        offset: usize,
        len: usize,
        lock_ref: &Arc<YieldingMutex<()>>,
    ) -> ZxResult<Arc<VMObjectPaged>> {
        if self.cache_policy != CachePolicy::Cached || self.pin_count != 0 {
            return Err(ZxError::BAD_STATE);
        }
        // Walk up the parent chain to find the best parent for the
        // new child, matching Fuchsia's FindParentAndRangeForCloneLocked.
        // The child is hung as high as possible — we only stop when an
        // ancestor owns pages in the child's visible range.
        //
        // `cur_offset` = child's offset within current candidate parent.
        // `vis_limit` = visible LENGTH (bytes) the child can see.
        // Both match Fuchsia's `offset` and `parent_limit` variables.
        let mut cur_offset = offset;
        let mut vis_limit = if self.size > offset {
            len.min(self.size - offset)
        } else {
            0
        };
        let mut target: Arc<VMObjectPaged> = self.self_ref.upgrade().unwrap();
        loop {
            let (has_owned, next_parent_arc, par_offset, par_limit) = {
                let cur_inner = target.borrow_inner();
                // Check owned pages in [cur_offset, cur_offset + vis_limit).
                let start_pg = cur_offset / PAGE_SIZE;
                let end_pg = (cur_offset + vis_limit).div_ceil(PAGE_SIZE);
                let has_owned = if end_pg > start_pg {
                    cur_inner
                        .frames
                        .keys()
                        .any(|&k| k >= start_pg && k < end_pg)
                        || cur_inner
                            .zero_markers
                            .iter()
                            .any(|&k| k >= start_pg && k < end_pg)
                } else {
                    false
                };
                let next = cur_inner.parent.clone();
                (
                    has_owned,
                    next,
                    cur_inner.parent_offset,
                    cur_inner.parent_limit,
                )
            };
            if has_owned || vis_limit == 0 {
                break;
            }
            let Some(next_parent) = next_parent_arc else {
                break;
            };
            {
                let next_inner = next_parent.borrow_inner();
                if next_inner.type_.is_hidden() {
                    break;
                }
            }
            // Fuchsia: parent_limit = ClampedLimit(offset, parent_limit, cur.parent_limit_)
            //        = min(parent_limit, cur.parent_limit_ - offset)
            // Then:   offset += cur.parent_offset_
            vis_limit = if par_limit > cur_offset {
                vis_limit.min(par_limit - cur_offset)
            } else {
                0
            };
            cur_offset += par_offset;
            target = next_parent;
        }
        let child = VMObjectPaged::wrap(
            VMObjectPagedInner {
                owner: new_owner_id(),
                type_: VMOType::UnidirectionalChild,
                parent: None, // set below
                parent_offset: cur_offset,
                parent_limit: cur_offset + vis_limit,
                size: len,
                frames: BTreeMap::new(),
                zero_markers: BTreeSet::new(),
                mappings: Vec::new(),
                cache_policy: CachePolicy::Cached,
                contiguous: false,
                pager_backed: false,
                in_pager_tree: {
                    let ti = target.borrow_inner();
                    ti.pager_backed || ti.in_pager_tree
                },
                content_boundary_pages: usize::MAX,
                supplying: false,
                self_ref: Default::default(),
                pin_count: 0,
            },
            Some(lock_ref.clone()),
        );
        child.borrow_inner_mut().parent = Some(target);
        Ok(child)
    }

    /// Replace a child of the hidden node.
    /// `new_start` and `new_end` are in bytes
    fn replace_child(
        &mut self,
        old: &WeakRef,
        old_id: KoID,
        new: WeakRef,
        new_range: Option<(usize, usize)>,
        // #943: upgraded child Arcs are collected here instead of
        // dropping inline — see remove_child. Dropping an upgrade
        // inside the locked region can run the child's Drop on this
        // call chain and re-enter the tree lock (deadlock).
        deferred: &mut DeferredDrops,
    ) {
        let (tag, other) = self.type_.get_tag_and_other(old);
        let Some(arc_other_child) = other.upgrade() else {
            // Other child already dropped — just update the child ref.
            if let VMOType::Hidden { left, right, .. } = &mut self.type_ {
                if left.ptr_eq(old) {
                    *left = new;
                } else if right.ptr_eq(old) {
                    *right = new;
                }
            }
            return;
        };
        let other_child = arc_other_child.borrow_inner_mut();
        let mut unwanted = VecDeque::<usize>::new();
        if let Some((new_start, new_end)) = new_range {
            let other_start = other_child.parent_offset / PAGE_SIZE;
            let other_end = other_child.parent_limit / PAGE_SIZE;
            let start = new_start / PAGE_SIZE;
            let end = new_end / PAGE_SIZE;
            for i in 0..self.size / PAGE_SIZE {
                let not_in_range =
                    !((start <= i && end > i) || (other_start <= i && other_end > i));
                if not_in_range {
                    // if not in this node's range
                    if self.frames.contains_key(&i) {
                        // if the frame is in our, remove it
                        assert!(self.frames.remove(&i).is_some());
                    } else {
                        // or it is in our ancestor, tell them we do not need it.
                        unwanted.push_back(i + self.parent_offset / PAGE_SIZE);
                    }
                } else {
                    // if in this node's range, check if it can be moved
                    if let Some(frame) = self.frames.get(&i) {
                        if frame.tag.is_split() {
                            // Check if the split is stale: the frame was
                            // split to the old child (frame.tag == tag)
                            // but the replacement child can't see this
                            // page (out of its range).
                            let split_is_stale = frame.tag == tag && (i < start || i >= end);
                            if split_is_stale {
                                // The split tag pointed to the old child
                                // but the replacement child can't see
                                // this page. Reset the tag so the other
                                // child (and its subtree) can see it.
                                // Also check if this frame is an
                                // intermediate copy that shadows a parent
                                // frame — if so, remove it and un-tag
                                // the parent's frame.
                                let has_parent_frame = self.parent.as_ref().is_some_and(|p| {
                                    let pi = i + self.parent_offset / PAGE_SIZE;
                                    p.borrow_inner().frames.contains_key(&pi)
                                });
                                if has_parent_frame {
                                    // This frame is an intermediate COW
                                    // copy. Remove it and un-tag the
                                    // parent's frame.
                                    let _removed = self.frames.remove(&i);
                                    if let Some(ref parent) = self.parent {
                                        let parent_idx = i + self.parent_offset / PAGE_SIZE;
                                        let p = parent.borrow_inner_mut();
                                        if let Some(pf) = p.frames.get_mut(&parent_idx) {
                                            if pf.tag.is_split() {
                                                pf.tag = PageStateTag::Owned;
                                            }
                                        }
                                    }
                                } else {
                                    // This is the original page (no
                                    // parent copy). Just reset the tag
                                    // so both children can see it.
                                    if let Some(f) = self.frames.get_mut(&i) {
                                        f.tag = PageStateTag::Owned;
                                    }
                                }
                            } else {
                                let mut new_frame = self.frames.remove(&i).unwrap();
                                if self.contiguous
                                    && !other_child.contiguous
                                    && new_frame.pin_count >= 1
                                {
                                    new_frame.pin_count -= 1;
                                }
                                if new_frame.tag == tag && other_start <= i && other_end > i {
                                    new_frame.tag = PageStateTag::Owned;
                                    let new_key = i - other_child.parent_offset / PAGE_SIZE;
                                    other_child.frames.insert(new_key, new_frame);
                                }
                            }
                        }
                    }
                }
            }
        }

        self.release_unwanted_pages_in_parent(unwanted);

        if old_id == self.owner {
            let mut option_parent = self.parent.clone();
            let mut child = self.self_ref.clone();
            let mut skip_owner = old_id;
            while let Some(parent) = option_parent {
                let parent_inner = parent.borrow_inner_mut();
                if parent_inner.owner == old_id {
                    let (_, other) = parent_inner.type_.get_tag_and_other(&child);
                    let Some(arc_other) = other.upgrade() else {
                        break;
                    };
                    let new_owner = arc_other.borrow_inner().owner;
                    child = parent_inner.self_ref.clone();
                    assert_ne!(new_owner, skip_owner);
                    parent_inner.owner = new_owner;
                    skip_owner = new_owner;
                    option_parent = parent_inner.parent.clone();
                    // #943: defer the upgrade — see remove_child.
                    deferred.push(arc_other);
                } else {
                    break;
                }
            }
        }

        self.owner = other_child.owner;
        // #538: non-hidden parents don't track children via left/right
        // (the caller already guards is_hidden) — skipping them is
        // semantically correct, not just safe.
        if let VMOType::Hidden { left, right, .. } = &mut self.type_ {
            if left.ptr_eq(old) {
                *left = new;
            } else if right.ptr_eq(old) {
                *right = new;
            } else {
                // #538: child reference mismatch — the tree is already
                // inconsistent. Log and skip (the stale Weak will fail
                // to upgrade later) rather than freeze the kernel.
                error!("[vmo] replace_child: parent does not list the dying child");
            }
        }
        // #943: the upgraded sibling drops after the tree lock is
        // released (the caller extends its DeferredDrops with it).
        deferred.push(arc_other_child);
    }

    fn complete_info(&self, info: &mut VmoInfo) {
        if matches!(self.type_, VMOType::Snapshot | VMOType::UnidirectionalChild) {
            info.flags |= VmoInfoFlags::IS_COW_CLONE;
        }
        if self.is_contiguous() {
            info.flags |= VmoInfoFlags::CONTIGUOUS;
        }
        info.num_mappings = self.mappings.len() as u64;
        info.share_count = if self.mappings.is_empty() { 0 } else { 1 };

        // Compute attribution by walking the COW tree with proper
        // tag-based visibility. This gives us total_bytes (raw),
        // private_bytes, and scaled_bytes (fractional).
        let total_pages = self.size / PAGE_SIZE;
        let attribution = self.compute_attribution(0, total_pages);

        // committed_bytes / populated_bytes: total raw bytes of pages
        // this VMO owns (locally or through parent chain).
        // Matches Fuchsia's counts.total_bytes().
        info.committed_bytes = attribution.total_bytes;
        info.populated_bytes = attribution.total_bytes;

        // Private bytes: pages with share_count == 0 (no sharing).
        info.committed_private_bytes = attribution.private_bytes;
        info.populated_private_bytes = attribution.private_bytes;

        // Scaled bytes: fractional attribution.
        info.committed_scaled_bytes = attribution.scaled_bytes;
        info.populated_scaled_bytes = attribution.scaled_bytes;
        info.committed_fractional_scaled_bytes = attribution.fractional_scaled_bytes;
        info.populated_fractional_scaled_bytes = attribution.fractional_scaled_bytes;
    }

    /// Compute per-page fractional attribution using share_count.
    ///
    /// Matches Fuchsia's GetAttributedMemoryInRangeLocked: for each
    /// page this VMO "owns" (locally or through parent chain), use
    /// `PAGE_SIZE / (share_count + 1)` for fractional attribution.
    /// Local pages have share_count=0 (private). Pages in hidden
    /// parents use the parent's share_count.
    /// Compute page attribution for this VMO in the given range.
    ///
    /// Walks the COW tree from this leaf node upward through hidden
    /// parents, respecting tag-based visibility. A page in a hidden
    /// node is visible to a child if `page.tag != child_tag`.
    ///
    /// For each visible page:
    /// - `total_bytes += PAGE_SIZE` (raw, unscaled)
    /// - `private_bytes += PAGE_SIZE` if share_count == 0
    /// - `scaled_bytes += PAGE_SIZE / (share_count + 1)` (fractional)
    ///
    /// This matches Fuchsia's `GetAttributedMemoryInRangeLocked`.
    fn compute_attribution(&self, start_idx: usize, end_idx: usize) -> Attribution {
        let pages = self.size / PAGE_SIZE;
        if pages == 0 || start_idx >= pages {
            return Attribution::default();
        }
        let end_idx = end_idx.min(pages);
        let mut result = Attribution::default();
        if end_idx <= start_idx {
            return result;
        }

        // Fast path: a node with no parent can only attribute its own
        // frames. Walk the frame map (cost proportional to committed
        // pages) instead of the byte range (cost proportional to the
        // VMO size). The old per-page loop made `ZX_INFO_VMO` /
        // `ZX_INFO_PROCESS` cost seconds for a multi-GB VMO with a
        // small committed set, while holding the VMO lock and stalling
        // every page fault and mapping on it.
        //
        // The result is identical: a parent-less node has no frames
        // outside `self.frames`, so a page either has a local frame
        // (share_count + 1) or contributes nothing.
        if self.parent.is_none() {
            for (_idx, page) in self.frames.range(start_idx..end_idx) {
                result.add_page((page.share_count as u64) + 1);
            }
            return result;
        }

        for i in start_idx..end_idx {
            // Case 1: local frame in this (visible) leaf node.
            // Local frames are always private to this node.
            if let Some(page) = self.frames.get(&i) {
                // For a visible leaf node, share_count should be 0
                // (private). But use the actual value for correctness.
                result.add_page((page.share_count as u64) + 1);
                continue;
            }
            // Zero markers block attribution — the page uses no memory.
            if self.zero_markers.contains(&i) {
                continue;
            }
            // Check if this page is within the parent's visible range.
            if self.parent.is_none() {
                continue;
            }
            let parent_byte_offset = i * PAGE_SIZE;
            if parent_byte_offset >= self.parent_limit {
                continue;
            }
            // Case 2: walk up the parent chain to find the owning node.
            // Track which child we are at each level for tag checks.
            let mut current = self.parent.clone();
            let mut current_idx = i + self.parent_offset / PAGE_SIZE;
            let mut child_ref = self.self_ref.clone();

            while let Some(vmop) = current {
                let inner = vmop.borrow_inner();
                // Non-hidden nodes (pager root, Origin) are not part
                // of the COW tree — their pages are attributed to
                // themselves, not to children reading through them.
                // Stop the walk here to avoid double-counting.
                if !inner.type_.is_hidden() {
                    break;
                }
                // Zero markers in ancestors block attribution.
                if inner.zero_markers.contains(&current_idx) {
                    break;
                }
                if let Some(frame) = inner.frames.get(&current_idx) {
                    // Check tag visibility: in a hidden node, the child
                    // can only see pages where tag != child_tag.
                    let (child_tag, _) = inner.type_.get_tag_and_other(&child_ref);
                    if frame.tag == child_tag {
                        // This page was split away from us — we have
                        // our own copy (which we already checked in
                        // our local frames). Skip it.
                        break;
                    }
                    result.add_page((frame.share_count as u64) + 1);
                    break;
                }
                // No frame here — continue walking up.
                if inner.parent.is_none() {
                    break;
                }
                let next_byte = current_idx * PAGE_SIZE;
                if next_byte >= inner.parent_limit {
                    break;
                }
                let next_idx = current_idx + inner.parent_offset / PAGE_SIZE;
                child_ref = inner.self_ref.clone();
                current = inner.parent.clone();
                current_idx = next_idx;
            }
        }
        result
    }

    fn release_unwanted_pages_in_parent(&mut self, mut unwanted: VecDeque<usize>) {
        let mut option_parent = self.parent.clone();
        let mut child = self.self_ref.clone();
        while let Some(parent) = option_parent {
            let parent_inner = parent.borrow_inner_mut();
            // Non-hidden parents don't have left/right child tracking.
            if !parent_inner.type_.is_hidden() {
                break;
            }
            let (tag, other) = parent_inner.type_.get_tag_and_other(&child);
            // If the other child is already dropped (concurrent
            // destruction race), just remove unwanted pages from the
            // parent — there's no sibling to transfer them to.
            let arc_other = match other.upgrade() {
                Some(o) => o,
                None => {
                    for _ in 0..unwanted.len() {
                        let idx = unwanted.pop_front().unwrap();
                        parent_inner.frames.remove(&idx);
                    }
                    break;
                }
            };
            let other_inner = arc_other.borrow_inner_mut();
            let start = other_inner.parent_offset / PAGE_SIZE;
            let end = other_inner.parent_limit / PAGE_SIZE;
            for _ in 0..unwanted.len() {
                let idx = unwanted.pop_front().unwrap();
                // if the frame is in other_inner's range, check if it can be move to other_inner
                if start <= idx && idx < end {
                    if parent_inner.frames.contains_key(&idx) {
                        let new_key = idx - start;
                        // Only move to the other child if it doesn't
                        // already have a local frame (COW copy) there.
                        if other_inner.frames.contains_key(&new_key) {
                            // Other child has its own copy — just
                            // remove the parent frame (no longer needed).
                            parent_inner.frames.remove(&idx);
                        } else {
                            let mut to_insert = parent_inner.frames.remove(&idx).unwrap();
                            if parent_inner.contiguous
                                && !other_inner.contiguous
                                && to_insert.pin_count >= 1
                            {
                                to_insert.pin_count -= 1;
                            }
                            // One fewer viewer — decrement share_count.
                            to_insert.share_count = to_insert.share_count.saturating_sub(1);
                            if to_insert.tag != tag.negate() {
                                to_insert.tag = PageStateTag::Owned;
                                other_inner.frames.insert(new_key, to_insert);
                            }
                        }
                        unwanted.push_back(idx + parent_inner.parent_offset / PAGE_SIZE);
                    }
                } else {
                    // otherwise, if it exists in our frames, remove it; if not, push_back it again
                    if parent_inner.frames.contains_key(&idx) {
                        parent_inner.frames.remove(&idx);
                    } else {
                        unwanted.push_back(idx + parent_inner.parent_offset / PAGE_SIZE);
                    }
                }
            }
            child = parent_inner.self_ref.clone();
            option_parent = parent_inner.parent.clone();
        }
    }

    /// Decrement share_count for pages this VMO sees through the parent
    /// chain in the given range. Skips pages with local frames.
    fn decrement_parent_share_counts(&self, start_page: usize, end_page: usize) {
        if self.parent.is_none() {
            return;
        }
        let parent_vis = self.parent_limit.saturating_sub(self.parent_offset) / PAGE_SIZE;
        let vis_pages = end_page.min(parent_vis);
        for i in start_page..vis_pages {
            if self.frames.contains_key(&i) {
                continue;
            }
            let mut cur = self.parent.clone();
            let mut cur_idx = i + self.parent_offset / PAGE_SIZE;
            while let Some(vmop) = cur {
                let p = vmop.borrow_inner_mut();
                // Stop at non-hidden parents — they don't participate
                // in bidirectional COW share_count tracking.
                if !p.type_.is_hidden() {
                    break;
                }
                if let Some(page) = p.frames.get_mut(&cur_idx) {
                    if page.share_count > 0 {
                        page.share_count -= 1;
                    }
                    break;
                }
                if p.parent_limit == 0 || p.parent.is_none() {
                    break;
                }
                let next = cur_idx + p.parent_offset / PAGE_SIZE;
                if next * PAGE_SIZE >= p.parent_limit {
                    break;
                }
                cur_idx = next;
                cur = p.parent.clone();
            }
        }
    }

    /// Truncate to `new_size`.
    ///
    /// Returns the frames removed by the truncation to the CALLER: the
    /// caller unmaps the truncated range from every mapping and must
    /// not release the frames before that unmap has been applied. A
    /// frame freed while a stale PTE still maps it can be reallocated
    /// and zeroed by its new owner, and the old mapping then reads
    /// zeros — the #523 "reads-as-zeros" corruption family (Scudo
    /// reports it as "corrupted chunk header ... chunk header is
    /// zero" in a live userspace chunk).
    fn resize(
        &mut self,
        new_size: usize,
    ) -> (Option<Arc<VMObjectPaged>>, DeferredDrops, Vec<PageState>) {
        let mut old_parent = None;
        let mut deferred = DeferredDrops::default();
        let mut removed_frames: Vec<PageState> = Vec::new();
        if new_size == 0 && new_size < self.size {
            // Decrement share_count for ALL visible parent pages
            // before clearing frames and detaching from parent.
            self.decrement_parent_share_counts(0, self.size / PAGE_SIZE);
            removed_frames.extend(core::mem::take(&mut self.frames).into_values());
            if let Some(parent) = self.parent.as_ref() {
                deferred = parent.borrow_inner_mut().remove_child(&self.self_ref);
            }
            // We cannot drop the parent Arc here since we are holding the lock
            // pass it to caller who can drop it after unlocking the lock
            old_parent = self.parent.take();
            self.parent_offset = 0;
            self.parent_limit = 0;
        } else if new_size < self.size {
            // Decrement share_count for parent pages being truncated
            // BEFORE decommitting local frames (decommit removes them).
            self.decrement_parent_share_counts(new_size / PAGE_SIZE, self.size / PAGE_SIZE);
            let mut unwanted = VecDeque::<usize>::new();
            let parent_end = (self.parent_limit - self.parent_offset) / PAGE_SIZE;
            for i in new_size / PAGE_SIZE..self.size / PAGE_SIZE {
                if let Some(state) = self.decommit(i) {
                    removed_frames.push(state);
                }
                if parent_end > i {
                    unwanted.push_back(i + self.parent_offset / PAGE_SIZE);
                }
            }

            self.release_unwanted_pages_in_parent(unwanted);
            if new_size < self.parent_limit - self.parent_offset {
                self.parent_limit = self.parent_offset + new_size;
            }
        }
        self.size = new_size;
        (old_parent, deferred, removed_frames)
    }

    fn is_contiguous(&self) -> bool {
        self.contiguous
    }

    fn clear_invalild_mappings(&mut self) {
        for x in core::mem::take(&mut self.mappings) {
            if x.strong_count() > 0 {
                self.mappings.push(x);
            }
        }
    }

    /// Check whether it is not physically contiguous when it should be
    fn check_contig(&self) -> bool {
        if !self.contiguous {
            return true;
        }
        let mut base = 0;
        for (key, ps) in self.frames.iter() {
            let new_base = ps.frame.paddr().0 - key * PAGE_SIZE;
            if base == 0 || new_base == base {
                base = new_base;
            } else {
                return false;
            }
        }
        true
    }

    fn as_mut_buf(&mut self) -> ZxResult<(usize, usize)> {
        if self.contiguous {
            let addr = phys_to_virt(self.commit_page(0, MMUFlags::WRITE)?) as usize;
            let size = self.size;
            return Ok((addr, size));
        }
        Err(ZxError::UNAVAILABLE)
    }
}

impl Drop for VMObjectPaged {
    fn drop(&mut self) {
        // Collect Arcs that must be dropped AFTER releasing the tree
        // lock. Dropping them while the lock is held would trigger
        // cascading VMObjectPaged::drop → get_inner_mut → deadlock.
        let deferred;
        {
            let (_guard, inner) = self.get_inner_mut();
            // Decrement share_count for pages this VMO sees through the
            // parent chain, then remove from parent's child list.

            deferred = if let Some(parent) = &inner.parent {
                // Unidirectional children whose parent is still a non-hidden
                // node (pager root) skip share_count tracking and remove_child.
                // But if a unidirectional child later created a bidirectional
                // child (hidden node), its parent changed to the hidden node.
                // In that case, it must participate in normal COW merge.
                let parent_is_hidden = parent.borrow_inner().type_.is_hidden();
                if inner.type_.is_unidirectional() && !parent_is_hidden {
                    // True unidirectional: parent is still the pager root.
                    // No share_count, no merge needed.
                    DeferredDrops::default()
                } else {
                    inner.decrement_parent_share_counts(0, inner.size / PAGE_SIZE);
                    parent.borrow_inner_mut().remove_child(&inner.self_ref)
                }
            } else {
                DeferredDrops::default()
            };
            let is_conti = inner.is_contiguous();
            for frame in inner.frames.iter_mut() {
                if is_conti && frame.1.pin_count >= 1 {
                    frame.1.pin_count -= 1;
                }
                // Clear any remaining pin count. Fuchsia doesn't panic
                // when dropping VMOs with pinned pages — it just unpins.
                // Panicking here crashes the kernel when a test fails
                // to clean up its BTI pins.
                if frame.1.pin_count > 0 {
                    warn!(
                        "VMObjectPaged::drop: frame has pin_count={}, clearing",
                        frame.1.pin_count
                    );
                    inner.pin_count -= frame.1.pin_count as usize;
                    frame.1.pin_count = 0;
                }
            }
            // _guard dropped here — tree lock released.
        }
        // Now safe to drop deferred Arcs — tree lock is free.
        drop(deferred);
    }
}

/// Generate a owner ID.
fn new_owner_id() -> u64 {
    static OWNER_ID: AtomicU64 = AtomicU64::new(1);
    OWNER_ID.fetch_add(1, Ordering::SeqCst)
}

const VM_PAGE_OBJECT_MAX_PIN_COUNT: u8 = 31;

#[cfg(test)]
// NOTE: no module-level marker — it would wrap the #[serial] trio
// (zero_page_write, disjoint_clones_attribution,
// resize_child_data_isolation) in an OUTER parallel/shared lock,
// letting every parallel-marked test run through their exclusive
// windows (#880). Each test is marked individually below.
mod tests {
    use super::*;

    #[test]
    #[serial_test::parallel]
    fn read_write() {
        let vmo = VmObject::new_paged(2);
        super::super::tests::read_write(&vmo);
    }

    #[test]
    #[serial_test::parallel]
    fn create_child() {
        let vmo = VmObject::new_paged(1);
        let child_vmo = vmo.create_child(false, 0, PAGE_SIZE).unwrap();

        // write to parent and make sure clone doesn't see it
        vmo.test_write(0, 1);
        assert_eq!(vmo.test_read(0), 1);
        assert_eq!(child_vmo.test_read(0), 0);

        // write to clone and make sure parent doesn't see it
        child_vmo.test_write(0, 2);
        assert_eq!(vmo.test_read(0), 1);
        assert_eq!(child_vmo.test_read(0), 2);
    }

    /// Asserts on the global `vmo_page_bytes()` counter, which other
    /// concurrently-running VMO tests also move (allocate/free), so it
    /// must run exclusively: `#[serial_test::serial]` blocks all
    /// `#[serial_test::parallel]` tests for its duration.
    ///
    /// For that to hold, every test module whose tests commit paged
    /// VMO pages (moving the global VMO page counters) must be marked
    /// `#[serial_test::parallel]` at module level: vm/vmo/paged,
    /// vm/vmar, vm/stream, signal/clock, signal/pager. New test
    /// modules that allocate VMO memory must follow the same rule.
    #[test]
    #[serial_test::serial]
    fn zero_page_write() {
        let vmo0 = VmObject::new_paged(1);
        let vmo1 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
        let vmo2 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
        let vmos = [vmo0, vmo1, vmo2];
        let origin = vmo_page_bytes();

        // no committed pages
        for vmo in &vmos {
            assert_eq!(vmo.get_info().committed_bytes, 0);
        }

        // copy-on-write
        for i in 0..3 {
            vmos[i].test_write(0, i as u8);
            #[allow(clippy::needless_range_loop)]
            for j in 0..3 {
                assert_eq!(vmos[j].test_read(0), if j <= i { j as u8 } else { 0 });
                assert_eq!(
                    vmos[j].get_info().committed_bytes as usize,
                    if j <= i { PAGE_SIZE } else { 0 }
                );
            }
            assert_eq!(vmo_page_bytes() - origin, (i + 1) * PAGE_SIZE);
        }
    }

    #[test]
    #[serial_test::parallel]
    fn overflow() {
        let vmo0 = VmObject::new_paged(2);
        vmo0.test_write(0, 1);
        let vmo1 = vmo0.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
        vmo1.test_write(1, 2);
        let vmo2 = vmo1.create_child(false, 0, 3 * PAGE_SIZE).unwrap();
        vmo2.test_write(2, 3);
        // committed_bytes counts all pages visible through the parent chain.
        // vmo0: page 0 in H1 (1 page). Page 1 was never written by vmo0.
        assert_eq!(vmo0.get_info().committed_bytes as usize, PAGE_SIZE);
        // vmo1: page 0 from H1 + page 1 written locally (now in H2) = 2 pages.
        assert_eq!(vmo1.get_info().committed_bytes as usize, 2 * PAGE_SIZE);
        // vmo2: page 0 from H1 + page 1 from H2 + page 2 written locally = 3 pages.
        assert_eq!(vmo2.get_info().committed_bytes as usize, 3 * PAGE_SIZE);
    }

    /// #523 D2: `committed_pages_in_range` must not probe every page
    /// index of a parentless VMO. A 1 GiB mostly-empty VMO used to cost
    /// ~1.3 s per `ZX_INFO_PROCESS_VMOS` call under TCG because every
    /// index was visited. The fast path counts the committed frames in
    /// the range directly; this pins the exact counting semantics.
    /// Shrinking a VMO must keep the retained pages intact and drop
    /// the truncated ones; `set_len` now releases the removed frames
    /// only after the mappings have been invalidated (a frame freed
    /// under a live PTE is the #523 reads-as-zeros family).
    #[test]
    #[serial_test::serial]
    fn resize_shrink_keeps_retained_pages_and_drops_the_rest() {
        let pages = 4;
        let vmo = VmObject::new_paged_with_resizable(true, pages);
        for p in 0..pages {
            vmo.test_write(p, p as u8 + 1);
        }
        assert_eq!(vmo.get_info().committed_bytes as usize, pages * PAGE_SIZE);

        vmo.set_len(2 * PAGE_SIZE).unwrap();

        assert_eq!(vmo.len(), 2 * PAGE_SIZE);
        assert_eq!(vmo.get_info().committed_bytes as usize, 2 * PAGE_SIZE);
        assert_eq!(vmo.test_read(0), 1);
        assert_eq!(vmo.test_read(1), 2);
    }

    #[test]
    #[serial_test::serial]
    fn committed_pages_in_range_counts_frames_of_parentless_vmo() {
        let pages = 4096;
        let vmo = VmObject::new_paged(pages);
        vmo.test_write(3, 1);
        vmo.test_write(100, 1);
        vmo.test_write(pages - 1, 1);

        assert_eq!(vmo.committed_pages_in_range(0, pages), 3);
        assert_eq!(vmo.committed_pages_in_range(3, 4), 1);
        // page 100 lies in [4, pages); only [4, 100) is empty.
        assert_eq!(vmo.committed_pages_in_range(4, 100), 0);
        assert_eq!(vmo.committed_pages_in_range(4, pages - 1), 1);
        assert_eq!(vmo.committed_pages_in_range(101, pages - 1), 0);
        // Ranges are clamped to the VMO bounds (never panic).
        assert_eq!(vmo.committed_pages_in_range(pages - 1, pages + 1024), 1);
        assert_eq!(vmo.committed_pages_in_range(pages, pages + 1024), 0);
        assert_eq!(vmo.committed_pages_in_range(0, 0), 0);
    }

    /// The parent-chain walk must keep counting pages inherited by a
    /// COW child (the fast path is parentless-only).
    #[test]
    #[serial_test::serial]
    fn committed_pages_in_range_counts_inherited_pages() {
        let parent = VmObject::new_paged(2);
        parent.test_write(0, 7);

        let child = parent.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
        assert_eq!(child.committed_pages_in_range(0, 2), 1);

        // A page committed in the child adds to the inherited one.
        child.test_write(1, 9);
        assert_eq!(child.committed_pages_in_range(0, 2), 2);
        assert_eq!(child.committed_pages_in_range(1, 2), 1);
    }

    /// A parent-less VMO's attribution must be proportional to its
    /// *committed* pages, not to its size.
    ///
    /// `ZX_INFO_VMO` (and task stats, which attribute every mapping)
    /// used to loop over every page index, doing a frame-map lookup
    /// and a parent-chain walk each — seconds under the VMO lock for a
    /// multi-GB sparse VMO, stalling every fault and mapping on it.
    #[test]
    #[serial_test::parallel]
    fn attribution_cost_scales_with_committed_pages() {
        // 1 GiB = 256 K page indices; one committed page.
        let vmo = VmObject::new_paged(1024 * 1024 * 1024);
        vmo.test_write(0, 0x5a);

        let start = std::time::Instant::now();
        let info = vmo.get_info();
        let elapsed = start.elapsed();

        assert_eq!(info.committed_bytes, PAGE_SIZE as u64);
        assert_eq!(info.committed_private_bytes, PAGE_SIZE as u64);
        assert_eq!(info.committed_scaled_bytes, PAGE_SIZE as u64);
        // The frame-map walk is O(1) here (microseconds); the per-index
        // walk is O(256 K) and takes seconds in a debug build.
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "ZX_INFO_VMO on a sparse 1 GiB VMO took {elapsed:?}; attribution \
             must walk committed frames, not page indices"
        );
    }

    #[test]
    #[serial_test::serial]
    fn disjoint_clones_attribution() {
        // Mimics ResizeDisjointChild: 3-page parent, 3 disjoint 1-page clones.
        let vmo = VmObject::new_paged(3);
        vmo.test_write(0, 1);
        vmo.test_write(1, 2);
        vmo.test_write(2, 3);

        let c0 = vmo.create_child(false, 0, PAGE_SIZE).unwrap();
        let c1 = vmo.create_child(false, PAGE_SIZE, PAGE_SIZE).unwrap();
        let c2 = vmo.create_child(false, 2 * PAGE_SIZE, PAGE_SIZE).unwrap();

        // Verify data
        assert_eq!(c0.test_read(0), 1);
        assert_eq!(c1.test_read(0), 2);
        assert_eq!(c2.test_read(0), 3);

        // Each page is shared between vmo and 1 clone → share_count=1 → 4096/2=2048 each.
        // vmo: 3 * 2048 = 6144
        let info = vmo.get_info();
        println!(
            "vmo info: committed={}, populated={}, scaled={}, frac_scaled={}, private={}",
            info.committed_bytes,
            info.populated_bytes,
            info.populated_scaled_bytes,
            info.populated_fractional_scaled_bytes,
            info.committed_private_bytes
        );
        for p in 0..3 {
            println!(
                "vmo committed page {}: {}",
                p,
                vmo.committed_pages_in_range(p, p + 1)
            );
        }
        // Check clones can find their pages
        println!("c0 committed: {}", c0.committed_pages_in_range(0, 1));
        println!("c1 committed: {}", c1.committed_pages_in_range(0, 1));
        println!("c2 committed: {}", c2.committed_pages_in_range(0, 1));
        // Check if VmoCheck reads caused vmo to get local frames
        println!(
            "vmo local frames: {}",
            vmo.get_info().committed_private_bytes
        );
        assert_eq!(
            info.populated_scaled_bytes as usize,
            3 * PAGE_SIZE / 2,
            "vmo should have 3 * page/2 = {} but got {}",
            3 * PAGE_SIZE / 2,
            info.populated_scaled_bytes
        );
        // Each clone: 1 * 2048 = 2048
        assert_eq!(
            c0.get_info().populated_scaled_bytes as usize,
            PAGE_SIZE / 2,
            "c0 populated_scaled_bytes"
        );
        assert_eq!(
            c1.get_info().populated_scaled_bytes as usize,
            PAGE_SIZE / 2,
            "c1 populated_scaled_bytes"
        );
        assert_eq!(
            c2.get_info().populated_scaled_bytes as usize,
            PAGE_SIZE / 2,
            "c2 populated_scaled_bytes"
        );
    }

    #[test]
    #[serial_test::serial]
    fn resize_child_data_isolation() {
        // Mimics VmoCloneResizeTests::ResizeChild
        let vmo = VmObject::new_paged_with_resizable(true, 4);
        for i in 0..4u8 {
            vmo.test_write(i as usize, i + 1);
        }
        let clone = vmo.create_child(true, 0, 4 * PAGE_SIZE).unwrap();

        // Write to parent page 1 and clone page 2
        vmo.write(PAGE_SIZE, &[5u8]).unwrap();
        clone.write(2 * PAGE_SIZE, &[5u8]).unwrap();

        // Verify data isolation
        assert_eq!(vmo.test_read(0), 1, "parent page 0");
        assert_eq!(vmo.test_read(1), 5, "parent page 1 (written)");
        assert_eq!(vmo.test_read(2), 3, "parent page 2 (should be original)");
        assert_eq!(vmo.test_read(3), 4, "parent page 3");

        assert_eq!(clone.test_read(0), 1, "clone page 0");
        assert_eq!(clone.test_read(1), 2, "clone page 1 (original)");
        assert_eq!(clone.test_read(2), 5, "clone page 2 (written)");
        assert_eq!(clone.test_read(3), 4, "clone page 3");

        // Resize clone to 1 page
        clone.set_len(PAGE_SIZE).unwrap();

        // After resize, parent should still see all 4 pages correctly
        println!(
            "After resize: vmo reads: p0={} p1={} p2={} p3={}",
            vmo.test_read(0),
            vmo.test_read(1),
            vmo.test_read(2),
            vmo.test_read(3)
        );
        assert_eq!(vmo.test_read(0), 1, "parent page 0 after resize");
        assert_eq!(vmo.test_read(1), 5, "parent page 1 after resize");
        assert_eq!(vmo.test_read(2), 3, "parent page 2 after resize");
        assert_eq!(vmo.test_read(3), 4, "parent page 3 after resize");
    }

    #[test]
    #[serial_test::parallel]
    fn offset_test() {
        // Mimics VmoClone2TestCase.Offset
        let vmo = VmObject::new_paged(3);
        vmo.test_write(0, 1);
        vmo.test_write(1, 2);
        vmo.test_write(2, 3);

        let clone = vmo.create_child(false, PAGE_SIZE, 3 * PAGE_SIZE).unwrap();

        // Check data
        assert_eq!(clone.test_read(0), 2);
        assert_eq!(clone.test_read(1), 3);
        assert_eq!(clone.test_read(2), 0); // zero page

        // Check attribution before any writes
        let vmo_info = vmo.get_info();
        let clone_info = clone.get_info();
        println!(
            "Before write: vmo scaled={}, clone scaled={}",
            vmo_info.populated_scaled_bytes, clone_info.populated_scaled_bytes
        );
        assert_eq!(
            vmo_info.populated_scaled_bytes as usize,
            2 * PAGE_SIZE,
            "vmo should be 1 + 1/2 + 1/2 = 2 pages"
        );
        assert_eq!(
            clone_info.populated_scaled_bytes as usize, PAGE_SIZE,
            "clone should be 1/2 + 1/2 = 1 page"
        );

        // Write to clone page 1, drop vmo
        clone.write(PAGE_SIZE, &[4]).unwrap();
        drop(vmo);

        // Check data after drop
        assert_eq!(clone.test_read(0), 2);
        assert_eq!(clone.test_read(1), 4);
        assert_eq!(clone.test_read(2), 0);

        // Check attribution after drop — clone should own 2 pages
        let info = clone.get_info();
        println!(
            "After drop: clone scaled={} committed={} private={} pop={}",
            info.populated_scaled_bytes,
            info.committed_bytes,
            info.committed_private_bytes,
            info.populated_bytes
        );
        for p in 0..3 {
            println!(
                "  page {}: committed={}",
                p,
                clone.committed_pages_in_range(p, p + 1)
            );
        }
        assert_eq!(
            info.populated_scaled_bytes as usize,
            2 * PAGE_SIZE,
            "clone should own 2 pages after parent drops"
        );
    }

    /// COW clone permutation test. Flaky on macOS libos due to the
    /// mock frame allocator recycling stale physical pages without
    /// zeroing. This causes COW children to occasionally read
    /// content from a previously freed frame instead of the parent's
    /// page. Also flakes on Linux under full-suite concurrency —
    /// cross-test contamination in the mock memory layer, tracked in
    /// issue #880 (not yet quarantined: it passes in most runs and
    /// the failure carries diagnostic value for #880).
    #[test]
    #[serial_test::parallel]
    #[cfg_attr(target_os = "macos", ignore)]
    fn many_clones() {
        const N: usize = 4;
        let old: u8 = 0xa;
        let new: u8 = 0xb;
        let permutations = [
            [0, 1, 2, 3],
            [0, 1, 3, 2],
            [0, 2, 1, 3],
            [0, 2, 3, 1],
            [0, 3, 1, 2],
            [0, 3, 2, 1],
            [1, 0, 2, 3],
            [1, 0, 3, 2],
            [1, 2, 0, 3],
            [1, 2, 3, 0],
            [1, 3, 0, 2],
            [1, 3, 2, 0],
            [2, 1, 0, 3],
            [2, 1, 3, 0],
            [2, 0, 1, 3],
            [2, 0, 3, 1],
            [2, 3, 1, 0],
            [2, 3, 0, 1],
            [3, 1, 2, 0],
            [3, 1, 0, 2],
            [3, 2, 1, 0],
            [3, 2, 0, 1],
            [3, 0, 1, 2],
            [3, 0, 2, 1],
        ];
        for perm in &permutations {
            let vmo0 = VmObject::new_paged(1);
            vmo0.write(0, &[old]).unwrap();
            let vmo1 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
            let vmo2 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
            let vmo3 = vmo1.create_child(false, 0, PAGE_SIZE).unwrap();
            let vmos: [Arc<VmObject>; 4] = [vmo0.clone(), vmo1.clone(), vmo2.clone(), vmo3.clone()];
            let mut write: [bool; 4] = [false; 4];
            println!("{:?}", perm);
            for j in 0..N {
                println!("j = {}, write = {}", j, perm[j]);
                vmos[perm[j]].write(0, &[new]).unwrap();
                write[perm[j]] = true;
                let mut buf: [u8; 1] = [0];
                for k in 0..N {
                    vmos[k].read(0, &mut buf).unwrap();
                    println!("vmo[{}] = {:x}", k, buf[0]);
                    if write[k] {
                        assert!(buf[0] == new);
                    } else {
                        assert!(buf[0] == old);
                    }
                    buf[0] = 0;
                }
            }
        }
    }

    impl VmObject {
        pub fn test_write(&self, page: usize, value: u8) {
            self.write(page * PAGE_SIZE, &[value]).unwrap();
        }

        pub fn test_read(&self, page: usize) -> u8 {
            let mut buf = [0; 1];
            self.read(page * PAGE_SIZE, &mut buf).unwrap();
            buf[0]
        }
    }

    #[test]
    #[serial_test::parallel]
    fn set_size() {
        let vmo = VmObject::new_paged_with_resizable(true, 2);
        assert_eq!(vmo.len(), 2 * PAGE_SIZE);

        // Grow
        vmo.set_len(4 * PAGE_SIZE).unwrap();
        assert_eq!(vmo.len(), 4 * PAGE_SIZE);

        // Shrink
        vmo.set_len(PAGE_SIZE).unwrap();
        assert_eq!(vmo.len(), PAGE_SIZE);

        // Non-resizable VMO should fail
        let fixed_vmo = VmObject::new_paged(2);
        assert!(fixed_vmo.set_len(4 * PAGE_SIZE).is_err());
    }

    #[test]
    #[serial_test::parallel]
    fn zero_range() {
        let vmo = VmObject::new_paged(1);
        // Write data
        vmo.write(0, b"Hello World!").unwrap();
        // Zero a portion
        vmo.zero(0, 5).unwrap();
        // Verify zeroed part
        let mut buf = [0u8; 12];
        vmo.read(0, &mut buf).unwrap();
        assert_eq!(&buf[0..5], &[0, 0, 0, 0, 0]);
        assert_eq!(&buf[5..12], b" World!");
    }
}

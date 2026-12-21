//! Zircon pager object.
//!
//! A pager creates VMOs whose pages are provided on demand by a
//! userspace pager process. When a thread faults on a pager-backed
//! VMO page, the kernel sends a `ZX_PAGER_VMO_READ` packet to the
//! pager's port. The pager supplies pages via `pager_supply_pages`.

use crate::object::*;
use crate::signal::port::*;
use crate::vm::VmObject;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use lock::KernelMutex;

/// A pager object that manages demand-paged VMOs.
pub struct Pager {
    base: KObjectBase,
    inner: KernelMutex<PagerInner>,
}

impl_kobject!(Pager);

/// Per-VMO pager association.
/// Uses `Weak<VmObject>` to avoid reference cycles — the pager must
/// not keep the VMO alive after all userspace handles are closed.
#[allow(dead_code)] // port/key stored for future use (e.g. VMO complete notification)
struct PagerVmo {
    vmo: Weak<VmObject>,
    port: Arc<Port>,
    key: u64,
}

#[derive(Default)]
struct PagerInner {
    /// VMOs backed by this pager, with their port/key associations.
    vmos: Vec<PagerVmo>,
}

impl Pager {
    /// Create a new pager.
    pub fn new() -> Arc<Self> {
        Arc::new(Pager {
            base: KObjectBase::new(),
            inner: KernelMutex::new(PagerInner::default()),
        })
    }

    /// Create a VMO backed by this pager, associated with a port and key.
    ///
    /// When a page fault occurs on the VMO, a packet with the given
    /// `key` is sent to the `port`.
    pub fn create_vmo(
        self: &Arc<Self>,
        options: u32,
        port: &Arc<Port>,
        key: u64,
        size: u64,
    ) -> ZxResult<Arc<VmObject>> {
        const ZX_VMO_RESIZABLE: u32 = 1 << 1;
        const ZX_VMO_DISCARDABLE: u32 = 1 << 2;
        const ZX_VMO_TRAP_DIRTY: u32 = 1 << 3;
        const ZX_VMO_UNBOUNDED: u32 = 1 << 4;
        // Discardable pager-backed VMOs are not allowed.
        if options & ZX_VMO_DISCARDABLE != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let resizable = options & ZX_VMO_RESIZABLE != 0;
        let unbounded = options & ZX_VMO_UNBOUNDED != 0;
        let trap_dirty = options & ZX_VMO_TRAP_DIRTY != 0;
        // UNBOUNDED and RESIZABLE are mutually exclusive.
        if unbounded && resizable {
            return Err(ZxError::INVALID_ARGS);
        }
        // Validate size: must not overflow when rounded up to page boundary.
        // Fuchsia returns OUT_OF_RANGE for sizes that would overflow.
        // Zero size is INVALID_ARGS for pager VMOs (must have content).
        if !unbounded {
            if size == 0 {
                return Err(ZxError::INVALID_ARGS);
            }
            // Check if rounding up to page boundary would overflow u64.
            let page_mask = PAGE_SIZE as u64 - 1;
            if size.checked_add(page_mask).is_none() {
                return Err(ZxError::OUT_OF_RANGE);
            }
        }
        let vmo_pages = if unbounded {
            // UNBOUNDED: VMO capacity is maximum; size arg is just content_size.
            let cap = 256 * 1024usize; // 1GB in pages
                                       // Validate content_size fits within VMO capacity before allocating.
            if size as usize > cap * PAGE_SIZE {
                return Err(ZxError::OUT_OF_RANGE);
            }
            cap
        } else {
            (size as usize).div_ceil(PAGE_SIZE)
        };
        let vmo = VmObject::new_paged_with_resizable(resizable, vmo_pages);
        // The VMO length is page-rounded, but the stream/content size is
        // the size the caller requested (zx_pager_create_vmo's `size`,
        // unrounded). Fuchsia keeps these separate: a zx_stream over a
        // pager VMO must not expose the page rounding, or readers that
        // seek to the end (e.g. the FAR archive reader locating its
        // footer) land past the real data. This is what made pkg-cache
        // fail with "Reading archive: failed to fill whole buffer".
        vmo.set_content_size(size as usize)?;
        vmo.set_name("pager-vmo");
        // Associate the pager's port and key with the VMO for
        // demand-paging notifications. set_pager also marks the VMO
        // as pager-backed so commit_page won't auto-allocate zero frames.
        vmo.set_pager(port.clone(), key, self.base.id);
        if trap_dirty {
            vmo.set_trap_dirty(vmo_pages);
        }
        if unbounded {
            let stream_pages = (size as usize).div_ceil(PAGE_SIZE);
            vmo.set_unbounded(vmo_pages, stream_pages);
        }

        let mut inner = self.inner.lock();
        inner.vmos.push(PagerVmo {
            vmo: Arc::downgrade(&vmo),
            port: port.clone(),
            key,
        });
        Ok(vmo)
    }

    /// Check if a VMO belongs to this pager.
    pub fn owns_vmo(&self, vmo: &Arc<VmObject>) -> bool {
        let inner = self.inner.lock();
        inner
            .vmos
            .iter()
            .any(|pv| pv.vmo.upgrade().is_some_and(|v| Arc::ptr_eq(&v, vmo)))
    }

    /// Detach a VMO from this pager.
    ///
    /// After detaching, page faults on the VMO will no longer be
    /// forwarded to the pager.
    pub fn detach_vmo(&self, vmo: &Arc<VmObject>) -> ZxResult {
        // Non-pager-backed VMO → INVALID_ARGS.
        if !vmo.is_pager_backed() {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut inner = self.inner.lock();
        if let Some(pos) = inner
            .vmos
            .iter()
            .position(|pv| pv.vmo.upgrade().is_some_and(|v| Arc::ptr_eq(&v, vmo)))
        {
            let pv = inner.vmos.remove(pos);
            // Send COMPLETE packet to notify the pager.
            info!("pager: sending COMPLETE for detached VMO key={:#x}", pv.key);
            pv.port.push(PortPacketRepr {
                key: pv.key,
                status: ZxError::OK,
                data: PayloadRepr::PageRequest(PacketPageRequest {
                    command: ZX_PAGER_VMO_COMPLETE,
                    flags: 0,
                    _reserved0: 0,
                    offset: 0,
                    length: 0,
                    _reserved1: 0,
                }),
            });
            // Clear the pager association FIRST so that new waiters
            // arriving in wait_for_page see pager_port=None and
            // return BAD_STATE immediately. Then drain existing
            // waiters. This closes the race window where a waiter
            // could register between fail and clear.
            vmo.clear_pager();
            vmo.fail_pager_requests(ZxError::BAD_STATE);
            // Decommit clean pages — matching Fuchsia behavior where
            // the kernel reclaims physical memory for pages that haven't
            // been modified. Dirty pages survive detach.
            vmo.decommit_clean_pages();
            Ok(())
        } else {
            // VMO is pager-backed but doesn't belong to this pager.
            Err(ZxError::INVALID_ARGS)
        }
    }

    /// Supply pages to a pager-backed VMO from an auxiliary VMO.
    ///
    /// Copies `length` bytes starting at `offset` in the pager VMO
    /// from `aux_offset` in `aux_vmo`.
    pub fn supply_pages(
        &self,
        vmo: &Arc<VmObject>,
        offset: u64,
        length: u64,
        aux_vmo: &Arc<VmObject>,
        aux_offset: u64,
    ) -> ZxResult {
        // Validate: VMO must belong to this pager.
        if !self.owns_vmo(vmo) {
            return Err(ZxError::INVALID_ARGS);
        }
        // Validate: offset and length must be page-aligned.
        if !(offset as usize).is_multiple_of(PAGE_SIZE)
            || !(length as usize).is_multiple_of(PAGE_SIZE)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        // Validate: aux_offset must be page-aligned.
        if !(aux_offset as usize).is_multiple_of(PAGE_SIZE) {
            return Err(ZxError::INVALID_ARGS);
        }
        // Validate: destination range must be within the VMO.
        let end = offset.checked_add(length).ok_or(ZxError::OUT_OF_RANGE)?;
        if end as usize > vmo.len() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Validate: source range must be within the aux VMO.
        let aux_end = aux_offset
            .checked_add(length)
            .ok_or(ZxError::OUT_OF_RANGE)?;
        if aux_end as usize > aux_vmo.len() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Reject physical, contiguous, or pager-backed VMOs as the aux source.
        // Fuchsia requires non-pager paged VMOs for supply_pages.
        if aux_vmo.is_contiguous() || aux_vmo.is_physical() || aux_vmo.is_pager_backed() {
            return Err(ZxError::NOT_SUPPORTED);
        }
        // Reject aux VMOs with pinned pages in the source range.
        if aux_vmo.has_pinned_pages(aux_offset as usize, length as usize) {
            return Err(ZxError::BAD_STATE);
        }
        let mut buf = alloc::vec![0u8; PAGE_SIZE];
        let mut src_off = aux_offset as usize;
        let mut dst_off = offset as usize;
        let end = offset as usize + length as usize;

        // Ensure dirty tracking is initialized for query_dirty_ranges.
        let total_pages = vmo.len() / PAGE_SIZE;
        vmo.ensure_dirty_tracking(total_pages);

        // Allow commit_page to allocate frames on this pager-backed VMO.
        vmo.set_supplying(true);

        while dst_off < end {
            let chunk = PAGE_SIZE.min(end - dst_off);
            if let Err(e) = aux_vmo.read(src_off, &mut buf[..chunk]) {
                vmo.set_supplying(false);
                let written = dst_off - offset as usize;
                if written > 0 {
                    vmo.complete_pager_requests(offset as usize, written);
                }
                return Err(e);
            }
            let page_idx = dst_off / PAGE_SIZE;
            // Skip pages already present (committed frame or zero
            // marker). supply_pages doesn't overwrite existing pages.
            // Exception: zero markers from RESIZE (PAGE_ZERO_DIRTY in
            // dirty tracking) can be overwritten by supply.
            let already_committed = vmo.has_committed_page(page_idx);
            let has_marker = vmo.has_zero_marker(page_idx);
            if already_committed || has_marker {
                // Page already present — skip. supply_pages does not
                // overwrite existing content (committed frames or
                // zero markers, including resize zero markers).
                // Decommit the source page to match Fuchsia's contract
                // where supply_pages transfers ownership of aux pages.
                let _ = aux_vmo.decommit(src_off, chunk);
                src_off += chunk;
                dst_off += chunk;
                continue;
            }
            // Check if source data is all zeros from an uncommitted
            // source page → create zero marker instead of frame.
            let is_src_uncommitted =
                aux_vmo.committed_pages_in_range(src_off / PAGE_SIZE, src_off / PAGE_SIZE + 1) == 0;
            let is_zero_page = is_src_uncommitted && buf[..chunk].iter().all(|&b| b == 0);
            if is_zero_page {
                vmo.insert_zero_marker(page_idx);
                // #967: Fuchsia's userpager dirty-tracks every page,
                // and pages supplied to a non-TRAP_DIRTY pager are
                // writable without trapping — they are BORN DIRTY.
                // Zircon's DetachSource keeps dirty pages and zero
                // intervals; zCore's decommit_clean_pages was treating
                // them as clean (no dirty entry) and reclaimed every
                // supplied page at pager detach, so post-detach
                // accesses faulted with BAD_STATE (50+ spurious
                // usercopy aborts per boot across pkg-served
                // processes). auto_mark_dirty is a no-op for
                // TRAP_DIRTY VMOs, whose pages stay clean until an
                // explicit dirty op — matching Zircon.
                vmo.auto_mark_dirty(page_idx);
            } else {
                if let Err(e) = vmo.write(dst_off, &buf[..chunk]) {
                    vmo.set_supplying(false);
                    let written = dst_off - offset as usize;
                    if written > 0 {
                        vmo.complete_pager_requests(offset as usize, written);
                    }
                    return Err(e);
                }
                // #967: see the zero-marker branch above.
                vmo.auto_mark_dirty(page_idx);
                crate::vm::VMO_PAGER_PAGES.add(1);
            }
            src_off += chunk;
            dst_off += chunk;
        }
        // Done supplying — restore the pager-backed guard.
        vmo.set_supplying(false);
        // Decommit source pages from the aux VMO — supply_pages
        // transfers ownership. After this, reads from the aux VMO's
        // mapped addresses return zeros (matching Fuchsia's behavior).
        let _ = aux_vmo.decommit(aux_offset as usize, length as usize);
        // Wake threads waiting for pages in this range.
        vmo.complete_pager_requests(offset as usize, length as usize);
        Ok(())
    }

    /// Perform a pager operation on a range of a pager-backed VMO.
    pub fn op_range(
        &self,
        op: u32,
        vmo: &Arc<VmObject>,
        offset: u64,
        length: u64,
        data: u64,
    ) -> ZxResult {
        // Validate op code first.
        if !matches!(
            op,
            ZX_PAGER_OP_FAIL
                | ZX_PAGER_OP_DIRTY
                | ZX_PAGER_OP_WRITEBACK_BEGIN
                | ZX_PAGER_OP_WRITEBACK_END
        ) {
            return Err(ZxError::NOT_SUPPORTED);
        }
        let is_writeback = op == ZX_PAGER_OP_WRITEBACK_BEGIN || op == ZX_PAGER_OP_WRITEBACK_END;
        if is_writeback {
            // Writeback: VMO must be (or have been) pager-backed.
            if !vmo.is_pager_backed() && !vmo.was_pager_backed() {
                return Err(ZxError::INVALID_ARGS);
            }
            // Verify this pager owns the VMO. For detached VMOs,
            // check the stored pager KoID.
            if vmo.is_pager_backed() {
                let inner = self.inner.lock();
                if !inner
                    .vmos
                    .iter()
                    .any(|pv| pv.vmo.upgrade().is_some_and(|v| Arc::ptr_eq(&v, vmo)))
                {
                    return Err(ZxError::INVALID_ARGS);
                }
                drop(inner);
            } else if vmo.pager_koid() != self.base.id {
                return Err(ZxError::INVALID_ARGS);
            }
        } else {
            // FAIL/DIRTY: VMO must have an active pager.
            if !vmo.is_pager_backed() {
                return Err(ZxError::INVALID_ARGS);
            }
            let inner = self.inner.lock();
            if !inner
                .vmos
                .iter()
                .any(|pv| pv.vmo.upgrade().is_some_and(|v| Arc::ptr_eq(&v, vmo)))
            {
                return Err(ZxError::INVALID_ARGS);
            }
            drop(inner);
        }
        // Validate alignment.
        if !(offset as usize).is_multiple_of(PAGE_SIZE)
            || !(length as usize).is_multiple_of(PAGE_SIZE)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        // Validate range doesn't overflow and is within VMO bounds.
        let end = (offset as usize)
            .checked_add(length as usize)
            .ok_or(ZxError::OUT_OF_RANGE)?;
        if end > vmo.len() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        match op {
            ZX_PAGER_OP_FAIL => {
                // Data must be a properly sign-extended 32-bit value.
                // Reject if the 64-bit value doesn't match the sign-
                // extended form of its lower 32 bits.
                let data_i32 = data as i32;
                if data != (data_i32 as i64 as u64) {
                    return Err(ZxError::INVALID_ARGS);
                }
                // Only specific negative Fuchsia error codes are allowed.
                // Values match current Fuchsia ABI (post-renumbering).
                let err = if data_i32 == -40 {
                    ZxError::IO // ZX_ERR_IO
                } else if data_i32 == -42 {
                    ZxError::IO_DATA_INTEGRITY // ZX_ERR_IO_DATA_INTEGRITY
                } else if data_i32 == -15 {
                    ZxError::BUFFER_TOO_SMALL // ZX_ERR_BUFFER_TOO_SMALL
                } else if data_i32 == -20 {
                    ZxError::BAD_STATE // ZX_ERR_BAD_STATE
                } else if data_i32 == -54 {
                    ZxError::NO_SPACE // ZX_ERR_NO_SPACE
                } else {
                    return Err(ZxError::INVALID_ARGS);
                };
                vmo.fail_pager_requests_range(offset as usize, length as usize, err);
                Ok(())
            }
            ZX_PAGER_OP_DIRTY => {
                // data must be 0.
                if data != 0 {
                    return Err(ZxError::INVALID_ARGS);
                }
                // OP_DIRTY requires TRAP_DIRTY on the VMO.
                if !vmo.is_trap_dirty() {
                    return Err(ZxError::NOT_SUPPORTED);
                }
                // Can only dirty supplied (committed) pages.
                vmo.mark_pages_dirty(offset as usize, length as usize)
            }
            ZX_PAGER_OP_WRITEBACK_BEGIN => {
                // data must be 0 or ZX_VMO_DIRTY_RANGE_IS_ZERO (1).
                const ZX_VMO_DIRTY_RANGE_IS_ZERO: u64 = 1;
                if data != 0 && data != ZX_VMO_DIRTY_RANGE_IS_ZERO {
                    return Err(ZxError::INVALID_ARGS);
                }
                vmo.writeback_begin(offset as usize, length as usize, data);
                Ok(())
            }
            ZX_PAGER_OP_WRITEBACK_END => {
                // data must be 0.
                if data != 0 {
                    return Err(ZxError::INVALID_ARGS);
                }
                vmo.writeback_end(offset as usize, length as usize);
                Ok(())
            }
            _ => Err(ZxError::NOT_SUPPORTED),
        }
    }
}

impl Drop for Pager {
    fn drop(&mut self) {
        let inner = self.inner.lock();
        for pv in &inner.vmos {
            if let Some(vmo) = pv.vmo.upgrade() {
                // Same order as detach_vmo: clear the pager association
                // FIRST (sets pager_detached so waiters arriving after
                // the drain fail with BAD_STATE instead of parking
                // forever), THEN drain the already-registered waiters.
                vmo.clear_pager();
                vmo.fail_pager_requests(ZxError::BAD_STATE);
            }
        }
    }
}

use hal::PAGE_SIZE;

// Pager operation codes (from Fuchsia's zircon/types.h)
const ZX_PAGER_OP_FAIL: u32 = 1;
const ZX_PAGER_OP_DIRTY: u32 = 2;
const ZX_PAGER_OP_WRITEBACK_BEGIN: u32 = 3;
const ZX_PAGER_OP_WRITEBACK_END: u32 = 4;

#[cfg(test)]
#[serial_test::parallel]
mod tests {
    use super::*;
    use crate::signal::Port;
    use crate::vm::VmObject;

    fn test_port() -> Arc<Port> {
        Port::new(0).unwrap()
    }

    #[test]
    fn create_pager() {
        let pager = Pager::new();
        assert_eq!(pager.inner.lock().vmos.len(), 0);
    }

    #[test]
    fn create_vmo() {
        let pager = Pager::new();
        let port = test_port();
        let vmo = pager.create_vmo(0, &port, 0, PAGE_SIZE as u64).unwrap();
        assert_eq!(vmo.len(), PAGE_SIZE);
        assert_eq!(pager.inner.lock().vmos.len(), 1);
    }

    #[test]
    fn detach_vmo() {
        let pager = Pager::new();
        let port = test_port();
        let vmo = pager.create_vmo(0, &port, 0, PAGE_SIZE as u64).unwrap();
        assert_eq!(pager.inner.lock().vmos.len(), 1);
        pager.detach_vmo(&vmo).unwrap();
        assert_eq!(pager.inner.lock().vmos.len(), 0);

        // Detaching again should fail
        assert!(pager.detach_vmo(&vmo).is_err());
    }

    #[test]
    fn content_size_is_the_requested_size_not_page_rounded() {
        // zx_pager_create_vmo: the VMO length is rounded to pages, but
        // the content/stream size is the requested size. A zx_stream
        // must not expose the rounding (FAR readers seek to the end).
        let pager = Pager::new();
        let port = test_port();
        let requested = (2 * PAGE_SIZE + 123) as u64;
        let vmo = pager
            .create_vmo(0, &port, 0, requested)
            .expect("create_vmo failed");
        assert_eq!(vmo.len(), 3 * PAGE_SIZE, "VMO length is page-rounded");
        assert_eq!(
            vmo.content_size(),
            requested as usize,
            "content size must be the requested (unrounded) size"
        );
    }

    #[test]
    fn reference_of_pager_vmo_is_unidirectionally_cloneable() {
        // The ELF loader gets library blobs as REFERENCE children of the
        // pager-backed file VMO (fuchsia.io File.GetBackingMemory) and
        // then clones the writable segment with
        // zx_vmo_create_child(SNAPSHOT_AT_LEAST_ON_WRITE).
        //
        // VMObjectSlice used to inherit the trait default
        // `can_unidirectional_clone() == false`, so such a window
        // reported "cannot clone" and the create_child failed with
        // NOT_SUPPORTED (the intermittent `Error loading shared library
        // libfostr_shared.so` during D2). Cloneability is the parent
        // cow pages' property, not the window's.
        let pager = Pager::new();
        let port = test_port();
        let vmo = pager
            .create_vmo(0, &port, 0, (PAGE_SIZE * 2) as u64)
            .unwrap();
        let reference = vmo.create_reference_slice(0, vmo.len(), false).unwrap();

        assert!(
            reference.can_unidirectional_clone(),
            "a reference over a pager VMO must be unidirectionally cloneable"
        );

        // The exact loader path: clone the reference's cow pages with
        // SNAPSHOT_AT_LEAST_ON_WRITE; the child is parented to the
        // reference (parent_koid) but lives in the pager's cow tree.
        let child = reference
            .create_child_unidirectional(0, PAGE_SIZE, false)
            .expect("SNAPSHOT_AT_LEAST_ON_WRITE through a reference must succeed");
        assert_eq!(child.len(), PAGE_SIZE);
        assert!(child.can_unidirectional_clone());
        assert!(
            child.parent().is_some_and(|p| Arc::ptr_eq(&p, &reference)),
            "the child is parented to the reference (parent_koid semantics)"
        );
    }

    #[test]
    fn stream_read_on_unsupplied_pager_page_is_should_wait() {
        // Issue #523 D2: a synchronous stream read over a pager VMO must
        // report SHOULD_WAIT for a page that is not resident yet, so the
        // caller can demand it and retry. Reporting EOF here is what made
        // pkg-cache's FAR reader fail with "failed to fill whole buffer".
        use crate::vm::Stream;
        let pager = Pager::new();
        let port = test_port();
        let vmo = pager.create_vmo(0, &port, 0, PAGE_SIZE as u64).unwrap();
        let stream = Stream::create(vmo.clone(), 0, 0);

        let mut buf = [0xEEu8; 16];
        assert_eq!(
            stream.read(&mut buf).unwrap_err(),
            ZxError::SHOULD_WAIT,
            "an unsupplied pager page must not be reported as EOF"
        );

        // Supply the page; the same read now returns the data.
        let src = VmObject::new_paged(1);
        src.write(0, &[0xABu8; 16]).unwrap();
        pager
            .supply_pages(&vmo, 0, PAGE_SIZE as u64, &src, 0)
            .unwrap();
        let n = stream.read(&mut buf).unwrap();
        assert_eq!(n, 16);
        assert_eq!(buf, [0xABu8; 16]);
    }

    #[test]
    fn supply_pages() {
        let pager = Pager::new();
        let port = test_port();
        let pager_vmo = pager.create_vmo(0, &port, 0, PAGE_SIZE as u64).unwrap();

        // Create a source VMO with data
        let src_vmo = VmObject::new_paged(1);
        src_vmo.write(0, b"pager data!").unwrap();

        // Supply the page
        let result = pager.supply_pages(&pager_vmo, 0, PAGE_SIZE as u64, &src_vmo, 0);
        assert!(result.is_ok());
    }

    #[test]
    fn op_range_on_wrong_vmo() {
        let pager = Pager::new();
        let port = test_port();
        let _pager_vmo = pager.create_vmo(0, &port, 0, PAGE_SIZE as u64).unwrap();
        let other_vmo = VmObject::new_paged(1);
        // Operating on a VMO that doesn't belong to this pager should fail
        assert!(pager
            .op_range(ZX_PAGER_OP_FAIL, &other_vmo, 0, PAGE_SIZE as u64, 0)
            .is_err());
    }
}

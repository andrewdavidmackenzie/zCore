//! Lock-order graph for the VM subsystem (#829 Batch 5E-1).
//!
//! The levels and edges below were derived from the *actual blocking
//! paths* in the code (each edge cites its site). Note that two
//! historical documents disagreed with the code and were corrected
//! here: the old lockdep's hierarchy placed VmObjectInner before
//! VmMappingInner with the reverse justification, and the #711
//! comment claimed the page-fault handler holds the mapping inner
//! across VMO calls — it does not (it is collect-then-act); the real
//! VMO→mapping nesting is the eager-map path.
//!
//! ```text
//! Unlocked → VmarInnerLock  ──→ VmMappingInnerLock ──→ PageTableLock
//! Unlocked → StreamInnerLock ↘   ↗
//! Unlocked → VmObjectInnerLock ──┘ (→ PageTableLock)
//! ```
//!
//! ## Edges (each verified against a blocking acquisition site)
//!
//! - `VmarInnerLock → VmMappingInnerLock`: destroy/split holds the
//!   VMAR inner across `map.cut()` (which takes the mapping inner).
//! - `VmarInnerLock → VmObjectInnerLock`: destroy/split calls
//!   `new.vmo.append_mapping(..)` under the VMAR inner.
//! - `VmarInnerLock → PageTableLock`: allocation clears stale PTEs
//!   with `page_table.lock().unmap_cont(..)` under the VMAR inner
//!   (task context — legal KernelMutex discipline; the deferral
//!   alternative opened an ownership window, CodeRabbit #1105).
//! - `VmObjectInnerLock → VmMappingInnerLock`: the eager-map path —
//!   `VmMapping::map` runs its callback under
//!   `vmo.commit_pages_with(..)`, which holds the VMO lock while the
//!   callback takes the mapping inner (then the page table).
//! - `VmObjectInnerLock → PageTableLock`: `range_change` takes
//!   `page_table.lock()` while its caller (resize/decommit) holds
//!   the VMO lock.
//! - `VmMappingInnerLock → PageTableLock`: `VmMapping::map`'s
//!   callback, `unmap`, and `unmap_all_pages` take the page table
//!   under the mapping inner.
//! - `StreamInnerLock → VmObjectInnerLock`: `Stream::read`/`write`
//!   hold the stream inner across `read_at`/`write_at`.
//!
//! ## Deliberately absent edge
//!
//! `VmMappingInnerLock → VmObjectInnerLock` does **not** exist:
//! nothing blocks on a VMO lock while holding a mapping lock (the
//! fault handler and `fill_in_task_status` are collect-then-act).
//! Since the eager-map path blocks VMO → mapping, a blocking
//! mapping → VMO acquisition would be an ABBA against it — a
//! compile error against this graph. The #711 `try_lock` in
//! `range_change` predates the fault handler's restructure to
//! collect-then-act; its original rationale ("the fault handler
//! holds mapping then VMO") no longer describes the code, but the
//! try_lock is retained as defense-in-depth for the PTE-skip
//! caveat documented there.
//!
//! ## Same-type disciplines (documented; not graph-expressible)
//!
//! - COW tree: never hold one VMO's lock across another VMO's lock —
//!   collect-then-act (upgrade the parent Arc, drop the guard, call).
//! - VMAR tree: parent before child (`Drop` clears children under the
//!   parent inner, which takes child inners in the child `Drop`s).
//!
//! `PagerInnerLock` is currently a leaf (collect-then-act everywhere)
//! and is not declared; it joins when it gains a nested path.

use hal::vm::GenericPageTable;
use lock::lockgraph::{LockAfter, LockFor, Unlocked};
use lock::KernelMutexGuard;

use super::stream::Stream;
use super::vmar::{VmAddressRegion, VmMapping};
use super::vmo::VmObject;

// ── Lock levels ─────────────────────────────────────────────────────

/// The `VmAddressRegion::inner` lock.
pub enum VmarInnerLock {}

/// The `VmMapping::inner` lock.
pub enum VmMappingInnerLock {}

/// The `VmObject::inner` lock.
pub enum VmObjectInnerLock {}

/// The shared page-table lock (`Arc<KernelMutex<dyn GenericPageTable>>`).
pub enum PageTableLock {}

/// The `Stream::inner` lock.
pub enum StreamInnerLock {}

// ── The graph ───────────────────────────────────────────────────────
//
// Single-parent levels use `impl_lock_after!` (its transitivity
// blanket is unambiguous). Multi-parent levels — VmMappingInnerLock
// (after VMAR or VMO), VmObjectInnerLock (after VMAR or Stream), and
// PageTableLock (after every level) — must use DIRECT impls
// enumerating their predecessors: the macro's blankets would overlap
// on the shared predecessors (e.g. both would claim
// `LockAfter<Unlocked>` for the same level) and fail to compile.
// Cycle-safety of the direct impls is verified by inspection: the
// graph VMAR→{Mapping,VMO,PT}, VMO→{Mapping,PT}, Mapping→PT,
// Stream→VMO is acyclic.

// Roots (direct impls — see lockgraph docs).
impl LockAfter<Unlocked> for VmarInnerLock {}
impl LockAfter<Unlocked> for StreamInnerLock {}

// VMO: reachable from Unlocked (every plain vmo.read/write), after
// the VMAR (destroy/split's append_mapping), or after a stream.
// Note: the mapping is DOWNSTREAM of the VMO (the eager-map path),
// not upstream.
impl LockAfter<Unlocked> for VmObjectInnerLock {}
impl LockAfter<VmarInnerLock> for VmObjectInnerLock {}
impl LockAfter<StreamInnerLock> for VmObjectInnerLock {}

// Mapping: after the VMAR (destroy/split) or after the VMO (the
// eager-map callback runs under commit_pages_with's VMO lock).
// The REVERSE (Mapping → VMO) is deliberately absent — see the
// module docs.
impl LockAfter<Unlocked> for VmMappingInnerLock {}
impl LockAfter<VmarInnerLock> for VmMappingInnerLock {}
impl LockAfter<VmObjectInnerLock> for VmMappingInnerLock {}

// Page table: the terminal lock in every chain — reachable from
// Unlocked and after every other VM level. The VmarInnerLock →
// PageTableLock edge stays: map_ext's pager-backed stale-PTE clear
// runs inline under the VMAR guard (the deferral alternative opened
// an ownership window — see the map_ext comment; CodeRabbit #1105).
// The map path is task context, so the blocking acquisition is the
// legal KernelMutex discipline, not the #829/#862 tripwire shape.
impl LockAfter<Unlocked> for PageTableLock {}
impl LockAfter<VmarInnerLock> for PageTableLock {}
impl LockAfter<VmObjectInnerLock> for PageTableLock {}
impl LockAfter<VmMappingInnerLock> for PageTableLock {}
impl LockAfter<StreamInnerLock> for PageTableLock {}

// ── LockFor: connecting levels to the real fields ──────────────────

impl LockFor<VmarInnerLock> for VmAddressRegion {
    type Data = Option<super::vmar::VmarInner>;
    type Guard<'l> = KernelMutexGuard<'l, Option<super::vmar::VmarInner>>;
    fn lock(&self) -> Self::Guard<'_> {
        self.inner.lock()
    }
}

impl LockFor<PageTableLock> for VmAddressRegion {
    // `dyn GenericPageTable` is unsized; `Data` is informational only
    // (the machinery uses `Guard`).
    type Data = ();
    type Guard<'l> = KernelMutexGuard<'l, dyn GenericPageTable>;
    fn lock(&self) -> Self::Guard<'_> {
        self.page_table.lock()
    }
}

impl LockFor<VmMappingInnerLock> for VmMapping {
    type Data = super::vmar::VmMappingInner;
    type Guard<'l> = KernelMutexGuard<'l, super::vmar::VmMappingInner>;
    fn lock(&self) -> Self::Guard<'_> {
        self.inner.lock()
    }
}

impl LockFor<PageTableLock> for VmMapping {
    // See the VmAddressRegion impl — `Data` is informational only.
    type Data = ();
    type Guard<'l> = KernelMutexGuard<'l, dyn GenericPageTable>;
    fn lock(&self) -> Self::Guard<'_> {
        self.page_table.lock()
    }
}

impl LockFor<VmObjectInnerLock> for VmMapping {
    type Data = super::vmo::VmObjectInner;
    type Guard<'l> = KernelMutexGuard<'l, super::vmo::VmObjectInner>;
    fn lock(&self) -> Self::Guard<'_> {
        self.vmo.inner.lock()
    }
}

impl LockFor<VmObjectInnerLock> for VmObject {
    type Data = super::vmo::VmObjectInner;
    type Guard<'l> = KernelMutexGuard<'l, super::vmo::VmObjectInner>;
    fn lock(&self) -> Self::Guard<'_> {
        self.inner.lock()
    }
}

impl LockFor<StreamInnerLock> for Stream {
    type Data = super::stream::StreamInner;
    type Guard<'l> = KernelMutexGuard<'l, super::stream::StreamInner>;
    fn lock(&self) -> Self::Guard<'_> {
        self.inner.lock()
    }
}

// ── Tests ───────────────────────────────────────────────────────────
//
// The compile-fail doc tests below reproduce the two forbidden
// acquisition shapes; the unit tests exercise the legal chains.

/// The ABBA guard: holding a mapping lock and then blocking on a VMO
/// lock. The eager-map path blocks VMO → mapping (under
/// `commit_pages_with`), so a blocking mapping → VMO acquisition
/// would deadlock against it. Nothing in the code does this today
/// (the fault handler and `fill_in_task_status` are
/// collect-then-act) — and it must stay that way.
///
/// ```compile_fail
/// use lock::lockgraph::{LockFor, Locked};
/// use zircon_object::vm::lock_order::{
///     VmFixture as Vm, VmMappingInnerLock, VmObjectInnerLock,
/// };
///
/// let v = Vm::new();
/// let mut locked = Locked::new(&v);
/// let (_map_guard, map_ctx) = locked.lock_and::<VmMappingInnerLock>();
/// // Mapping → VMO has no edge — the eager-map path holds the
/// // reverse order.
/// let _vmo_guard = map_ctx.lock::<VmObjectInnerLock>();
/// ```
///
/// The reverse-VMAR pattern: holding a mapping lock and then
/// acquiring the VMAR lock (the graph is VMAR → mapping).
///
/// ```compile_fail
/// use lock::lockgraph::{LockFor, Locked};
/// use zircon_object::vm::lock_order::{
///     VmFixture as Vm, VmarInnerLock, VmMappingInnerLock,
/// };
///
/// let v = Vm::new();
/// let mut locked = Locked::new(&v);
/// let (_map_guard, map_ctx) = locked.lock_and::<VmMappingInnerLock>();
/// let _vmar_guard = map_ctx.lock::<VmarInnerLock>();
/// ```
///
/// #1083: the VMAR → page-table pattern — a blocking PageTable
/// (spinlock) acquisition under the VMAR inner was the
/// spinlock→KernelMutex nesting window behind the historical
/// `VmarInnerLock contended while IrqLock held` tripwire. That edge
/// is legal (task context, KernelMutex discipline) and stays — the
/// deferral alternative opened an ownership window (CodeRabbit
/// #1105: a SPECIFIC_OVERWRITE between the guard-drop and the
/// deferred clear would have its fresh PTEs wiped). See the
/// `VmarInnerLock → PageTableLock` edge comment in the module docs.
///
/// The compile-fail test that briefly guarded the removed edge was
/// itself removed with the restoration.
#[cfg(test)]
#[allow(dead_code)] // constructed by the compile-fail doc tests above
pub(crate) struct VmFixture {
    vmar: lock::KernelMutex<u32>,
    mapping: lock::KernelMutex<u64>,
    vmo: lock::KernelMutex<u16>,
    page_table: lock::KernelMutex<u8>,
    stream: lock::KernelMutex<u32>,
}

#[cfg(test)]
impl VmFixture {
    #[allow(dead_code)] // used by the compile-fail doc tests above
    pub(crate) fn new() -> Self {
        VmFixture {
            vmar: lock::KernelMutex::new(1),
            mapping: lock::KernelMutex::new(2),
            vmo: lock::KernelMutex::new(3),
            page_table: lock::KernelMutex::new(4),
            stream: lock::KernelMutex::new(5),
        }
    }
}

#[cfg(test)]
impl LockFor<VmarInnerLock> for VmFixture {
    type Data = u32;
    type Guard<'l> = KernelMutexGuard<'l, u32>;
    fn lock(&self) -> Self::Guard<'_> {
        self.vmar.lock()
    }
}

#[cfg(test)]
impl LockFor<VmMappingInnerLock> for VmFixture {
    type Data = u64;
    type Guard<'l> = KernelMutexGuard<'l, u64>;
    fn lock(&self) -> Self::Guard<'_> {
        self.mapping.lock()
    }
}

#[cfg(test)]
impl LockFor<VmObjectInnerLock> for VmFixture {
    type Data = u16;
    type Guard<'l> = KernelMutexGuard<'l, u16>;
    fn lock(&self) -> Self::Guard<'_> {
        self.vmo.lock()
    }
}

#[cfg(test)]
impl LockFor<PageTableLock> for VmFixture {
    type Data = u8;
    type Guard<'l> = KernelMutexGuard<'l, u8>;
    fn lock(&self) -> Self::Guard<'_> {
        self.page_table.lock()
    }
}

#[cfg(test)]
impl LockFor<StreamInnerLock> for VmFixture {
    type Data = u32;
    type Guard<'l> = KernelMutexGuard<'l, u32>;
    fn lock(&self) -> Self::Guard<'_> {
        self.stream.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lock::lockgraph::Locked;
    use lock::KernelMutex;

    #[test]
    fn legal_vmar_mapping_page_table_chain() {
        let v = VmFixture::new();
        let mut locked = Locked::new(&v);
        let (_v, mut ctx) = locked.lock_and::<VmarInnerLock>();
        let (_m, mut ctx) = ctx.lock_and::<VmMappingInnerLock>();
        let _pt = ctx.lock::<PageTableLock>();
    }

    #[test]
    fn legal_eager_map_order_vmo_mapping_page_table() {
        // The eager-map path's real order: the commit_pages_with
        // callback runs under the VMO lock and takes the mapping
        // inner, then the page table.
        let v = VmFixture::new();
        let mut locked = Locked::new(&v);
        let (_o, mut ctx) = locked.lock_and::<VmObjectInnerLock>();
        let (_m, mut ctx) = ctx.lock_and::<VmMappingInnerLock>();
        let _pt = ctx.lock::<PageTableLock>();
    }

    #[test]
    fn legal_stream_vmo_chain() {
        let v = VmFixture::new();
        let mut locked = Locked::new(&v);
        let (_s, mut ctx) = locked.lock_and::<StreamInnerLock>();
        let _o = ctx.lock::<VmObjectInnerLock>();
    }

    #[test]
    fn legal_transitive_vmar_straight_to_page_table() {
        let v = VmFixture::new();
        let mut locked = Locked::new(&v);
        let (_v, mut ctx) = locked.lock_and::<VmarInnerLock>();
        // Transitivity: VMAR → (mapping → VMO →) page table. The edge
        // is legal (task-context KernelMutex discipline — see the map_ext
        // comment; the deferral alternative opened an ownership window).
        let _pt = ctx.lock::<PageTableLock>();
    }

    #[test]
    fn legal_unlocked_entry_at_any_level() {
        // Every level is reachable from a root, so any level can be
        // entered with no locks held.
        let v = VmFixture::new();
        let mut locked = Locked::new(&v);
        let (_o, _ctx) = locked.lock_and::<VmObjectInnerLock>();
        let mut locked2 = Locked::new(&v);
        let (_pt, _ctx2) = locked2.lock_and::<PageTableLock>();
        let _ = KernelMutex::new(0u8); // silence unused import when tests compile standalone
    }
}

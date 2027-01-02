use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
// use core::task::{RawWaker, RawWakerVTable};
use woke::Woke;

#[derive(Debug)]
pub struct AtomicU64SC(AtomicU64);
pub const WAKER_PAGE_SIZE: usize = 64;

impl AtomicU64SC {
    #[inline(always)]
    #[allow(unused)]
    pub fn new(val: u64) -> Self {
        AtomicU64SC(AtomicU64::new(val))
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_or(&self, val: u64) {
        self.0.fetch_or(val, Ordering::SeqCst);
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_and(&self, val: u64) {
        self.0.fetch_and(val, Ordering::SeqCst);
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_add(&self, val: u64) -> u64 {
        self.0.fetch_add(val, Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_sub(&self, val: u64) -> u64 {
        self.0.fetch_sub(val, Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn load(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn swap(&self, val: u64) -> u64 {
        self.0.swap(val, Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn as_mut_ptr(&mut self) -> *mut u64 {
        self.0.as_ptr()
    }
}

/// A page is used by the scheduler to hold the current status of 64 different futures in the
/// scheduler. So we use 64bit integers where the ith bit represents the ith future. Pages are
/// arranged by the scheduler in a `pages` vector of pages which grows as needed allocating space
/// for 64 more futures at a time.
#[derive(Debug)]
#[repr(align(64))]
pub struct WakerPage {
    /// A 64 element bit vector representing the futures for this page which have been notified
    /// by a wake and are ready to be polled again. The ith bit represents the ith future in the
    /// corresponding memory slab.
    notified: AtomicU64SC,
    /// #1103/#1146 slot generations: bumped every time a slot is
    /// (re)initialized for a new occupant. `WakerTarget`s capture the
    /// generation at build/redirect time and reject operations from
    /// clones of a PREVIOUS occupant — a leaked waker clone (held by
    /// a kernel registration that outlived its task) otherwise fires
    /// `notify`/`mark_dropped` into the recycled slot, and a stale
    /// `mark_dropped` makes `take_notified` silently discard the new
    /// occupant's wakes: the task strands in its blocking wait with
    /// `notified=0` forever (the frozen-serve-task wedge, RCA on
    /// #1103/#1146).
    gens: [AtomicU32; 64],
    /// #862 diagnostics: total wake count per slot (saturating). Lets
    /// the stuck-task dumper distinguish a storm of wakes from a
    /// single lost wake.
    wake_counts: [AtomicU64SC; 64],
    /// #1062 diagnostics: TSC (x86_64) or a global progress counter
    /// at the LAST wake per slot. Two dumps compared over time show
    /// whether wakes are still arriving for stranded tasks.
    wake_last: [AtomicU64; 64],
    // completed: AtomicU64SC,
    dropped: AtomicU64SC,
    borrowed: AtomicU64SC,
    /// CPU ID that owns this waker page. Used for cross-CPU IPI wakeup.
    cpu_id: AtomicU8,
}

impl WakerPage {
    pub fn new_inner() -> Self {
        WakerPage {
            notified: AtomicU64SC::new(0),
            gens: core::array::from_fn(|_| AtomicU32::new(0)),
            wake_counts: core::array::from_fn(|_| AtomicU64SC::new(0)),
            wake_last: core::array::from_fn(|_| AtomicU64::new(0)),
            // completed: AtomicU64SC::new(0),
            dropped: AtomicU64SC::new(0),
            borrowed: AtomicU64SC::new(0),
            // Host tests cannot read the per-CPU id (bare-metal GS
            // access); the field is only used for IPI targeting,
            // which tests never exercise.
            cpu_id: AtomicU8::new(if cfg!(test) { 0 } else { crate::arch::cpu_id() }),
        }
    }

    pub fn new() -> Arc<Self> {
        Arc::new(WakerPage::new_inner())
    }

    /// Create a new WakerPage owned by a specific CPU.
    /// Used when a task is spawned on a remote CPU — the page must
    /// record the owning CPU, not the spawning CPU, so that IPI
    /// wakeups are sent to the correct target.
    pub fn new_for_cpu(cpu_id: u8) -> Arc<Self> {
        let mut page = WakerPage::new_inner();
        page.cpu_id = AtomicU8::new(cpu_id);
        Arc::new(page)
    }

    /// Get the owning CPU ID.
    pub fn owner_cpu(&self) -> u8 {
        self.cpu_id.load(Ordering::Relaxed)
    }

    pub fn initialize(&self, idx: usize) {
        debug_assert!(idx < 64);
        // A new occupant: retire every waker clone of the previous
        // one (see `gens` above). Wrapping: 4 billion recycles of one
        // slot is fine to alias.
        self.gens[idx].fetch_add(1, Ordering::Relaxed);
        self.notified.fetch_or(1 << idx);
        // self.completed.fetch_and(!(1 << idx));
        self.dropped.fetch_and(!(1 << idx));
        self.borrowed.fetch_and(!(1 << idx));
    }

    /// #1103/#1146: the current generation of a slot.
    pub fn gen(&self, idx: usize) -> u32 {
        debug_assert!(idx < 64);
        self.gens[idx].load(Ordering::Relaxed)
    }

    pub fn mark_dropped(&self, idx: usize) {
        debug_assert!(idx < 64);
        self.dropped.fetch_or(1 << idx);
    }

    // pub fn mark_complete(&self, idx: usize) {
    //     debug_assert!(idx < 64);
    //     self.completed.fetch_or(1 << idx);
    // }

    /// #862 diagnostics: total wakes this slot has received.
    pub fn wake_count(&self, idx: usize) -> u64 {
        self.wake_counts[idx].load()
    }

    pub fn notify(&self, offset: usize) -> u64 {
        debug_assert!(offset < 64);
        let count = self.wake_counts[offset].fetch_add(1) + 1;
        // #1062: record the wake time (TSC ticks on x86_64; a global
        // progress counter elsewhere) so periodic stuck dumps show
        // whether wakes still arrive per slot.
        #[cfg(target_arch = "x86_64")]
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        #[cfg(not(target_arch = "x86_64"))]
        let now = crate::task_collection::FOUND_COUNT.load(Ordering::Relaxed);
        self.wake_last[offset].store(now, Ordering::Relaxed);
        crate::waker_page::WAKE_AUDIT.push(
            self as *const _ as usize,
            offset,
            crate::waker_page::SWEEP_GEN.load(Ordering::Relaxed),
        );
        self.notified.fetch_or(1 << offset);
        count
    }

    /// #1062 diagnostics: TSC/counter timestamp of the last wake on a
    /// slot.
    pub fn wake_last(&self, idx: usize) -> u64 {
        self.wake_last[idx].load(Ordering::Relaxed)
    }

    pub fn mark_borrowed(&self, offset: usize, borrowed: bool) {
        debug_assert!(offset < 64);
        if borrowed {
            self.borrowed.fetch_or(1 << offset);
        } else {
            self.borrowed.fetch_and(!(1 << offset));
        }
    }

    // pub fn mark_completed(&self, offset: usize) {
    //     debug_assert!(offset < 64);
    //     self.completed.fetch_or(1 << offset);
    // }

    /// Return a bit vector representing the futures in this page which are ready to be
    /// polled again.
    ///
    /// Atomically takes all notified bits, then masks out futures that are currently
    /// borrowed (being polled) or dropped (completed). Any notifications that arrive
    /// while a future is borrowed would be lost by the `swap(0)`, so we restore
    /// those masked-out bits back into `notified` to ensure they are seen on the
    /// next call.
    ///
    /// #943 mode-B: a notification on a DROPPED slot is NOT restored.
    /// The task is gone — the wake is stale by definition — and the
    /// old restore loop pinned such bits in `notified` forever (each
    /// scan took and re-set them), tripping the storm detector on
    /// every scan and racing the per-slot wake counters. Discard
    /// them; slot reuse (`initialize`) re-arms the slot cleanly.
    pub fn take_notified(&self) -> u64 {
        let raw = self.notified.swap(0);
        let borrowed = self.borrowed.load();
        let dropped = self.dropped.load();
        // Restore notifications we couldn't act on because the slot
        // is mid-poll; they must survive until the poll finishes.
        let deferred = raw & borrowed;
        if deferred != 0 {
            self.notified.fetch_or(deferred);
        }
        // #1103/#1146: a wake filtered out by a dropped bit is the
        // pre-generation-tag loss signature. Count it so the [stuck]
        // dump can distinguish "no wake ever fired" from "a stale
        // dropped bit ate the wake". (Legitimate completions drop
        // their slot AFTER the final poll and never re-park, so a
        // dropped-filtered wake on a live kernel should be rare;
        // with generation tags, stale mark_dropped ops are rejected
        // before they can set the bit at all.)
        let eaten = raw & !borrowed & dropped;
        if eaten != 0 {
            DISCARDED_DROPPED_WAKE.fetch_add(eaten.count_ones() as u64, Ordering::Relaxed);
        }
        raw & !borrowed & !dropped
    }

    /// Peek at notified bits without clearing them.
    pub fn peek_notified(&self) -> u64 {
        self.notified.load()
    }

    /// #862 diagnostics: peek dropped bits without consuming.
    pub fn peek_dropped(&self) -> u64 {
        self.dropped.load()
    }

    /// #862 diagnostics: peek borrowed (mid-poll) bits without
    /// consuming. A notification on a borrowed slot is deferred by
    /// `take_notified` until the poll finishes — it persists
    /// legitimately while a poll runs.
    pub fn peek_borrowed(&self) -> u64 {
        self.borrowed.load()
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0)
    }

    pub fn clear(&self, idx: usize) {
        debug_assert!(idx < 64);
        let mask = !(1 << idx);
        self.notified.fetch_and(mask);
        // self.completed.fetch_and(mask);
        self.dropped.fetch_and(mask);
        self.borrowed.fetch_and(mask)
    }

    /// Create a `WakerRef` for a slot, with a fresh `WakerTarget`.
    /// All clones of this `WakerRef` share the same `WakerTarget`,
    /// which can be redirected during task migration.
    pub fn make_waker(self: &Arc<Self>, idx: usize, dropped: &Arc<AtomicBool>) -> WakerRef {
        WakerRef {
            target: WakerTarget::new(self.clone(), idx),
            dropped: dropped.clone(),
        }
    }

    /// Create a `WakerRef` that shares an existing `WakerTarget`.
    /// Used when re-creating a waker after task migration — the
    /// `WakerTarget` is shared with all previous waker clones so
    /// redirecting it updates everyone.
    pub fn make_waker_with_target(dropped: &Arc<AtomicBool>, target: Arc<WakerTarget>) -> WakerRef {
        WakerRef {
            target,
            dropped: dropped.clone(),
        }
    }
}

/// #1062 lost-wake audit: a bounded ring of (page_addr, slot, tsc)
/// for every fired wake. The executor's scan records a receipt when
/// it dispatches the slot; a sweeper task names any entry that
/// survives unreceived for seconds — the silent lost wake, caught in
/// the act instead of inferred from the frozen end state.
pub(crate) struct WakeAuditRing {
    inner: spin::Mutex<alloc::collections::VecDeque<(usize, usize, u64)>>,
}

/// #1103/#1146 diagnostics: waker ops rejected by the slot
/// generation check — i.e. leaked clones of a previous slot occupant
/// still firing. Each rejection names a registration site that
/// outlives its task (the withdrawal-audit follow-up); a healthy
/// kernel counts zero.
pub static STALE_WAKER_OPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// #1103/#1146 diagnostics: wakes discarded by `take_notified`
/// because the slot's dropped bit was set — the pre-generation-tag
/// loss signature (a stale `mark_dropped` eating a live occupant's
/// wake). Must stay 0 on a healthy kernel.
pub static DISCARDED_DROPPED_WAKE: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

pub fn stale_waker_ops() -> u64 {
    STALE_WAKER_OPS.load(Ordering::Relaxed)
}

pub fn discarded_dropped_wakes() -> u64 {
    DISCARDED_DROPPED_WAKE.load(Ordering::Relaxed)
}

/// Sweeper generation: bumped every sweep. Entries pushed before
/// (current - 1) that still lack a receipt are lost wakes.
pub(crate) static SWEEP_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

pub(crate) static WAKE_AUDIT: WakeAuditRing = WakeAuditRing {
    inner: spin::Mutex::new(alloc::collections::VecDeque::new()),
};

impl WakeAuditRing {
    pub fn push(&self, page: usize, slot: usize, gen: u64) {
        let mut q = self.inner.lock();
        if q.len() >= 8192 {
            q.pop_front();
        }
        q.push_back((page, slot, gen));
    }

    /// Remove the oldest unreceived entry for (page, slot).
    pub fn take_receipt(&self, page: usize, slot: usize) {
        let mut q = self.inner.lock();
        if let Some(idx) = q.iter().position(|&(p, s, _)| p == page && s == slot) {
            q.remove(idx);
        }
    }

    /// All unreceived entries (for the sweeper).
    pub fn snapshot(&self) -> alloc::collections::VecDeque<(usize, usize, u64)> {
        self.inner.lock().clone()
    }
}

/// Indirection cell for waker targeting. Shared by all `WakerRef`
/// clones for a single task. When a task migrates between CPUs, the
/// `WakerTarget` is atomically updated to point at the new CPU's
/// waker page and slot index. Existing `Waker` clones captured by
/// the future's internals continue to work correctly because they
/// dereference the `WakerTarget` on every `wake_by_ref()` call.
pub struct WakerTarget {
    inner: spin::Mutex<WakerTargetInner>,
}

struct WakerTargetInner {
    page: Arc<WakerPage>,
    idx: usize,
    /// #1103/#1146: the slot generation this target was built
    /// against. Ops are rejected when the slot has been recycled
    /// (`initialize` bumped the generation) — leaked clones of a
    /// previous occupant must not touch the new one.
    gen: u32,
}

impl WakerTarget {
    /// Create a new waker target pointing at the given page and slot.
    pub fn new(page: Arc<WakerPage>, idx: usize) -> Arc<Self> {
        let gen = page.gen(idx);
        Arc::new(Self {
            inner: spin::Mutex::new(WakerTargetInner { page, idx, gen }),
        })
    }

    /// #862 diagnostics: (owner_cpu, slot_idx) this target points at.
    pub fn debug_target(&self) -> (u8, usize) {
        let inner = self.inner.lock();
        (inner.page.owner_cpu(), inner.idx)
    }

    /// Atomically redirect this waker target to a new page and slot.
    /// Called during task migration and on every dispatch
    /// (take_task reuses the target); re-captures the slot
    /// generation so a recycled slot's stale clones stay rejected.
    pub fn redirect(&self, new_page: Arc<WakerPage>, new_idx: usize) {
        let gen = new_page.gen(new_idx);
        let mut inner = self.inner.lock();
        inner.page = new_page;
        inner.idx = new_idx;
        inner.gen = gen;
    }

    /// Atomically redirect to a new page+slot AND clear the old slot,
    /// transferring any pending notification. This is called during
    /// task migration to ensure no wake is lost between redirect and
    /// old-slot clear.
    ///
    /// The sequence under the lock is:
    /// 1. Read old page's notified bit for our slot
    /// 2. Update inner to point at new page+slot
    /// 3. Clear old page slot (notified, dropped, borrowed)
    /// 4. If old slot was notified, set notified on new page
    ///
    /// Any concurrent `wake_by_ref()` will either:
    /// - Arrive before we lock: sets old page notified → we transfer it
    /// - Arrive after we lock: blocks until we're done, then uses new page
    pub fn redirect_and_clear_old(
        &self,
        new_page: Arc<WakerPage>,
        new_idx: usize,
        old_page: &WakerPage,
        old_idx: usize,
    ) {
        let gen = new_page.gen(new_idx);
        let mut inner = self.inner.lock();
        // Check if the old slot had a pending notification.
        let old_notified = old_page.peek_notified() & (1u64 << old_idx);
        // Switch to new target.
        inner.page = new_page;
        inner.idx = new_idx;
        inner.gen = gen;
        // Clear old slot entirely.
        old_page.clear(old_idx);
        // Transfer notification to new slot if present, and IPI the
        // new CPU so it wakes from HLT/WFI to see the notification.
        if old_notified != 0 {
            inner.page.notify(inner.idx);
            crate::ipi_wakeup(inner.page.owner_cpu());
        }
    }

    /// #1103/#1146: validate the captured generation against the
    /// slot's current one. Returns false (and counts the op) when
    /// this target belongs to a previous slot occupant — its task is
    /// gone and a leaked clone must not touch the new occupant.
    fn gen_valid(inner: &WakerTargetInner) -> bool {
        if inner.page.gen(inner.idx) == inner.gen {
            true
        } else {
            STALE_WAKER_OPS.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    /// Notify the current target page and send IPI to its CPU.
    #[track_caller]
    fn notify(&self) {
        let inner = self.inner.lock();
        if !Self::gen_valid(&inner) {
            return;
        }
        let count = inner.page.notify(inner.idx);
        // #862 wake-storm diagnostics: a slot receiving tens of
        // thousands of wakes per second (the pre-hang storm observed
        // in repros — 58k wakes/sec) means some event source is
        // re-firing a task that never progresses. Log the caller
        // every 50k wakes on a slot so the storm's wake source is
        // named in the serial log.
        if count > 0 && count.is_multiple_of(50_000) {
            lock::early_error_fmt(format_args!(
                "[wake-storm] slot={} wake_count={} last source: {}\n",
                inner.idx,
                count,
                core::panic::Location::caller()
            ));
        }
        crate::ipi_wakeup(inner.page.owner_cpu());
    }

    /// Set or clear the borrowed bit on the current target page.
    fn mark_borrowed(&self, borrowed: bool) {
        let inner = self.inner.lock();
        if !Self::gen_valid(&inner) {
            return;
        }
        inner.page.mark_borrowed(inner.idx, borrowed);
    }

    /// Mark the current target page slot as dropped.
    fn mark_dropped(&self) {
        let inner = self.inner.lock();
        if !Self::gen_valid(&inner) {
            return;
        }
        inner.page.mark_dropped(inner.idx);
    }
}

pub type DroperRef = WakerRef;

pub struct WakerRef {
    target: Arc<WakerTarget>,
    dropped: Arc<AtomicBool>,
}

impl WakerRef {
    pub fn mark_borrowed(&self, borrowed: bool) {
        self.target.mark_borrowed(borrowed);
    }

    pub fn wake_by_ref(&self) {
        if !self.dropped.load(Ordering::SeqCst) {
            self.target.notify();
        }
    }

    pub fn drop_by_ref(&self) {
        if !self.dropped.swap(true, Ordering::SeqCst) {
            self.target.mark_dropped();
        }
    }

    /// Get the shared waker target. Used during task migration to
    /// redirect all existing waker clones to the new CPU's page.
    pub fn waker_target(&self) -> &Arc<WakerTarget> {
        &self.target
    }
}

impl Woke for WakerRef {
    fn wake_by_ref(waker: &Arc<Self>) {
        waker.wake_by_ref();
    }
}

impl Clone for WakerRef {
    fn clone(&self) -> Self {
        WakerRef {
            target: self.target.clone(),
            dropped: self.dropped.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_notified_discards_dropped_slot_wakes() {
        // #943 mode-B: a stale wake on a completed (dropped) slot must
        // be discarded, not restored — the old take-and-restore loop
        // pinned such bits in `notified` forever.
        let page = WakerPage::new();
        page.initialize(3);
        page.mark_dropped(3);
        page.notify(3);
        assert_eq!(page.take_notified(), 0);
        assert_eq!(page.peek_notified(), 0, "stale wake must not be restored");
    }

    #[test]
    fn take_notified_defers_borrowed_slot_wakes() {
        // A wake arriving mid-poll must survive until the poll ends.
        let page = WakerPage::new();
        page.initialize(5);
        page.mark_borrowed(5, true);
        page.notify(5);
        assert_eq!(page.take_notified(), 0);
        assert_ne!(
            page.peek_notified() & (1 << 5),
            0,
            "mid-poll wake must be deferred"
        );
        page.mark_borrowed(5, false);
        assert_ne!(page.take_notified() & (1 << 5), 0);
        assert_eq!(page.peek_notified(), 0);
    }

    #[test]
    fn stale_target_notify_rejected_after_reinitialize() {
        // #1103/#1146: a waker clone of a PREVIOUS slot occupant must
        // not notify the recycled slot — its wake would be a spurious
        // poll of the new occupant (and its mark_dropped would eat the
        // new occupant's next wake: the frozen-serve-task wedge).
        let page = WakerPage::new();
        page.initialize(2);
        let finish = Arc::new(AtomicBool::new(false));
        let old = page.make_waker(2, &finish);
        // The slot is freed and recycled by a new task.
        page.clear(2);
        page.initialize(2);
        // Consume the born-RUNNABLE bit initialize() sets.
        let _ = page.take_notified();
        old.wake_by_ref();
        assert_eq!(
            page.peek_notified(),
            0,
            "stale clone must not set the recycled slot's notified bit"
        );
        assert!(
            stale_waker_ops() >= 1,
            "the rejection must be counted (global counter; sibling tests also increment it)"
        );
    }

    #[test]
    fn stale_target_mark_dropped_rejected_after_reinitialize() {
        // The S1 regression: a leaked droper of the previous occupant
        // must not mark the recycled slot dropped — take_notified
        // would then silently discard the new occupant's wakes.
        let page = WakerPage::new();
        page.initialize(7);
        let finish = Arc::new(AtomicBool::new(false));
        let old = page.make_waker(7, &finish);
        // Slot freed and recycled.
        page.clear(7);
        page.initialize(7);
        // Consume the born-RUNNABLE bit initialize() sets.
        let _ = page.take_notified();
        old.drop_by_ref();
        assert_eq!(page.peek_dropped(), 0, "stale droper must be rejected");
        // The new occupant's wake must survive the scan.
        page.notify(7);
        assert_ne!(page.take_notified() & (1 << 7), 0);
        assert_eq!(discarded_dropped_wakes(), 0);
    }

    #[test]
    fn current_gen_wake_still_works() {
        // The generation check must not break the normal path: a
        // waker built for the CURRENT occupant wakes it fine.
        let page = WakerPage::new();
        page.initialize(4);
        let finish = Arc::new(AtomicBool::new(false));
        let w = page.make_waker(4, &finish);
        w.wake_by_ref();
        assert_ne!(page.take_notified() & (1 << 4), 0);
        w.mark_borrowed(true);
        assert_ne!(page.peek_borrowed() & (1 << 4), 0);
    }
}

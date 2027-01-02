use crate::waker_page::{DroperRef, WakerPage, WakerRef, WakerTarget, WAKER_PAGE_SIZE};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use bit_iter::BitIter;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use slab::Slab;
use spin::{Mutex, MutexGuard};
use {
    alloc::boxed::Box,
    core::future::Future,
    core::pin::Pin,
    core::task::{Context, Poll},
};

use core::fmt::{Debug, Formatter, Result};

// #[allow(unused)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    // BLOCKED,
    RUNNABLE,
    RUNNING,
}

pub struct Task {
    id: usize,
    future: Mutex<Pin<Box<dyn Future<Output = ()> + Send>>>,
    inner: Mutex<TaskInner>,
    finish: Arc<AtomicBool>,
    /// #862 diagnostics: opaque label supplied by the spawner (the
    /// Zircon thread KoID), so a [stuck] dump names the stranded
    /// thread instead of only an internal task id.
    debug_label: AtomicUsize,
    /// #862 diagnostics: the ThreadState discriminant while the task
    /// is parked in a blocking wait (0 = not waiting). Named in the
    /// stranded-task dump so a hang shows WHAT the thread waits on.
    debug_wait: AtomicU16,
    /// #943 diagnostics: total polls of this task. The [stuck] dump
    /// prints it so a hang can distinguish "never dispatched" (frozen
    /// count despite a set notified bit — dispatch chain broken) from
    /// "wake storm" (racing count — the wake source is spurious).
    poll_count: AtomicU64,
    /// #1062: TSC of the last syscall COMPLETION (the future returned
    /// to the syscall layer). Frozen while polls advance = the task
    /// is spinning inside the kernel without ever completing.
    last_user_tsc: AtomicU64,
    /// #1062: count of INTERNAL_INTR_RETRY aborts from blocking_run.
    /// Climbing on a frozen task = a suspend/kill signal spam loop
    /// restarting its syscall forever.
    intr_restarts: AtomicU64,
    /// #1062: KoID of the object this task's current blocking wait is
    /// on (0 = none/not a wait on an object). Lets the stranded-task
    /// dump name the exact port/channel a frozen thread waits on.
    debug_wait_obj: AtomicU64,
    /// #1062: syscall number of the last syscall this task completed,
    /// and the total count. Busy-loopers spinning on one syscall show
    /// a frozen last_syscall with a racing count.
    last_syscall: AtomicU64,
    syscall_count: AtomicU64,
    /// #1103/#1146: scan number of this task's last responder
    /// force-notify (0 = never). The lost-wake responder re-fires a
    /// parked task's waker-page bit when the whole system goes
    /// quiescent (a wake was lost); the epoch enforces the per-task
    /// backoff so a genuinely-dead task cannot be pin-wheeled.
    recover_epoch: AtomicU64,
    /// Shared waker target for this task. All `WakerRef` clones
    /// (including those captured by the future's internals) share
    /// this target. During migration, the target is redirected to
    /// the new CPU's waker page slot, so existing wakers continue
    /// to reach the task on its new CPU.
    waker_target: Mutex<Option<Arc<WakerTarget>>>,
}

struct TaskInner {
    priority: usize,
    state: TaskState,
    intr_enable: bool,
}

impl core::fmt::Debug for Task {
    fn fmt(&self, f: &mut Formatter) -> Result {
        let inner = self.inner.lock();
        let mut f = f.debug_struct("X86PTE");
        f.field("priority", &inner.priority);
        f.field("state", &inner.state);
        f.field("intr_enable", &inner.intr_enable);
        f.finish()
    }
}

fn alloc_id() -> usize {
    static TASK_ID: AtomicUsize = AtomicUsize::new(1);
    TASK_ID.fetch_add(1, Ordering::SeqCst)
}

impl Task {
    pub fn new(future: impl Future<Output = ()> + Send + 'static, priority: usize) -> Self {
        Self {
            id: alloc_id(),
            future: Mutex::new(Box::pin(future)),
            inner: Mutex::new(TaskInner {
                priority,
                state: TaskState::RUNNABLE,
                intr_enable: true,
            }),
            finish: Arc::new(AtomicBool::new(false)),
            debug_label: AtomicUsize::new(0),
            debug_wait: AtomicU16::new(0),
            poll_count: AtomicU64::new(0),
            last_user_tsc: AtomicU64::new(0),
            intr_restarts: AtomicU64::new(0),
            debug_wait_obj: AtomicU64::new(0),
            last_syscall: AtomicU64::new(0),
            syscall_count: AtomicU64::new(0),
            recover_epoch: AtomicU64::new(0),
            waker_target: Mutex::new(None),
        }
    }
    pub fn poll(&self, cx: &mut Context) -> Poll<()> {
        // #943 mode-B defense: this task's future already completed (a
        // previous poll returned Ready and ran the completion path).
        // A racing re-dispatch — a notification that landed in the
        // window between `mark_borrowed(false)` and `drop_by_ref` and
        // was taken before the dropped mask, or a slot-reuse race —
        // must not poll the completed async fn: that traps with
        // "async fn resumed after completion" in the driver-host
        // worker and, through the crash handler, wedges the whole
        // boot. Return Ready; the completion path is idempotent
        // (`drop_by_ref` no-ops on the second run).
        if self.finish.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        self.poll_count.fetch_add(1, Ordering::Relaxed);
        let mut f = self.future.lock();
        if self.inner.lock().intr_enable {
            crate::arch::intr_on();
        }
        let ret = f.as_mut().poll(cx);
        self.inner.lock().intr_enable = crate::arch::intr_get();
        crate::arch::intr_off();
        ret
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub fn label(&self) -> usize {
        self.debug_label.load(Ordering::Relaxed)
    }

    pub fn set_label(&self, label: usize) {
        self.debug_label.store(label, Ordering::Relaxed);
    }

    pub fn wait(&self) -> u16 {
        self.debug_wait.load(Ordering::Relaxed)
    }

    /// #1062: syscall completed — stamp the TSC and the syscall number.
    pub fn touch_progress(&self, syscall_num: usize) {
        #[cfg(target_arch = "x86_64")]
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        #[cfg(not(target_arch = "x86_64"))]
        let now = FOUND_COUNT.load(Ordering::Relaxed);
        self.last_user_tsc.store(now, Ordering::Relaxed);
        self.last_syscall
            .store(syscall_num as u64, Ordering::Relaxed);
        self.syscall_count.fetch_add(1, Ordering::Relaxed);
    }

    /// #1062: one more INTERNAL_INTR_RETRY abort.
    pub fn note_retry(&self) {
        self.intr_restarts.fetch_add(1, Ordering::Relaxed);
    }

    /// #1062: the object this task's wait is on.
    pub fn set_wait_obj(&self, koid: u64) {
        self.debug_wait_obj.store(koid, Ordering::Relaxed);
    }

    pub fn set_wait(&self, kind: u16) {
        self.debug_wait.store(kind, Ordering::Relaxed);
    }

    /// Set the waker target for this task. Called when the task's
    /// waker is first created (in `take_task`).
    pub fn set_waker_target(&self, target: Arc<WakerTarget>) {
        *self.waker_target.lock() = Some(target);
    }

    /// Get the current waker target. Returns `None` if the task
    /// has never been polled (no waker created yet).
    pub fn waker_target(&self) -> Option<Arc<WakerTarget>> {
        self.waker_target.lock().clone()
    }
}

pub struct FutureCollection {
    pub slab: Slab<Arc<Task>>,
    // pub vec: VecDeque<Key>,
    pub pages: Vec<Arc<WakerPage>>,
    pub priority: usize,
    /// CPU ID that owns this collection. WakerPages created for this
    /// collection use this ID so IPI wakeups target the correct CPU.
    owner_cpu: u8,
}

impl FutureCollection {
    pub fn new(priority: usize, owner_cpu: u8) -> Self {
        Self {
            slab: Slab::new(),
            // vec: VecDeque::new(),
            pages: vec![],
            priority,
            owner_cpu,
        }
    }
    /// Our pages hold 64 contiguous future wakers, so we can do simple arithmetic to access the
    /// correct page as well as the index within page.
    /// Given the `key` representing a future, return a reference to that page, `Arc<WakerPage>`. And
    /// the index _within_ that page (usize).
    pub fn page(&self, key: Key) -> (&Arc<WakerPage>, usize) {
        let (_, page_idx, subpage_idx) = unpack_key(key);
        (&self.pages[page_idx], subpage_idx)
    }

    /// Insert a future into our scheduler returning an integer key representing this future. This
    /// key is used to index into the slab for accessing the future.
    pub fn insert<F: Future<Output = ()> + 'static + Send>(&mut self, future: F) -> (Key, usize) {
        let task = Arc::new(Task::new(future, self.priority));
        let task_id = task.id();
        let key = self.slab.insert(task);
        // Add a new page to hold this future's status if the current page is filled.
        while key >= self.pages.len() * WAKER_PAGE_SIZE {
            self.pages.push(WakerPage::new_for_cpu(self.owner_cpu));
        }
        let (page, subpage_idx) = self.page(key);
        page.initialize(subpage_idx);
        // self.vec.push_back(key);
        (key, task_id)
    }

    /// Insert an existing `Arc<Task>` (e.g., one stolen from another CPU).
    /// Returns the slab key (without priority bits). The slot is initialized
    /// as notified so it will be polled immediately.
    pub fn insert_task(&mut self, task: Arc<Task>) -> Key {
        let key = self.slab.insert(task);
        while key >= self.pages.len() * WAKER_PAGE_SIZE {
            self.pages.push(WakerPage::new_for_cpu(self.owner_cpu));
        }
        let (page, subpage_idx) = self.page(key);
        page.initialize(subpage_idx);
        key
    }

    /// Extract a task from this collection by slab key, clearing its
    /// waker page slot. Returns the `Arc<Task>` if found.
    pub fn extract(&mut self, key: Key) -> Option<Arc<Task>> {
        let slab_key = unmask_priority(key);
        if self.slab.contains(slab_key) {
            let (page, subpage_idx) = self.page(key);
            page.clear(subpage_idx);
            Some(self.slab.remove(slab_key))
        } else {
            None
        }
    }

    pub fn remove(&mut self, key: Key) -> bool {
        let (page, subpage_idx) = self.page(key);
        page.clear(subpage_idx);
        let slab_key = unmask_priority(key);
        if self.slab.contains(slab_key) {
            self.slab.remove(slab_key);
            true
        } else {
            false
        }
    }
}

pub struct TaskCollection {
    cpu_id: u8,
    future_collections: Vec<Mutex<FutureCollection>>,
    pub task_num: AtomicUsize,
    pub sched_state: Mutex<crate::sched::SchedState>,
    /// Key of a task that yielded voluntarily, pending re-queue.
    pending_yield: Mutex<Option<Key>>,
    /// #862: this collection's scan count. The previous global
    /// counter interleaved all CPUs' scans, so a single hung CPU
    /// sampled its own state only every ~10k*ncpus scans — too
    /// rarely to catch a CI hang.
    scan_count: AtomicU64,
    /// #862: consecutive samples with zero system-wide wake
    /// progress (FOUND_COUNT frozen) while tasks are parked in
    /// this collection — the quiescent lost-wakeup trigger.
    quiescent_samples: AtomicU64,
    /// #862: consecutive samples with the same notified bits set,
    /// including at least one actionable (non-borrowed) bit — a
    /// wake storm re-firing a slot faster than tasks progress, or
    /// a set bit the scanner never dispatches.
    storm_samples: AtomicU64,
    /// #862: FOUND_COUNT at this collection's previous sample.
    last_found: AtomicU64,
    /// #862: this collection's previous snapshot's notified bits.
    prev_notified_bits: AtomicU64,
    /// #862: scan# of this collection's last stuck-state dump.
    /// Dumps are rate-limited to one per 30k scans (~3 samples)
    /// instead of a fixed count: churn-time false positives (the
    /// syscall-yield "storm", test-boundary lulls) exhausted the old
    /// fixed budget before a real hang could dump anything.
    last_dump_scan: AtomicU64,
    /// #1103/#1146: scan# of this collection's last responder sweep.
    /// The lost-wake responder runs only while the system is
    /// quiescent (FOUND_COUNT frozen); this bounds it to one sweep
    /// per 30k scans so even a long hang fires it at a slow, steady
    /// cadence.
    last_recover_scan: AtomicU64,
}

/// #862 / #943: global cumulative found-notification count across all
/// collections' scans. Read by the timer-path watchdog
/// (`runtime::watchdog_tick`) for the wake-progress context in
/// `[frozen]` lines.
pub(crate) static FOUND_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// #1103/#1146: the wake-loss probe, registered by the object layer
/// at boot (before SMP start; read-only afterwards). Given a KoID the
/// probe answers: is the object provably in a state that SHOULD have
/// woken one of its waiters (e.g. a port with READABLE asserted and
/// packets still queued)? Combined with a task parked on that object,
/// that is a demonstrated lost wake — not a heuristic.
static WAKE_LOSS_PROBE: spin::Once<fn(u64) -> bool> = spin::Once::new();

/// Register the object-layer wake-loss probe (kernel init).
pub fn set_wake_loss_probe(probe: fn(u64) -> bool) {
    let _ = WAKE_LOSS_PROBE.call_once(|| probe);
}

fn wake_loss_probe(koid: u64) -> bool {
    WAKE_LOSS_PROBE.get().map(|f| f(koid)).unwrap_or(false)
}

impl TaskCollection {
    pub fn new(cpu_id: u8) -> Arc<Self> {
        let mut task_collection = Arc::new(TaskCollection {
            cpu_id,
            future_collections: Vec::with_capacity(MAX_PRIORITY),
            task_num: AtomicUsize::new(0),
            sched_state: Mutex::new(crate::sched::new(cpu_id)),
            pending_yield: Mutex::new(None),
            scan_count: AtomicU64::new(0),
            quiescent_samples: AtomicU64::new(0),
            storm_samples: AtomicU64::new(0),
            last_found: AtomicU64::new(0),
            prev_notified_bits: AtomicU64::new(0),
            last_dump_scan: AtomicU64::new(0),
            last_recover_scan: AtomicU64::new(0),
        });
        let tc = Arc::get_mut(&mut task_collection).expect("Arc just created, must be unique");
        for priority in 0..MAX_PRIORITY {
            tc.future_collections
                .push(Mutex::new(FutureCollection::new(priority, cpu_id)));
        }
        task_collection
    }

    /// Insert a Future with DEFAULT_PRIORITY.
    pub fn add_task<F: Future<Output = ()> + 'static + Send>(&self, future: F) -> (usize, usize) {
        self.priority_add_task(DEFAULT_PRIORITY, future)
    }

    /// Remove the task corresponding to the key.
    pub fn remove_task(&self, key: Key) {
        // Lock ordering: sched_state first, then future_collections.
        let mut sched = self.sched_state.lock();
        let mut inner = self.get_mut_inner(key >> PRIORITY_SHIFT);
        if inner.remove(unmask_priority(key)) {
            crate::sched::on_task_removed(&mut sched, key);
            self.task_num.fetch_sub(1, Ordering::Relaxed);
        }
    }

    pub fn priority_add_task<F: Future<Output = ()> + 'static + Send>(
        &self,
        priority: usize,
        future: F,
    ) -> (Key, usize) {
        debug_assert!(
            priority < MAX_PRIORITY,
            "priority {} >= MAX {}",
            priority,
            MAX_PRIORITY
        );
        // Lock ordering: sched_state first, then future_collections
        // (same as scan_notifications to avoid deadlock).
        // 5G-2: graph-checked sched_state acquisition — the entry
        // point for the sched→fc order.
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut sched = locked.lock_and::<crate::lock_order::SchedStateLock>().0;
        let (key, task_id) = self.future_collections[priority].lock().insert(future);
        debug_assert!(key < TASK_NUM_PER_PRIORITY);
        let full_key = key | (priority << PRIORITY_SHIFT);
        crate::sched::on_task_added(&mut sched, full_key, priority);
        // #1103/#1142 spawn-loss hardening: a freshly spawned task is
        // RUNNABLE, so enqueue it NOW, under the same sched_state lock
        // — do not leave its first dispatch dependent on a later
        // scan_notifications consuming the born-RUNNABLE waker-page
        // bit. That bit is the task's ONLY ticket to a first poll
        // (nothing else enqueues it), and it can be lost before any
        // scan runs: a stale-clone `mark_dropped` racing the slot
        // recycle makes take_notified discard it forever, and a
        // spawned-then-halted CPU relies entirely on the IPI/tick to
        // scan. Observed as the boot-livelock family: driver-host
        // threads stuck in pthread_create — created, never dispatched
        // (#1062's "syscount=0" tasks, the frozen driver host that
        // strands platform-bus and kills virtio discovery). Idempotent
        // with the scan path: on_task_notified skips keys already
        // queued.
        crate::sched::on_task_notified(&mut sched, full_key);
        self.task_num.fetch_add(1, Ordering::Relaxed);
        (full_key, task_id)
    }

    fn get_mut_inner(&self, priority: usize) -> MutexGuard<'_, FutureCollection> {
        self.future_collections[priority].lock()
    }

    pub fn task_num(&self) -> usize {
        self.task_num.load(Ordering::Relaxed)
    }

    /// #943 watchdog: this collection's scan count (lock-free read;
    /// the timer-path watchdog snapshots it from IRQ context).
    pub fn scan_count(&self) -> u64 {
        self.scan_count.load(Ordering::Relaxed)
    }

    /// #967: dump every task's state (id, notified/borrowed bits,
    /// wake count, waker target) right now — used by the frozen-CPU
    /// watchdog (the frozen CPU's own scan-gated dump can never fire).
    pub fn force_dump_stuck_state(&self) {
        self.dump_stuck_state(true);
    }

    /// #967: IRQ-SAFE frozen-collection dump — reads only lock-free
    /// per-slot state (the waker page's notified/borrowed/dropped bits
    /// and the task's atomic poll count). The full dump_stuck_state
    /// takes task locks (KernelMutex), which cannot be acquired from
    /// the timer context this runs in: a contended acquisition would
    /// spin forever with interrupts disabled, wedging the watchdog
    /// CPU itself. Priorities whose collection mutex is held (e.g. by
    /// the frozen CPU) are skipped and reported — never waited on.
    pub fn force_dump_stuck_state_irqsafe(&self) {
        use core::sync::atomic::Ordering;
        lock::early_error_fmt(format_args!(
            "[stuck-irq] cpu={} task_num={} (lock-free view)\n",
            self.cpu_id,
            self.task_num.load(Ordering::Relaxed)
        ));
        for priority in 0..MAX_PRIORITY {
            // try_lock: the frozen CPU may hold this mutex mid-scan —
            // blocking here with interrupts disabled would extend the
            // freeze to this (healthy) CPU.
            let Some(inner) = self.future_collections[priority].try_lock() else {
                lock::early_error_fmt(format_args!(
                    "[stuck-irq] prio {} collection busy (held by the frozen CPU?) — skipped\n",
                    priority
                ));
                continue;
            };
            for (slab_key, task) in inner.slab.iter() {
                let full_key = slab_key | (priority << PRIORITY_SHIFT);
                let page_idx = slab_key >> PAGE_INDEX_SHIFT;
                let subpage = slab_key & 63;
                let (n, d, b) = match inner.pages.get(page_idx) {
                    Some(p) => (
                        (p.peek_notified() >> subpage) & 1,
                        (p.peek_dropped() >> subpage) & 1,
                        (p.peek_borrowed() >> subpage) & 1,
                    ),
                    None => (0, 0, 0),
                };
                lock::early_error_fmt(format_args!(
                    "[stuck-irq] key={:#x} id={} label={} wait={} polls={} notified={} dropped={} borrowed={}\n",
                    full_key,
                    task.id,
                    task.label(),
                    task.wait(),
                    task.poll_count.load(Ordering::Relaxed),
                    n,
                    d,
                    b
                ));
            }
        }
    }

    /// #862/#829 diagnostics: dump every task slot in this collection
    /// and the scheduler queues. Triggered by the quiescent or storm
    /// detectors in `scan_notifications`. Rate-limited to one dump
    /// per 30k of this collection's scans (~3 samples): churn-time
    /// false positives can no longer starve a real hang's dump, and
    /// a minutes-long hang always has budget.
    fn dump_stuck_state(&self, force: bool) {
        use core::sync::atomic::Ordering;
        let now = self.scan_count.load(Ordering::Relaxed);
        let last = self.last_dump_scan.load(Ordering::Relaxed);
        if !force && now.saturating_sub(last) < 30_000 {
            return;
        }
        self.last_dump_scan.store(now, Ordering::Relaxed);
        error!(
            "[stuck] cpu={} task_num={} force_wakes={} sched: {}",
            self.cpu_id,
            self.task_num.load(Ordering::Relaxed),
            crate::runtime::FORCE_WAKE_COUNT.load(Ordering::Relaxed),
            crate::sched::debug_summary(&self.sched_state.lock())
        );
        for priority in 0..MAX_PRIORITY {
            let inner = self.get_mut_inner(priority);
            for (slab_key, task) in inner.slab.iter() {
                let full_key = slab_key | (priority << PRIORITY_SHIFT);
                let page_idx = slab_key >> PAGE_INDEX_SHIFT;
                let subpage = slab_key & 63;
                let (n, d, b, wc) = match inner.pages.get(page_idx) {
                    Some(p) => (
                        (p.peek_notified() >> subpage) & 1,
                        (p.peek_dropped() >> subpage) & 1,
                        (p.peek_borrowed() >> subpage) & 1,
                        p.wake_count(subpage),
                    ),
                    None => (0, 0, 0, 0),
                };
                // #1103/#1142: no recovery here — an earlier attempt
                // re-fired wakes for parked tasks matching the #1062
                // stranded signature (polls>=1, no pending bit,
                // wait==0) from this dump's cadence, but the re-polls
                // destabilized both arches: on x86 they became their
                // own wake storm (polls=932, [wake-storm] 150000
                // wakes on one slot), on aarch64 they correlated with
                // [spin-hang] lock stalls and the tool-output loss
                // rate got WORSE than the pre-fix baseline. The dump
                // remains detection-only; the strand classes and the
                // recovery design (a bounded force-notify responder)
                // are documented on #1103. The safe spawn-time half —
                // eager enqueue at spawn (priority_add_task) — stays.
                let ti = task.inner.lock();
                let wt = task.waker_target.lock();
                let target = wt.as_ref().map(|t| t.debug_target());
                let wlast = match inner.pages.get(page_idx) {
                    Some(p) => p.wake_last(subpage),
                    None => 0,
                };
                error!(
                    "[stuck] key={:#x} id={} label={} wait={} state={:?} prio={} polls={} notified={} dropped={} borrowed={} wake_count={} wake_last={} last_user={} retries={} wait_obj={} syscall={:#x} syscount={} finish={} waker_target={:?}",
                    full_key,
                    task.id,
                    task.label(),
                    task.wait(),
                    ti.state,
                    ti.priority,
                    task.poll_count.load(Ordering::Relaxed),
                    n,
                    d,
                    b,
                    wc,
                    wlast,
                    task.last_user_tsc.load(Ordering::Relaxed),
                    task.intr_restarts.load(Ordering::Relaxed),
                    task.debug_wait_obj.load(Ordering::Relaxed),
                    task.last_syscall.load(Ordering::Relaxed),
                    task.syscall_count.load(Ordering::Relaxed),
                    task.finish.load(Ordering::Relaxed),
                    target
                );
            }
        }
        // #1062 orphan-slot census: enumerate every set notified bit
        // across all pages and mark whether a live slab task occupies
        // the slot. Bits without a task are wakes firing into
        // empty/recycled slots — the storm-detector's persistent bits.
        for priority in 0..MAX_PRIORITY {
            let inner = self.get_mut_inner(priority);
            for (page_idx, page) in inner.pages.iter().enumerate() {
                let bits = page.peek_notified();
                if bits == 0 {
                    continue;
                }
                for subpage in 0..64 {
                    if bits & (1 << subpage) == 0 {
                        continue;
                    }
                    let slab_key = (page_idx << PAGE_INDEX_SHIFT) | subpage;
                    let occupied = inner.slab.get(slab_key).is_some();
                    error!(
                        "[stuck] orphan-bit prio={} page={} slot={} occupied={} borrowed={} dropped={} wake_count={}",
                        priority,
                        page_idx,
                        subpage,
                        occupied,
                        (page.peek_borrowed() >> subpage) & 1,
                        (page.peek_dropped() >> subpage) & 1,
                        page.wake_count(subpage)
                    );
                }
            }
        }
    }

    /// #1103/#1146: the lost-wake responder.
    ///
    /// Re-arms the waker-page bit of a stranded task so the next scan
    /// dispatches it through the normal path (FOUND_COUNT advances,
    /// healing the quiescent detector). Two triggers:
    ///
    /// - **Evidence-gated** (the aarch64 busy-churn strand class): the
    ///   task is parked in a registered blocking wait
    ///   (`wait != 0 && wait_obj != 0`) and the object-layer probe says
    ///   the wait object is provably readable with work queued — the
    ///   waiter's `wait_signal(READABLE)` oneshot fired into a stale
    ///   or recycled waker slot and the wake is demonstrably lost.
    ///   Runs on the diagnostic cadence regardless of system-wide
    ///   progress: the probe IS the proof, so it can never amplify
    ///   healthy churn.
    /// - **Quiescence-gated** (the x86 frozen-hang class): the whole
    ///   system made zero wake progress for consecutive samples
    ///   (FOUND_COUNT frozen) — re-arm parked tasks that have no
    ///   probeable object (async-internal parks, `wait == 0`, the
    ///   #1062 "runnable, never re-dispatched" signature).
    ///
    /// Safety bounds (all learned from the reverted first attempt):
    /// - sweep cadence: at most one sweep per 30k scans;
    /// - per-task backoff: a task is re-armed at most once per
    ///   RECOVER_BACKOFF scans (200k), so a permanently-parked task
    ///   cannot be pin-wheeled into a storm;
    /// - slot exclusions: mid-poll (borrowed), dropped, and already
    ///   notified slots are skipped — the notify itself is the
    ///   idempotent `WakerPage::notify`, and a spurious wake merely
    ///   re-polls the task, which re-parks if its wait stands
    ///   (the same argument that makes `force_wake_task` safe on
    ///   the exit path).
    fn responder_sweep(&self, scan_num: u64, quiescent: bool) {
        /// Per-task backoff: a stranded task is re-armed at most
        /// once per this many scans (a few minutes of a real hang —
        /// recovery latency, not correctness, is traded).
        const RECOVER_BACKOFF: u64 = 200_000;
        /// Sweep cadence for the EVIDENCE path (matches the stuck-dump
        /// rate limit). The QUIESCENT path bypasses it: the quiescent
        /// window is exactly when recovery must fire, and rate-limiting
        /// it past the window (observed: sweep gated at 30k while
        /// quiescence lasted only ~10k) leaves the strand unhealed
        /// until the next window. Per-task backoff bounds the
        /// quiescent path instead.
        const SWEEP_INTERVAL: u64 = 30_000;

        let last = self.last_recover_scan.load(Ordering::Relaxed);
        if !quiescent && scan_num.saturating_sub(last) < SWEEP_INTERVAL {
            return;
        }
        self.last_recover_scan.store(scan_num, Ordering::Relaxed);

        let mut recovered = 0usize;
        // Sweep census: makes the responder observable when it fires
        // nothing (a strand with no probeable evidence is invisible
        // otherwise — the [stuck] dumps only fire on quiescence,
        // which busy-churn boots never reach).
        let mut census_registered = 0usize;
        let mut census_async = 0usize;
        let mut census_probe_hit = 0usize;
        for priority in 0..MAX_PRIORITY {
            let inner = self.get_mut_inner(priority);
            for (slab_key, task) in inner.slab.iter() {
                let page_idx = slab_key >> PAGE_INDEX_SHIFT;
                let subpage = slab_key & 63;
                let Some(page) = inner.pages.get(page_idx) else {
                    continue;
                };
                // Lock-free slot state — identical reads to the dump
                // path, so responder and dump always agree.
                let (n, d, b) = (
                    (page.peek_notified() >> subpage) & 1,
                    (page.peek_dropped() >> subpage) & 1,
                    (page.peek_borrowed() >> subpage) & 1,
                );
                if n != 0 || d != 0 || b != 0 {
                    continue;
                }
                // A finishing task is on the exit path (the exit
                // sweep already force-wakes it).
                if task.finish.load(Ordering::Relaxed) {
                    continue;
                }
                let wait = task.debug_wait.load(Ordering::Relaxed);
                let wait_obj = task.debug_wait_obj.load(Ordering::Relaxed);
                if wait != 0 {
                    census_registered += 1;
                } else {
                    census_async += 1;
                }
                // Evidence-gated: parked on an object that is
                // provably ready for this waiter (the probe may also
                // have just healed a lost push on it). Quiescence-
                // gated: the whole system is frozen — covers every
                // park class (in a frozen system a spurious re-poll
                // has nothing to lose; the task re-parks).
                let evidence = wait != 0 && wait_obj != 0 && wake_loss_probe(wait_obj);
                if evidence {
                    census_probe_hit += 1;
                }
                if !evidence && !quiescent {
                    continue;
                }
                // Per-task backoff.
                let epoch = task.recover_epoch.load(Ordering::Relaxed);
                if epoch != 0 && scan_num.saturating_sub(epoch) < RECOVER_BACKOFF {
                    continue;
                }
                task.recover_epoch.store(scan_num, Ordering::Relaxed);
                page.notify(subpage);
                recovered += 1;
                warn!(
                    "[wake-respond] cpu={} key={:#x} id={} label={} wait={} wait_obj={} \
                     polls={} evidence={} quiescent={} epoch={}",
                    self.cpu_id,
                    slab_key | (priority << PRIORITY_SHIFT),
                    task.id,
                    task.debug_label.load(Ordering::Relaxed),
                    wait,
                    wait_obj,
                    task.poll_count.load(Ordering::Relaxed),
                    evidence,
                    quiescent,
                    scan_num
                );
            }
        }
        // Census: silent on healthy boots (nothing parked-probeable or
        // recovered); full observability during wedges.
        if recovered > 0 || census_probe_hit > 0 || quiescent {
            warn!(
                "[wake-respond] cpu={} sweep scan={} parked_registered={} parked_async={} \
                 probe_hit={} recovered={} quiescent={}",
                self.cpu_id,
                scan_num,
                census_registered,
                census_async,
                census_probe_hit,
                recovered,
                quiescent
            );
        }
        if recovered > 0 {
            warn!(
                "[wake-respond] cpu={} sweep at scan {} re-armed {} task(s)",
                self.cpu_id, scan_num, recovered
            );
        }
    }

    /// #1045 lost-wake fix: are there actionable (non-borrowed,
    /// non-dropped) notified bits pending right now? The pre-halt retry
    /// in the executor's idle path defers-and-restores bits that arrive
    /// for mid-poll (borrowed) slots; if the poll has since returned,
    /// those restored bits are actionable but were not consumed by the
    /// retry's own scan. Halting with such bits set strands the waiter
    /// (its oneshot handler is gone) — the #1045 stall. The idle path
    /// calls this instead of halting.
    pub fn has_actionable_notifications(&self) -> bool {
        for priority in 0..MAX_PRIORITY {
            let inner = self.get_mut_inner(priority);
            for page in inner.pages.iter() {
                let notified = page.peek_notified();
                if notified == 0 {
                    continue;
                }
                let borrowed = page.peek_borrowed();
                let dropped = page.peek_dropped();
                if notified & !borrowed & !dropped != 0 {
                    return true;
                }
            }
        }
        false
    }

    /// Scan waker pages for notifications and dropped tasks.
    /// Feeds notified tasks into the scheduler and removes dropped ones.
    fn scan_notifications(&self) {
        use core::sync::atomic::Ordering as AtOrd;
        // #862: per-collection scan count. A global counter
        // interleaves all CPUs' scans, so a hung CPU sampled its own
        // state only every ~10k*ncpus of ITS scans — far too rarely
        // to catch a CI hang within the job timeout.
        let scan_num = self.scan_count.fetch_add(1, AtOrd::Relaxed);
        // Diagnostic cadence (#829 CI-stability hunt): every 10k scans
        // so hang-time state (remaining tasks + notified_bits) is
        // captured within a short hang. notified_bits != 0 while a
        // task never runs = the scheduler dropped a marked wake;
        // notified_bits == 0 with a parked task = the wake never
        // reached the waker page.
        if scan_num > 0 && scan_num.is_multiple_of(10_000) {
            let found = FOUND_COUNT.load(AtOrd::Relaxed);
            let task_num = self.task_num.load(Ordering::Relaxed);
            if task_num > 0 {
                // #1103/#1146: evidence-gated responder pass — the
                // object-layer probe decides whether a parked task's
                // wait object is provably ready, so this runs on the
                // diagnostic cadence regardless of system-wide wake
                // progress (the sweep's own 30k-scan gate bounds it).
                self.responder_sweep(scan_num, false);
                // Dump waker page state for this CPU
                let mut notified_bits = 0u64;
                let mut borrowed_bits = 0u64;
                let mut total_pages = 0usize;
                for priority in 0..MAX_PRIORITY {
                    let inner = self.get_mut_inner(priority);
                    for page_idx in 0..inner.pages.len() {
                        total_pages += 1;
                        let page = &inner.pages[page_idx];
                        notified_bits |= page.peek_notified();
                        borrowed_bits |= page.peek_borrowed();
                    }
                }
                warn!(
                    "scan: cpu={} scan#{} found={} tasks={} pages={} notified_bits={:#x} borrowed_bits={:#x}",
                    self.cpu_id, scan_num, found, task_num, total_pages, notified_bits, borrowed_bits
                );
                // #1062: force a periodic dump so wake_last deltas can
                // be compared across snapshots of a wedged boot (the
                // detector-triggered dumps alone fire too rarely).
                if scan_num.is_multiple_of(100_000) {
                    self.dump_stuck_state(false);
                }
                // #523/#862 hang-hunt: the quiescent/storm detectors
                // only fire on a CPU whose local view looks stuck; a
                // slow wake storm anywhere keeps the GLOBAL found
                // counter moving, so the CPUs holding the actually-hung
                // tasks never dump. Dump every collection periodically
                // instead — 1M scans is rare enough to keep the log
                // readable while tests run, and a minutes-long hang
                // always captures full per-CPU state.
                if scan_num.is_multiple_of(1_000_000) && self.task_num() > 0 {
                    self.dump_stuck_state(false);
                }
                // #862 quiescent mode: zero system-wide wake progress
                // while tasks are parked. During normal operation
                // FOUND_COUNT always increases (wakes are found and
                // dispatched); CI hangs show it FROZEN for the whole
                // hang. found frozen across consecutive samples is the
                // silent lost-wakeup signature. (The old trigger —
                // notified_bits == 0 at this CPU only — fired on
                // busy-churn lulls where other CPUs kept making
                // progress, exhausting the dump budget at boot.)
                let found_prev = self.last_found.swap(found, AtOrd::Relaxed);
                if found == found_prev {
                    let q = self.quiescent_samples.fetch_add(1, AtOrd::Relaxed);
                    if q >= 2 {
                        self.dump_stuck_state(false);
                        // #1103/#1146: the quiescent lost-wake
                        // responder (covers unprobeable parks while
                        // the whole system is frozen).
                        self.responder_sweep(scan_num, true);
                    }
                } else {
                    self.quiescent_samples.store(0, AtOrd::Relaxed);
                }
                // #862 storm mode: the same notified bits set at every
                // sample, with at least one actionable (non-borrowed)
                // bit — either a wake storm re-firing a slot faster
                // than tasks make progress (repro: hang with `found`
                // racing at ~60k wakes/sec and a bit set at every
                // peek), or a set bit the scanner never dispatches.
                // Bits deferred for a borrowed (mid-poll) slot are
                // excluded: they persist legitimately while a poll
                // runs, and were the main false-positive source.
                let prev = self.prev_notified_bits.swap(notified_bits, AtOrd::Relaxed);
                let same_bits = notified_bits != 0 && notified_bits == prev;
                if same_bits && (notified_bits & !borrowed_bits) != 0 {
                    let s = self.storm_samples.fetch_add(1, AtOrd::Relaxed);
                    if s >= 4 {
                        self.dump_stuck_state(false);
                    }
                } else {
                    self.storm_samples.store(0, AtOrd::Relaxed);
                }
            } else {
                // #862 (review): reset the detectors while the
                // collection is empty — otherwise stale counts from a
                // previous occupancy would fire a dump after the next
                // task parks, on fewer than the intended consecutive
                // samples.
                self.quiescent_samples.store(0, AtOrd::Relaxed);
                self.storm_samples.store(0, AtOrd::Relaxed);
                self.last_found.store(found, AtOrd::Relaxed);
            }
        }
        // 5G-2: graph-checked sched_state acquisition. The fc loop
        // below takes future_collections[priority] under sched — the
        // documented sched→fc order.
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut sched = locked.lock_and::<crate::lock_order::SchedStateLock>().0;
        for priority in 0..MAX_PRIORITY {
            let mut inner = self.get_mut_inner(priority);
            for page_idx in 0..inner.pages.len() {
                let page = &inner.pages[page_idx];
                let notified = page.take_notified();
                let dropped = page.take_dropped();
                if notified != 0 {
                    FOUND_COUNT.fetch_add(notified.count_ones() as u64, AtOrd::Relaxed);
                    for subpage_idx in BitIter::from(notified) {
                        let key = pack_key(priority, page_idx, subpage_idx);
                        crate::sched::on_task_notified(&mut sched, key);
                        // #1062: mark the wake as received.
                        crate::waker_page::WAKE_AUDIT
                            .take_receipt(page as *const _ as usize, subpage_idx);
                    }
                }
                if dropped != 0 {
                    for subpage_idx in BitIter::from(dropped) {
                        let key = pack_key(priority, page_idx, subpage_idx);
                        if inner.remove(key) {
                            self.task_num.fetch_sub(1, Ordering::Relaxed);
                            crate::sched::on_task_removed(&mut sched, key);
                        }
                    }
                }
            }
        }
    }

    /// Change a task's scheduling priority.
    ///
    /// Updates the scheduler's priority mapping and moves the task
    /// between ready queues if it's currently enqueued.
    pub fn change_task_priority(&self, key: Key, new_priority: usize) {
        let mut sched = self.sched_state.lock();
        crate::sched::change_priority(&mut sched, key, new_priority);
    }

    /// Steal one runnable task from this collection directly into
    /// `dest` (another CPU's collection).
    ///
    /// The migration is atomic with respect to the waker system: the
    /// destination slot is reserved and initialized, and the task's
    /// waker target is redirected, all while the source's scheduler
    /// lock is held and the task is still in the source's slab. Only
    /// then is the source slot cleared and the slab entry removed.
    /// There is no window in which the task is reachable by neither
    /// CPU's scanner, so no wake-up can be lost in transit and the
    /// source's freed slot cannot be reused before it is retired.
    ///
    /// Only default-priority tasks are migrated. All other priorities
    /// (including Zircon threads at priority 16) are popped and
    /// re-queued so the source CPU keeps them.
    ///
    /// Lock order: source.sched → source.fc, then the destination
    /// locks via `try_lock` (never blocking). Blocking on a second
    /// collection's locks while holding the source's could deadlock
    /// against a mirror-image steal on another CPU; try_lock makes
    /// this function a leaf holder that always makes progress.
    pub fn steal_into(&self, dest: &TaskCollection) -> Option<usize> {
        // Lock ordering: sched_state first, then future_collections.
        // 5G-2: graph-checked source sched_state acquisition. The
        // destination's locks below use try_lock (the cross-CPU
        // same-type protocol — never blocking).
        let mut locked = lock::lockgraph::Locked::new(self);
        let mut sched = locked.lock_and::<crate::lock_order::SchedStateLock>().0;
        // Pick the lowest-priority runnable task from the scheduler.
        // Stealing the least-important task minimizes disruption to
        // the source CPU.
        let key = crate::sched::pick_lowest(&mut sched)?;
        // The key's priority bits are the SPAWN priority and can go
        // stale after change_task_priority(); the slab entry is
        // addressed by them, but migration eligibility must use the
        // scheduler's CURRENT priority.
        let storage_priority = key >> PRIORITY_SHIFT;
        if storage_priority >= MAX_PRIORITY {
            return None;
        }
        // Only default-priority tasks migrate. All other priorities
        // (including Zircon threads at 16, system tasks) are popped
        // and re-queued so the source CPU keeps them: migrating them
        // would disrupt time-sensitive threads (see #783).
        let current_priority = crate::sched::current_priority(&sched, key);
        if current_priority != DEFAULT_PRIORITY {
            crate::sched::on_task_notified(&mut sched, key);
            return None;
        }
        let mut inner = self.get_mut_inner(storage_priority);
        let slab_key = unmask_priority(key);
        if !inner.slab.contains(slab_key) {
            // Slab entry was already removed (race with take_task).
            return None;
        }
        let (_, page_idx, subpage_idx) = unpack_key(slab_key);
        if page_idx >= inner.pages.len() {
            return None;
        }
        let task: Arc<Task> = inner.slab.get(slab_key).unwrap().clone();

        // Reserve the destination slot while still holding the source
        // locks. The slot is initialized notified, so the destination
        // CPU's scanner will queue and poll the task.
        //
        // The destination locks are taken with try_lock: if another
        // CPU concurrently holds them (e.g. it is stealing from us),
        // we skip this attempt instead of blocking. Blocking here
        // while holding the source locks could deadlock against the
        // other CPU doing the mirror-image steal.
        let mut dest_sched = match dest.sched_state.try_lock() {
            Some(guard) => guard,
            None => {
                // Put the popped key back so the source keeps the task.
                crate::sched::on_task_notified(&mut sched, key);
                return None;
            }
        };
        let mut dest_inner = match dest.future_collections[current_priority].try_lock() {
            Some(guard) => guard,
            None => {
                drop(dest_sched);
                crate::sched::on_task_notified(&mut sched, key);
                return None;
            }
        };
        let new_slab_key = dest_inner.insert_task(task.clone());
        // The new key encodes the CURRENT priority so the destination's
        // take_task finds the slab entry in the matching collection.
        let new_full_key = new_slab_key | (current_priority << PRIORITY_SHIFT);
        let (_, new_page_idx, new_subpage_idx) = unpack_key(new_slab_key);

        // Redirect the task's waker target to the destination slot and
        // retire the source slot, atomically under the target's lock:
        // a concurrent wake either lands on the source slot before we
        // take the lock (its pending bit is transferred by the
        // redirect) or on the destination slot after we release it.
        if let Some(target) = task.waker_target() {
            target.redirect_and_clear_old(
                dest_inner.pages[new_page_idx].clone(),
                new_subpage_idx,
                &inner.pages[page_idx],
                subpage_idx,
            );
        } else {
            // Never polled — no wakers exist, so nothing can be lost.
            inner.pages[page_idx].clear(subpage_idx);
        }

        // Detach from the source. The slab entry is removed only after
        // the waker target points at the destination, and the source
        // slot was already cleared under the target lock above.
        inner.slab.remove(slab_key);
        drop(dest_inner);
        crate::sched::on_task_added(&mut dest_sched, new_full_key, current_priority);
        // Same spawn-loss hardening as priority_add_task: the stolen
        // task is RUNNABLE on arrival — enqueue it under the same
        // lock instead of waiting for a scan to find its born bit.
        crate::sched::on_task_notified(&mut dest_sched, new_full_key);
        drop(dest_sched);
        drop(inner);
        crate::sched::on_task_removed(&mut sched, key);
        drop(sched);
        self.task_num.fetch_sub(1, Ordering::Relaxed);
        dest.task_num.fetch_add(1, Ordering::Relaxed);
        Some(task.id())
    }

    /// Store the key of a task that yielded voluntarily.
    pub fn set_pending_yield(&self, key: Key) {
        *self.pending_yield.lock() = Some(key);
    }

    /// Force-set the notified bit for `key`'s waker slot and IPI this
    /// collection's CPU, after verifying the slot still holds
    /// `task_id`. Returns `false` if the slot holds a different task
    /// (stale key, e.g. after a work-stealing migration recycled it)
    /// or the task is gone.
    ///
    /// Used at process exit to re-fire kill wake-ups that may have
    /// been lost, so shutdown never depends on perfect wake delivery.
    /// A spurious re-notify is harmless: the task is simply polled
    /// once more and re-parks if its wait is not satisfied.
    pub fn force_notify_verified(&self, key: Key, task_id: usize) -> bool {
        let priority = key >> PRIORITY_SHIFT;
        if priority >= MAX_PRIORITY {
            return false;
        }
        // Disable interrupts while holding the collection lock so a
        // timer preemption cannot context-switch away with the lock
        // held (the lock would stay held until the preempted context
        // resumes).
        let enable = crate::arch::intr_get();
        if enable {
            crate::arch::intr_off();
        }
        let page = {
            let inner = self.future_collections[priority].lock();
            let slab_key = unmask_priority(key);
            match inner.slab.get(slab_key) {
                Some(task) if task.id() == task_id => {
                    let (_, page_idx, subpage_idx) = unpack_key(slab_key);
                    if page_idx >= inner.pages.len() {
                        None
                    } else {
                        Some((inner.pages[page_idx].clone(), subpage_idx))
                    }
                }
                _ => None,
            }
        };
        if enable {
            crate::arch::intr_on();
        }
        if let Some((page, subpage_idx)) = page {
            page.notify(subpage_idx);
            crate::ipi_wakeup(self.cpu_id);
            true
        } else {
            false
        }
    }

    /// #1062: record a syscall completion (TSC + number) on a task.
    pub fn touch_progress_verified(&self, key: Key, task_id: usize, syscall_num: usize) -> bool {
        let (priority, _, _) = unpack_key(key);
        if priority >= MAX_PRIORITY {
            return false;
        }
        let inner = self.get_mut_inner(priority);
        match inner.slab.get(unmask_priority(key)) {
            Some(t) if t.id() == task_id => {
                t.touch_progress(syscall_num);
                true
            }
            _ => false,
        }
    }

    /// #1062: this collection's owning CPU (for the sweeper log).
    pub fn cpu(&self) -> u8 {
        self.cpu_id
    }

    /// #1062: find the task occupying a waker-page slot, for the
    /// lost-wake sweeper. Returns (task_id, label, wait_kind).
    pub fn find_task_by_slot(&self, page_ptr: usize, slot: usize) -> Option<(usize, usize, u16)> {
        for priority in 0..MAX_PRIORITY {
            let inner = self.get_mut_inner(priority);
            for (page_idx, page) in inner.pages.iter().enumerate() {
                if page as *const _ as usize != page_ptr {
                    continue;
                }
                let slab_key = (page_idx << PAGE_INDEX_SHIFT) | slot;
                let t = inner.slab.get(slab_key)?;
                return Some((t.id(), t.label(), t.wait()));
            }
        }
        None
    }

    /// #1062: record the waited-object KoID on a task.
    pub fn set_wait_obj_verified(&self, key: Key, task_id: usize, koid: u64) -> bool {
        let (priority, _, _) = unpack_key(key);
        if priority >= MAX_PRIORITY {
            return false;
        }
        let inner = self.get_mut_inner(priority);
        match inner.slab.get(unmask_priority(key)) {
            Some(t) if t.id() == task_id => {
                t.set_wait_obj(koid);
                true
            }
            _ => false,
        }
    }

    /// #1062: record an INTERNAL_INTR_RETRY abort on a task.
    pub fn note_retry_verified(&self, key: Key, task_id: usize) -> bool {
        let (priority, _, _) = unpack_key(key);
        if priority >= MAX_PRIORITY {
            return false;
        }
        let inner = self.get_mut_inner(priority);
        match inner.slab.get(unmask_priority(key)) {
            Some(t) if t.id() == task_id => {
                t.note_retry();
                true
            }
            _ => false,
        }
    }

    /// Set a task's wait kind, verified by its key and id.
    pub fn set_wait_verified(&self, key: Key, task_id: usize, kind: u16) -> bool {
        let (priority, _, _) = unpack_key(key);
        if priority >= MAX_PRIORITY {
            return false;
        }
        let inner = self.get_mut_inner(priority);
        match inner.slab.get(unmask_priority(key)) {
            Some(t) if t.id() == task_id => {
                t.set_wait(kind);
                true
            }
            _ => false,
        }
    }

    /// Set a task's wait kind by id, searching every priority.
    pub fn set_wait_by_id(&self, task_id: usize, kind: u16) -> bool {
        for priority in 0..MAX_PRIORITY {
            let inner = self.get_mut_inner(priority);
            for (_, t) in inner.slab.iter() {
                if t.id() == task_id {
                    t.set_wait(kind);
                    return true;
                }
            }
        }
        false
    }

    /// Set a task's debug label, verified by its key and id.
    pub fn set_label_verified(&self, key: Key, task_id: usize, label: usize) -> bool {
        let (priority, _, _) = unpack_key(key);
        if priority >= MAX_PRIORITY {
            return false;
        }
        let inner = self.get_mut_inner(priority);
        match inner.slab.get(unmask_priority(key)) {
            Some(t) if t.id() == task_id => {
                t.set_label(label);
                true
            }
            _ => false,
        }
    }

    /// Set a task's debug label by id, searching every priority
    /// (migration-robust). Returns `true` if found.
    pub fn set_label_by_id(&self, task_id: usize, label: usize) -> bool {
        for priority in 0..MAX_PRIORITY {
            let inner = self.get_mut_inner(priority);
            for (_, t) in inner.slab.iter() {
                if t.id() == task_id {
                    t.set_label(label);
                    return true;
                }
            }
        }
        false
    }

    /// Find a task by id anywhere in this collection and force-notify
    /// its waker slot. Returns `true` if the task was found.
    ///
    /// The fallback path of the process-exit sweep: work stealing can
    /// migrate a task to another CPU, leaving the location saved by
    /// `Thread::start` stale; this resolves the task's current home.
    pub fn force_notify_by_id(&self, task_id: usize) -> bool {
        for priority in 0..MAX_PRIORITY {
            // Disable interrupts while holding the collection lock so a
            // timer preemption cannot context-switch away with the lock
            // held (the lock would stay held until the preempted context
            // resumes).
            let enable = crate::arch::intr_get();
            if enable {
                crate::arch::intr_off();
            }
            let page = {
                let inner = self.future_collections[priority].lock();
                let mut found = None;
                for (slab_key, task) in inner.slab.iter() {
                    if task.id() == task_id {
                        let (_, page_idx, subpage_idx) = unpack_key(slab_key);
                        if page_idx < inner.pages.len() {
                            found = Some((inner.pages[page_idx].clone(), subpage_idx));
                        }
                        break;
                    }
                }
                found
            };
            if enable {
                crate::arch::intr_on();
            }
            if let Some((page, subpage_idx)) = page {
                page.notify(subpage_idx);
                crate::ipi_wakeup(self.cpu_id);
                return true;
            }
        }
        false
    }

    /// Select the next task to run using the scheduler.
    pub fn take_task(&self) -> Option<(Key, Arc<Task>, WakerRef, DroperRef)> {
        self.scan_notifications();
        // Re-queue any task that yielded AFTER scanning notifications.
        // This ensures newly-notified tasks (e.g., child threads) are
        // in the queue BEFORE the yielding task, giving them priority.
        {
            let mut sched = self.sched_state.lock();
            if let Some(yield_key) = self.pending_yield.lock().take() {
                crate::sched::on_yield(&mut sched, yield_key);
            }
        }
        // #943: a key popped off the scheduler queue whose slab entry
        // is gone (task dropped while queued, or a stale pending_yield
        // key whose slot was recycled) must not consume the whole call
        // — the remaining queued tasks would wait for the next scan,
        // and a re-queued dead key every round would wedge the
        // executor. Skip dead keys and keep picking.
        let mut dead_keys = 0;
        loop {
            let key = crate::sched::pick_next(&mut self.sched_state.lock())?;
            let (priority, page_idx, subpage_idx) = unpack_key(key);
            let inner = self.get_mut_inner(priority);
            let task = match inner.slab.get(unmask_priority(key)) {
                Some(task) if page_idx < inner.pages.len() => task.clone(),
                _ => {
                    dead_keys += 1;
                    if dead_keys == 1 {
                        warn!(
                            "[take_task] cpu={} key={:#x} popped from queue but absent \
                             from slab (dropped while queued?); skipping",
                            self.cpu_id, key
                        );
                    }
                    if dead_keys >= 16 {
                        return None;
                    }
                    continue;
                }
            };
            // If the task already has a WakerTarget (e.g., from a previous
            // poll or migration), reuse it so all existing waker clones
            // share the same target. Otherwise create a fresh one.
            let waker = if let Some(existing_target) = task.waker_target() {
                // Redirect the existing target to this page+idx (may have
                // changed due to migration or slab reuse).
                existing_target.redirect(inner.pages[page_idx].clone(), subpage_idx);
                WakerPage::make_waker_with_target(&task.finish, existing_target)
            } else {
                let w = inner.pages[page_idx].make_waker(subpage_idx, &task.finish);
                task.set_waker_target(w.waker_target().clone());
                w
            };
            let droper = waker.clone();
            return Some((key, task, waker, droper));
        }
    }
}

pub use key::*;

pub mod key {
    pub type Key = usize;
    pub const PRIORITY_SHIFT: usize = 58;
    pub const TASK_NUM_PER_PRIORITY: usize = 1 << PRIORITY_SHIFT;
    pub const MAX_PRIORITY: usize = 1 << 5;
    pub const DEFAULT_PRIORITY: usize = 4;

    pub const PAGE_INDEX_SHIFT: usize = 6;

    pub fn unpack_key(key: Key) -> (usize, usize, usize) {
        let subpage_idx = key & 0x3F;
        let priority = key >> PRIORITY_SHIFT;
        // Mask out the priority bits before extracting page_idx.
        // The old formula `(key << 5) >> 11` overflowed for priorities >= 12,
        // corrupting page_idx with leftover priority bits.
        let page_idx = (key & ((1 << PRIORITY_SHIFT) - 1)) >> PAGE_INDEX_SHIFT;
        (priority, page_idx, subpage_idx)
    }

    pub fn pack_key(priority: usize, page_idx: usize, subpage_idx: usize) -> Key {
        (priority << PRIORITY_SHIFT) | (page_idx << PAGE_INDEX_SHIFT) | subpage_idx
    }

    pub fn unmask_priority(key: Key) -> usize {
        key & !(0x1F << PRIORITY_SHIFT)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pack_unpack_roundtrip() {
            for priority in 0..MAX_PRIORITY {
                for page_idx in [0, 1, 10, 100] {
                    for subpage_idx in [0, 1, 63] {
                        let key = pack_key(priority, page_idx, subpage_idx);
                        let (p, pg, sp) = unpack_key(key);
                        assert_eq!(
                            (p, pg, sp),
                            (priority, page_idx, subpage_idx),
                            "roundtrip failed for priority={priority} page={page_idx} sub={subpage_idx} key={key:#x}"
                        );
                    }
                }
            }
        }

        #[test]
        fn unmask_priority_strips_top_bits() {
            for priority in 0..MAX_PRIORITY {
                let key = pack_key(priority, 42, 7);
                let slab_key = unmask_priority(key);
                assert_eq!(slab_key, (42 << PAGE_INDEX_SHIFT) | 7);
            }
        }

        /// #943 mode-B regression: a completed task that is re-polled
        /// by a racing re-dispatch must return Ready instead of
        /// resuming the completed async fn (which traps with "async
        /// fn resumed after completion" — the driver-host worker
        /// crash that wedges the boot through the crash handler).
        /// The guard short-circuits before any poll machinery (and
        /// before the host-illegal intr_on/off), so this runs on the
        /// host with the finish flag set directly.
        #[test]
        fn poll_after_completion_returns_ready() {
            use crate::task_collection::Task;
            use crate::waker_page::WakerPage;
            let task = Task::new(async {}, DEFAULT_PRIORITY);
            // The completion path (droper.drop_by_ref) sets the shared
            // finish flag:
            task.finish
                .store(true, core::sync::atomic::Ordering::SeqCst);
            // A racing re-dispatch polls again: must return Ready (the
            // guard), never resume the completed future.
            let page = WakerPage::new();
            let waker_ref = alloc::sync::Arc::new(page.make_waker(0, &task.finish));
            let waker = woke::waker_ref(&waker_ref);
            let mut cx = core::task::Context::from_waker(&waker);
            assert!(matches!(task.poll(&mut cx), core::task::Poll::Ready(())));
        }
    }
}

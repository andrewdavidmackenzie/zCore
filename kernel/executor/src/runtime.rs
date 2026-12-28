use crate::{executor::Executor, task_collection::*};
use crate::{set_thread_slot, take_thread_slot};

#[cfg(target_arch = "x86_64")]
use crate::context::Context;
#[cfg(not(target_arch = "x86_64"))]
use crate::context::ContextData as Context;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{future::Future, pin::Pin};
use spin::{Mutex, MutexGuard};

pub struct ExecutorRuntime {
    // runtime only run on this cpu
    cpu_id: u8,

    // Runs on a single core only; no synchronization needed.
    task_collection: Arc<TaskCollection>,

    // force_switch_future demotes the strong_executor to a weak_executor.
    strong_executor: Arc<Pin<Box<Executor>>>,

    // Dropped after executing one future.
    weak_executors: Vec<Option<Arc<Pin<Box<Executor>>>>>,

    // The currently running executor.
    current_executor: Option<Arc<Pin<Box<Executor>>>>,

    // runtime context, WARN: riscv and x86_64 use different struct
    context: Context,
}

impl ExecutorRuntime {
    pub fn new(cpu_id: u8) -> Self {
        let task_collection = TaskCollection::new(cpu_id);
        let tc_clone = task_collection.clone();
        ExecutorRuntime {
            cpu_id,
            task_collection,
            strong_executor: Arc::new(Executor::new(tc_clone)),
            weak_executors: vec![],
            current_executor: None,
            context: Context::default(),
        }
    }

    pub fn cpu_id(&self) -> u8 {
        self.cpu_id
    }

    pub(crate) fn weak_executor_num(&self) -> usize {
        self.weak_executors.len()
    }

    // return task number of current cpu.
    pub fn task_num(&self) -> usize {
        self.task_collection.task_num()
    }

    fn add_weak_executor(&mut self, weak_executor: Arc<Pin<Box<Executor>>>) {
        self.weak_executors.push(Some(weak_executor));
    }

    /// #909: retire an executor abandoned by a kernel-trap fatal path
    /// (`abandon_current_poll`). Marks it KILLED and parks it in the
    /// weak list solely so the upcoming `retain` drops it (freeing
    /// the 512 KiB stack) — it is never resumed. Contrast with
    /// [`Self::downgrade_strong_executor`], which keeps a preempted
    /// executor runnable so it can finish and release its locks.
    fn retire_abandoned_executor(&mut self) {
        let mut old = self.strong_executor.clone();
        // SAFETY: same discipline as downgrade_strong_executor —
        // run_until_idle runs with interrupts disabled on this CPU
        // and current_executor is None, so no other reference to this
        // Arc is reachable while the uniqueness assumption is used.
        unsafe {
            Arc::get_mut_unchecked(&mut old).mark_killed();
        }
        self.add_weak_executor(old);
        self.strong_executor = Arc::new(Executor::new(self.task_collection.clone()));
    }

    fn downgrade_strong_executor(&mut self) {
        let mut old = self.strong_executor.clone();
        // SAFETY: downgrade_strong_executor is called from
        // run_until_idle, which runs with interrupts disabled
        // on a single CPU. No other code path can access this
        // Arc clone concurrently. mark_weak() sets an AtomicBool
        // on the Executor, which does not invalidate any
        // references — it only affects future scheduling decisions.
        unsafe {
            Arc::get_mut_unchecked(&mut old).mark_weak();
        }
        self.add_weak_executor(old);
        self.strong_executor = Arc::new(Executor::new(self.task_collection.clone()));
    }

    // Add a task. Its initial state is notified, meaning it is ready to execute.
    fn add_task<F: Future<Output = ()> + 'static + Send>(
        &self,
        priority: usize,
        future: F,
    ) -> (Key, usize) {
        debug_assert!(priority < MAX_PRIORITY);
        self.task_collection.priority_add_task(priority, future)
    }

    fn remove_task(&self, key: Key) {
        self.task_collection.remove_task(key)
    }

    fn get_context(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            self.context.get_context()
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            &self.context as *const Context as usize
        }
    }
}

impl Drop for ExecutorRuntime {
    fn drop(&mut self) {
        // #538: statics never drop in a no_std kernel; in libos mode
        // a host teardown could conceivably reach here. Log loudly
        // instead of crashing the host process.
        error!("executor runtime dropped — this should never happen");
    }
}

// SAFETY: runs on a single core only; no synchronization needed
unsafe impl Send for ExecutorRuntime {}
unsafe impl Sync for ExecutorRuntime {}

/// Per-CPU executor runtimes, keyed by CPU ID.
/// Uses a spin::Once<HashMap> populated during SMP boot.
static CPU_RUNTIMES: spin::Once<hashbrown::HashMap<u8, Mutex<ExecutorRuntime>>> = spin::Once::new();

/// Per-CPU task collections, accessible without the runtime lock.
/// Used by work stealing to avoid deadlock: the runtime lock and
/// sched_state lock must never be held simultaneously by different
/// CPUs (the timer handler on the source CPU holds sched_state via
/// the executor, while trying to acquire the runtime lock in
/// sched_yield).
/// #862 diagnostics: total force_wake_task invocations (kill sweep /
/// migration fallback). Compare with per-task wake counts at hang time.
pub static FORCE_WAKE_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

static CPU_TASK_COLLECTIONS: spin::Once<hashbrown::HashMap<u8, Arc<TaskCollection>>> =
    spin::Once::new();

/// CPUs whose executor runtimes are eligible for task placement, as a
/// bitmap over the same u8 CPU-ID keys as [`CPU_RUNTIMES`].
///
/// Runtimes are INELIGIBLE until their CPU completes bring-up and
/// marks itself online: the BSP right after `init_runtimes`, an AP at
/// the end of `ap_entry` — after `register_ap` and past every failure
/// path (an AP that parks itself on the CR4.OSXSAVE verification
/// failure, #942, never marks itself). This makes placement races
/// structurally impossible: there is no online→offline transition
/// that an in-flight `spawn_task` selection could lose against, and a
/// CPU that never finishes bring-up — for any reason — is never a
/// placement target, so its provably-empty runtime cannot strand
/// tasks. Lock-free bitmap: read on every auto-placed spawn, written
/// once per online CPU.
static ONLINE_CPUS: [core::sync::atomic::AtomicU64; 4] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 4];

/// Mark `cpu_id`'s runtime eligible for task placement. Call only
/// once, from a CPU that has completed bring-up and is about to run
/// its executor loop — after every failure path that could park or
/// abort the CPU, and after `register_ap` so wake IPIs for newly
/// placed tasks resolve.
pub fn mark_cpu_online(cpu_id: u8) {
    ONLINE_CPUS[(cpu_id >> 6) as usize]
        .fetch_or(1u64 << (cpu_id & 63), core::sync::atomic::Ordering::SeqCst);
}

/// Whether `cpu_id`'s runtime accepts task placement.
fn cpu_online(cpu_id: u8) -> bool {
    ONLINE_CPUS[(cpu_id >> 6) as usize].load(core::sync::atomic::Ordering::SeqCst)
        & (1u64 << (cpu_id & 63))
        != 0
}

/// #1097: whether `cpu_id` actually started (its executor completed
/// bring-up and called `mark_cpu_online`). `num_cpus()` counts
/// ACPI-ENUMERATED processors, which includes APs that never started;
/// per-CPU records must derive their online flag from THIS, not from
/// `num_cpus()`.
pub fn is_cpu_online(cpu_id: u8) -> bool {
    cpu_online(cpu_id)
}

/// Global shutdown request, set by the kernel's shutdown path (the
/// `run_executor` wrapper once its future completes). Checked by
/// `run_until_idle`'s loop so the caller regains control even while
/// this CPU still has parked tasks: the loop otherwise spins inside
/// the executor's idle hlt until every task is gone, and a task whose
/// wake-up was lost (an issue #834 zombie) parks forever, hanging
/// shutdown.
static SHUTDOWN_REQUESTED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Request that all CPUs' `run_until_idle` loops return to their
/// callers. Called by `run_executor` when its wrapped future
/// completes (the init process exited — the machine is shutting
/// down).
pub fn request_shutdown() {
    SHUTDOWN_REQUESTED.store(true, core::sync::atomic::Ordering::Release);
}

/// Whether shutdown has been requested.
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(core::sync::atomic::Ordering::Acquire)
}

/// Initialize executor runtimes for a set of CPU IDs.
/// Called once by the BSP during boot, before any AP starts using the executor.
pub fn init_runtimes(cpu_ids: &[u8]) {
    CPU_RUNTIMES.call_once(|| {
        let mut map = hashbrown::HashMap::with_capacity(cpu_ids.len());
        for &id in cpu_ids {
            map.insert(id, Mutex::new(ExecutorRuntime::new(id)));
        }
        map
    });
    CPU_TASK_COLLECTIONS.call_once(|| {
        let runtimes = CPU_RUNTIMES.get().unwrap();
        let mut map = hashbrown::HashMap::with_capacity(cpu_ids.len());
        for &id in cpu_ids {
            let rt = runtimes.get(&id).unwrap().lock();
            map.insert(id, rt.task_collection.clone());
        }
        map
    });
}

fn get_runtime(cpu_id: u8) -> &'static Mutex<ExecutorRuntime> {
    CPU_RUNTIMES
        .get()
        .expect("executor runtimes not initialized")
        .get(&cpu_id)
        .unwrap_or_else(|| panic!("no runtime for cpu_id {}", cpu_id))
}

/// Steal one runnable task from another CPU directly into the local
/// CPU's collection.
///
/// The whole migration happens atomically under the source's
/// scheduler lock (see [`TaskCollection::steal_into`]) — there is no
/// transit window in which the task is unreachable by either CPU's
/// scanner, so wake-ups cannot be lost during migration.
///
/// Only steals from CPUs with > 1 task to avoid starving them.
/// Accesses task collections via `CPU_TASK_COLLECTIONS` (not via the
/// runtime lock) to prevent deadlock with the timer handler.
///
/// Returns the stolen task's id.
///
/// NOTE: currently unused — the executor's idle path keeps work
/// stealing disabled pending the wake-loss race tracked in the
/// follow-up to #783. Kept compiled (and exercised by future
/// re-enablement) with the rest of the Phase 6 infrastructure.
#[allow(dead_code)]
pub(crate) fn steal_task_from_other_cpu_into(dest: &Arc<TaskCollection>) -> Option<usize> {
    let tc_map = CPU_TASK_COLLECTIONS.get()?;
    let current = crate::arch::cpu_id();
    for (&cpu_id, source_tc) in tc_map.iter() {
        if cpu_id == current {
            continue;
        }
        if source_tc.task_num() <= 1 {
            continue;
        }
        if let Some(task_id) = source_tc.steal_into(dest) {
            return Some(task_id);
        }
    }
    None
}

/// Force-notify a task's waker slot, re-firing a potentially lost
/// wake-up. Safe to call from any CPU.
///
/// Used at process exit so shutdown does not depend on every kill
/// wake-up having been delivered (see the exit sweep in
/// `Process::exit`).
///
/// The saved `(cpu_id, key)` from `spawn_with_priority` can go
/// stale when work stealing migrates the task to another CPU (the
/// old slot is cleared and recycled). The task id disambiguates:
/// if the slot no longer holds that task, every collection is
/// searched for the id and the task is woken where it lives now.
/// A spurious re-notify is harmless: the task is simply polled
/// once more and re-parks if its wait is not satisfied.
pub fn force_wake_task(cpu_id: u8, key: usize, task_id: usize) {
    FORCE_WAKE_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let Some(map) = CPU_TASK_COLLECTIONS.get() else {
        return;
    };
    let Some(tc) = map.get(&cpu_id) else {
        return;
    };
    if tc.force_notify_verified(key, task_id) {
        return;
    }
    // Stale location (e.g. the task was migrated and the slot
    // recycled): find the task by id and wake it where it is now.
    for (_, other) in map.iter() {
        if other.force_notify_by_id(task_id) {
            return;
        }
    }
}

/// #862: record the current blocking-wait state on a task (0 = clear).
pub fn set_task_wait(cpu_id: u8, key: usize, task_id: usize, kind: u16) {
    let Some(map) = CPU_TASK_COLLECTIONS.get() else {
        return;
    };
    if let Some(tc) = map.get(&cpu_id) {
        if tc.set_wait_verified(key, task_id, kind) {
            return;
        }
    }
    for (_, other) in map.iter() {
        if other.set_wait_by_id(task_id, kind) {
            return;
        }
    }
}

/// #1062: stamp a syscall completion on a task (found by key+id,
/// migration-robust like set_task_wait).
pub fn touch_task_progress(cpu_id: u8, key: usize, task_id: usize, syscall_num: usize) {
    let Some(map) = CPU_TASK_COLLECTIONS.get() else {
        return;
    };
    if let Some(tc) = map.get(&cpu_id) {
        if tc.touch_progress_verified(key, task_id, syscall_num) {
            return;
        }
    }
    for (_, other) in map.iter() {
        if other.touch_progress_verified(key, task_id, syscall_num) {
            return;
        }
    }
}

/// #1062: one lost-wake sweep. Called by the port diag task (which
/// owns the sleep loop — the executor crate cannot spawn or sleep).
/// Each call bumps the sweep generation and reports wakes that fired
/// two or more sweeps ago and were never dispatched — the silent
/// lost wake, named live with its slot's task identity.
pub fn lost_wake_sweep_once() {
    use core::sync::atomic::Ordering;
    let gen = crate::waker_page::SWEEP_GEN.fetch_add(1, Ordering::Relaxed);
    let entries = crate::waker_page::WAKE_AUDIT.snapshot();
    for (page, slot, pushed_gen) in entries {
        if pushed_gen >= gen.saturating_sub(1) {
            continue; // too young
        }
        // Lost wake: never dispatched across >= 2 sweeps.
        let mut ident = None;
        if let Some(map) = CPU_TASK_COLLECTIONS.get() {
            for tc in map.values() {
                if let Some(x) = tc.find_task_by_slot(page, slot) {
                    ident = Some((x, tc.cpu()));
                    break;
                }
            }
        }
        match ident {
            Some(((id, label, wait), cpu)) => log::warn!(
                "[lost-wake] cpu={} slot={} task_id={} koid={} wait={} — wake fired, never dispatched",
                cpu, slot, id, label, wait
            ),
            None => log::warn!(
                "[lost-wake] page={:#x} slot={} — no task at slot (orphan wake)",
                page, slot
            ),
        }
    }
}

/// #1062: record the waited-object KoID on a task.
pub fn set_task_wait_obj(cpu_id: u8, key: usize, task_id: usize, koid: u64) {
    let Some(map) = CPU_TASK_COLLECTIONS.get() else {
        return;
    };
    if let Some(tc) = map.get(&cpu_id) {
        if tc.set_wait_obj_verified(key, task_id, koid) {
            return;
        }
    }
    for (_, other) in map.iter() {
        if other.set_wait_obj_verified(key, task_id, koid) {
            return;
        }
    }
}

/// #1062: count an INTERNAL_INTR_RETRY abort on a task.
pub fn note_task_retry(cpu_id: u8, key: usize, task_id: usize) {
    let Some(map) = CPU_TASK_COLLECTIONS.get() else {
        return;
    };
    if let Some(tc) = map.get(&cpu_id) {
        if tc.note_retry_verified(key, task_id) {
            return;
        }
    }
    for (_, other) in map.iter() {
        if other.note_retry_verified(key, task_id) {
            return;
        }
    }
}

/// #862: attach an opaque debug label (the Zircon thread KoID) to a
/// spawned task so the `[stuck]` dump names the stranded thread
/// instead of only an internal task id. Migration-robust (falls back
/// to searching all collections by task id).
pub fn set_task_label(cpu_id: u8, key: usize, task_id: usize, label: usize) {
    let Some(map) = CPU_TASK_COLLECTIONS.get() else {
        return;
    };
    if let Some(tc) = map.get(&cpu_id) {
        if tc.set_label_verified(key, task_id, label) {
            return;
        }
    }
    for (_, other) in map.iter() {
        if other.set_label_by_id(task_id, label) {
            return;
        }
    }
}

/// Get the local CPU's task collection for accepting stolen tasks.
pub(crate) fn local_task_collection() -> Option<&'static Arc<TaskCollection>> {
    let tc_map = CPU_TASK_COLLECTIONS.get()?;
    tc_map.get(&crate::arch::cpu_id())
}

/// #943: throttled, capped demote for kernel-work parks of the
/// strong executor.
///
/// Kernel work that yields outside a task poll — the deferred-callback
/// drain at `Executor::run`'s idle branch, trap-resumed paths — parks
/// the strong executor mid-work with `task_id == 0`. The #950 liveness
/// check (`is_running_future` == `task_id != 0`) misreads such a park
/// as the halt dance's idle park: no demote, an empty `weak_executors`
/// list, and the runtime ping-pongs loop-top ↔ the suspended poll
/// forever — `take_task` never runs again on that CPU, every other
/// task starves (including whichever task holds the lock the parked
/// work is spinning on), and the CPU freezes with the
/// `[frozen] scan#K ... weak=0` signature (the ~30% boot flake; a
/// holder was even observed suspended mid-release, between the
/// guard's holder-field clears and the `locked = false` store).
///
/// Demoting such parks restores liveness (a fresh strong executor runs
/// `take_task`; the weak-resume loop returns to the parked work AND
/// the starved holder), but an unconditioned demote is its own failure
/// mode: when the contended lock never releases, every fresh strong
/// executor re-enters the same work, parks, and is demoted again — an
/// unbounded demote→park cycle that exhausts the executor stack pool
/// (`Alloction Stack Failed`) and cascades system-wide.
///
/// Guard rails:
/// - Halt-dance parks carry `is_cpu_halted() == true` (set before
///   their `sched_yield`): exempt — an idle CPU must not spawn
///   executors.
/// - A kernel-work park (`task_id == 0`, not halted) demotes only
///   after `DEMOTE_THROTTLE` consecutive parks with no task dispatch
///   in between (the ping-pong signature), so healthy systems never
///   demote and wedged ones demote at a bounded rate.
/// - No demote once `weak_executors` reaches `WEAK_CAP`: the CPU
///   degrades to the pre-#943 ping-pong instead of exhausting the
///   stack pool machine-wide.
static NO_DISPATCH_PARKS: [core::sync::atomic::AtomicU64; 64] = {
    const ZERO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    [ZERO; 64]
};

/// Per-CPU count of task-poll dispatches (incremented by
/// `Executor::run` after every `task.poll`). `run_until_idle` compares
/// it across strong-executor switch returns to detect the ping-pong:
/// parks piling up with no dispatch in between.
pub(crate) static DISPATCH_COUNT: [core::sync::atomic::AtomicU64; 64] = {
    const ZERO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    [ZERO; 64]
};

/// Consecutive no-dispatch parks before a kernel-work park may demote.
const DEMOTE_THROTTLE: u64 = 20;
/// Hard cap on weak executors per CPU: beyond this, no further demotes
/// (the CPU degrades to the ping-pong wedge rather than exhausting the
/// executor stack pool system-wide).
const WEAK_CAP: usize = 64;

/// Record a task-poll dispatch on the current CPU (resets the
/// no-dispatch park streak).
pub(crate) fn note_dispatch() {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < 64 {
        DISPATCH_COUNT[cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        NO_DISPATCH_PARKS[cpu].store(0, core::sync::atomic::Ordering::Relaxed);
    }
}

/// #943: whether the strong executor's just-returned park should
/// demote it. Called once per strong-executor switch return.
/// `dispatched_last_round` is whether a task poll ran since the
/// previous return (the ping-pong detector's input).
fn should_demote_kernel_work_park(dispatched_last_round: bool, weak_len: usize) -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= 64 {
        return false;
    }
    if dispatched_last_round {
        NO_DISPATCH_PARKS[cpu].store(0, core::sync::atomic::Ordering::Relaxed);
        return false;
    }
    // The halt dance parks with the halted flag set: an idle park.
    if crate::is_cpu_halted(cpu as u8) {
        return false;
    }
    let n = NO_DISPATCH_PARKS[cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    n >= DEMOTE_THROTTLE && weak_len < WEAK_CAP
}

/// #943: executor-liveness watchdog, called from the timer path.
///
/// Every scan-path diagnostic (the `[stuck]` dumps, the `scan:` prints)
/// lives inside `scan_notifications` — exactly what freezes in the
/// silent post-#950/#952 wedge. The timer IRQ demonstrably keeps
/// firing on a wedged CPU (the `[timer]` prints continue for the
/// whole hang), so this check runs from there and survives the freeze.
///
/// Lock-free by necessity: it runs in IRQ context. It snapshots each
/// CPU's collection `scan_count` (an atomic) and reports CPUs whose
/// scan made no progress since the previous check while tasks or
/// weak executors remain — with the executor diagnostics mirrored
/// into `CpuSchedStats` (last task polled, weak-executor count) so
/// the line names the frozen executor's state.
pub fn watchdog_tick() {
    use core::sync::atomic::Ordering as AtOrd;
    static LAST_SNAPSHOT: [core::sync::atomic::AtomicU64; 64] = {
        const ZERO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
        [ZERO; 64]
    };
    /// Consecutive no-progress checks required before declaring a wipe.
    ///
    /// The timer fires every ~10ms, but this runs under TCG where a vCPU
    /// can be descheduled by the host for tens of milliseconds while
    /// making perfectly good progress. A single missed 10ms window is
    /// not evidence of a wedge and produced false `[frozen]` lines on
    /// healthy D2 boots (the guest continued loading libraries right
    /// after them). Require a full second of no scans.
    const FROZEN_STALL_CHECKPOINTS: u64 = 100;
    static STALLS: [core::sync::atomic::AtomicU64; 64] = {
        const ZERO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
        [ZERO; 64]
    };
    let Some(map) = CPU_TASK_COLLECTIONS.get() else {
        return;
    };
    let found = crate::task_collection::FOUND_COUNT.load(AtOrd::Relaxed);
    for (&cpu, tc) in map.iter() {
        let idx = (cpu as usize).min(63);
        let scan_now = tc.scan_count();
        let prev = LAST_SNAPSHOT[idx].swap(scan_now, AtOrd::Relaxed);
        if prev != scan_now {
            STALLS[idx].store(0, AtOrd::Relaxed);
            continue;
        }
        let stalls = STALLS[idx].fetch_add(1, AtOrd::Relaxed) + 1;
        if stalls >= FROZEN_STALL_CHECKPOINTS {
            // A full second with no scan progress.
            let tasks = tc.task_num.load(AtOrd::Relaxed);
            let stats = crate::cpu_stats(cpu as usize);
            let weak = stats.weak_executors.load(AtOrd::Relaxed);
            if tasks == 0 && weak == 0 {
                continue; // legitimately idle
            }
            // Lock-free: this runs in the timer IRQ. A blocking logger
            // here can wedge on the console lock held by a CPU we are
            // reporting, freezing the reporter too.
            lock::early_error_fmt(format_args!(
                "[frozen] cpu={} scan#{} tasks={} last_polled_task={} weak={} found={}\n",
                cpu,
                scan_now,
                tasks,
                stats.last_polled_task.load(AtOrd::Relaxed),
                weak,
                found
            ));
            // #967 hang hunt: the frozen CPU's scan is stuck, so the
            // periodic [stuck] dump (gated on scan count) can never
            // fire from that CPU. Dump the frozen collection's tasks
            // from here (the timer context on a HEALTHY CPU) — rate
            // limited to once per 20 reports.
            static FROZEN_DUMP_COUNT: [core::sync::atomic::AtomicU64; 64] = {
                #[allow(clippy::declare_interior_mutable_const)]
                const ZERO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
                [ZERO; 64]
            };
            let idx = (cpu as usize).min(63);
            let n = FROZEN_DUMP_COUNT[idx].fetch_add(1, AtOrd::Relaxed);
            if n.is_multiple_of(20) {
                tc.force_dump_stuck_state_irqsafe();
            }
        }
    }
}

// per-cpu scheduler.
pub fn run_until_idle() -> bool {
    debug!("run_until_idle");
    // #943: the previous strong-executor switch return's dispatch
    // count (the ping-pong detector's baseline).
    let mut last_dispatch_count = 0u64;
    loop {
        // Disable interrupts before locking the runtime. The timer
        // interrupt handler calls sched_yield → get_current_runtime,
        // which locks the same runtime. Holding the runtime lock
        // with interrupts enabled causes a self-deadlock when the
        // timer fires on this CPU.
        crate::arch::intr_off();
        let mut runtime = get_current_runtime();
        let runtime_cx = runtime.get_context();
        let executor_cx = runtime.strong_executor.context.get_context();
        debug!("switch idle -> {}", runtime.strong_executor.id());
        runtime.current_executor = Some(runtime.strong_executor.clone());
        // Release the runtime lock before switching. Interrupts
        // stay disabled across the switch to prevent sched_yield
        // from re-entering the runtime context.
        drop(runtime);
        crate::cpu_stats(crate::arch::cpu_id() as usize)
            .context_switches
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        switch(runtime_cx, executor_cx);
        // Interrupts stay disabled from the intr_off at loop top.
        // Re-acquire runtime lock (still under intr_off).
        runtime = get_current_runtime();
        runtime.current_executor = None;
        // #943 ping-pong detector input: did a task poll run since the
        // previous strong-executor switch return?
        let dispatch_now = DISPATCH_COUNT[(crate::arch::cpu_id() as usize).min(63)]
            .load(core::sync::atomic::Ordering::Relaxed);
        let dispatched_last_round = dispatch_now != last_dispatch_count;
        last_dispatch_count = dispatch_now;
        // #943 liveness: a demoted (weak) executor may be parked
        // mid-poll holding a KernelMutex — spin-yield contention or a
        // preemption at syscall return demoted it, and only the
        // weak-executor loop below can resume it. Returning "idle"
        // while any exist strands the holder forever: every contender
        // on that lock then spins at timer-tick rate while the
        // executor's take_task loop never runs again (the frozen-scan
        // mode-A Fuchsia-boot wedge and the core-tests hang family).
        // Only declare this CPU idle once every demoted executor has
        // run to completion and released its locks.
        if runtime.task_num() == 0 && runtime.weak_executors.is_empty() {
            drop(runtime);
            crate::arch::intr_on();
            return false;
        }
        // When shutdown is requested, return to the caller even if
        // tasks remain: the caller (run_executor) is shutting the
        // machine down and must not wait for parked tasks whose
        // wake-ups may never arrive.
        if shutdown_requested() {
            drop(runtime);
            crate::arch::intr_on();
            return true;
        }
        // #1032: the abandoned check FIRST and unconditional — the
        // stale-task_id window (see abandon_current_poll's mirror
        // fallback) can leave the abandoned flag set with
        // is_running_future() false; the old nested placement would
        // then neither retire nor downgrade, and the next loop
        // iteration would switch back into the abandoned executor's
        // stale saved context.
        if runtime.strong_executor.is_abandoned() {
            // #909: the poll was abandoned by a kernel-trap fatal
            // path (abandon_current_poll) — its saved context
            // points into the faulted poll's frames and must
            // never be resumed. Retire the executor; the
            // weak-list retain below drops it and frees the
            // stack. The orphaned task's staged death is
            // completed by the kernel-trap reaper.
            runtime.retire_abandoned_executor();
        } else if runtime.strong_executor.is_running_future()
            || should_demote_kernel_work_park(dispatched_last_round, runtime.weak_executors.len())
        {
            // When the strong executor was preempted mid-poll (holding
            // kernel locks, etc.), demote it to a weak executor and create
            // a fresh strong executor. Fall through to run all weak
            // executors so the preempted one can finish and release locks.
            // #943: besides mid-poll parks (`is_running_future`), demote a
            // THROTTLED, CAPPED class of kernel-work parks: `task_id == 0`,
            // not the halt dance (not halted), part of a no-dispatch
            // ping-pong — the signature of the deferred-callback drain (or
            // any kernel work) spinning on a lock held by a task this CPU
            // can no longer dispatch. See should_demote_kernel_work_park.
            crate::cpu_stats(crate::arch::cpu_id() as usize)
                .preempts
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            runtime.downgrade_strong_executor();
        }
        // Run all pending weak executors. This is critical for
        // preemption correctness: a demoted executor may hold a
        // kernel lock (e.g., the COW tree mutex). If we don't
        // resume it, every subsequent task that tries to acquire
        // the same lock will also block, creating an ever-growing
        // pile of demoted executors — a livelock.
        runtime.weak_executors.retain(|executor| {
            executor.is_some()
                    // #1032 (CodeRabbit #1117): an abandoned WEAK
                    // executor must never be resumed either — a
                    // kernel-trap fatal inside a demoted executor's
                    // poll marks THAT executor; the strong-only
                    // retire above doesn't see it, and without this
                    // filter the dispatch loop below would switch
                    // back into its stale frames (the #909 hazard).
                    // Dropping it here frees the stack, matching the
                    // strong retire's semantics.
                    && !executor.as_ref().unwrap().killed()
                    && !executor.as_ref().unwrap().is_abandoned()
        });
        // #943 watchdog mirror: the weak count is read lock-free from
        // the timer path — demoted executors may hold kernel locks.
        crate::cpu_stats(crate::arch::cpu_id() as usize)
            .weak_executors
            .store(
                runtime.weak_executors.len() as u64,
                core::sync::atomic::Ordering::Relaxed,
            );
        if !runtime.weak_executors.is_empty() {
            debug!("run weak executor");
            for idx in 0..runtime.weak_executors.len() {
                if let Some(executor) = &runtime.weak_executors[idx] {
                    if executor.killed() {
                        continue;
                    }
                    let executor = executor.clone();
                    let executor_ctx = executor.context.get_context();
                    debug!("switch idle -> {}", executor.id());
                    runtime.current_executor = Some(executor);
                    // Already under intr_off from loop top.
                    drop(runtime);
                    switch(runtime_cx as _, executor_ctx as _);
                    // Back from weak executor. Re-acquire under intr_off.
                    runtime = get_current_runtime();
                    runtime.current_executor = None;
                }
            }
        }
        drop(runtime);
        crate::arch::intr_on();
    }
}

pub fn spawn(future: impl Future<Output = ()> + Send + 'static) {
    let enable = crate::arch::intr_get();
    if enable {
        crate::arch::intr_off();
    }
    let cpu_id = crate::arch::cpu_id();
    let _ = spawn_task(future, None, Some(cpu_id));
    if enable {
        crate::arch::intr_on();
    }
}

/// Spawn a future with a specific priority, distributed across CPUs.
///
/// Uses the least-loaded CPU for load-balancing when multiple CPUs
/// are available. Falls back to current CPU if the executor hasn't
/// been initialized yet (early boot).
///
/// Returns `(task_key, cpu_id, task_id)` so the caller can later
/// change the task's priority via `change_task_priority` and
/// force-wake it via `force_wake_task` (the task id makes the wake
/// robust to work-stealing migration).
pub fn spawn_with_priority(
    future: impl Future<Output = ()> + Send + 'static,
    priority: usize,
) -> (Key, u8, usize) {
    let enable = crate::arch::intr_get();
    if enable {
        crate::arch::intr_off();
    }
    // Distribute tasks across CPUs on x86_64. On aarch64/riscv64,
    // hardware interrupts (serial, timer) are routed to CPU 0 and
    // the waker system doesn't propagate cross-CPU (#684). Tasks
    // on secondary CPUs can't be woken by IRQs on the BSP.
    // x86_64 uses polled serial I/O so this isn't an issue there.
    let cpu = if cfg!(target_arch = "x86_64") && CPU_RUNTIMES.get().is_some() {
        None
    } else {
        Some(crate::arch::cpu_id())
    };
    let result = spawn_task(future, Some(priority), cpu);
    if enable {
        crate::arch::intr_on();
    }
    result
}

/// Spawn a coroutine with `priority` on a specific CPU (by ID).
/// Default priority: DEFAULT_PRIORITY
/// Default CPU: the one with fewest tasks
///
/// Returns `(task_key, cpu_id, task_id)`.
pub fn spawn_task(
    future: impl Future<Output = ()> + Send + 'static,
    priority: Option<usize>,
    cpu_id: Option<u8>,
) -> (Key, u8, usize) {
    debug!("try to spawn {:?} cpu_id={:?}", priority, cpu_id);
    let priority = priority.unwrap_or(DEFAULT_PRIORITY);
    // Disable interrupts while holding runtime locks. The timer
    // interrupt handler calls sched_yield → get_current_runtime,
    // which locks the runtime. If we hold a runtime lock with
    // interrupts enabled, a timer on this CPU deadlocks on the
    // same lock.
    let enable = crate::arch::intr_get();
    if enable {
        crate::arch::intr_off();
    }
    let (runtime, actual_cpu) = if let Some(id) = cpu_id {
        (get_runtime(id), id)
    } else {
        let map = CPU_RUNTIMES.get().expect("executor not initialized");
        let current = crate::arch::cpu_id();
        let current_rt = map.get(&current);
        let current_tasks = current_rt.map(|r| r.lock().task_num()).unwrap_or(0);
        // Only distribute to other CPUs if the current CPU already
        // has tasks. This ensures the first spawned task (init process)
        // runs on the BSP, and subsequent tasks get distributed.
        if current_tasks == 0 {
            (current_rt.expect("current CPU not in runtime map"), current)
        } else {
            // Only place on CPUs that completed bring-up and marked
            // themselves online (see ONLINE_CPUS): a runtime whose
            // executor loop never runs — an AP that parked on the
            // OSXSAVE failure path (#942) or never finished bring-up
            // for any reason — always reports zero tasks and would
            // otherwise win every selection, stranding the task.
            let (best_cpu, best_rt) = map
                .iter()
                .filter(|(&cpu, _)| cpu_online(cpu))
                .min_by_key(|(_, r)| r.lock().task_num())
                .expect("no online CPUs registered");
            (best_rt, *best_cpu)
        }
    };
    let (key, task_id) = runtime.lock().add_task(priority, future);
    if enable {
        crate::arch::intr_on();
    }
    // If the task was spawned on a different CPU, send an IPI to
    // wake it from HLT/WFI so it sees the new task immediately.
    // Without this, a halted CPU won't poll the task until its
    // next timer interrupt (~10ms), causing WaitForBlocked timeouts.
    crate::ipi_wakeup(actual_cpu);
    (key, actual_cpu, task_id)
}

/// Change the scheduling priority of a task identified by its key on
/// a specific CPU. The task stays in the same FutureCollection slab
/// (the key's priority bits become stale) but the scheduler's internal
/// priority mapping and ready queue placement are updated.
///
/// This is safe to call from any CPU — it acquires the target CPU's
/// runtime lock with interrupts disabled.
pub fn change_task_priority(cpu_id: u8, key: Key, new_priority: usize) {
    let enable = crate::arch::intr_get();
    if enable {
        crate::arch::intr_off();
    }
    let runtime = get_runtime(cpu_id);
    runtime
        .lock()
        .task_collection
        .change_task_priority(key, new_priority);
    if enable {
        crate::arch::intr_on();
    }
}

/// Deferred-wake drain hook (#523/#829): a function registered by the
/// HAL (hal-impl's timer module) that drains deferred timer-callback
/// wakes in task context. Called once per executor-loop iteration —
/// see `Executor::run`. 0 = not registered (e.g. libos).
static DEFERRED_DRAIN_FN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register the HAL's deferred-wake drain function. Call once during
/// kernel init, before the executor runtimes start.
pub fn set_deferred_drain_fn(f: fn()) {
    DEFERRED_DRAIN_FN.store(f as usize, core::sync::atomic::Ordering::Release);
}

#[inline]
pub(crate) fn run_deferred_drain() {
    let f = DEFERRED_DRAIN_FN.load(core::sync::atomic::Ordering::Acquire);
    if f != 0 {
        // SAFETY: the pointer was stored from a valid `fn()` that the
        // HAL guarantees remains valid for the kernel's lifetime.
        unsafe { core::mem::transmute::<usize, fn()>(f)() };
    }
}

/// Timer tick bookkeeping.
///
/// #523: this must NOT context-switch away from the interrupted
/// coroutine. Since the ThreadSwitchFuture IrqLock removal made
/// polls run with interrupts enabled, the timer IRQ can land
/// mid-poll — and a mid-poll `sched_yield` suspends the task at an
/// ARBITRARY point, possibly while it holds a non-IRQ-safe lock
/// (e.g. `WakerTarget::inner`, a `spin::Mutex` taken by the wake
/// path). The IRQ-side wake then spins on that lock forever — with
/// `manager_lapic` held — and every other CPU piles up behind it:
/// the core-tests system freeze (all 8 CPUs in `Apic::handle_irq`,
/// observed live via gdb).
///
/// Preemption still happens at the documented safe points, where no
/// task-context lock can be held:
///  - syscall return: trap.rs already calls `set_preempt_pending()`
///    before this, and the loader's run loop checks it via
///    `take_preempt_pending()` → `preempt_yield()`;
///  - await parks: the poll returns, dropping all guards first.
///
/// This matches Zircon's invariant that context switches only happen
/// at defined points under the scheduler lock, never by suspending
/// arbitrary kernel-side execution.
pub fn handle_timeout() {
    debug!("handle kernel timeout");
    let cpu = crate::arch::cpu_id() as usize;
    crate::cpu_stats(cpu)
        .reschedules
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Run executor.run()
#[no_mangle]
pub(crate) fn run_executor(executor_addr: usize) {
    let mut p = unsafe { Box::from_raw(executor_addr as *mut Executor) };
    p.run();
    // Weak executor may return. Disable interrupts before locking
    // the runtime to prevent handle_timeout → sched_yield from
    // deadlocking on the same lock.
    crate::arch::intr_off();
    let runtime = get_current_runtime();
    let executor_cx = p.context.get_context();
    let runtime_cx = runtime.get_context();
    debug!("executor all done! switch {} -> idle", p.id());
    drop(runtime);
    switch(executor_cx as _, runtime_cx as _);
    unreachable!();
}

/// switch to runtime, which would select an appropriate executor to run.
pub fn sched_yield() {
    let runtime = get_current_runtime();
    if let Some(executor) = runtime.current_executor.clone() {
        // #1062: freeze the current-thread slot with this stack. The
        // runtime loop and any other executor that runs while we are
        // parked must not attribute faults to our thread — and when
        // this stack resumes (right after the switch below returns),
        // the slot must be ours again, or syscalls that continue
        // after the resume cannot demand-page their user buffers
        // (try_handle_page_fault sees an empty slot and guarded user
        // copies abort with a spurious error).
        executor.set_saved_thread_slot(take_thread_slot());
        let executor_cx = executor.context.get_context();
        debug!("switch {} -> idle", executor.id());
        let runtime_cx = runtime.get_context();
        drop(runtime);
        switch(executor_cx, runtime_cx);
        // Resumed: restore our slot. Fresh executors never reach this
        // point (their first entry is executor_entry, not a resume).
        set_thread_slot(executor.saved_thread_slot());
    }
}

/// Abandon the current poll and switch to the runtime idle context
/// WITHOUT saving the faulted context. Never returns on success.
///
/// For the kernel-trap fatal path (#523): a kernel-mode fault inside a
/// task's poll can neither be resumed (the faulting instruction would
/// re-execute forever) nor unwound (locks may be held). Halting the
/// CPU loses it entirely; `sched_yield` would save the faulted context
/// and the demoted-weak-executor machinery would resume it later,
/// re-faulting in an infinite loop. Instead: discard the context. The
/// faulted task is orphaned — its future is never re-polled, so the
/// `Arc<Thread>` it holds leaks (an accepted graceful-degradation
/// tradeoff, bounded by the number of kernel faults) — and the
/// executor's stack is reused by subsequent polls, clobbering the
/// abandoned frames.
///
/// The abandoned executor is left mid-poll (`task_id != 0`), so when
/// the runtime next returns from `switch` it takes the existing
/// preemption path: demotes it to a weak executor and later resumes it
/// at its last legitimate suspension point (saved by a prior
/// `sched_yield`), after which the normal weak-executor completion
/// path (WEAK → KILLED → dropped → stack freed) reclaims it.
///
/// # Safety
///
/// Must be called from interrupt context with interrupts disabled
/// (the runtime-lock discipline — see `run_until_idle`). Returns
/// `false` without switching when the runtime lock is held by the
/// interrupted (faulted) code, when no executor is running a poll, or
/// on architectures without the no-save switch; the caller must halt
/// the CPU in that case.
pub fn abandon_current_poll() -> bool {
    // Lock discipline: the runtime lock is only ever held with
    // interrupts disabled. We are in interrupt context, so any
    // contention means the lock is held either by another CPU (about
    // to release — but we cannot yield to wait) or, worse, by the
    // interrupted task on this CPU (which can never release it — its
    // poll is about to be abandoned). try_lock, never spin.
    if crate::arch::intr_get() {
        return false; // must run with interrupts disabled
    }
    // #1082/#909 port: also aarch64. The body is arch-neutral given
    // `switch_no_save` exists in the arch module (x86_64 since #909;
    // aarch64 for the #1082 boot-death fix — the aarch64 trap handler
    // used to just panic, and the panic spin-loop with IRQs
    // re-enabled created borrowed zombie executors that bounced in
    // the weak loop, re-executing stale code through stale pointers).
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let Some(runtime) = get_runtime(crate::arch::cpu_id()).try_lock() else {
            return false;
        };
        // Borrow through the guard instead of cloning: a clone would
        // leak (this function never returns past the switch) and keep
        // the executor's Arc refcount elevated, breaking
        // `Arc::get_mut_unchecked`'s uniqueness assumption in
        // `downgrade_strong_executor` and leaking the 512 KiB stack.
        // #1032: `is_running_future()` (task_id != 0) is the primary
        // mid-poll signal, but a build-layout-sensitive window exists
        // where a mid-poll fault reads a stale task_id == 0 (captured
        // in the trap-fatal hunt: the faulting poll's per-CPU mirror
        // held the live task id while the executor field read 0 —
        // both written adjacently in Executor::run, so the fault
        // landed in a window where the field read stale). The mirror
        // (cpu_stats.last_polled_task) is written on THIS CPU beside
        // the poll, so for a synchronous fault it is coherent: trust
        // it as the fallback mid-poll signal — but ONLY when an
        // executor is registered as current: a fault in the RUNTIME
        // loop with a merely PARKED mid-poll executor must not
        // abandon the runtime context. A fault outside any poll
        // legitimately falls to halt.
        let ce_live = runtime.current_executor.is_some();
        let running = runtime
            .current_executor
            .as_ref()
            .is_some_and(|executor| executor.is_running_future());
        let mirror_poll_live = ce_live
            && crate::cpu_stats(crate::arch::cpu_id() as usize)
                .last_polled_task
                .load(core::sync::atomic::Ordering::Relaxed)
                != 0;
        if !running && !mirror_poll_live {
            return false; // not mid-poll — nothing to abandon
        }
        // #909: mark the executor so run_until_idle RETIRES it
        // instead of downgrading it to a weak executor — the weak
        // loop would resume it at a context pointing into the
        // faulted poll's consumed stack (re-fault or corrupted
        // state). Retiring parks it as KILLED; the weak-list retain
        // drops it and frees the stack. The orphaned task's staged
        // death is completed by the kernel-trap reaper.
        runtime.current_executor.as_ref().unwrap().mark_abandoned();
        let runtime_cx = runtime.get_context();
        drop(runtime);
        // CodeRabbit review (#1102): clear the current-thread slot.
        // Normal poll completion clears it (thread.rs) and normal
        // suspension saves it (runtime.rs) — the abandoned poll does
        // neither, so kernel-private work after the switch inherits
        // the crashed thread's identity (the logger reads the slot
        // for its thread/process ids; the reaper runs as a directly
        // spawned future). The slot is never restored: the abandoned
        // thread's identity must not leak past its death.
        crate::take_thread_slot();
        // SAFETY: `runtime_cx` is this CPU's saved runtime-loop
        // context (saved by the switch that entered the abandoned
        // poll). The current (faulted) context is discarded — it must
        // never be resumed.
        unsafe { crate::arch::switch_no_save(runtime_cx as _) };
        unreachable!()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

pub(crate) fn switch(from_ctx: usize, to_ctx: usize) {
    unsafe {
        crate::arch::switch(from_ctx as _, to_ctx as _);
    }
}

/// return runtime `MutexGuard` of current cpu.
pub(crate) fn get_current_runtime() -> MutexGuard<'static, ExecutorRuntime> {
    get_runtime(crate::arch::cpu_id()).lock()
}

#[allow(dead_code)]
// Just for debug
pub fn get_current_executor_id() -> (usize, usize) {
    let runtime = get_current_runtime();
    if let Some(executor) = runtime.current_executor.as_ref() {
        (executor.id(), executor.task_id())
    } else {
        (0, 0)
    }
}

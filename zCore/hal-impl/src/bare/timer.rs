//! Time and clock functions — one-shot timer model.
//!
//! Matches Fuchsia's timer architecture: a global timer queue protected
//! by a spinlock with interrupts disabled. Each `timer_set` adds a
//! callback and reprograms the local APIC/timer to fire at the earliest
//! pending deadline. The timer interrupt handler expires due timers and
//! reprograms to the next deadline.
//!
//! All timer queue access and hardware programming happen inside a
//! single critical section (interrupts off + lock held), preventing
//! races between task-context `timer_set` and interrupt-context
//! `timer_tick` on the same CPU. This matches Fuchsia's
//! `Guard<MonitoredSpinLock, IrqSave>` pattern.
//!
//! Timer callbacks (e.g., `signal_set`) acquire `KObjectBase::inner`
//! which is an InterruptSpinLock, so they are safe to call from IRQ
//! context. Other kernel object locks (KernelMutex) must NOT be
//! acquired from timer callbacks.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::time::Duration;

use lock::IrqLock;
use naive_timer::Timer;

/// Maximum interval between timer interrupts (backstop for scheduler
/// preemption). Even when no software timers are pending, we ensure
/// the hardware fires at least every 10ms so the executor can
/// re-evaluate task priorities.
pub(crate) const MAX_TIMER_INTERVAL: Duration = Duration::from_millis(10);

static NAIVE_TIMER: spin::Lazy<IrqLock<Timer>> = spin::Lazy::new(|| IrqLock::new(Timer::default()));

/// Deferred timer callbacks (#523/#829 fix).
///
/// `Timer::expire` runs callbacks INLINE while the `NAIVE_TIMER`
/// IrqLock is held with interrupts disabled. The Zircon timer object's
/// callback (`TimerSignal::touch`) fires a signal and wakes waiters —
/// kernel-object work that acquires `KernelMutex`es (ports, thread
/// state, signal handlers) — a genuine spinlock→KernelMutex nesting
/// violation that escalates to the mutex.rs nested-spin panic whenever
/// the wakeup contends with another CPU (constant during
/// process-crash teardown: every CPU's timer fires into the cascade).
///
/// Fix, matching Fuchsia's timer-DPC design: timer callbacks may only
/// do interrupt-safe, lock-free work — deferring the heavy part here.
/// The callback (running under the timer lock) enqueues an `Arc`'d
/// closure into this queue (a nested but briefly-held IrqLock, no
/// allocation); the queue is drained AFTER the timer lock is released,
/// where kernel-object locks may be taken and yielding is possible.
/// The type of deferred timer callbacks: heavy work moved out of the
/// timer interrupt context (see below).
pub type DeferredCallback = Arc<dyn Fn(Duration) + Send + Sync>;

/// Per-entry lifecycle state for the deferred-callback queue.
const ENTRY_PENDING: u8 = 0;
const ENTRY_RUNNING: u8 = 1;
const ENTRY_DONE: u8 = 2;

/// One deferred callback with its completion tracking (#967 fix).
///
/// Entries stay in the queue until their callback has actually run
/// (`ENTRY_DONE`); only then does the drain's compaction remove them.
/// A drain that is suspended mid-callback leaves its entry in
/// `ENTRY_RUNNING` — the next drain re-runs it once it goes stale (see
/// [`DRAIN_STALE_MS`]) rather than dropping the wake it was
/// delivering. The old drain swapped the whole batch out of the queue
/// and counted it as drained BEFORE running it, so a suspended (and
/// never resumed) drain silently destroyed every remaining callback in
/// its frame: the deferred wakes for the sleeping tasks were dropped
/// unfired while the enqueue/drain counters still agreed (forensically
/// confirmed on a wedged VM: the stranded tasks' WakerTarget refcount
/// was 1 — the callbacks' clones were gone).
struct DeferredEntry {
    /// Monotonic id: identifies the entry across compaction while a
    /// drain runs its callback outside the queue lock.
    id: u64,
    f: DeferredCallback,
    now: Duration,
    state: core::sync::atomic::AtomicU8,
    /// `timer_now` (ms) when this entry last entered RUNNING — the
    /// staleness clock for lost-drain recovery.
    started_ms: core::sync::atomic::AtomicU64,
}

static DEFERRED_CALLBACKS: IrqLock<VecDeque<DeferredEntry>> = IrqLock::new(VecDeque::new());

/// Monotonic entry id source.
static DEFERRED_NEXT_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// How long an ENTRY_RUNNING entry may sit before a later drain
/// re-queues it (#967 lost-drain recovery). A legitimate callback
/// finishes in microseconds-to-milliseconds; a drain that was
/// suspended mid-callback (its executor preempted and never resumed)
/// never does. Generous enough (25 timer ticks) that only a genuinely
/// lost drain triggers the retry, whose cost is one duplicate
/// delivery of an entry whose original run will never complete.
const DRAIN_STALE_MS: u64 = 250;

/// #967 diagnostics: entries re-queued from a lost drain's stalled
/// RUNNING state. Zero in healthy operation; nonzero proves the
/// recovery path fired (and names the would-be hang).
pub static DRAIN_RECOVERY_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Enqueue heavy work from a timer callback. Interrupt-safe,
/// allocation-free (amortized); must be called while `NAIVE_TIMER` is
/// held (or any interrupt context).
pub fn enqueue_deferred_timer_callback(f: Arc<dyn Fn(Duration) + Send + Sync>, now: Duration) {
    let id = DEFERRED_NEXT_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    DEFERRED_CALLBACKS.lock().push_back(DeferredEntry {
        id,
        f,
        now,
        state: core::sync::atomic::AtomicU8::new(ENTRY_PENDING),
        started_ms: core::sync::atomic::AtomicU64::new(0),
    });
}

/// Drain deferred timer callbacks. MUST run in task context: the
/// callbacks perform kernel-object work (signals, waiters) that may
/// contend KernelMutexes and yield. Returns the number of callbacks
/// executed (callers use it to choose between yield and sleep).
fn drain_deferred_callbacks() -> usize {
    use core::sync::atomic::Ordering;
    let now_ms = || super::arch::timer::timer_now().as_millis() as u64;
    let mut executed = 0usize;
    loop {
        // Pick the next runnable entry under the lock: recover stale
        // RUNNING entries (a lost drain's — the #967 mode-X
        // suspension), then claim a PENDING one by moving it to
        // RUNNING. The claim is atomic per entry, so concurrent
        // drains never run the same entry simultaneously (except a
        // stale recovery, by design).
        let picked = {
            let mut queue = DEFERRED_CALLBACKS.lock();
            let now = now_ms();
            // Pop the completed prefix first: during a sustained
            // callback burst (wakes arriving faster than they drain),
            // DONE entries would otherwise accumulate ahead of the
            // scan and make every later pick O(queue-len) — quadratic
            // over the burst. The head pop is O(1) per completed
            // entry and keeps the scan short.
            while queue
                .front()
                .is_some_and(|e| e.state.load(Ordering::Acquire) == ENTRY_DONE)
            {
                queue.pop_front();
            }
            for e in queue.iter() {
                if e.state.load(Ordering::Acquire) == ENTRY_RUNNING
                    && now.saturating_sub(e.started_ms.load(Ordering::Acquire)) > DRAIN_STALE_MS
                {
                    e.state.store(ENTRY_PENDING, Ordering::Release);
                    let n = DRAIN_RECOVERY_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                    // Rate-limited: the recovery is rare (a genuinely
                    // lost drain); only the first and every 10000th
                    // merits a line.
                    if n == 1 || n.is_multiple_of(10_000) {
                        warn!("[defer-drain] recovering a stalled callback #{}", n);
                    }
                }
            }
            // Claim the first PENDING entry whose CAS succeeds; a
            // racing drain that claimed it first makes us try the
            // next one.
            let mut picked = None;
            for e in queue.iter() {
                if e.state.load(Ordering::Acquire) != ENTRY_PENDING {
                    continue;
                }
                if e.state
                    .compare_exchange(
                        ENTRY_PENDING,
                        ENTRY_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    continue; // lost the race — try the next entry
                }
                e.started_ms.store(now, Ordering::Release);
                picked = Some((e.id, e.f.clone(), e.now));
                break;
            }
            if picked.is_none() {
                // Nothing runnable: drop the finished entries and
                // finish. Retain keeps the queue's capacity.
                queue.retain(|e| e.state.load(Ordering::Acquire) != ENTRY_DONE);
            }
            picked
        };
        let Some((entry_id, f, now)) = picked else {
            break;
        };
        // Run with no locks held (the callback may contend a
        // KernelMutex and yield — an IrqLock must never be held
        // across that). If this context is suspended here and lost,
        // the entry stays ENTRY_RUNNING until a later drain's
        // staleness recovery re-queues it.
        f(now);
        // Mark completed by id — the queue may have compacted while
        // the callback ran, so the id (not an index) identifies it.
        {
            let queue = DEFERRED_CALLBACKS.lock();
            if let Some(e) = queue.iter().find(|e| e.id == entry_id) {
                e.state.store(ENTRY_DONE, Ordering::Release);
            }
        }
        executed += 1;
    }
    executed
}

/// #862 diagnostics: timer activity counters.
static TICK_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static EXPIRE_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Program this CPU's hardware timer to the next pending deadline,
/// capped at `now + MAX_TIMER_INTERVAL`.
///
/// MUST be called with NAIVE_TIMER lock held and interrupts disabled.
/// This matches Fuchsia's `UpdatePlatformTimerLocked` which asserts
/// `arch_ints_disabled()` and runs under `timer_lock`.
#[allow(dead_code)]
fn update_platform_timer_locked(timer: &Timer) {
    let now = super::arch::timer::timer_now();
    let backstop = now + MAX_TIMER_INTERVAL;
    let next = timer.next().unwrap_or(backstop);
    let target = next.min(backstop);
    // #862 diagnostics: the deadline actually programmed into the
    // hardware (min of queue head and backstop), for gap reporting.
    LAST_ARMED_NANOS.store(
        target.as_nanos() as u64,
        core::sync::atomic::Ordering::Relaxed,
    );
    super::arch::timer::set_oneshot_timer(target);
}

/// #862 diagnostics: the last deadline programmed into the hardware.
static LAST_ARMED_NANOS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

hal_fn_impl! {
    impl mod crate::hal_fn::timer {
        fn timer_enable() {
            super::arch::timer_init();
        }

        fn timer_now() -> Duration {
            super::arch::timer::timer_now()
        }

        fn defer_timer_callback(f: DeferredCallback, now: Duration) {
            enqueue_deferred_timer_callback(f, now)
        }

        fn drain_deferred_timer_callbacks() -> usize {
            drain_deferred_callbacks()
        }

        fn timer_set(
            deadline: Duration,
            callback: Box<dyn FnOnce(Duration) + Send + Sync>,
        ) -> naive_timer::TimerHandle {
            debug!("Set timer at: {:?}", deadline);

            // Disable interrupts first, then acquire the lock.
            // This prevents the timer interrupt from firing while we
            // hold the lock (same-CPU deadlock) and ensures the APIC
            // programming is atomic w.r.t. interrupts (no immediate
            // re-entry). Matches Fuchsia's IrqSave guard pattern.
            let irq_was_on = crate::interrupt::intr_get();
            crate::interrupt::intr_off();
            let handle = {
                let mut timer = NAIVE_TIMER.lock();
                // #862 diagnostics: count executed callbacks.
                let handle = timer.add(deadline, move |now| {
                    EXPIRE_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    callback(now);
                });
                // Expire past-due timers while we hold the lock.
                let now = super::arch::timer::timer_now();
                if deadline <= now {
                    timer.expire(now);
                }
                // NOTE: no hardware arming here — the periodic tick
                // (see timer_tick) fires deadlines within one period;
                // cross-CPU one-shot arming was the frozen-idle bug.
                handle
            };
            if irq_was_on {
                crate::interrupt::intr_on();
            }
            handle
        }

        fn timer_cancel(handle: naive_timer::TimerHandle) {
            // Same lock discipline as timer_set: the timer IRQ takes
            // this lock, so interrupts go off first (same-CPU
            // deadlock prevention).
            let irq_was_on = crate::interrupt::intr_get();
            crate::interrupt::intr_off();
            {
                let mut timer = NAIVE_TIMER.lock();
                // #1048: eagerly remove the armed entry so it never
                // expires. A `false` return (already expired or
                // cancelled) is fine — idempotent by design.
                timer.cancel(handle);
            }
            if irq_was_on {
                crate::interrupt::intr_on();
            }
        }

        fn timer_tick() {
            // Called from the timer interrupt handler.
            // Interrupts are already disabled by the interrupt gate.
            let now = super::arch::timer::timer_now();
            {
                let mut timer = NAIVE_TIMER.lock();
                timer.expire(now);
                // #862/#523: PERIODIC re-arm of THIS CPU's timer only.
                // The queue is global but the hardware is per-CPU:
                // arming for the queue head from any CPU's handler
                // lets one CPU consume another's deadline (the shared
                // event expires under the first tick) leaving the
                // other's CVAL stale and its WFI asleep forever — the
                // frozen-idle hangs. With the periodic model each
                // CPU's handler re-arms only itself at a fixed
                // interval; timer_set never touches hardware;
                // deadlines fire with ≤10ms latency at the next tick
                // of whichever CPU ticks first. The interval matches
                // the scheduler's quantum design.
                super::arch::timer::set_oneshot_timer(now + MAX_TIMER_INTERVAL);
            }
            // NOTE: deferred callbacks are NOT drained here — running
            // kernel-object work from IRQ context re-introduces the
            // #862 hazard and nests IRQs (found the hard way: early
            // boot hung). A dedicated task-context drain task owns
            // them; see drain_deferred_timer_callbacks.
            // #862 diagnostics: report OUTSIDE the NAIVE_TIMER lock —
            // the logger allocates and may contend the heap lock, and
            // logging under the timer lock can deadlock against
            // timer_set on another CPU. Every 10k ticks: rates and the
            // gap between now and the deadline actually armed.
            use core::sync::atomic::Ordering;
            let n = TICK_COUNT.fetch_add(1, Ordering::Relaxed);
            // #943: executor-liveness watchdog, every 1000 ticks
            // (10s at 100Hz). Lock-free (IRQ context); reports CPUs
            // whose executor scan is frozen while tasks or weak
            // executors remain — the silent wedge's only surviving
            // diagnostic, since every scan-path diagnostic freezes
            // with the executor it instruments.
            if n > 0 && n.is_multiple_of(1_000) {
                executor::watchdog_tick();
            }
            if n > 0 && n.is_multiple_of(10_000) {
                let expired = EXPIRE_COUNT.load(Ordering::Relaxed);
                let armed = LAST_ARMED_NANOS.load(Ordering::Relaxed);
                let gap_us = armed.saturating_sub(now.as_nanos() as u64) / 1000;
                // IRQ context: never take the console lock here.
                crate::hal_fn::console::console_write_fmt_early(format_args!(
                    "[timer] ticks={} expired={} armed_gap={}us now={:?}\n",
                    n, expired, gap_us, now
                ));
            }
        }
    }
}

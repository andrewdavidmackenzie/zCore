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
const MAX_TIMER_INTERVAL: Duration = Duration::from_millis(10);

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

static DEFERRED_CALLBACKS: IrqLock<VecDeque<(DeferredCallback, Duration)>> =
    IrqLock::new(VecDeque::new());

/// The entry a drain is currently running (#967 mode-X fix).
///
/// The old drain swapped the whole batch out of the queue and counted
/// it as drained BEFORE running it — a drain suspended mid-callback
/// (an executor preempted at a contended waker lock and never
/// resumed) silently dropped every remaining callback in its frame:
/// the deferred wakes for the sleeping tasks were destroyed unfired
/// while the enqueue/drain counters still agreed. The tasks stayed
/// parked forever with valid waker slots that no wake would ever
/// touch (forensically confirmed: the stranded tasks' WakerTarget
/// refcount was 1 — the callbacks' clones were gone).
///
/// With the in-flight slot, a lost drain leaves its entry HERE: the
/// next drain (every CPU's idle path runs one per timer tick) re-runs
/// it before taking new work. Timer wakes are idempotent — a slot's
/// notified bit — so a retry costs at most a duplicate wake, never a
/// lost one.
static DRAIN_IN_FLIGHT: IrqLock<Option<(DeferredCallback, Duration)>> = IrqLock::new(None);

/// #967 diagnostics: entries recovered from a lost drain's in-flight
/// slot. Zero in healthy operation; nonzero proves the recovery path
/// fired (and names the would-be hang).
pub static DRAIN_RECOVERY_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Enqueue heavy work from a timer callback. Interrupt-safe,
/// allocation-free; must be called while `NAIVE_TIMER` is held (or any
/// interrupt context).
pub fn enqueue_deferred_timer_callback(f: Arc<dyn Fn(Duration) + Send + Sync>, now: Duration) {
    DEFERRED_CALLBACKS.lock().push_back((f, now));
}

/// Drain deferred timer callbacks. MUST run in task context: the
/// callbacks perform kernel-object work (signals, waiters) that may
/// contend KernelMutexes and yield. Returns the number of callbacks
/// executed (callers use it to choose between yield and sleep).
fn drain_deferred_callbacks() -> usize {
    let mut executed = 0usize;
    // First, recover an orphaned in-flight entry: a previous drain
    // may have been suspended mid-callback and never resumed. Its
    // entry is still here — re-run it (idempotent) rather than lose
    // the wake it was delivering.
    if let Some((f, now)) = DRAIN_IN_FLIGHT.lock().take() {
        let n = DRAIN_RECOVERY_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
        // Rate-limited: concurrent drains routinely find each other's
        // in-flight entries (every CPU's idle path drains each tick);
        // a takeover then costs one idempotent duplicate. Only the
        // rare first recovery and every 10000th after merits a line.
        if n == 1 || n.is_multiple_of(10_000) {
            warn!("[defer-drain] recovering an in-flight callback #{}", n);
        }
        f(now);
        executed += 1;
    }
    loop {
        // Take the head entry into the in-flight slot, then release
        // the queue lock before running it (callbacks may yield — an
        // IrqLock must never be held across that).
        let (f, now) = {
            let mut queue = DEFERRED_CALLBACKS.lock();
            let Some(entry) = queue.pop_front() else {
                break;
            };
            *DRAIN_IN_FLIGHT.lock() = Some(entry.clone());
            entry
        };
        // Run with no locks held. If this context is suspended here
        // and lost, the entry stays in DRAIN_IN_FLIGHT for the next
        // drain to retry.
        f(now);
        // Completed: clear the slot. A drain that also ran this entry
        // concurrently (duplicate wake) clearing it first is fine —
        // the entry already left the queue and both runs are
        // idempotent.
        *DRAIN_IN_FLIGHT.lock() = None;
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

        fn timer_set(deadline: Duration, callback: Box<dyn FnOnce(Duration) + Send + Sync>) {
            debug!("Set timer at: {:?}", deadline);

            // Disable interrupts first, then acquire the lock.
            // This prevents the timer interrupt from firing while we
            // hold the lock (same-CPU deadlock) and ensures the APIC
            // programming is atomic w.r.t. interrupts (no immediate
            // re-entry). Matches Fuchsia's IrqSave guard pattern.
            let irq_was_on = crate::interrupt::intr_get();
            crate::interrupt::intr_off();
            {
                let mut timer = NAIVE_TIMER.lock();
                // #862 diagnostics: count executed callbacks.
                timer.add(deadline, move |now| {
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
                warn!(
                    "[timer] ticks={} expired={} armed_gap={}us now={:?}",
                    n, expired, gap_us, now
                );
            }
        }
    }
}

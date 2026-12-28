// Timer::inner uses InterruptSpinLock (not KernelMutex) because
// Timer::touch() is called from timer interrupt callbacks via
// timer_tick() → expire() → callback → touch() → inner.lock().
use crate::kobject::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::time::Duration;
use lock::IrqLock;

/// An object that may be signaled at some point in the future
///
/// ## SYNOPSIS
///
/// A timer is used to wait until a specified point in time has occurred
/// or the timer has been canceled.
pub struct Timer {
    base: KObjectBase,
    _counter: CountHelper,
    #[allow(dead_code)]
    slack: Slack,
    inner: IrqLock<TimerInner>,
}

impl_kobject!(Timer);
define_count_helper!(Timer);

#[derive(Default)]
struct TimerInner {
    deadline: Option<Duration>,
    slack: Duration,
    /// #1048: the handle of the entry currently armed in the
    /// backend timer (NAIVE_TIMER on bare-metal, the scheduler
    /// queue in libos). `None` when nothing is armed. Cancelled in
    /// `set` (replacement) and `cancel` — previously the old entry
    /// stayed armed and fired as silent stale overhead (~190
    /// callbacks/s on a D3 boot).
    handle: Option<hal_impl::TimerHandle>,
}

/// Slack specifies how much a timer or event is allowed to deviate from its deadline.
///
/// **Not supported: Now slack has no effect on the timer.**
#[repr(u32)]
#[derive(Debug, Copy, Clone)]
pub enum Slack {
    /// slack is centered around deadline
    Center = 0,
    /// slack interval is (deadline - slack, deadline]
    Early = 1,
    /// slack interval is [deadline, deadline + slack)
    Late = 2,
}

impl Timer {
    /// Create a new `Timer`.
    pub fn new() -> Arc<Self> {
        Self::with_slack(Slack::Center)
    }

    /// Create a new `Timer` with slack.
    pub fn with_slack(slack: Slack) -> Arc<Self> {
        Arc::new(Timer {
            base: KObjectBase::default(),
            _counter: CountHelper::new(),
            slack,
            inner: IrqLock::default(),
        })
    }

    /// Create a one-shot timer.
    pub fn one_shot(deadline: Duration) -> Arc<Self> {
        let timer = Timer::new();
        timer.set(deadline, Duration::default());
        timer
    }

    /// Starts a one-shot timer that will fire when `deadline` passes.
    ///
    /// If a previous call to `set` was pending, the previous timer is canceled
    /// and `Signal::SIGNALED` is de-asserted as needed.
    ///
    /// If the deadline is already in the past (or zero), the timer fires
    /// immediately by asserting SIGNALED synchronously.
    pub fn set(self: &Arc<Self>, deadline: Duration, slack: Duration) {
        let (fire_now, stale_handle) = {
            let mut inner = self.inner.lock();
            inner.slack = slack;
            // #1048: the previous entry (if any) must be cancelled —
            // `timer_set` below arms a fresh one. Taking it out under
            // the lock keeps concurrent `set`/`cancel` callers from
            // double-cancelling; the backend cancel itself runs
            // outside `inner` (it takes the NAIVE_TIMER lock; see the
            // lock-ordering note in `cancel`).
            let stale_handle = inner.handle.take();
            let now = hal_impl::timer::timer_now();
            if deadline <= now {
                inner.deadline = None;
                (true, stale_handle)
            } else {
                inner.deadline = Some(deadline);
                (false, stale_handle)
            }
        };
        if let Some(h) = stale_handle {
            hal_impl::timer::timer_cancel(h);
        }
        // Signal operations are done outside the lock to avoid
        // potential deadlocks with signal handler callbacks.
        if fire_now {
            self.base.signal_set(Signal::SIGNALED);
        } else {
            self.base.signal_clear(Signal::SIGNALED);
            let weak = Arc::downgrade(self);
            // #523/#829: `Timer::expire` runs callbacks INLINE under the
            // NAIVE_TIMER IrqLock with interrupts disabled. `touch` fires
            // the signal and wakes waiters — KernelMutex work that cannot
            // yield there (the mutex.rs nested-spin panic during crash
            // teardowns). Defer it: the (allocation-free) enqueue runs
            // under the timer lock; the touch itself runs from
            // `drain_deferred_callbacks` after the lock is released.
            let deferred: Arc<dyn Fn(core::time::Duration) + Send + Sync> =
                Arc::new(move |now| weak.upgrade().map(|timer| timer.touch(now)).unwrap_or(()));
            let handle = hal_impl::timer::timer_set(
                deadline,
                Box::new(move |now| hal_impl::timer::defer_timer_callback(deferred, now)),
            );
            // Store the new handle so a later set/cancel can cancel
            // it. If a concurrent `set` already replaced it, the
            // inner.handle we take here is the NEWER one — the
            // cancel above ran under the same lock ordering, so the
            // loser's handle is simply stale-but-cancelled-later (the
            // backend cancel is idempotent).
            let stale = {
                let mut inner = self.inner.lock();
                inner.handle.replace(handle)
            };
            if let Some(h) = stale {
                hal_impl::timer::timer_cancel(h);
            }
        }
    }

    /// Cancel the pending timer started by `set`.
    ///
    /// Clears `Signal::SIGNALED` if it was asserted.
    pub fn cancel(&self) {
        let stale_handle = {
            let mut inner = self.inner.lock();
            inner.deadline = None;
            inner.handle.take()
        };
        // #1048: actually remove the armed backend entry. Runs
        // outside `inner` — `timer_cancel` takes the NAIVE_TIMER
        // lock, and `inner` (IrqLock) must never be held across it
        // (timer callbacks re-take `inner` from IRQ context).
        if let Some(h) = stale_handle {
            hal_impl::timer::timer_cancel(h);
        }
        self.base.signal_clear(Signal::SIGNALED);
    }

    /// Get timer info for `ZX_INFO_TIMER`.
    ///
    /// Returns `(options, deadline_nanos, slack_nanos)` where options
    /// encodes the slack mode (0=Center, 1=Early, 2=Late).
    pub fn get_info(&self) -> (u32, i64, i64) {
        let inner = self.inner.lock();
        let options = self.slack as u32;
        let deadline = inner
            .deadline
            .map_or(0i64, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        let slack = i64::try_from(inner.slack.as_nanos()).unwrap_or(i64::MAX);
        (options, deadline, slack)
    }

    /// Called by HAL timer.
    fn touch(&self, now: Duration) {
        let mut inner = self.inner.lock();
        if let Some(deadline) = inner.deadline {
            if now >= deadline {
                self.base.signal_set(Signal::SIGNALED);
                inner.deadline = None;
                // #1048: the entry has now expired in the backend —
                // drop the stale handle (a later cancel of it is a
                // harmless no-op, but don't leave it looking armed).
                inner.handle = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hal_impl::timer::timer_now;

    // Timer callback delivery depends on host OS threads getting CPU time
    // within a few ms (hal-impl's libos timer_set spawns a std::thread).
    // On resource-constrained CI runners (macOS: 3 cores) both the test
    // thread and the timer thread can be scheduled tens of ms late, so
    // these tests never assume a sleep took only as long as requested:
    // every timing assertion is gated on the *actual* elapsed time read
    // from the same monotonic clock the timer uses, and is skipped when
    // runner jitter makes it inconclusive.
    //
    // These tests are `#[serial_test::serial]` (exclusive lock on the
    // default key) while every other test in this crate is marked
    // `#[serial_test::parallel]` (shared lock on the same key). That
    // combination means: all other tests still run in parallel with each
    // other, but while a timer test runs, they are all blocked — the
    // timer thread only competes with the one test thread that spawned it.

    /// Wait for the timer to fire, allowing `grace` beyond `deadline` for
    /// timer-thread wake-up jitter. A timer that never fires fails the test.
    fn wait_signaled(timer: &Timer, deadline: Duration, grace: Duration) {
        loop {
            if timer.signal() == Signal::SIGNALED {
                return;
            }
            assert!(
                timer_now() < deadline + grace,
                "timer did not fire within {:?} after its deadline",
                grace
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn one_shot() {
        let deadline = timer_now() + Duration::from_millis(15);
        let timer = Timer::one_shot(deadline);
        // Sleep is a minimum: the thread may wake much later on a loaded
        // runner. Read the signal first, then the clock: if the clock
        // (read after the signal) is still before the deadline, the
        // signal snapshot is provably from before the deadline too.
        std::thread::sleep(Duration::from_millis(5));
        let signal = timer.signal();
        if timer_now() < deadline {
            assert_eq!(signal, Signal::empty());
        }
        wait_signaled(&timer, deadline, Duration::from_millis(500));
    }

    #[test]
    fn set() {
        let start = timer_now();
        let timer = Timer::new();
        timer.set(start + Duration::from_millis(10), Duration::default());
        let second_deadline = start + Duration::from_millis(20);
        timer.set(second_deadline, Duration::default());

        // The second set() must replace the first deadline: once past the
        // first (10ms) deadline but still before the second (20ms), the
        // timer must not have fired. Skip the check if jitter has already
        // carried us past the second deadline.
        while timer_now() < start + Duration::from_millis(12) {
            std::thread::sleep(Duration::from_millis(2));
        }
        let signal = timer.signal();
        if timer_now() < second_deadline {
            assert_eq!(signal, Signal::empty());
        }
        wait_signaled(&timer, second_deadline, Duration::from_millis(500));

        // Re-arming a fired timer clears the signal synchronously.
        timer.set(
            timer_now() + Duration::from_millis(100),
            Duration::default(),
        );
        assert_eq!(timer.signal(), Signal::empty());
    }

    #[test]
    fn cancel() {
        let deadline = timer_now() + Duration::from_millis(20);
        let timer = Timer::new();
        timer.set(deadline, Duration::default());
        // Leave the timer pending for a while, then cancel it.
        std::thread::sleep(Duration::from_millis(5));
        timer.cancel();
        // The cancellation only proves "never fires" if it completed
        // before the deadline; reading the clock after cancel() returns
        // proves the cancel itself happened before the deadline.
        if timer_now() < deadline {
            while timer_now() < deadline + Duration::from_millis(100) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(timer.signal(), Signal::empty());
        }
    }
}

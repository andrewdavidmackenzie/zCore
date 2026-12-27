//! Executor-level async primitives with zero hardware dependencies.
//!
//! These were in hal-impl's `common/future.rs` but have no HAL
//! dependencies — they are pure executor self-wake patterns. The
//! HW-coupled futures (SleepFuture arms hardware timers;
//! ConsoleReadFuture polls UART) stay in hal-impl where the
//! implementation lives.

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};

/// Yields execution back to the async runtime once.
#[must_use = "`yield_now()` does nothing unless polled/`await`-ed"]
#[derive(Default)]
pub struct YieldFuture {
    flag: bool,
}

impl Future for YieldFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        if self.flag {
            Poll::Ready(())
        } else {
            self.flag = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Yields to the async runtime, ensuring the current task goes to
/// the BACK of the scheduler queue, after any newly-notified tasks.
///
/// Unlike `yield_now()` (which self-wakes via the waker, potentially
/// getting re-polled immediately), this sets a flag that the executor
/// uses to defer re-queueing until after scanning for new
/// notifications. Used by the timer interrupt handler to give child
/// threads a fair chance to run.
///
/// #967: the self-wake below is the durable re-queue — the notified
/// bit is durable (it sits on the waker page until a scan takes it),
/// so the re-queue survives any preemption. The flag remains as the
/// fairness hint; a double re-queue is harmless.
#[must_use = "`preempt_yield()` does nothing unless polled/`await`-ed"]
#[derive(Default)]
pub struct PreemptYieldFuture {
    flag: bool,
}

impl Future for PreemptYieldFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        if self.flag {
            Poll::Ready(())
        } else {
            self.flag = true;
            #[cfg(not(feature = "libos"))]
            crate::set_yield_pending();
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Yields execution back to the async runtime.
pub async fn yield_now() {
    YieldFuture::default().await
}

/// Preemptive yield: yields execution and ensures the current task
/// goes to the BACK of the scheduler queue, after any newly-notified
/// tasks. Used by the timer interrupt handler to give child threads
/// a fair chance to run.
pub async fn preempt_yield() {
    PreemptYieldFuture::default().await
}

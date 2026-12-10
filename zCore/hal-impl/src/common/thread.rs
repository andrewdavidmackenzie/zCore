use core::time::Duration;

pub use super::future::SleepFuture;
use super::future::YieldFuture;

/// Sleeps until the specified of time.
pub async fn sleep_until(deadline: Duration) {
    SleepFuture::new(deadline).await
}

/// Yields execution back to the async runtime.
pub async fn yield_now() {
    YieldFuture::default().await
}

/// Preemptive yield: yields execution and ensures the current task
/// goes to the BACK of the scheduler queue, after any newly-notified
/// tasks. Used by the timer interrupt handler to give child threads
/// a fair chance to run.
///
/// Unlike `yield_now()` (which self-wakes via the waker, potentially
/// getting re-polled immediately), this sets a flag that the executor
/// uses to defer re-queueing until after scanning for new notifications.
pub async fn preempt_yield() {
    super::future::PreemptYieldFuture::default().await
}

/// Whether the trap handler for `reason` already yields the thread
/// before it returns to user mode.
///
/// Syscall and interrupt entries yield inside their handlers (the
/// syscall path in `run_syscall`, the interrupt path via
/// `preempt_yield`). Every other entry — page faults above all — must
/// check preemption when it returns: a thread demand-faulting a large
/// region takes tens of thousands of faults back to back, and without
/// a yield at each return it can own its CPU for 10+ seconds, starving
/// every other ready task on it.
pub fn trap_reason_self_yields(reason: &hal::TrapReason) -> bool {
    matches!(
        reason,
        hal::TrapReason::Syscall | hal::TrapReason::Interrupt(_)
    )
}

/// Check and clear the preemption-pending flag for the current CPU.
///
/// Returns `true` if the timer interrupt has fired since the last check,
/// indicating the current task's time quantum has expired and a
/// reschedule should be considered.
#[cfg(not(feature = "libos"))]
pub fn take_preempt_pending() -> bool {
    executor::take_preempt_pending()
}

/// In libos mode, always return false (host OS handles preemption).
#[cfg(feature = "libos")]
pub fn take_preempt_pending() -> bool {
    false
}

/// Perform an executor-level context switch for preemptive scheduling.
#[cfg(not(feature = "libos"))]
pub fn sched_yield() {
    executor::sched_yield();
}

#[cfg(feature = "libos")]
pub fn sched_yield() {
    // No-op for libos.
}

#[cfg(test)]
mod tests {
    use super::trap_reason_self_yields;
    use hal::TrapReason;

    /// Syscall and interrupt entries yield inside their own handlers,
    /// so the run loop must not yield a second time.
    #[test]
    fn syscall_and_interrupt_yield_inside_handler() {
        assert!(trap_reason_self_yields(&TrapReason::Syscall));
        assert!(trap_reason_self_yields(&TrapReason::Interrupt(240)));
    }

    /// Regression (#523 D2): a page-fault storm used to run for many
    /// seconds inside one executor poll because page-fault returns
    /// never yielded. Page-fault returns must check preemption.
    #[test]
    fn page_fault_returns_must_check_preemption() {
        assert!(!trap_reason_self_yields(&TrapReason::PageFault(
            0x1000,
            hal::MMUFlags::READ
        )));
    }

    /// Non-page-fault traps also return without yielding internally.
    #[test]
    fn other_faults_must_check_preemption() {
        assert!(!trap_reason_self_yields(&TrapReason::UndefinedInstruction));
        assert!(!trap_reason_self_yields(&TrapReason::GeneralFault(13)));
        assert!(!trap_reason_self_yields(&TrapReason::UnalignedAccess));
    }
}

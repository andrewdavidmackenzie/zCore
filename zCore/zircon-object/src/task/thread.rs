mod thread_state;

pub use self::thread_state::ThreadStateKind;

use alloc::{boxed::Box, sync::Arc};
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use core::{any::Any, future::Future, pin::Pin};

use bitflags::bitflags;
use cfg_if::cfg_if;
use futures::{channel::oneshot::*, future::FutureExt, pin_mut, select_biased};
use hal_impl::context::UserContext;
use lock::KernelMutex;

use self::thread_state::ContextAccessState;
use super::{exception::*, Process, Task};
use crate::object::{KObjectBase, KoID, Signal};
use crate::{define_count_helper, impl_kobject, ZxError, ZxResult};

/// Runnable / computation entity
///
/// ## SYNOPSIS
///
/// TODO
///
/// ## DESCRIPTION
///
/// The thread object is the construct that represents a time-shared CPU execution
/// context. Thread objects live associated to a particular
/// [Process Object](crate::task::Process) which provides the memory and the handles to other
/// objects necessary for I/O and computation.
///
/// ### Lifetime
/// Threads are created by calling [`Thread::create()`], but only start executing
/// when either [`Thread::start()`] or [`Process::start()`] are called. Both syscalls
/// take as an argument the entrypoint of the initial routine to execute.
///
/// The thread passed to [`Process::start()`] should be the first thread to start execution
/// on a process.
///
/// A thread terminates execution:
/// - by calling [`CurrentThread::exit()`]
/// - when the parent process terminates
/// - by calling [`Task::kill()`]
/// - after generating an exception for which there is no handler or the handler
///   decides to terminate the thread.
///
/// Returning from the entrypoint routine does not terminate execution. The last
/// action of the entrypoint should be to call [`CurrentThread::exit()`].
///
/// Closing the last handle to a thread does not terminate execution. In order to
/// forcefully kill a thread for which there is no available handle, use
/// `KernelObject::get_child()` to obtain a handle to the thread. This method is strongly
/// discouraged. Killing a thread that is executing might leave the process in a
/// corrupt state.
///
/// Fuchsia native threads are always *detached*. That is, there is no *join()* operation
/// needed to do a clean termination. However, some runtimes above the kernel, such as
/// C11 or POSIX might require threads to be joined.
///
/// ### Signals
/// Threads provide the following signals:
/// - [`THREAD_TERMINATED`]
/// - [`THREAD_SUSPENDED`]
/// - [`THREAD_RUNNING`]
///
/// When a thread is started [`THREAD_RUNNING`] is asserted. When it is suspended
/// [`THREAD_RUNNING`] is deasserted, and [`THREAD_SUSPENDED`] is asserted. When
/// the thread is resumed [`THREAD_SUSPENDED`] is deasserted and
/// [`THREAD_RUNNING`] is asserted. When a thread terminates both
/// [`THREAD_RUNNING`] and [`THREAD_SUSPENDED`] are deasserted and
/// [`THREAD_TERMINATED`] is asserted.
///
/// Note that signals are OR'd into the state maintained by the
/// `KernelObject::wait_signal()` family of functions thus
/// you may see any combination of requested signals when they return.
///
/// [`Thread::create()`]: Thread::create
/// [`CurrentThread::exit()`]: CurrentThread::exit
/// [`Process::exit()`]: crate::task::Process::exit
/// [`THREAD_TERMINATED`]: crate::object::Signal::THREAD_TERMINATED
/// [`THREAD_SUSPENDED`]: crate::object::Signal::THREAD_SUSPENDED
/// [`THREAD_RUNNING`]: crate::object::Signal::THREAD_RUNNING
pub struct Thread {
    base: KObjectBase,
    _counter: CountHelper,
    /// Strong reference to the owning process. Matches Fuchsia where
    /// ThreadDispatcher holds fbl::RefPtr<ProcessDispatcher>. The
    /// process stays alive as long as any thread exists. The reverse
    /// link (Process → Thread) is Weak to avoid a reference cycle.
    proc: Arc<Process>,
    ext: Box<dyn Any + Send + Sync>,
    pub(super) inner: KernelMutex<ThreadInner>,
    exceptionate: Arc<Exceptionate>,
}

impl_kobject!(Thread
    fn related_koid(&self) -> KoID {
        self.proc.id()
    }
);
define_count_helper!(Thread);

/// The kind of wait registered in `ThreadInner::suspend_interrupt`.
enum SuspendWait {
    /// A blocking syscall (channel read/write, port, object wait,
    /// futex, nanosleep). Suspension aborts it: the saved context's
    /// return register is set to ZX_ERR_INTERNAL_INTR_RETRY (-6) and
    /// the wait returns the same error, so userspace retries after
    /// resume (Fuchsia's interruptible-wait semantics).
    Syscall(Sender<()>),
    /// A pager/usercopy fault wait. Suspension aborts it (the fault
    /// re-executes after resume) but the saved context is NOT
    /// touched — its registers hold live user data.
    Pager(Sender<()>),
}

#[derive(Default)]
pub struct ThreadInner {
    /// aarch64: ESR_EL1/FAR_EL1 captured at the trap that is currently
    /// being handled.
    ///
    /// The per-CPU registers cannot be read when the exception report is
    /// built: handling a pager-backed fault awaits (the page request may
    /// fail long after), and any trap taken in between — by this thread or
    /// another task on this CPU — overwrites them. Reporting the stale
    /// syndrome made `PagerWriteback.FailDirtyRequests` see an SVC's ESR
    /// instead of the data abort's FAR.
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    trap_esr: u64,
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    trap_far: u64,

    /// aarch64: user-programmed hardware watchpoints (DBGWCR, DBGWVR).
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    debug_wps: [(u64, u64); 16],

    /// Thread context
    ///
    /// It will be taken away when running this thread.
    context: Option<Box<UserContext>>,

    /// Thread context before handling the signal,
    /// (trapframe, siginfo_address, user_signal_ctx_address)
    ///
    /// It only works when executing signal handlers
    context_before: Option<(UserContext, usize, usize)>,

    /// The number of existing `SuspendToken`.
    suspend_count: usize,
    /// True when the thread is in a non-suspendable blocking wait
    /// (e.g., kernel usercopy pager wait via blocking_run). When set,
    /// state() does NOT return Suspended even if suspend_count > 0,
    /// matching Fuchsia's behavior where kernel-mode pager waits are
    /// not interrupted by suspend.
    in_nonsuspendable_block: bool,
    /// The waker of task when suspending.
    waker: Option<Waker>,
    /// A token used to kill blocking thread
    killer: Option<Sender<()>>,
    /// A token used to interrupt suspendable blocking waits. When a
    /// thread is suspended during an escapable blocking_run, this
    /// channel fires to abort the wait so the run loop can process
    /// the suspend and go Pending in wait_for_run.
    ///
    /// The KIND decides the suspension policy — it is a property of
    /// the wait, not the thread state (both channel reads and
    /// channel_call waits are BlockedChannel, but only the former may
    /// be escaped). Waits that must SURVIVE suspension (exception
    /// handling, zx_channel_call's reply wait) register nothing: only
    /// kill() escapes those, via the killer channel.
    suspend_interrupt: Option<SuspendWait>,
    /// Thread state
    ///
    /// NOTE: This variable will never be `Suspended`. On suspended, the
    /// `suspend_count` is non-zero, and this represents the state before suspended.
    state: ThreadState,
    /// The currently processing exception
    exception: Option<Arc<Exception>>,
    /// Should The ProcessStarting exception generated at start of this thread
    first_thread: bool,
    /// Should The ThreadExiting exception do not block this thread
    killed: bool,
    /// The time this thread has run on cpu (nanoseconds).
    time: u128,
    /// Time spent in the ready queue waiting to be scheduled (nanoseconds).
    queue_time: u128,
    /// Timestamp (nanos) when the thread last entered userspace (0 if not in userspace).
    uspace_enter_time: u128,
    flags: ThreadFlag,
    /// Restartable sequence registration.
    rseq: Option<RseqRegistration>,
    /// VMO bound for restricted mode state (zx_restricted_state_t).
    /// Set by restricted_bind_state, cleared by restricted_unbind_state.
    restricted_state_vmo: Option<Arc<crate::vm::VmObject>>,
    /// Whether a kick is pending (forces exit from restricted mode).
    restricted_kick_pending: bool,
    /// Pending policy exception to deliver when returning to userspace.
    /// `Some((synth_code, synth_data))` when a policy exception has been
    /// signalled but not yet delivered, matching Fuchsia's
    /// `THREAD_SIGNAL_POLICY_EXCEPTION` deferred delivery model.
    pending_policy_exception: Option<(u32, u32)>,
    /// Set when a debugger modifies the return value register via
    /// write_state while the thread is suspended in a blocking syscall.
    /// The syscall return path checks this flag and uses the modified
    /// register value instead of the syscall's result.
    debugger_return_override: bool,
    /// Set by suspend() when the thread was in a blocking syscall
    /// (rax set to INTR_RETRY). Cleared by write_state after checking.
    /// Guards debugger_return_override against false positives when
    /// write_state is called on a suspended thread that was NOT in a
    /// blocking syscall (e.g., during thread start).
    suspended_from_blocked: bool,
    /// The user-space address of the futex this thread is currently
    /// blocked on, or 0 if not blocking on any futex. Matches Fuchsia's
    /// `blocking_futex_id_`. Set when entering `futex_wait`, cleared
    /// when the wait completes (woken, timed out, or cancelled).
    /// Used by `futex_requeue` to validate the proposed new owner
    /// without scanning the waiter queues.
    pub(crate) blocking_futex_addr: usize,
    /// Scheduling priority (0 = lowest, 31 = highest).
    /// Default is `ZIRCON_DEFAULT_PRIORITY` (16), matching Fuchsia.
    /// Set via `zx_object_set_profile()`.
    priority: usize,
    /// Per-thread time slice quantum (nanoseconds). When the thread
    /// accumulates this much CPU time since last preemption, it yields
    /// to other same-priority threads. For fair threads: derived from
    /// priority weight. For deadline threads: set to capacity.
    time_slice_ns: u64,
    /// CPU time accumulated since the last preemption yield (nanoseconds).
    /// Reset when the thread does a preempt_yield.
    time_slice_used_ns: u64,
    /// Syscall count since last preemption yield. Used to force
    /// preempt_yield after many fast syscalls (e.g., WaitForBlocked
    /// polling loops) to avoid starving newly-spawned threads.
    syscall_count_since_yield: u32,
    /// Deadline scheduling parameters, if this thread has a deadline
    /// profile applied. `None` for fair-scheduled threads.
    deadline_params: Option<super::profile::SchedDeadlineParams>,
    /// Highest priority inherited from threads waiting on futexes
    /// owned by this thread (priority inheritance). The effective
    /// scheduling priority is `max(priority, inherited_priority)`.
    inherited_priority: usize,
    /// CPU affinity mask. Bit N set means the thread may run on CPU N.
    /// Default: all online CPUs (bit 0 for single-CPU).
    /// Set via `zx_object_set_profile()` with CPU_MASK flag.
    cpu_affinity_mask: [u64; 8],
    /// Executor task identifiers `(task_key, cpu_id, task_id)`, set
    /// when the thread is started. `task_key`/`cpu_id` address the
    /// task for priority changes; `task_id` additionally makes the
    /// process-exit force-wake robust to work-stealing migration (a
    /// migrated task's saved slot goes stale, but its id still
    /// resolves it). `None` before `start()` or after `terminate()`.
    task_sched: Option<(usize, u8, usize)>,
}

impl ThreadInner {
    fn state(&self) -> ThreadState {
        // Dying > Exception > Suspend > Blocked
        // Non-suspendable blocking waits (kernel usercopy) suppress
        // Suspended state, matching Fuchsia's behavior.
        if self.suspend_count == 0
            || self.in_nonsuspendable_block
            || self.context.is_none()
            || self.state == ThreadState::BlockedException
            || self.state == ThreadState::Dying
            || self.state == ThreadState::Dead
        {
            self.state
        } else {
            ThreadState::Suspended
        }
    }

    /// Change state and update signal.
    fn change_state(&mut self, state: ThreadState, base: &KObjectBase) {
        let old = self.state;
        self.state = state;
        // Log thread lifecycle transitions to Dying/Dead for debugging
        // hangs where threads die unexpectedly.
        if matches!(state, ThreadState::Dying | ThreadState::Dead) {
            warn!("thread state: {} {:?} -> {:?}", base.id, old, state,);
        }
        // #862 diagnostics: a terminal state must never regress — any
        // transition away from Dying/Dead loses every downstream kill
        // check (blocking_run entry, run_user loop) and strands the
        // thread in a wait whose killer channel was already consumed.
        if matches!(old, ThreadState::Dying | ThreadState::Dead)
            && !matches!(state, ThreadState::Dying | ThreadState::Dead)
        {
            error!(
                "[state-regression] thread {} {:?} -> {:?}",
                base.id, old, state
            );
        }
        match self.state() {
            ThreadState::Dead => base.signal_change(
                Signal::THREAD_RUNNING | Signal::THREAD_SUSPENDED,
                Signal::THREAD_TERMINATED,
            ),
            ThreadState::New | ThreadState::Dying => base.signal_clear(
                Signal::THREAD_RUNNING | Signal::THREAD_SUSPENDED | Signal::THREAD_TERMINATED,
            ),
            // A held suspend token keeps ZX_THREAD_SUSPENDED asserted and
            // ZX_THREAD_RUNNING deasserted while the thread is actually
            // stopped in the kernel. This includes BlockedException: the
            // state accessor deliberately reports the raw state (so the
            // exception can be delivered while suspended — Fuchsia gives
            // exceptions priority over suspension for the *state*), but the
            // *signals* still reflect the suspension, like Fuchsia's
            // ThreadDispatcher::UpdateState.
            //
            // The signal must NOT be asserted before the suspension takes
            // effect: a thread that is still executing — running user code
            // with no saved context, or inside a nonsuspendable kernel
            // block — keeps ZX_THREAD_RUNNING until it next enters the
            // kernel and parks. This matches Fuchsia's asynchronous
            // suspension of running threads: observers that wait for
            // ZX_THREAD_SUSPENDED may assume the thread has actually
            // stopped (e.g. Threads.SuspendStopsThread relies on this).
            ThreadState::Suspended => base.signal_change(
                Signal::THREAD_RUNNING | Signal::THREAD_TERMINATED,
                Signal::THREAD_SUSPENDED,
            ),
            _ if self.suspend_count > 0
                && self.context.is_some()
                && !self.in_nonsuspendable_block =>
            {
                base.signal_change(
                    Signal::THREAD_RUNNING | Signal::THREAD_TERMINATED,
                    Signal::THREAD_SUSPENDED,
                )
            }
            _ => base.signal_change(
                Signal::THREAD_TERMINATED | Signal::THREAD_SUSPENDED,
                Signal::THREAD_RUNNING,
            ),
        }
    }

    /// Backup current context
    fn backup_context(&mut self, context: UserContext, siginfo: usize, uctx: usize) {
        self.context_before = Some((context, siginfo, uctx));
    }
}

/// Per-thread restartable sequence registration.
pub struct RseqRegistration {
    /// VMO containing the zx_rseq_t structure.
    pub vmo: Arc<crate::vm::VmObject>,
    /// Byte offset of zx_rseq_t within the VMO.
    pub offset: u64,
}

bitflags! {
    /// Thread flags.
    #[derive(Default)]
    pub struct ThreadFlag: usize {
        /// The thread currently has a VCPU.
        const VCPU = 1 << 3;
    }
}

type ThreadFuture = dyn Future<Output = ()> + Send;
type ThreadFuturePinned = Pin<Box<ThreadFuture>>;

/// Default scheduling priority for new threads, matching Fuchsia's
/// `DEFAULT_PRIORITY` (midpoint of 0-31 range).
pub const ZIRCON_DEFAULT_PRIORITY: usize = 16;

/// Base scheduling period (nanoseconds). Matches Fuchsia's
/// `kDefaultFairPeriod` (10ms).
pub const FAIR_PERIOD_NS: u64 = 10_000_000; // 10ms

/// Weight table: maps priority 0-31 to a fixed-point weight (10 fractional bits).
/// `weight = round(1024 * 1.1^(priority - 31))`
/// Priority 31 = 1024 (1.0), Priority 16 = 245 (~0.24), Priority 0 = 53 (~0.05)
const WEIGHT_TABLE: [u32; 32] = [
    53, 59, 65, 71, 78, 86, 95, 104, 114, 126, 138, 152, 167, 184, 203, 223, 245, 270, 297, 326,
    359, 395, 434, 478, 525, 578, 636, 699, 769, 846, 931, 1024,
];

/// Calculate the time slice quantum (nanoseconds) for a given priority.
/// Higher priority = larger weight = longer time slice within the
/// strict-priority scheduler. Note: this provides priority-dependent
/// quanta (how long a thread runs before yielding to same-priority
/// peers), NOT cross-priority proportional sharing. A higher-priority
/// thread always preempts a lower-priority one regardless of quanta.
pub fn priority_to_time_slice_ns(priority: usize) -> u64 {
    let p = priority.min(31);
    let weight = WEIGHT_TABLE[p] as u64;
    // time_slice = FAIR_PERIOD * (weight / 1024)
    // Minimum 0.5ms to prevent starvation
    (FAIR_PERIOD_NS * weight / 1024).max(500_000)
}

/// The type of a new thread function.
pub type ThreadFn = fn(thread: CurrentThread) -> ThreadFuturePinned;

impl Thread {
    /// Create a new thread.
    pub fn create(proc: &Arc<Process>, name: &str) -> ZxResult<Arc<Self>> {
        Self::create_with_ext(proc, name, ())
    }

    /// Create a new thread with extension info.
    ///
    /// # Example
    /// ```
    /// # use std::sync::Arc;
    /// # use zircon_object::task::*;
    /// # hal_impl::init();
    /// let job = Job::root();
    /// let proc = Process::create(&job, "proc").unwrap();
    /// // create a thread with extension info
    /// let thread = Thread::create_with_ext(&proc, "thread", job.clone()).unwrap();
    /// // get the extension info
    /// let ext = thread.ext().downcast_ref::<Arc<Job>>().unwrap();
    /// assert!(Arc::ptr_eq(ext, &job));
    /// ```
    pub fn create_with_ext(
        proc: &Arc<Process>,
        name: &str,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        let thread = Arc::new(Thread {
            base: KObjectBase::with_name(name),
            _counter: CountHelper::new(),
            proc: proc.clone(),
            ext: Box::new(ext),
            exceptionate: Exceptionate::new(ExceptionChannelType::Thread),
            inner: KernelMutex::new(ThreadInner {
                context: Some(Box::new(UserContext::new())),
                priority: ZIRCON_DEFAULT_PRIORITY,
                time_slice_ns: priority_to_time_slice_ns(ZIRCON_DEFAULT_PRIORITY),
                cpu_affinity_mask: {
                    let mut mask = [0u64; 8];
                    mask[0] = 1; // Default: CPU 0 available
                    mask
                },
                ..Default::default()
            }),
        });
        Process::add_thread(proc, thread.clone())?;
        Ok(thread)
    }

    /// Get the process.
    ///
    /// # Panics
    ///
    /// Panics if the owning process has already been dropped. This should
    /// never happen while the thread is alive, since `Process::inner.threads`
    /// holds a strong `Arc<Thread>` and the process only drops after all
    /// threads are removed.
    pub fn proc(&self) -> Arc<Process> {
        self.proc.clone()
    }

    /// Get the process, returning `None` if it has already been dropped.
    ///
    /// This is the non-panicking variant of [`proc()`](Self::proc).
    /// Returns the process reference. With the thread holding a strong
    /// `Arc<Process>`, the process is always alive while the thread exists.
    pub fn proc_try(&self) -> Option<Arc<Process>> {
        Some(self.proc.clone())
    }

    /// Get the extension info.
    pub fn ext(&self) -> &Box<dyn Any + Send + Sync> {
        &self.ext
    }

    /// Get the thread's scheduling priority (0-31).
    pub fn priority(&self) -> usize {
        self.inner.lock().priority
    }

    /// Set the thread's scheduling priority (0-31).
    ///
    /// Called when a profile is applied via `zx_object_set_profile()`.
    /// The priority is clamped to 0-31. If the thread has been started,
    /// the executor's scheduler is also updated so the priority change
    /// takes effect immediately.
    pub fn set_priority(&self, priority: usize) {
        let new_priority = priority.min(31);
        let (effective, task_sched) = {
            let mut inner = self.inner.lock();
            inner.priority = new_priority;
            // Effective priority accounts for PI boost.
            let effective = new_priority.max(inner.inherited_priority);
            inner.time_slice_ns = priority_to_time_slice_ns(effective);
            (effective, inner.task_sched)
        };
        if let Some((task_key, task_cpu, _)) = task_sched {
            hal_impl::thread::change_task_priority(task_cpu, task_key, effective);
        }
    }

    /// Set deadline scheduling parameters.
    ///
    /// The thread is scheduled at priority 31 (highest) with its
    /// time slice set to the deadline capacity. This ensures deadline
    /// threads preempt all fair threads and run for exactly their
    /// requested capacity per period.
    pub fn set_deadline(&self, params: super::profile::SchedDeadlineParams) {
        let task_sched = {
            let mut inner = self.inner.lock();
            inner.priority = 31; // Deadline threads run at highest priority
            inner.time_slice_ns = params.capacity.max(0) as u64;
            inner.deadline_params = Some(params);
            inner.task_sched
        };
        if let Some((task_key, task_cpu, _)) = task_sched {
            hal_impl::thread::change_task_priority(task_cpu, task_key, 31);
        }
    }

    /// Get the deadline parameters, if any.
    pub fn deadline_params(&self) -> Option<super::profile::SchedDeadlineParams> {
        self.inner.lock().deadline_params
    }

    /// Get the effective scheduling priority, accounting for priority
    /// inheritance. Returns `max(base_priority, inherited_priority)`.
    pub fn effective_priority(&self) -> usize {
        let inner = self.inner.lock();
        inner.priority.max(inner.inherited_priority)
    }

    /// Set the priority inheritance boost to `boost`. Unlike a
    /// monotonic raise, this can also lower the inherited priority
    /// (e.g., when the highest-priority waiter leaves). Updates the
    /// scheduler and time slice if the effective priority changes.
    pub fn boost_priority(&self, boost: usize) {
        let (new_effective, task_sched, blocking_addr) = {
            let mut inner = self.inner.lock();
            inner.inherited_priority = boost;
            let effective = inner.priority.max(inner.inherited_priority);
            inner.time_slice_ns = priority_to_time_slice_ns(effective);
            (effective, inner.task_sched, inner.blocking_futex_addr)
        };
        if let Some((task_key, task_cpu, _)) = task_sched {
            hal_impl::thread::change_task_priority(task_cpu, task_key, new_effective);
        }
        // Transitive priority inheritance: if this thread is blocked
        // on a futex, propagate the boost to that futex's owner.
        // Uses try_lock to avoid deadlock when the caller holds the
        // futex inner lock (common in the futex wait path).
        if blocking_addr != 0 && new_effective > 0 {
            Self::propagate_pi_chain(self, new_effective, 8);
        }
    }

    /// Propagate priority inheritance transitively through the futex
    /// ownership chain, up to `max_depth` levels.
    ///
    /// Uses `Futex::try_owner()` to avoid deadlock when the caller
    /// already holds a futex inner lock (which happens when
    /// `boost_priority` is called from within `futex.wait_with_owner`).
    fn propagate_pi_chain(start: &Self, priority: usize, max_depth: usize) {
        let mut current_addr = {
            let inner = start.inner.lock();
            inner.blocking_futex_addr
        };
        let proc = start.proc();
        for _ in 0..max_depth {
            if current_addr == 0 {
                break;
            }
            let futex = proc.get_futex(current_addr);
            // Use try_owner to avoid deadlock: if the futex lock is
            // already held (by our caller), skip this level.
            let owner = futex.try_owner();
            drop(futex);
            let owner = match owner {
                Some(o) if priority > o.effective_priority() => o,
                _ => break,
            };
            let (effective, task_sched, next_addr) = {
                let mut inner = owner.inner.lock();
                inner.inherited_priority = inner.inherited_priority.max(priority);
                let eff = inner.priority.max(inner.inherited_priority);
                inner.time_slice_ns = priority_to_time_slice_ns(eff);
                (eff, inner.task_sched, inner.blocking_futex_addr)
            };
            if let Some((task_key, task_cpu, _)) = task_sched {
                hal_impl::thread::change_task_priority(task_cpu, task_key, effective);
            }
            current_addr = next_addr;
        }
    }

    /// Clear the priority inheritance boost. Reverts the thread's
    /// scheduler priority to the base priority.
    pub fn clear_pi_boost(&self) {
        self.boost_priority(0);
    }

    /// Set the CPU affinity mask for this thread.
    ///
    /// Bit N set means the thread may run on CPU N.
    /// If the thread is currently running on a CPU not in the mask,
    /// `task_sched` is updated to report the target CPU via
    /// `ZX_INFO_THREAD_STATS.last_scheduled_cpu`.
    ///
    /// Full task migration (moving the executor task to the target
    /// CPU) is not performed because the waker page is bound to the
    /// spawn CPU (#680). The thread physically stays on its original
    /// CPU but reports the affinity CPU for `last_scheduled_cpu`.
    pub fn set_cpu_affinity_mask(&self, mask: [u64; 8]) {
        let mut inner = self.inner.lock();
        inner.cpu_affinity_mask = mask;
        // NOTE: `task_sched` deliberately keeps the executor task's
        // REAL owning CPU. It routes scheduler operations (priority
        // changes, the process-exit wake sweep) to the CPU whose
        // collection actually holds the task — the task is not
        // migrated on affinity changes (the waker page is bound to
        // the spawn CPU, #680). `last_cpu()` reports the
        // affinity-adjusted CPU instead.
    }

    /// Get the CPU affinity mask.
    pub fn cpu_affinity_mask(&self) -> [u64; 8] {
        self.inner.lock().cpu_affinity_mask
    }

    /// Signal a deferred policy exception, matching Fuchsia's
    /// `Thread::Current::SignalPolicyException`.
    ///
    /// The exception is stored and delivered later when
    /// [`CurrentThread::deliver_pending_policy_exception`] is called
    /// (typically by the syscall dispatch loop before returning to
    /// userspace).
    pub fn signal_policy_exception(&self, synth_code: u32, synth_data: u32) {
        self.inner.lock().pending_policy_exception = Some((synth_code, synth_data));
    }

    /// Take the pending policy exception, if any.
    ///
    /// Returns `Some((synth_code, synth_data))` and clears the pending
    /// state, or `None` if no exception is pending.
    pub fn take_pending_policy_exception(&self) -> Option<(u32, u32)> {
        self.inner.lock().pending_policy_exception.take()
    }

    /// Check and clear the debugger return override flag.
    /// Returns `true` if a debugger modified the return value register
    /// via write_state during a suspend, meaning the syscall should
    /// return the modified value instead of its own result.
    pub fn take_debugger_return_override(&self) -> bool {
        let mut inner = self.inner.lock();
        let flag = inner.debugger_return_override;
        inner.debugger_return_override = false;
        flag
    }

    /// Returns a copy of saved context of current thread, or `Err(ZxError::BAD_STATE)`
    /// if the thread is running.
    pub fn context_cloned(&self) -> ZxResult<UserContext> {
        self.with_context(|ctx| *ctx)
    }

    /// Access saved context of current thread, or `Err(ZxError::BAD_STATE)` if
    /// the thread is running.
    pub fn with_context<T, F>(&self, f: F) -> ZxResult<T>
    where
        F: FnOnce(&mut UserContext) -> T,
    {
        let mut inner = self.inner.lock();
        if let Some(ctx) = inner.context.as_mut() {
            Ok(f(ctx))
        } else {
            Err(ZxError::BAD_STATE)
        }
    }

    /// Backup current user context before calling signal handler
    pub fn backup_context(&self, context: UserContext, siginfo: usize, uctx: usize) {
        let mut inner = self.inner.lock();
        inner.backup_context(context, siginfo, uctx);
    }

    /// Fetch the context backup
    pub fn fetch_backup_context(&self) -> Option<(UserContext, usize, usize)> {
        let mut inner = self.inner.lock();
        inner.context_before.take()
    }

    /// Get this thread's executor task identifiers
    /// `(task_key, cpu_id, task_id)`, if it has been started. Used to
    /// re-fire wake-ups at process exit (the task id resolves the task
    /// even after a work-stealing migration).
    pub fn task_sched(&self) -> Option<(usize, u8, usize)> {
        self.inner.lock().task_sched
    }

    /// Whether this thread has (or is about to have) a live executor
    /// task: the state leaves `New` before `Thread::start` spawns the
    /// task, and `task_sched` is set once the spawn returns. Used by
    /// `Process::exit` to decide which threads can never call
    /// `remove_thread` themselves: a thread that is mid-`start` has a
    /// (runnable) task even though `task_sched` is not yet published,
    /// so it must stay registered for the kill (its task observes
    /// `Dying` when polled) rather than being retained away.
    pub fn has_live_task(&self) -> bool {
        let inner = self.inner.lock();
        inner.task_sched.is_some() || inner.state != ThreadState::New
    }

    /// #1032/#965: complete a STAGED (abandoned) thread death from
    /// outside — called by the kernel-trap reaper.
    ///
    /// The kernel-trap-fatal path stages a death (queue_reap) after
    /// `abandon_current_poll` orphans the faulted poll — the thread's
    /// executor task is gone, so NOTHING can run `CurrentThread::drop`
    /// → `terminate()` for it. `kill()` alone moves it to Dying and
    /// then waits for a wake that can never arrive: the thread parks
    /// in Dying forever, THREAD_TERMINATED never fires, and every
    /// waiter (including the #965 regression test) hangs.
    ///
    /// Only the reaper calls this, and every thread it reaps was
    /// abandoned by construction (queue_reap is reachable only
    /// through handle_kernel_trap_fatal after a successful
    /// abandon_current_poll), so no live task races this completion.
    /// Idempotent: a thread already Dead returns.
    ///
    /// NOTE: cannot use `task_sched.is_none()` as the liveness gate —
    /// abandonment does NOT clear task_sched (only terminate does),
    /// so the orphaned thread still reports a (stale) task.
    pub fn complete_staged_death(arc_self: &Arc<Self>) {
        {
            let inner = arc_self.inner.lock();
            if inner.state == ThreadState::Dead {
                return;
            }
        }
        Self::terminate(arc_self);
    }

    /// Start execution on the thread.
    pub fn start(self: &Arc<Self>, thread_fn: ThreadFn) -> ZxResult {
        let priority = {
            let mut inner = self.inner.lock();
            inner.change_state(ThreadState::Running, &self.base);
            inner.priority
        };

        let current = CurrentThread(self.clone(), false);
        let future = thread_fn(current);

        let (task_key, task_cpu, task_id) = hal_impl::thread::spawn_with_priority(
            ThreadSwitchFuture::new(self.clone(), future),
            priority,
        );
        // #862: label the executor task with this thread's KoID so a
        // [stuck] dump names which thread is stranded.
        hal_impl::thread::set_task_label(task_cpu, task_key, task_id, self.base.id as usize);
        // Store the executor task identifiers and reconcile priority.
        // If set_priority() or boost_priority() raced between reading
        // inner.priority above and this point, the scheduler has the
        // old priority. Re-apply the effective priority under the lock.
        {
            let mut inner = self.inner.lock();
            inner.task_sched = Some((task_key, task_cpu, task_id));
            let effective = inner.priority.max(inner.inherited_priority);
            if effective != priority {
                hal_impl::thread::change_task_priority(task_cpu, task_key, effective);
            }
        }
        Ok(())
    }

    /// Setup the instruction and stack pointer, then tart execution on the thread
    pub fn start_with_entry(
        self: &Arc<Self>,
        entry: usize,
        stack: usize,
        arg1: usize,
        arg2: usize,
        thread_fn: ThreadFn,
    ) -> ZxResult {
        self.with_context(|ctx| ctx.setup_uspace(entry, stack, &[arg1, arg2, 0]))?;
        self.start(thread_fn)
    }

    /// Stop the thread. Internal implementation of `exit` and `kill`.
    ///
    /// The thread do not terminate immediately when stopped. It is just made dying.
    /// It will terminate after some cleanups (when `terminate` are called **explicitly** by upper layer).
    fn stop(&self, killed: bool) {
        let mut inner = self.inner.lock();
        if inner.state == ThreadState::Dead {
            return;
        }
        if killed {
            inner.killed = true;
        }
        if inner.state == ThreadState::Dying {
            if killed {
                if let Some(killer) = inner.killer.take() {
                    // A send failure here means the receiver was
                    // dropped — the thread left its blocking_run
                    // before this kill arrived. That is the benign
                    // completion race (the thread is already
                    // proceeding and will observe Dying at its next
                    // state check), not a lost kill.
                    if killer.send(()).is_err() {
                        debug!(
                            "[kill-race] thread {} (Dying re-kill): receiver gone — thread already left blocking_run",
                            self.base.id
                        );
                    }
                }
            }
            return;
        }
        inner.change_state(ThreadState::Dying, &self.base);
        if let Some(waker) = inner.waker.take() {
            crate::wake_diag::log_wake_fire();
            waker.wake_by_ref();
        }
        // For blocking thread, use the killer
        if let Some(killer) = inner.killer.take() {
            // See the Dying branch above: a send failure is the benign
            // completion race, not a lost kill.
            if killer.send(()).is_err() {
                debug!(
                    "[kill-race] thread {} (first kill): receiver gone — thread already left blocking_run",
                    self.base.id
                );
            }
        }
    }

    /// Read one aspect of thread state.
    pub fn read_state(&self, kind: ThreadStateKind, buf: &mut [u8]) -> ZxResult<usize> {
        let inner = self.inner.lock();
        let state = inner.state();
        if state != ThreadState::BlockedException && state != ThreadState::Suspended {
            if inner.exception.is_some() {
                return Err(ZxError::NOT_SUPPORTED);
            }
            return Err(ZxError::BAD_STATE);
        }
        // aarch64 debug state: expose the ESR/FAR of the current
        // exception (far/esr/counts). The struct is Fuchsia's
        // zx_arm64_thread_state_debug_regs_t (528 bytes).
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        if matches!(kind, ThreadStateKind::Debug) {
            const DEBUG_SIZE: usize = 528;
            if buf.len() < DEBUG_SIZE {
                return Err(ZxError::BUFFER_TOO_SMALL);
            }
            let mut out = [0u8; DEBUG_SIZE];
            for (i, (wcr, wvr)) in inner.debug_wps.iter().enumerate() {
                let base = 256 + i * 16;
                out[base..base + 4].copy_from_slice(&(*wcr as u32).to_ne_bytes());
                out[base + 8..base + 16].copy_from_slice(&wvr.to_ne_bytes());
            }
            if let Some(exception) = inner.exception.as_ref() {
                let report = exception.report();
                out[512..520].copy_from_slice(&report.arch_far().to_ne_bytes()); // far
                out[520..524].copy_from_slice(&report.arch_esr().to_ne_bytes());
                // esr
            }
            // hw_bps_count / hw_wps_count: 0 (none exposed by this port).
            buf[..DEBUG_SIZE].copy_from_slice(&out);
            return Ok(DEBUG_SIZE);
        }
        let context = inner.context.as_ref().ok_or(ZxError::BAD_STATE)?;
        context.read_state(kind, buf)
    }

    /// Write one aspect of thread state.
    pub fn write_state(&self, kind: ThreadStateKind, buf: &[u8]) -> ZxResult {
        let mut inner = self.inner.lock();
        let state = inner.state();
        if state != ThreadState::BlockedException && state != ThreadState::Suspended {
            if inner.exception.is_some() {
                return Err(ZxError::NOT_SUPPORTED);
            }
            return Err(ZxError::BAD_STATE);
        }
        // aarch64 debug state: store the watchpoint registers, which are
        // programmed into DBGWCR/DBGWVR around user-mode execution. The
        // fault FAR/ESR are read-only.
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        if matches!(kind, ThreadStateKind::Debug) {
            const DEBUG_SIZE: usize = 528;
            if buf.len() < DEBUG_SIZE {
                return Err(ZxError::BUFFER_TOO_SMALL);
            }
            for (i, slot) in inner.debug_wps.iter_mut().enumerate() {
                let base = 256 + i * 16;
                let wcr = u32::from_ne_bytes(buf[base..base + 4].try_into().unwrap());
                let wvr = u64::from_ne_bytes(buf[base + 8..base + 16].try_into().unwrap());
                *slot = (wcr as u64, wvr);
            }
            return Ok(());
        }
        let context = inner.context.as_mut().ok_or(ZxError::BAD_STATE)?;
        let result = context.write_state(kind, buf);
        // If the register state was modified (especially RIP), interrupt
        // any blocking wait so the thread re-enters user mode with the
        // new state on resume. Without this, a modified RIP has no effect
        // until the current syscall naturally completes.
        if result.is_ok()
            && state == ThreadState::Suspended
            && matches!(kind, ThreadStateKind::General)
        {
            // Check if the debugger modified the return value register
            // from INTR_RETRY to a different value. Only relevant when
            // the thread was suspended from a blocking syscall (which
            // set rax to INTR_RETRY). Without this guard, write_state
            // during thread start (rax=0, not -6) would incorrectly
            // set the override.
            if inner.suspended_from_blocked {
                if let Some(ctx) = inner.context.as_mut() {
                    use hal_impl::context::UserContextField;
                    let rax = ctx.get_field(UserContextField::ReturnValue);
                    if rax != (-6i64 as usize) {
                        inner.debugger_return_override = true;
                    }
                }
            }
            if let Some(killer) = inner.killer.take() {
                let _ = killer.send(());
            }
        }
        result
    }

    /// Record the syndrome/fault address of the trap being handled.
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    pub fn record_trap_arch(&self, esr: u64, far: u64) {
        let mut inner = self.inner.lock();
        inner.trap_esr = esr;
        inner.trap_far = far;
    }

    /// The syndrome/fault address of the trap being handled.
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    pub fn trap_arch(&self) -> (u64, u64) {
        let inner = self.inner.lock();
        (inner.trap_esr, inner.trap_far)
    }

    /// Get the thread's information.
    /// aarch64: the user-programmed hardware watchpoints (DBGWCR, DBGWVR).
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    pub fn debug_watchpoints(&self) -> [(u64, u64); 16] {
        self.inner.lock().debug_wps
    }

    pub fn get_thread_info(&self) -> ThreadInfo {
        let inner = self.inner.lock();
        ThreadInfo {
            state: inner.state() as u32,
            wait_exception_channel_type: inner
                .exception
                .as_ref()
                .map_or(0, |exception| exception.current_channel_type() as u32),
            cpu_affinity_mask: inner.cpu_affinity_mask,
        }
    }

    /// Get the thread's exception report.
    pub fn get_thread_exception_info(&self) -> ZxResult<ExceptionReport> {
        let inner = self.inner.lock();
        if inner.state() != ThreadState::BlockedException {
            return Err(ZxError::BAD_STATE);
        }
        let report = inner.exception.as_ref().ok_or(ZxError::BAD_STATE)?.report();
        Ok(report)
    }

    /// Set the current exception on this thread (for user-raised exceptions).
    pub fn set_exception(&self, exception: Arc<Exception>) {
        self.inner.lock().exception = Some(exception);
    }

    /// Clear the current exception.
    pub fn clear_exception(&self) {
        self.inner.lock().exception = None;
    }

    /// Get the thread state.
    pub fn state(&self) -> ThreadState {
        self.inner.lock().state()
    }

    /// Set the futex address this thread is blocking on.
    /// Called when entering `futex_wait`. Cleared (set to 0) on exit.
    pub fn set_blocking_futex(&self, addr: usize) {
        self.inner.lock().blocking_futex_addr = addr;
    }

    /// Get the futex address this thread is blocking on (0 = none).
    pub fn blocking_futex_addr(&self) -> usize {
        self.inner.lock().blocking_futex_addr
    }

    /// Check if the thread has a pending suspend (suspend_count > 0).
    pub fn is_suspended(&self) -> bool {
        self.inner.lock().suspend_count > 0
    }

    /// Mark the thread as in a non-suspendable blocking wait.
    /// While set, `state()` does NOT return `Suspended` even if
    /// `suspend_count > 0`, matching Fuchsia's kernel-mode pager
    /// wait behavior.
    pub fn set_nonsuspendable_block(&self, active: bool) {
        let mut inner = self.inner.lock();
        inner.in_nonsuspendable_block = active;
        // Recompute signals — state() result may have changed
        // (Suspended ↔ BlockedPager transition).
        let state = inner.state;
        inner.change_state(state, &self.base);
    }

    /// Set the thread state (e.g., to BlockedPager during pager waits).
    pub fn set_state(&self, state: ThreadState) {
        self.inner.lock().change_state(state, &self.base);
    }

    /// Add the parameter to the time this thread has run on cpu.
    /// Also accumulates time toward the per-thread time slice.
    pub fn time_add(&self, time: u128) {
        let mut inner = self.inner.lock();
        inner.time += time;
        inner.time_slice_used_ns = inner.time_slice_used_ns.saturating_add(time as u64);
        inner.uspace_enter_time = 0;
    }

    /// Check if this thread has exhausted its time slice quantum.
    /// Returns true if the accumulated CPU time since last preemption
    /// exceeds the quantum. The caller should use `preempt_yield`
    /// instead of `yield_now` to give other same-priority threads
    /// a chance to run.
    pub fn quantum_exhausted(&self) -> bool {
        let inner = self.inner.lock();
        inner.time_slice_used_ns >= inner.time_slice_ns
    }

    /// Reset the time slice counter. Called after a preemption yield
    /// so the thread gets a fresh quantum on its next scheduling.
    pub fn reset_quantum(&self) {
        let mut inner = self.inner.lock();
        inner.time_slice_used_ns = 0;
        inner.syscall_count_since_yield = 0;
    }

    /// Increment the syscall counter and return true if a preempt
    /// yield should be forced. This prevents tight polling loops
    /// (e.g., WaitForBlocked calling get_info repeatedly) from
    /// starving newly-spawned threads that haven't reached their
    /// first yield point yet.
    pub fn should_force_preempt_yield(&self) -> bool {
        let mut inner = self.inner.lock();
        inner.syscall_count_since_yield += 1;
        // Force yield every 8 fast syscalls. Aggressive threshold
        // needed because WaitForBlocked polling (get_info in a loop)
        // must yield quickly enough for newly-spawned threads to
        // reach their pager wait point.
        inner.syscall_count_since_yield >= 8
    }

    /// Add time spent in the ready queue (waiting to be scheduled).
    pub fn queue_time_add(&self, time: u128) {
        self.inner.lock().queue_time += time;
    }

    /// Get the accumulated queue time (nanoseconds).
    pub fn queue_time(&self) -> u128 {
        self.inner.lock().queue_time
    }

    /// Record that the thread is entering userspace now.
    pub fn mark_uspace_enter(&self, now_nanos: u128) {
        self.inner.lock().uspace_enter_time = now_nanos;
    }

    /// Get the time this thread has run on cpu, including the current
    /// userspace session if the thread is currently in userspace.
    /// Get the CPU ID this thread was last scheduled on.
    /// Returns 0xFFFFFFFF if the thread hasn't been started yet.
    pub fn last_cpu(&self) -> u32 {
        let inner = self.inner.lock();
        let Some((_, cpu, _)) = inner.task_sched else {
            return 0xFFFF_FFFFu32;
        };
        // Report the affinity-adjusted CPU: the executor task is not
        // migrated on affinity changes, so if its owning CPU is no
        // longer in the mask, report the first CPU in the mask (where
        // the thread is scheduled to run next).
        let mask = inner.cpu_affinity_mask;
        let owner_in_mask = mask
            .get(cpu as usize / 64)
            .is_some_and(|w| w & (1u64 << (cpu as usize % 64)) != 0);
        if owner_in_mask {
            return cpu as u32;
        }
        for (word_idx, &word) in mask.iter().enumerate() {
            if word != 0 {
                return (word_idx as u32) * 64 + word.trailing_zeros();
            }
        }
        cpu as u32
    }

    pub fn get_time(&self) -> u64 {
        let inner = self.inner.lock();
        let mut total = inner.time;
        if inner.uspace_enter_time > 0 {
            // Thread is currently in userspace — add the in-progress time.
            let now = hal_impl::timer::timer_now().as_nanos();
            total += now.saturating_sub(inner.uspace_enter_time);
        }
        // For threads that have been started (Running/Blocked/Dying), ensure
        // at least 1ns is reported.
        if total == 0 && inner.state() != ThreadState::New && inner.state() != ThreadState::Dead {
            total = 1;
        }
        total as u64
    }

    /// Set this thread as the first thread of a process.
    pub(super) fn set_first_thread(&self) {
        self.inner.lock().first_thread = true;
    }

    /// Whether this thread is the first thread of a process.
    pub fn is_first_thread(&self) -> bool {
        self.inner.lock().first_thread
    }

    /// Get the thread's flags.
    pub fn flags(&self) -> ThreadFlag {
        self.inner.lock().flags
    }

    /// Apply `f` to the thread's flags.
    pub fn update_flags(&self, f: impl FnOnce(&mut ThreadFlag)) {
        f(&mut self.inner.lock().flags)
    }

    /// Register a restartable sequence for this thread.
    ///
    /// Only one rseq can be registered at a time; returns
    /// ALREADY_EXISTS if one is already set.
    pub fn set_rseq(&self, vmo: Arc<crate::vm::VmObject>, offset: u64) -> ZxResult {
        let mut inner = self.inner.lock();
        if inner.rseq.is_some() {
            return Err(ZxError::ALREADY_EXISTS);
        }
        inner.rseq = Some(RseqRegistration { vmo, offset });
        Ok(())
    }

    /// Unregister the restartable sequence for this thread.
    pub fn clear_rseq(&self) {
        self.inner.lock().rseq = None;
    }

    /// Get the rseq registration, if any.
    pub fn rseq_registration(&self) -> Option<(Arc<crate::vm::VmObject>, u64)> {
        let inner = self.inner.lock();
        inner.rseq.as_ref().map(|r| (r.vmo.clone(), r.offset))
    }

    /// Bind a restricted mode state VMO to this thread.
    ///
    /// Creates a new VMO to hold `zx_restricted_state_t` and binds it
    /// to the calling thread. Only one VMO can be bound at a time;
    /// calling again replaces the previous binding.
    pub fn restricted_bind_state(&self, vmo: Arc<crate::vm::VmObject>) -> ZxResult {
        let mut inner = self.inner.lock();
        inner.restricted_state_vmo = Some(vmo);
        inner.restricted_kick_pending = false;
        Ok(())
    }

    /// Unbind any restricted mode state VMO from this thread.
    pub fn restricted_unbind_state(&self) {
        let mut inner = self.inner.lock();
        inner.restricted_state_vmo = None;
        inner.restricted_kick_pending = false;
    }

    /// Check whether a restricted mode state VMO is bound.
    pub fn has_restricted_state(&self) -> bool {
        self.inner.lock().restricted_state_vmo.is_some()
    }

    /// Get the restricted mode state VMO, if bound.
    pub fn restricted_state_vmo(&self) -> Option<Arc<crate::vm::VmObject>> {
        self.inner.lock().restricted_state_vmo.clone()
    }

    /// Set the kick-pending flag. When the thread next enters (or is
    /// currently in) restricted mode, it will exit with
    /// `ZX_RESTRICTED_REASON_KICK`.
    pub fn restricted_kick(&self) -> ZxResult {
        let mut inner = self.inner.lock();
        if inner.state == ThreadState::Dead || inner.state == ThreadState::Dying {
            return Err(ZxError::BAD_STATE);
        }
        inner.restricted_kick_pending = true;
        // TODO: if the thread is currently in restricted mode, force
        // an exit by sending an IPI or setting a pending interrupt.
        Ok(())
    }

    /// Check and clear the kick-pending flag.
    pub fn check_restricted_kick(&self) -> bool {
        let mut inner = self.inner.lock();
        let pending = inner.restricted_kick_pending;
        if pending {
            inner.restricted_kick_pending = false;
        }
        pending
    }

    /// Terminate the current running thread.
    ///
    /// Takes the thread's `Arc` so the lockgraph context (`TaskCtx`)
    /// can be constructed — the Arc provides the upward chain
    /// (process, job) without unsafe code.
    ///
    /// The thread lock acquisition goes through the lockgraph,
    /// enforcing the declared lock order at compile time for the
    /// acquisitions that go through contexts. NOTE: the process lock
    /// taken inside `remove_thread` below is still a raw acquisition
    /// (an escape hatch until 5D-5 converts it), so the guard's
    /// lifetime — not the graph — is what prevents the #838 ABBA
    /// here. The guard is dropped before `remove_thread` by the
    /// scoped block.
    fn terminate(arc_self: &Arc<Self>) {
        let this = arc_self.as_ref();
        {
            let ctx = super::task_ctx::TaskCtx::from_thread(arc_self.clone());
            let mut locked = ctx.locked();
            let (mut inner, _thread_ctx) = locked.lock_and::<super::lock_order::ThreadInnerLock>();
            this.exceptionate.shutdown();
            // Clear task identifiers so a stale set_priority() cannot
            // address a reused executor slab slot.
            inner.task_sched = None;
            inner.change_state(ThreadState::Dead, &this.base);
            // Wake the wait_for_run waker so the run_user future can
            // observe the Dead state and exit. Without this, threads
            // killed while suspended (e.g., unhandled exceptions) leak
            // their executor task — the run_user future stays Pending
            // forever, accumulating over time and slowing down the
            // executor's scan_notifications.
            if let Some(waker) = inner.waker.take() {
                crate::wake_diag::log_wake_fire();
                waker.wake();
            }
            // Also fire the suspend interrupt and killer to unblock any
            // blocking_run_suspendable or blocking_run that may be
            // holding the run_user future. Kill escapes EVERY wait
            // kind (including ones suspension cannot touch).
            if let Some(wait) = inner.suspend_interrupt.take() {
                let sender = match wait {
                    SuspendWait::Syscall(s) | SuspendWait::Pager(s) => s,
                };
                let _ = sender.send(());
            }
            if let Some(killer) = inner.killer.take() {
                let _ = killer.send(());
            }
        }
        // The thread lock guard is RELEASED (end of the scoped block
        // above) BEFORE remove_thread. This is load-bearing and the
        // compiler cannot catch a regression here:
        //
        // - remove_thread acquires ProcessInnerLock through a NEW
        //   lockgraph context (Job → Process chaining); it starts
        //   from Unlocked, so a thread guard still held by the CALLER
        //   is invisible to the graph — the context proves nothing
        //   about the caller's already-held guards.
        // - Process::exit and suspend_checked snapshot the thread
        //   list under the process lock and release it before calling
        //   into threads (collect-then-act), so no path holds the
        //   process lock while taking a thread lock — the #838 ABBA
        //   exists only if THIS guard leaks across the call.
        //
        // It hung PThreadBarrierTest when the guard drop was lost in
        // a clippy fix. Do not remove the scoped block.
        Process::remove_thread(&this.proc, this.base.id);
    }
}

impl Task for Thread {
    fn kill(self: &Arc<Self>) {
        self.stop(true)
    }

    fn suspend(self: &Arc<Self>) {
        let mut inner = self.inner.lock();
        inner.suspend_count += 1;
        let state = inner.state;
        // Abort escapable waits. The registered wait KIND decides the
        // context policy (see SuspendWait):
        // - Syscall waits: set the return register to
        //   ZX_ERR_INTERNAL_INTR_RETRY (-6) — it tells the debugger
        //   "the syscall was interrupted; if you resume without
        //   modifying rax, the kernel will retry it" — and abort the
        //   wait with the same error.
        // - Pager waits: abort only. The thread is in a page fault
        //   handler, not a syscall; the return register holds live
        //   user data, and overwriting it with -6 corrupts user
        //   state, crashing the re-executed faulting instruction.
        // - Waits that must survive suspension register nothing:
        //   Fuchsia suspensions do not escape exception handling
        //   (Threads.SuspendMultiple: "suspends don't escape out of
        //   exception handling, unlike blocking syscalls where
        //   suspend will escape out of them"), and a suspended
        //   zx_channel_call stays pending and completes after resume
        //   (ChannelTest.CallSuspendedThreadResumesAndSucceeds). Only
        //   kill() escapes those, via the killer channel.
        match inner.suspend_interrupt.take() {
            Some(SuspendWait::Syscall(sender)) => {
                if inner.context.is_some() {
                    if let Some(ref mut ctx) = inner.context {
                        use hal_impl::context::UserContextField;
                        ctx.set_field(UserContextField::ReturnValue, (-6i64) as usize);
                    }
                    inner.suspended_from_blocked = true;
                }
                let _ = sender.send(());
            }
            Some(SuspendWait::Pager(sender)) => {
                let _ = sender.send(());
            }
            None => {}
        }
        inner.change_state(state, &self.base);
    }

    fn resume(self: &Arc<Self>) {
        let mut inner = self.inner.lock();
        assert_ne!(inner.suspend_count, 0);
        inner.suspend_count -= 1;
        if inner.suspend_count == 0 {
            // #920: do NOT clear suspended_from_blocked here either —
            // the resume can race ahead of the suspended thread's own
            // syscall-exit continuation (observed: state=Running with
            // the debugger's rax already staged, before run_syscall's
            // tail ran). The flag lives until put_context replaces
            // the frame it describes.
            let state = inner.state;
            inner.change_state(state, &self.base);
            if let Some(waker) = inner.waker.take() {
                crate::wake_diag::log_wake_fire();
                waker.wake_by_ref();
            }
        }
    }

    fn exceptionate(&self) -> Arc<Exceptionate> {
        self.exceptionate.clone()
    }

    fn debug_exceptionate(&self) -> Arc<Exceptionate> {
        // #538: threads have no debug exceptionate of their own;
        // thread-level debug exceptions route to the process's
        // debugger (the same routing exception.rs uses). No current
        // caller dispatches here, but if one ever does, delegating
        // matches the semantics instead of crashing.
        self.proc().debug_exceptionate()
    }
}

/// A handle to current thread.
///
/// This is a wrapper of [`Thread`] that provides additional methods for the thread runner.
/// It can only be obtained from the argument of `thread_fn` in a new thread started by [`Thread::start`].
///
/// It will terminate current thread on drop.
///
/// [`Thread`]: crate::task::Thread
/// [`Thread::start`]: crate::task::Thread::start
pub struct CurrentThread(Arc<Thread>, bool);

impl CurrentThread {
    /// Create a `CurrentThread` wrapper for testing.
    ///
    /// This bypasses the normal `Thread::start()` flow and allows
    /// constructing a `Syscall` struct directly for syscall-level
    /// tests in libos mode.
    #[cfg(any(test, feature = "testing"))]
    pub fn new_for_test(thread: Arc<Thread>) -> Self {
        CurrentThread(thread, true)
    }

    /// Whether this wrapper was built by the kernel-mode test harness.
    ///
    /// Such a thread is never actually scheduled and no user address
    /// space is active, so buffers passed to the syscall dispatcher are
    /// kernel memory. The dispatcher skips the VMAR user-buffer check
    /// for these calls — the guarded copy still rejects bad pointers.
    pub fn is_kernel_test(&self) -> bool {
        self.1
    }

    /// Returns the inner structure `Arc<Thread>`.
    pub fn inner(&self) -> Arc<Thread> {
        self.0.clone()
    }

    /// Exit the current thread.
    ///
    /// The thread do not terminate immediately when exited. It is just made dying.
    /// It will terminate after some cleanups on this struct drop.
    pub fn exit(&self) {
        self.stop(false);
    }

    /// Wait until the thread is ready to run (not suspended),
    /// and then take away its context to run the thread.
    pub fn wait_for_run(&self) -> impl Future<Output = Box<UserContext>> {
        #[must_use = "wait_for_run does nothing unless polled/`await`-ed"]
        struct RunnableChecker {
            thread: Arc<Thread>,
        }
        impl Future for RunnableChecker {
            type Output = Box<UserContext>;

            fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
                let mut inner = self.thread.inner.lock();
                if inner.state() != ThreadState::Suspended {
                    // resume:  return the context token from thread object
                    // For Dying/Dead threads, the context may have
                    // already been consumed. Return a dummy context so
                    // the run_user loop can observe the terminal state
                    // and exit, freeing the executor task.
                    let ctx = inner
                        .context
                        .take()
                        .unwrap_or_else(|| Box::new(UserContext::default()));
                    Poll::Ready(ctx)
                } else {
                    // suspend: put waker into the thread object
                    inner.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
        RunnableChecker {
            thread: self.0.clone(),
        }
    }

    /// The thread ends running and takes back the context.
    pub fn put_context(&self, context: Box<UserContext>) {
        let mut inner = self.inner.lock();
        // #920: a new trap frame replaces the old one — the
        // "INTR_RETRY staged in this frame" fact no longer holds.
        // This is the ONLY place suspended_from_blocked clears (the
        // suspend→write_state→tail window spans blocking_run's exit
        // and resume(), so neither may clear it).
        inner.suspended_from_blocked = false;
        inner.context = Some(context);
        let state = inner.state;
        inner.change_state(state, &self.base);
    }

    /// Set the thread's blocking state synchronously.
    ///
    /// Call this BEFORE `blocking_run().await` so that other threads
    /// observing this thread's state (via `zx_object_get_info`) can
    /// see the blocked state immediately, without waiting for the
    /// async executor to poll the future.
    ///
    /// Does nothing if the thread is already `Dying` or `Dead` — those
    /// are terminal states that must not be overwritten.  The subsequent
    /// `blocking_run` will observe `Dying` and return `ZxError::STOP`.
    pub fn set_blocking_state(&self, state: ThreadState) {
        let mut inner = self.inner.lock();
        if inner.state == ThreadState::Dying || inner.state == ThreadState::Dead {
            return;
        }
        inner.change_state(state, &self.base);
    }

    /// Wait until the thread is no longer suspended, or return immediately
    /// if the thread is dying/dead. Used by syscall handlers to pause
    /// execution during a suspend and resume transparently.
    ///
    /// The caller should fire `THREAD_SUSPENDED` signal before calling
    /// this by setting the thread state. The `change_state` call in
    /// `suspend()` already handles signal changes.
    pub async fn wait_for_resume(&self) {
        #[must_use = "wait_for_resume does nothing unless polled"]
        struct ResumeChecker {
            thread: Arc<Thread>,
        }
        impl Future for ResumeChecker {
            type Output = ();
            fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<()> {
                let mut inner = self.thread.inner.lock();
                if inner.suspend_count == 0
                    || inner.state == ThreadState::Dying
                    || inner.state == ThreadState::Dead
                {
                    Poll::Ready(())
                } else {
                    inner.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
        ResumeChecker {
            thread: self.0.clone(),
        }
        .await;
    }

    /// Run async future and change state while blocking.
    pub async fn blocking_run<F, T, FT>(
        &self,
        future: F,
        state: ThreadState,
        deadline: Duration,
        cancel_token: Option<Receiver<()>>,
    ) -> ZxResult<T>
    where
        F: Future<Output = FT> + Unpin,
        FT: IntoResult<T>,
    {
        let (old_state, killed, suspended, sched) = {
            let mut inner = self.inner.lock();
            if inner.state() == ThreadState::Dying {
                return Err(ZxError::STOP);
            }
            // #903: if the thread is ALREADY suspended (suspend()
            // fired before this wait registered), don't park —
            // return immediately so the run loop observes the
            // suspension and the syscall retries on resume
            // (Fuchsia's interruptible-wait semantics). Waits that
            // must survive suspension use blocking_run_uninterruptible.
            if inner.suspend_count > 0 && inner.context.is_some() {
                return Err(ZxError::INTERNAL_INTR_RETRY);
            }
            let (sender, receiver) = channel();
            inner.killer = Some(sender);
            // #903: register the suspend interrupt so suspend()
            // aborts this wait. Without it, a thread suspended
            // mid-syscall stays parked inside the select below until
            // the wait completes naturally — the handshake stall
            // behind DebugRegistersWatchpointSyscallPanicRepro (both
            // test threads parked, no state transitions). Fuchsia
            // aborts interruptible waits on suspension and returns
            // ZX_ERR_INTERNAL_INTR_RETRY to userspace.
            let (suspend_tx, suspend_rx) = channel();
            inner.suspend_interrupt = Some(SuspendWait::Syscall(suspend_tx));
            // State may already be set by set_blocking_state().
            // Record old state for restoration on completion.
            let old_state = if inner.state == state {
                ThreadState::Running
            } else {
                let old = inner.state;
                inner.change_state(state, &self.base);
                old
            };
            let sched = inner.task_sched;
            (old_state, receiver, suspend_rx, sched)
        };
        if let Some((k, c, id)) = sched {
            hal_impl::thread::set_task_wait(c, k, id, state as u16);
        }
        let ret = if let Some(cancel_token) = cancel_token {
            select_biased! {
                ret = future.fuse() => ret.into_result(),
                _ = killed.fuse() => Err(ZxError::STOP),
                _ = cancel_token.fuse() => Err(ZxError::CANCELED),
                _ = suspended.fuse() => Err(ZxError::INTERNAL_INTR_RETRY),
                _ = hal_impl::thread::sleep_until(deadline).fuse() => Err(ZxError::TIMED_OUT),
            }
        } else {
            select_biased! {
                ret = future.fuse() => ret.into_result(),
                _ = killed.fuse() => Err(ZxError::STOP),
                _ = suspended.fuse() => Err(ZxError::INTERNAL_INTR_RETRY),
                _ = hal_impl::thread::sleep_until(deadline).fuse() => Err(ZxError::TIMED_OUT),
            }
        };
        if matches!(ret, Err(ZxError::INTERNAL_INTR_RETRY)) {
            if let Some((k, c, id)) = sched {
                hal_impl::thread::note_task_retry(c, k, id);
            }
        }
        if let Some((k, c, id)) = sched {
            hal_impl::thread::set_task_wait(c, k, id, 0);
        }
        let mut inner = self.inner.lock();
        inner.killer = None;
        inner.suspend_interrupt = None;
        // #920: do NOT clear `suspended_from_blocked` here. The flag
        // says "the -6 INTR_RETRY marker is staged in the CURRENT
        // trap frame" — write_state (the debugger) may modify the
        // frame at ANY point while the thread is suspended, including
        // AFTER this exit runs but BEFORE run_syscall's tail consumes
        // the flag. Clearing here re-opens that window: the override
        // is never set and the tail's return-value staging clobbers
        // the debugger's value (Threads.SyscallDebuggerModifyResult,
        // ~20% flake). The flag is cleared where the frame it
        // describes is replaced: put_context() (the next trap).
        if inner.state() == ThreadState::Dying {
            return ret;
        }
        assert_eq!(inner.state, state);
        inner.change_state(old_state, &self.base);
        ret
    }

    /// #1062 diag: record the object this thread's blocking wait is
    /// on, for the stranded-task dump.
    pub fn set_wait_object(&self, koid: u64) {
        let sched = self.inner.lock().task_sched;
        if let Some((k, c, id)) = sched {
            hal_impl::thread::set_task_wait_obj(c, k, id, koid);
        }
    }

    /// #1062 diag: stamp a syscall completion on this thread's
    /// executor task (for the stranded-task dump). Called from the
    /// loader after each syscall body returns.
    pub fn touch_task_progress(&self, syscall_num: usize) {
        let sched = self.inner.lock().task_sched;
        if let Some((k, c, id)) = sched {
            hal_impl::thread::touch_task_progress(c, k, id, syscall_num);
        }
    }

    /// Run a future while blocking — interruptible by kill, deadline
    /// and cancel, but NOT by suspension.
    ///
    /// For waits that must survive a suspend (Fuchsia semantics):
    ///
    /// - Exception handling: "suspends don't escape out of exception
    ///   handling, unlike blocking syscalls where suspend will escape
    ///   out of them" (Threads.SuspendMultiple). The wait runs to
    ///   resolution; the suspension takes effect when the run loop
    ///   parks afterward. The saved context is restored verbatim on
    ///   exception resume, so no return-register marking either.
    /// - `zx_channel_call`'s reply wait: the call transaction stays
    ///   pending and the call completes after resume
    ///   (ChannelTest.CallSuspendedThreadResumesAndSucceeds).
    /// - `zx_interrupt_wait`: the wait stays armed across suspend and
    ///   resume — the thread reports SUSPENDED while parked, then
    ///   BLOCKED_INTERRUPT after resume, and only the interrupt
    ///   trigger resolves the wait
    ///   (InterruptTest.WaitThreadFunctionsAfterSuspendResume).
    ///
    /// No `suspend_interrupt` is registered — `suspend()` cannot
    /// abort this wait. `kill()` still escapes it via the killer
    /// channel, and the deadline/cancel paths behave as in
    /// [`blocking_run`].
    pub async fn blocking_run_uninterruptible<F, T, FT>(
        &self,
        future: F,
        state: ThreadState,
        deadline: Duration,
        cancel_token: Option<Receiver<()>>,
    ) -> ZxResult<T>
    where
        F: Future<Output = FT> + Unpin,
        FT: IntoResult<T>,
    {
        let (old_state, killed, sched) = {
            let mut inner = self.inner.lock();
            if inner.state() == ThreadState::Dying {
                return Err(ZxError::STOP);
            }
            let (sender, receiver) = channel();
            inner.killer = Some(sender);
            let old_state = if inner.state == state {
                ThreadState::Running
            } else {
                let old = inner.state;
                inner.change_state(state, &self.base);
                old
            };
            let sched = inner.task_sched;
            (old_state, receiver, sched)
        };
        if let Some((k, c, id)) = sched {
            hal_impl::thread::set_task_wait(c, k, id, state as u16);
        }
        let ret = if let Some(cancel_token) = cancel_token {
            select_biased! {
                ret = future.fuse() => ret.into_result(),
                _ = killed.fuse() => Err(ZxError::STOP),
                _ = cancel_token.fuse() => Err(ZxError::CANCELED),
                _ = hal_impl::thread::sleep_until(deadline).fuse() => Err(ZxError::TIMED_OUT),
            }
        } else {
            select_biased! {
                ret = future.fuse() => ret.into_result(),
                _ = killed.fuse() => Err(ZxError::STOP),
                _ = hal_impl::thread::sleep_until(deadline).fuse() => Err(ZxError::TIMED_OUT),
            }
        };
        if let Some((k, c, id)) = sched {
            hal_impl::thread::set_task_wait(c, k, id, 0);
        }
        let mut inner = self.inner.lock();
        inner.killer = None;
        if inner.state() == ThreadState::Dying {
            return ret;
        }
        assert_eq!(inner.state, state);
        inner.change_state(old_state, &self.base);
        ret
    }

    /// Run async future while blocking, interruptible by both kill AND suspend.
    ///
    /// Like `blocking_run`, but also listens for suspend notifications.
    /// When a suspend is requested during this wait, returns
    /// `Err(ZxError::CANCELED)` so the caller can allow the run loop
    /// to process the suspend and re-fault on resume. This matches
    /// Fuchsia's `Interruptible::Yes` + `suspendable=true` semantics in
    /// `PagerProxy::WaitOnEvent`.
    pub async fn blocking_run_suspendable<F, T, FT>(
        &self,
        future: F,
        state: ThreadState,
        deadline: Duration,
    ) -> ZxResult<T>
    where
        F: Future<Output = FT> + Unpin,
        FT: IntoResult<T>,
    {
        let (old_state, killed, suspended, sched) = {
            let mut inner = self.inner.lock();
            if inner.state() == ThreadState::Dying {
                return Err(ZxError::STOP);
            }
            // If already suspended, restore state and return immediately
            // so the run loop handles the pending suspend.
            if inner.suspend_count > 0 {
                // Restore to Running if we were set to BlockedPager
                // by set_blocking_state before this call.
                if inner.state == state {
                    inner.change_state(ThreadState::Running, &self.base);
                }
                return Err(ZxError::CANCELED);
            }
            let (kill_tx, kill_rx) = channel();
            inner.killer = Some(kill_tx);
            let (suspend_tx, suspend_rx) = channel();
            inner.suspend_interrupt = Some(SuspendWait::Pager(suspend_tx));
            let old_state = if inner.state == state {
                ThreadState::Running
            } else {
                let old = inner.state;
                inner.change_state(state, &self.base);
                old
            };
            let sched = inner.task_sched;
            (old_state, kill_rx, suspend_rx, sched)
        };
        if let Some((k, c, id)) = sched {
            hal_impl::thread::set_task_wait(c, k, id, state as u16);
        }
        let ret = select_biased! {
            ret = future.fuse() => ret.into_result(),
            _ = killed.fuse() => Err(ZxError::STOP),
            _ = suspended.fuse() => Err(ZxError::CANCELED),
            _ = hal_impl::thread::sleep_until(deadline).fuse() => Err(ZxError::TIMED_OUT),
        };
        if let Some((k, c, id)) = sched {
            hal_impl::thread::set_task_wait(c, k, id, 0);
        }
        let mut inner = self.inner.lock();
        inner.killer = None;
        inner.suspend_interrupt = None;
        // Clear any stale debugger return override set during this
        // non-syscall wait (e.g., pager fault). Without this, the
        // flag would persist and be consumed by the next syscall.
        inner.debugger_return_override = false;
        if inner.state() == ThreadState::Dying {
            return ret;
        }
        // If we were interrupted by suspend, the state might transition
        // to Suspended (via state() checking suspend_count). Don't assert
        // the exact state — just restore if we're still in the blocked state.
        if inner.state == state {
            inner.change_state(old_state, &self.base);
        }
        ret
    }

    /// Create an exception on this thread and wait for the handling.
    pub async fn handle_exception(&self, type_: ExceptionType) {
        let exception = {
            let mut inner = self.inner.lock();
            let cx = if !type_.is_synth() {
                inner.context.as_ref().map(|cx| cx.as_ref())
            } else {
                None
            };
            if !type_.is_synth() {
                error!(
                    "User mode exception: {:?} {:#x?}",
                    type_,
                    cx.expect("Architectural exception should has context")
                );
            }
            let exception = Exception::new(&self.0, type_, cx);
            inner.exception = Some(exception.clone());
            exception
        };
        self.handle_exception_dispatch(type_, exception).await;
    }

    /// Raise an architectural exception carrying explicit aarch64
    /// ESR/FAR data for `ZX_INFO_THREAD_EXCEPTION_REPORT`.
    #[allow(unused_variables)]
    pub async fn handle_exception_with_arch(
        &self,
        type_: ExceptionType,
        synth_code: u32,
        esr: u64,
        far: u64,
    ) {
        let exception = {
            let mut inner = self.inner.lock();
            let cx = inner.context.as_ref().map(|cx| cx.as_ref());
            let exception = Exception::new_with_arch(&self.0, type_, cx, synth_code, esr, far);
            inner.exception = Some(exception.clone());
            exception
        };
        self.handle_exception_dispatch(type_, exception).await;
    }

    /// Raise an architectural exception with a synthetic code.
    /// Used for page faults where the VMM error code should be
    /// reported in the exception report's synth_code field.
    pub async fn handle_exception_with_synth(&self, type_: ExceptionType, synth_code: u32) {
        let exception = {
            let mut inner = self.inner.lock();
            let cx = inner.context.as_ref().map(|cx| cx.as_ref());
            if !type_.is_synth() {
                error!(
                    "User mode exception with synth_code: {:?} code={} {:#x?}",
                    type_,
                    synth_code,
                    cx.expect("Architectural exception should have context")
                );
            }
            let exception = Exception::new_with_synth(&self.0, type_, cx, synth_code);
            inner.exception = Some(exception.clone());
            exception
        };
        self.handle_exception_dispatch(type_, exception).await;
    }

    /// Raise a user exception with synthetic code and data fields.
    pub async fn handle_exception_user(&self, synth_code: u32, synth_data: u32) {
        let exception = {
            let mut inner = self.inner.lock();
            let exception = Exception::new_user(&self.0, synth_code, synth_data);
            inner.exception = Some(exception.clone());
            exception
        };
        self.handle_exception_dispatch(ExceptionType::User, exception)
            .await;
    }

    /// Deliver any pending deferred policy exception.
    ///
    /// This should be called by the syscall dispatch loop after a sync
    /// syscall returns, before the result is delivered to userspace.
    /// Mirrors Fuchsia's `ProcessPendingSignals` which checks
    /// `THREAD_SIGNAL_POLICY_EXCEPTION`.
    pub async fn deliver_pending_policy_exception(&self) {
        if let Some((code, data)) = self.0.take_pending_policy_exception() {
            self.handle_exception_policy(code, data).await;
        }
    }

    /// Raise a policy error exception (e.g. handle leak).
    pub async fn handle_exception_policy(&self, synth_code: u32, synth_data: u32) {
        let exception = {
            let mut inner = self.inner.lock();
            let exception = Exception::new_policy(&self.0, synth_code, synth_data);
            inner.exception = Some(exception.clone());
            exception
        };
        self.handle_exception_dispatch(ExceptionType::PolicyError, exception)
            .await;
    }

    async fn handle_exception_dispatch(&self, type_: ExceptionType, exception: Arc<Exception>) {
        if type_ == ExceptionType::ThreadExiting {
            {
                let proc = &self.0.proc;
                let handled = proc.debug_exceptionate().send_exception(&exception);
                if let Ok(future) = handled {
                    self.dying_run(future).await.ok();
                }
            }
        } else {
            let future = exception.handle();
            pin_mut!(future);
            // Uninterruptible by suspension: Fuchsia suspends do not
            // escape exception handling — the wait runs to resolution
            // and the suspension applies when the run loop parks
            // afterward (Threads.SuspendMultiple).
            self.blocking_run_uninterruptible(
                future,
                ThreadState::BlockedException,
                Duration::from_nanos(u64::MAX),
                None,
            )
            .await
            .ok();
        }
        self.inner.lock().exception = None;
    }

    /// Run a blocking task when the thread is exited itself and dying.
    ///
    /// The task will stop running if and once the thread is killed.
    async fn dying_run<F, T, FT>(&self, future: F) -> ZxResult<T>
    where
        F: Future<Output = FT> + Unpin,
        FT: IntoResult<T>,
    {
        let killed = {
            let mut inner = self.inner.lock();
            if inner.killed {
                return Err(ZxError::STOP);
            }
            let (sender, receiver) = channel::<()>();
            inner.killer = Some(sender);
            receiver
        };
        select_biased! {
            ret = future.fuse() => ret.into_result(),
            _ = killed.fuse() => Err(ZxError::STOP),
        }
    }
}

impl core::ops::Deref for CurrentThread {
    type Target = Arc<Thread>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for CurrentThread {
    fn drop(&mut self) {
        Thread::terminate(&self.0);
    }
}

/// `into_result` returns `Self` if the type parameter is already a `ZxResult`,
/// otherwise wraps the value in an `Ok`.
///
/// Used to implement `Thread::blocking_run`, which takes a future whose `Output` may
/// or may not be a `ZxResult`.
pub trait IntoResult<T> {
    /// Performs the conversion.
    fn into_result(self) -> ZxResult<T>;
}

impl<T> IntoResult<T> for T {
    fn into_result(self) -> ZxResult<T> {
        Ok(self)
    }
}

impl<T> IntoResult<T> for ZxResult<T> {
    fn into_result(self) -> ZxResult<T> {
        self
    }
}

/// The thread state.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub enum ThreadState {
    /// The thread has been created but it has not started running yet.
    #[default]
    New = 0,
    /// The thread is running user code normally.
    Running = 1,
    /// Stopped due to `zx_task_suspend()`.
    Suspended = 2,
    /// In a syscall or handling an exception.
    Blocked = 3,
    /// The thread is in the process of being terminated, but it has not been stopped yet.
    Dying = 4,
    /// The thread has stopped running.
    Dead = 5,
    /// The thread is stopped in an exception.
    BlockedException = 0x103,
    /// The thread is stopped in `zx_nanosleep()`.
    BlockedSleeping = 0x203,
    /// The thread is stopped in `zx_futex_wait()`.
    BlockedFutex = 0x303,
    /// The thread is stopped in `zx_port_wait()`.
    BlockedPort = 0x403,
    /// The thread is stopped in `zx_channel_call()`.
    BlockedChannel = 0x503,
    /// The thread is stopped in `zx_object_wait_one()`.
    BlockedWaitOne = 0x603,
    /// The thread is stopped in `zx_object_wait_many()`.
    BlockedWaitMany = 0x703,
    /// The thread is stopped in `zx_interrupt_wait()`.
    BlockedInterrupt = 0x803,
    /// Pager.
    BlockedPager = 0x903,
}

impl ThreadState {
    /// Returns true if the thread is in any blocked syscall state.
    pub fn is_blocked(self) -> bool {
        matches!(
            self,
            ThreadState::Blocked
                | ThreadState::BlockedException
                | ThreadState::BlockedSleeping
                | ThreadState::BlockedFutex
                | ThreadState::BlockedPort
                | ThreadState::BlockedChannel
                | ThreadState::BlockedWaitOne
                | ThreadState::BlockedWaitMany
                | ThreadState::BlockedInterrupt
                | ThreadState::BlockedPager
        )
    }
}

/// The thread information.
#[repr(C)]
pub struct ThreadInfo {
    state: u32,
    wait_exception_channel_type: u32,
    cpu_affinity_mask: [u64; 8],
}

struct ThreadSwitchFuture {
    thread: Arc<Thread>,
    // #523/#829: this was an `IrqLock` (on all arches), whose guard
    // `poll` held across the ENTIRE poll — every syscall, page fault,
    // exception dispatch and teardown executed inside an
    // interrupt-disabling critical section (per-CPU IrqLock depth +1
    // for the whole thread execution). Any KernelMutex contended in
    // that state escalated to the mutex.rs nested-spin panic — the
    // fuchsia crash-teardown cascade, root-caused live via the
    // lock_anomaly_detected breakpoint (push site thread.rs:1732 on
    // every anomalous CPU). The lock had exactly one accessor (this
    // poll), so it provided no mutual exclusion at all — only IF=0.
    //
    // Removed on x86_64: the coroutine switch now saves/restores
    // rflags, so a task resumed from a park runs with its own
    // interrupt state (verified: fuchsia bringup, busybox and
    // boot-test all pass).
    //
    // KEPT on aarch64/riscv64 for now: their executor switches do
    // not yet save/restore the interrupt state correctly (the
    // aarch64 DAIF attempt regressed busybox boot — GIC EOI ordering
    // and per-CPU state still need auditing against Zircon's
    // "context switch only with interrupts disabled" invariant).
    // Until that lands, polls there run under the lock as they
    // always have — the previously-green behavior.
    #[cfg(target_arch = "x86_64")]
    future: ThreadFuturePinned,
    #[cfg(not(target_arch = "x86_64"))]
    future: lock::IrqLock<ThreadFuturePinned>,
}

impl ThreadSwitchFuture {
    pub fn new(thread: Arc<Thread>, future: ThreadFuturePinned) -> Self {
        Self {
            #[cfg(target_arch = "x86_64")]
            future,
            #[cfg(not(target_arch = "x86_64"))]
            future: lock::IrqLock::new(future),
            thread,
        }
    }
}

impl Future for ThreadSwitchFuture {
    type Output = ();
    // `mut` is only needed by the x86_64 as_mut() path.
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let proc = self.thread.proc.clone();

        let table_phys = proc.vmar().table_phys();
        // On bare-metal, a zero page table means the address space was
        // torn down — stop polling. In libos mode (hosted OS) there are
        // no real page tables, so table_phys is always 0; skip the check.
        #[cfg(target_os = "none")]
        if table_phys.0 == 0 {
            return Poll::Ready(());
        }
        cfg_if! {
            if #[cfg(all(target_os = "none", target_arch = "aarch64"))] {
                use hal::PhysAddr;
                use hal_impl::arch::config::USER_TABLE_FLAG;
                hal_impl::vm::activate_paging(PhysAddr::new(table_phys.0 | USER_TABLE_FLAG));
            } else {
                hal_impl::vm::activate_paging(table_phys);
            }
        }
        hal_impl::thread::set_current_thread(Some(self.thread.clone()));
        #[cfg(target_arch = "x86_64")]
        let ret = self.future.as_mut().poll(cx);
        #[cfg(not(target_arch = "x86_64"))]
        let ret = {
            // #523: mark the poll as preemptible while its only IrqLock is
            // the thread-future lock, so a page fault can yield to a
            // preempted KernelMutex holder instead of spinning forever.
            #[cfg(target_os = "none")]
            lock::set_preemptible_poll(true);
            let ret = self.future.lock().as_mut().poll(cx);
            #[cfg(target_os = "none")]
            lock::set_preemptible_poll(false);
            ret
        };
        hal_impl::thread::set_current_thread(None);
        // Switch back to the kernel page table and clear tracking.
        // This ensures that when we drop(proc), if the page table
        // is freed, no CPU has the old CR3 loaded. The next poll
        // will activate_paging again if the process is still alive.
        hal_impl::switch_to_kernel_page_table();
        drop(proc);
        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::*;
    use crate::task::*;

    #[test]
    fn create() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");
        assert_eq!(thread.flags(), ThreadFlag::empty());

        assert_eq!(thread.related_koid(), proc.id());
        let child = proc.get_child(thread.id()).unwrap().downcast_arc().unwrap();
        assert!(Arc::ptr_eq(&child, &thread));
        Process::exit(&proc, 0);
    }

    #[test]
    fn info() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let info = thread.get_thread_info();
        assert!(info.state == thread.state() as u32 && info.wait_exception_channel_type == 0);
        assert_eq!(
            thread.get_thread_exception_info().err(),
            Some(ZxError::BAD_STATE)
        );
        Process::exit(&proc, 0);
    }

    #[test]
    fn read_write_state() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        // aarch64 uses Fuchsia's zx_arm64_thread_state_general_regs_t
        // ABI layout (r[30], lr, sp, pc, cpsr, tpidr = 280 bytes), not
        // the trapframe's 256-byte context-switch frame.
        #[cfg(target_arch = "aarch64")]
        const SIZE: usize = 280;
        #[cfg(not(target_arch = "aarch64"))]
        const SIZE: usize = core::mem::size_of::<hal_impl::context::GeneralRegs>();
        let mut buf = [0; 10];
        assert_eq!(
            thread.read_state(ThreadStateKind::General, &mut buf).err(),
            Some(ZxError::BAD_STATE)
        );
        assert_eq!(
            thread.write_state(ThreadStateKind::General, &buf).err(),
            Some(ZxError::BAD_STATE)
        );

        thread.suspend();

        assert_eq!(
            thread.read_state(ThreadStateKind::General, &mut buf).err(),
            Some(ZxError::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            thread.write_state(ThreadStateKind::General, &buf).err(),
            Some(ZxError::BUFFER_TOO_SMALL)
        );

        let mut buf = [0; SIZE];
        assert!(thread
            .read_state(ThreadStateKind::General, &mut buf)
            .is_ok());
        assert!(thread.write_state(ThreadStateKind::General, &buf).is_ok());
        // TODO
        Process::exit(&proc, 0);
    }

    #[test]
    fn ext() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let _ext = thread.ext();
        // TODO
        Process::exit(&proc, 0);
    }

    #[test]
    fn time() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        assert_eq!(thread.get_time(), 0);
        thread.time_add(10);
        assert_eq!(thread.get_time(), 10);
        Process::exit(&proc, 0);
    }

    #[test]
    fn exit() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        // Initial state should be New (not Dying).
        assert_ne!(thread.state(), ThreadState::Dying);
        assert_eq!(thread.state(), ThreadState::New);

        // Wrap in CurrentThread and call exit.
        let current = CurrentThread(thread.clone(), false);
        current.exit();

        // After exit, thread state should be Dying.
        assert_eq!(thread.state(), ThreadState::Dying);

        // Calling exit again should be idempotent (not panic).
        current.exit();
        assert_eq!(thread.state(), ThreadState::Dying);
        Process::exit(&proc, 0);
    }

    #[test]
    fn priority_default() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        // New threads should have the Zircon default priority (16).
        assert_eq!(thread.priority(), ZIRCON_DEFAULT_PRIORITY);
        assert_eq!(thread.priority(), 16);
        Process::exit(&proc, 0);
    }

    #[test]
    fn priority_set_get() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        thread.set_priority(0);
        assert_eq!(thread.priority(), 0);

        thread.set_priority(31);
        assert_eq!(thread.priority(), 31);

        // Values above 31 are clamped.
        thread.set_priority(100);
        assert_eq!(thread.priority(), 31);
        Process::exit(&proc, 0);
    }
}

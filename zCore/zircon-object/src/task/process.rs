use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;

use futures::channel::oneshot::{self, Receiver, Sender};
use hashbrown::HashMap;
use lock::KernelMutex;

use super::exception::{ExceptionChannelType, Exceptionate};
use super::job_policy::{JobPolicy, PolicyAction, PolicyCondition};
use super::{Job, Task, Thread, ThreadFn};
use crate::object::{Handle, HandleBasicInfo, HandleValue, INVALID_HANDLE};
use crate::object::{KObjectBase, KernelObject, KoID, Rights, Signal};
use crate::vm::{VmarFlags, PAGE_SIZE};
use crate::{define_count_helper, impl_kobject};
use crate::{signal::Futex, vm::VmAddressRegion, ZxError, ZxResult};

/// Downcast `Arc<dyn KernelObject>` to `Arc<Resource>` without `TypeId`.
///
/// #536: fully safe — the vtable-dispatched `as_resource_arc` returns
/// the owned `Arc` from the concrete `Resource` impl (no cast), immune
/// to the LTO-induced `TypeId` instability that broke `downcast_arc`
/// (#510) and with no pointer-equality verification needed.
fn downcast_arc_to_resource(obj: Arc<dyn KernelObject>) -> ZxResult<Arc<crate::dev::Resource>> {
    obj.as_resource_arc().ok_or(ZxError::WRONG_TYPE)
}

/// Process abstraction
///
/// ## SYNOPSIS
///
/// A zircon process is an instance of a program in the traditional
/// sense: a set of instructions which will be executed by one or more
/// threads, along with a collection of resources.
///
/// ## DESCRIPTION
///
/// The process object is a container of the following resources:
///
/// + [Handles](crate::object::Handle)
/// + [Virtual Memory Address Regions](crate::vm::VmAddressRegion)
/// + [Threads](crate::task::Thread)
///
/// In general, it is associated with code which it is executing until it is
/// forcefully terminated or the program exits.
///
/// Processes are owned by [jobs](job.html) and allow an application that is
/// composed by more than one process to be treated as a single entity, from the
/// perspective of resource and permission limits, as well as lifetime control.
///
/// ### Lifetime
/// A process is created via [`Process::create()`] and its execution begins with
/// [`Process::start()`].
///
/// The process stops execution when:
/// - the last thread is terminated or exits
/// - the process calls [`Process::exit()`]
/// - the parent job terminates the process
/// - the parent job is destroyed
///
/// The call to [`Process::start()`] cannot be issued twice. New threads cannot
/// be added to a process that was started and then its last thread has exited.
///
/// [`Process::create()`]: Process::create
/// [`Process::start()`]: Process::start
/// [`Process::exit()`]: Process::exit
#[allow(dead_code)]
pub struct Process {
    base: KObjectBase,
    _counter: CountHelper,
    job: Arc<Job>,
    policy: JobPolicy,
    vmar: Arc<VmAddressRegion>,
    ext: Box<dyn Any + Send + Sync>,
    exceptionate: Arc<Exceptionate>,
    debug_exceptionate: Arc<Exceptionate>,
    pub(super) inner: KernelMutex<ProcessInner>,
}

impl_kobject!(Process
    fn get_child(&self, id: KoID) -> ZxResult<Arc<dyn KernelObject>> {
        let inner = self.inner.lock();
        let thread = inner.threads.iter().filter_map(|t| t.upgrade()).find(|o| o.id() == id).ok_or(ZxError::NOT_FOUND)?;
        Ok(thread)
    }
    fn related_koid(&self) -> KoID {
        self.job.id()
    }
    fn on_zero_handles(&self) {
        // When all handles to the process are closed and it was never
        // started (no threads), remove it from the job (firing
        // JOB_NO_PROCESSES) and destroy the VMAR. Already-exited
        // processes just need VMAR cleanup.
        let inner = self.inner.lock();
        let status = inner.status;
        let has_threads = !inner.threads.is_empty();
        drop(inner);
        if self.is_shared() {
            return;
        }
        if status == Status::Init && !has_threads {
            // Never started, no threads — remove from job and destroy VMAR.
            Job::remove_process(&self.job, self.base.id, 0);
            let _ = self.vmar.destroy();
        } else if matches!(status, Status::Exited(_)) {
            let _ = self.vmar.destroy();
        }
    }
);
define_count_helper!(Process);

impl Drop for Process {
    fn drop(&mut self) {
        // Ensure the VMAR is destroyed when the process is dropped.
        // This cleans up host memory mappings (munmap) before the
        // address space ID is recycled (#709).
        // Skip for shared processes — their VMAR is owned by the
        // source process and must not be destroyed here.
        if !self.is_shared() {
            let _ = self.vmar.destroy();
        }
    }
}

#[derive(Default)]
pub struct ProcessInner {
    status: Status,
    max_handle_id: u32,
    handles: HashMap<HandleValue, (Handle, Vec<Sender<()>>)>,
    futexes: HashMap<usize, Arc<Futex>>,
    /// Weak references to child threads. The thread holds a strong
    /// `Arc<Process>` back to us (matching Fuchsia's ThreadDispatcher
    /// → ProcessDispatcher ref). The process stays alive as long as
    /// any thread exists. Using Weak here avoids a reference cycle.
    threads: Vec<Weak<Thread>>,

    // special info
    debug_addr: usize,
    dyn_break_on_load: usize,
    /// Monotonic time at which process_start was called.
    start_time: i64,
    /// Accumulated CPU time from threads that have exited and been removed.
    exited_cpu_time: u64,
    critical_to_job: Option<(Arc<Job>, bool)>,
    /// Whether this process was created via create_shared (eligible
    /// as a source for further create_shared calls).
    is_shared: bool,
    /// UTC clock handle installed by _zx_utc_reference_swap.
    /// Used by libc's clock_gettime(CLOCK_REALTIME).
    utc_clock: HandleValue,
    /// Number of active process-level suspensions. Threads added while
    /// this is non-zero inherit the suspension count.
    suspend_count: usize,
    /// vDSO code mapping range [start, end). When non-zero, syscalls
    /// whose return address falls outside this range are rejected with
    /// a BAD_SYSCALL policy exception (they bypassed the vDSO).
    /// Zero means no vDSO mapped (petal/userstart) — check is skipped.
    vdso_code_range: (usize, usize),
    /// Set to `true` by `terminate()` after `PROCESS_TERMINATED` has
    /// been signaled. Once set, the exit code is frozen and `kill()`
    /// cannot overwrite it. Matches Fuchsia's DEAD state distinction:
    /// `Kill()` is a no-op when `state_ == State::DEAD`.
    terminated: bool,
}

/// Status of a process.
#[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
pub enum Status {
    /// Initial state, no thread present in process.
    #[default]
    Init,
    /// First thread has started and is running.
    Running,
    /// Process has exited with the code.
    Exited(i64),
}

impl Process {
    /// Create a new process in the `job`.
    pub fn create(job: &Arc<Job>, name: &str) -> ZxResult<Arc<Self>> {
        Self::create_with_ext(job, name, ())
    }

    /// Create a new process with extension info.
    pub fn create_with_ext(
        job: &Arc<Job>,
        name: &str,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        Self::create_with_vmar(job, name, ext, VmAddressRegion::new_root())
    }

    /// Create a new process with a custom root VMAR.
    ///
    /// Used by the Linux process spawner which needs a VMAR starting
    /// at address 0 (for non-PIE ELF binaries), while the default
    /// VMAR starts at `USER_ASPACE_BASE` (non-zero for Fuchsia Scudo).
    pub fn create_with_vmar(
        job: &Arc<Job>,
        name: &str,
        ext: impl Any + Send + Sync,
        vmar: Arc<VmAddressRegion>,
    ) -> ZxResult<Arc<Self>> {
        // On host, register VMAR for COW fault handling via signal handler.
        // On bare-metal, page faults go through the hardware trap handler.
        #[cfg(not(target_os = "none"))]
        crate::vm::vmar::register_cow_vmar(&vmar);
        let proc = Arc::new(Process {
            base: KObjectBase::with_name(name),
            _counter: CountHelper::new(),
            job: job.clone(),
            policy: job.policy(),
            vmar,
            ext: Box::new(ext),
            exceptionate: Exceptionate::new(ExceptionChannelType::Process),
            debug_exceptionate: Exceptionate::new(ExceptionChannelType::Debugger),
            inner: KernelMutex::new(ProcessInner::default()),
        });
        Job::add_process(job, proc.clone())?;
        Ok(proc)
    }

    /// Create a new process sharing the address space of `source`.
    ///
    /// The new process uses the same root VMAR (and page table) as
    /// `source`. A restricted child VMAR is allocated within the
    /// shared space for the new process's private mappings.
    /// Returns `(new_process, restricted_vmar)`.
    pub fn create_shared(
        source: &Arc<Process>,
        name: &str,
    ) -> ZxResult<(Arc<Self>, Arc<VmAddressRegion>)> {
        let job = source.job();
        let shared_vmar = source.vmar();

        // Allocate a restricted (private) child VMAR within the shared space.
        // Use a reasonable default size — 256 MiB for private mappings.
        const RESTRICTED_VMAR_SIZE: usize = 256 * 1024 * 1024;
        let restricted_vmar = shared_vmar.allocate(
            None,
            RESTRICTED_VMAR_SIZE,
            VmarFlags::CAN_MAP_RXW | VmarFlags::CAN_MAP_SPECIFIC,
            PAGE_SIZE,
        )?;

        let proc = Arc::new(Process {
            base: KObjectBase::with_name(name),
            _counter: CountHelper::new(),
            job: job.clone(),
            policy: job.policy(),
            vmar: shared_vmar,
            ext: Box::new(()),
            exceptionate: Exceptionate::new(ExceptionChannelType::Process),
            debug_exceptionate: Exceptionate::new(ExceptionChannelType::Debugger),
            inner: KernelMutex::new(ProcessInner::default()),
        });

        // Copy initial properties from source and mark as shared.
        {
            let source_inner = source.inner.lock();
            let mut new_inner = proc.inner.lock();
            new_inner.debug_addr = source_inner.debug_addr;
            new_inner.dyn_break_on_load = source_inner.dyn_break_on_load;
            new_inner.is_shared = true;
        }

        if let Err(e) = Job::add_process(&job, proc.clone()) {
            // Release the restricted VMAR from the source's children
            // to avoid leaking it.
            restricted_vmar.destroy()?;
            return Err(e);
        }
        Ok((proc, restricted_vmar))
    }

    /// Start the first thread in the process.
    ///
    /// This causes a thread to begin execution at the program
    /// counter specified by `entry` and with the stack pointer set to `stack`.
    /// The arguments `arg1` and `arg2` are arranged to be in the architecture
    /// specific registers used for the first two arguments of a function call
    /// before the thread is started. All other registers are zero upon start.
    ///
    pub fn start(
        &self,
        thread: &Arc<Thread>,
        entry: usize,
        stack: usize,
        arg1: Option<Handle>,
        arg2: usize,
        thread_fn: ThreadFn,
    ) -> ZxResult {
        let handle_value;
        {
            let mut inner = self.inner.lock();
            if !inner.contains_thread(thread) {
                return Err(ZxError::ACCESS_DENIED);
            }
            if inner.status != Status::Init {
                return Err(ZxError::BAD_STATE);
            }
            // INV-PROCESS-2: Running is only entered from Init.
            inv!(matches!(inner.status, Status::Init));
            inner.status = Status::Running;
            inner.start_time = hal_impl::timer::timer_now().as_nanos() as i64;
            handle_value = arg1.map_or(INVALID_HANDLE, |handle| inner.add_handle(handle));
        }
        thread.set_first_thread();
        let res = thread.start_with_entry(entry, stack, handle_value as usize, arg2, thread_fn);
        if res.is_err() && handle_value != INVALID_HANDLE {
            // Roll back the handle we added. Drop the removed Handle
            // AFTER the lock statement (a last reference to a child
            // Job takes the job lock in Drop — must not run under the
            // process lock; see remove_handles).
            let removed = self.inner.lock().remove_handle(handle_value);
            drop(removed);
        }
        res
    }

    /// Exit current process with `retcode`.
    /// The process do not terminate immediately when exited.
    /// It will terminate after all its child threads are terminated.
    /// Exit current process with `retcode`.
    ///
    /// Takes the process's `Arc` so the lockgraph context (`TaskCtx`)
    /// can be constructed for compile-time lock-order enforcement:
    /// the process lock acquisition goes through the declared graph
    /// (Unlocked → JobInnerLock → ProcessInnerLock → ThreadInnerLock),
    /// and any attempt to acquire a thread lock while holding the
    /// process context must come after it in the graph.
    pub fn exit(arc_self: &Arc<Self>, retcode: i64) {
        let zero_handles_objects;
        let should_terminate;
        let ctx = super::task_ctx::TaskCtx::from_process(arc_self.clone());
        let mut locked = ctx.locked();
        {
            let (mut inner, _proc_ctx) = locked.lock_and::<super::lock_order::ProcessInnerLock>();
            match inner.status {
                Status::Exited(existing) if existing == retcode => return,
                Status::Exited(_) => {
                    // Already exited with a different code. If terminate()
                    // has completed (PROCESS_TERMINATED signaled), the
                    // return code is frozen — a late kill() must not
                    // overwrite it. Matches Fuchsia where Kill() is a
                    // no-op when state_ == DEAD.
                    if inner.terminated {
                        return;
                    }
                    // Still dying (threads shutting down). Update the
                    // retcode so kill's code takes precedence over
                    // terminate's default of 0.
                    // INV-PROCESS-2: an Exited→Exited rewrite is allowed
                    // only before termination completes (code frozen after).
                    inv!(!inner.terminated);
                    inner.status = Status::Exited(retcode);
                    return;
                }
                _ => {}
            }
            // INV-PROCESS-2: Exited is entered from Init/Running (the
            // match above handled the already-Exited cases).
            inv!(matches!(inner.status, Status::Init | Status::Running));
            inner.status = Status::Exited(retcode);
            if inner.threads.is_empty() {
                zero_handles_objects = inner.clear_handles();
                drop(inner);
                for obj in &zero_handles_objects {
                    obj.on_zero_handles();
                }
                Self::terminate(arc_self);
                return;
            }
            // Collect the thread list under the lock, then act on each
            // thread OUTSIDE it. Both the unstarted classification
            // below (`task_sched()` takes the thread lock) and the
            // kills must not run under the process lock:
            // `Thread::terminate` holds the thread lock while calling
            // `remove_thread` (process lock), and both locks are
            // interrupt-disabling spinlocks — the mutual wait is a
            // permanent two-CPU freeze (the hang behind issue #834).
            // A thread collected here that terminates concurrently is
            // harmless: `kill()` on a Dying/Dead thread is a no-op (or
            // re-fires the killer, which is idempotent), and no new
            // threads can appear — `add_thread` rejects the Exited
            // status set above.
            let kill_threads: Vec<Arc<super::Thread>> =
                inner.threads.iter().filter_map(|t| t.upgrade()).collect();
            drop(inner);
            // A thread without a live executor task can never call
            // `remove_thread` itself, so it must be removed from the
            // list here. Classify by the task lifecycle (`has_live_task`:
            // `task_sched` published, or the state already left `New`
            // because `Thread::start` is mid-spawn) rather than the
            // effective suspend state: a started thread suspended
            // before its first poll reports `Suspended`, and a thread
            // still inside `Thread::start` has a runnable task even
            // though `task_sched` is not yet published — both must
            // stay registered for the kill and sweep. Threads that
            // finished terminating while we collected (state Dead,
            // `task_sched` cleared) also report a live task here, but
            // they already left the list, so the retain below is a
            // no-op for them.
            let unstarted: Vec<KoID> = kill_threads
                .iter()
                .filter(|t| !t.has_live_task())
                .map(|t| t.id())
                .collect();
            for t in &kill_threads {
                t.kill();
            }
            // Exit sweep: re-fire the kill wake-ups for every remaining
            // started thread. Thread::kill() wakes each thread via its
            // killer channel or parked waker, but a wake-up can be lost
            // (e.g. a race in cross-CPU wake delivery). Re-notify each
            // thread's executor task slot directly so shutdown never
            // depends on perfect wake delivery; a spurious re-notify
            // just polls the task once more.
            //
            // `task_sched()` returns `None` for threads that finished
            // terminating while we were killing, so late terminators
            // are naturally skipped. The task id makes the wake robust
            // to work-stealing migration: a migrated task's saved slot
            // is stale, and `force_wake_task` then finds the task by
            // id on its current CPU.
            for t in &kill_threads {
                if !unstarted.contains(&t.id()) {
                    if let Some((task_key, task_cpu, task_id)) = t.task_sched() {
                        hal_impl::thread::force_wake_task(task_cpu, task_key, task_id);
                    }
                }
            }
            let mut inner = locked.lock_and::<super::lock_order::ProcessInnerLock>().0;
            // Remove unstarted threads — they can never call
            // remove_thread().  Started threads (now Dying) will
            // call remove_thread() when their CurrentThread drops.
            inner
                .threads
                .retain(|t| t.upgrade().is_some_and(|t| !unstarted.contains(&t.id())));
            should_terminate = inner.threads.iter().all(|t| t.strong_count() == 0);
            zero_handles_objects = inner.clear_handles();
        }
        for obj in &zero_handles_objects {
            obj.on_zero_handles();
        }
        if should_terminate {
            Self::terminate(arc_self);
        }
    }

    /// The process finally terminates.
    ///
    /// Matches Fuchsia's `FinishDeadTransition`: signals
    /// `PROCESS_TERMINATED`, destroys the address space, and clears
    /// the handle table to break the `Process → Thread → Process`
    /// strong reference cycle (a process may hold handles to its
    /// own threads while `Thread.proc` holds the process).
    /// The process finally terminates.
    ///
    /// Takes the process's `Arc` so the lock acquisition goes through
    /// the lockgraph context (#829 Batch 5D-5). The cross-object calls
    /// (job remove_process, critical-job kill) all happen after the
    /// process lock is released — collect-then-act throughout.
    fn terminate(arc_self: &Arc<Self>) {
        let this = arc_self.as_ref();
        let ctx = super::task_ctx::TaskCtx::from_process(arc_self.clone());
        let mut locked = ctx.locked();
        let retcode;
        let zero_handles_objects;
        let proc_cpu_time;
        let critical;
        {
            let mut inner = locked.lock_and::<super::lock_order::ProcessInnerLock>().0;
            // Finalize only once: exit() and the last remove_thread() can
            // race to call terminate(), and running it twice would
            // double-count the process's CPU/queue time in the parent job.
            if inner.terminated {
                return;
            }
            retcode = match inner.status {
                Status::Exited(retcode) => retcode,
                _ => {
                    // Should not happen — exit() or remove_thread() should
                    // always set the status before calling terminate().
                    // Fall back to 0 if it does.
                    inv!(
                        matches!(inner.status, Status::Init | Status::Running),
                        "INV-PROCESS-2: terminate() fallback reached from {:?}",
                        inner.status
                    );
                    inner.status = Status::Exited(0);
                    0
                }
            };
            // Freeze the return code — no subsequent kill() may overwrite it.
            // Matches Fuchsia's DYING → DEAD transition.
            inner.terminated = true;
            // Clear the handle table to break reference cycles.
            // exit() may have already cleared handles; clear_handles on
            // an empty table is a harmless no-op.
            zero_handles_objects = inner.clear_handles();

            // Propagate accumulated CPU/queue time to the parent job so
            // job.total_cpu_time()/total_queue_time() include exited
            // processes.  Use at least 1ns for started processes.
            proc_cpu_time = inner.exited_cpu_time.max(1);
            critical = inner.critical_to_job.clone();
        }

        // Fire zero-handle callbacks outside the lock to avoid deadlock.
        for obj in &zero_handles_objects {
            obj.on_zero_handles();
        }

        this.base.signal_set(Signal::PROCESS_TERMINATED);
        this.exceptionate.shutdown();
        this.debug_exceptionate.shutdown();
        // Destroy the process's address space. After this, any
        // handle to the root VMAR will see it as destroyed
        // (get_info returns BAD_STATE), matching Fuchsia behavior.
        let _ = this.vmar.destroy();

        Job::remove_process(&this.job, this.base.id, proc_cpu_time);
        // If we are critical to a job, we need to take action.
        if let Some((job, retcode_nonzero)) = &critical {
            if !retcode_nonzero || retcode != 0 {
                Job::kill_with_code(job, super::TASK_RETCODE_CRITICAL_PROCESS_KILL);
            }
        }
    }

    /// Suspend the process (graph-checked variant, #829 Batch 5D-3).
    ///
    /// Update the count and collect the thread list in ONE critical
    /// section, then suspend each thread outside the process lock.
    ///
    /// Taking a thread lock while holding the process lock deadlocks
    /// against `Thread::terminate`, which takes the process lock in
    /// `remove_thread` after releasing its thread lock — a dying
    /// thread racing a process suspend/resume/exit was the machine
    /// hang behind issue #834 (ProcessTest.SuspendWithDyingThread).
    ///
    /// Collecting under the same lock section as the count update
    /// keeps `add_thread`'s compensation consistent: a thread added
    /// concurrently either sees the new count (and applies the
    /// suspension itself) or is included in our list (and we suspend
    /// it here).
    fn suspend_checked(arc_self: &Arc<Self>) {
        let ctx = super::task_ctx::TaskCtx::from_process(arc_self.clone());
        let mut locked = ctx.locked();
        let threads: Vec<Arc<Thread>> = {
            let mut inner = locked.lock_and::<super::lock_order::ProcessInnerLock>().0;
            inner.suspend_count += 1;
            inner.threads.iter().filter_map(|t| t.upgrade()).collect()
        };
        for t in &threads {
            t.suspend();
        }
    }

    /// Resume the process (graph-checked variant, #829 Batch 5D-3).
    ///
    /// Mirror of [`Process::suspend_checked`]: decrement the count and
    /// collect the thread list in one critical section, then resume
    /// each thread outside the process lock (see the lock-order
    /// comment there).
    fn resume_checked(arc_self: &Arc<Self>) {
        let ctx = super::task_ctx::TaskCtx::from_process(arc_self.clone());
        let mut locked = ctx.locked();
        let threads: Vec<Arc<Thread>> = {
            let mut inner = locked.lock_and::<super::lock_order::ProcessInnerLock>().0;
            assert_ne!(inner.suspend_count, 0, "resume without matching suspend");
            inner.suspend_count -= 1;
            inner.threads.iter().filter_map(|t| t.upgrade()).collect()
        };
        for t in &threads {
            t.resume();
        }
    }

    /// Check whether `condition` is allowed in the parent job's policy.
    ///
    /// This is the synchronous version that does **not** deliver policy
    /// exceptions.  For `AllowException` the operation is allowed
    /// silently; for `DenyException` the process is killed (same end
    /// result as an unhandled policy exception).
    ///
    /// Use [`Syscall::enforce_policy`] in the async syscall layer for
    /// full Fuchsia-compatible behaviour including exception delivery
    /// on `AllowException`/`DenyException`.
    pub fn check_policy(arc_self: &Arc<Self>, condition: PolicyCondition) -> ZxResult {
        let (result, _synth_code) = Self::check_policy_with_exception(arc_self, condition);
        // When an exception should be delivered but we can't (sync
        // context), DenyException must still kill — an unhandled policy
        // exception kills the process in Fuchsia too.
        if _synth_code.is_some() && result.is_err() {
            Self::exit(arc_self, super::TASK_RETCODE_POLICY_KILL);
        }
        result
    }

    /// Like [`check_policy`] but also returns the `synth_code` for
    /// policy exception delivery.
    ///
    /// Returns `(ZxResult, Option<synth_code>)`.  When the second
    /// element is `Some(code)`, the caller **must** deliver a
    /// `ZX_EXCP_POLICY_ERROR` exception with that `synth_code` (via
    /// `CurrentThread::handle_exception_policy`).
    ///
    /// The `synth_code` maps 1:1 to the `PolicyCondition` discriminant,
    /// matching Fuchsia's `kPolicyIdToPolicyException` table.
    pub fn check_policy_with_exception(
        arc_self: &Arc<Self>,
        condition: PolicyCondition,
    ) -> (ZxResult, Option<u32>) {
        let this = arc_self.as_ref();
        let synth_code = condition as u32;
        match this
            .policy
            .get_action(condition)
            .unwrap_or(PolicyAction::Allow)
        {
            PolicyAction::Allow => (Ok(()), None),
            PolicyAction::Deny => (Err(ZxError::ACCESS_DENIED), None),
            PolicyAction::AllowException => {
                // Allow the operation AND signal a policy exception.
                (Ok(()), Some(synth_code))
            }
            PolicyAction::DenyException => {
                // Deny the operation AND signal a policy exception.
                // The exception handler may resume the thread; if nobody
                // handles it the exception infrastructure kills the
                // process with TASK_RETCODE_EXCEPTION_KILL.
                (Err(ZxError::ACCESS_DENIED), Some(synth_code))
            }
            PolicyAction::Kill => {
                // Kill the process outright — no exception, just die.
                Self::exit(arc_self, super::TASK_RETCODE_POLICY_KILL);
                (Err(ZxError::ACCESS_DENIED), None)
            }
        }
    }

    /// Set a process as critical to the job.
    ///
    /// When process terminates, job will be terminated as if `task_kill()` was
    /// called on it. The return code used will be `ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL`.
    ///
    /// The job specified must be the parent of process, or an ancestor.
    ///
    /// If `retcode_nonzero` is true, then job will only be terminated if process
    /// has a non-zero return code.
    pub fn set_critical_at_job(
        &self,
        critical_to_job: &Arc<Job>,
        retcode_nonzero: bool,
    ) -> ZxResult {
        let mut inner = self.inner.lock();
        if inner.critical_to_job.is_some() {
            return Err(ZxError::ALREADY_BOUND);
        }

        let mut job = self.job.clone();
        loop {
            if job.id() == critical_to_job.id() {
                inner.critical_to_job = Some((job, retcode_nonzero));
                return Ok(());
            }
            if let Some(p) = job.parent() {
                job = p;
            } else {
                break;
            }
        }
        Err(ZxError::INVALID_ARGS)
    }

    /// Get process status.
    pub fn status(&self) -> Status {
        self.inner.lock().status
    }

    /// Force the process status to Running. Used in tests where
    /// a process needs to appear started without actually running
    /// a thread.
    pub fn set_status_running(&self) {
        let mut inner = self.inner.lock();
        // INV-PROCESS-2: test helper must not resurrect an exited process.
        inv!(
            !matches!(inner.status, Status::Exited(_)),
            "INV-PROCESS-2: set_status_running on exited process"
        );
        inner.status = Status::Running;
    }

    /// Transition from Init to Running if the process hasn't been started yet.
    /// Called by Thread::start to ensure the process is marked as Running
    /// when any thread begins execution (matching Fuchsia semantics where
    /// zx_process_start fails with BAD_STATE after any thread has started).
    pub fn ensure_running(&self) {
        let mut inner = self.inner.lock();
        if inner.status == Status::Init {
            // INV-PROCESS-2: Running only from Init (guard above).
            inner.status = Status::Running;
            inner.start_time = hal_impl::timer::timer_now().as_nanos() as i64;
        }
    }

    /// Get process exit code if it exited, else returns `None`.
    pub fn exit_code(&self) -> Option<i64> {
        if let Status::Exited(code) = self.status() {
            Some(code)
        } else {
            None
        }
    }

    /// Get the extension.
    pub fn ext(&self) -> &Box<dyn Any + Send + Sync> {
        &self.ext
    }

    /// Detect the process flavour from its extension type.
    ///
    /// Linux processes have a non-unit extension (LinuxProcess),
    /// Zircon processes have `()` as their extension.
    pub fn flavour(&self) -> super::Flavour {
        if self.ext.downcast_ref::<()>().is_some() {
            super::Flavour::Zircon
        } else {
            super::Flavour::Linux
        }
    }

    /// Get the `VmAddressRegion` of the process.
    pub fn vmar(&self) -> Arc<VmAddressRegion> {
        self.vmar.clone()
    }

    /// Set the vDSO code address range. Called during process spawn
    /// after the vDSO is mapped.
    pub fn set_vdso_code_range(&self, start: usize, size: usize) {
        self.inner.lock().vdso_code_range = (start, start + size);
    }

    /// Check if this process has any exception channel attached
    /// (process-level or debugger). Used to guard the BAD_SYSCALL
    /// check — only enforce it when someone is listening.
    pub fn has_exception_channel(&self) -> bool {
        self.exceptionate.has_channel() || self.debug_exceptionate.has_channel()
    }

    /// Check if a syscall return address should trigger BAD_SYSCALL.
    /// Returns true if the process has a vDSO mapped AND the address
    /// is NOT within the vDSO code range (i.e., the syscall bypassed
    /// the vDSO). Returns false if no vDSO is mapped (petal/userstart).
    pub fn is_syscall_from_outside_vdso(&self, ret_addr: usize) -> bool {
        let (start, end) = self.inner.lock().vdso_code_range;
        // No vDSO mapped — skip the check.
        if start == 0 && end == 0 {
            return false;
        }
        ret_addr < start || ret_addr >= end
    }

    /// Swap the UTC clock handle. Returns the old handle value.
    /// Called by the _zx_utc_reference_swap vDSO function.
    pub fn utc_reference_swap(&self, new_handle: HandleValue) -> HandleValue {
        let mut inner = self.inner.lock();
        let old = inner.utc_clock;
        inner.utc_clock = new_handle;
        old
    }

    /// Get the current UTC clock handle.
    /// Called by the _zx_utc_reference_get vDSO function.
    pub fn utc_reference_get(&self) -> HandleValue {
        self.inner.lock().utc_clock
    }

    /// Get the job of the process.
    /// Whether this process is eligible as a source for create_shared.
    pub fn is_shared(&self) -> bool {
        self.inner.lock().is_shared
    }

    pub fn job(&self) -> Arc<Job> {
        self.job.clone()
    }

    /// Add a handle to the process
    pub fn add_handle(&self, handle: Handle) -> HandleValue {
        // LOCAL ONLY D3b diag (#1052): a channel endpoint arrives at
        // component_manager as handle value ZERO (CHANNEL_WRITE_ETC
        // a0=0x0 <= BAD_HANDLE at t~92) — a handle lost in transfer.
        // Log every handle-table mutation in the suspect processes so
        // the failing handle value's full lifecycle is reconstructable.
        let diag =
            self.base.name().contains("scenic") || self.base.name().contains("component_manager");
        let koid = handle.object.id();
        let rights = handle.rights;
        let key = self.inner.lock().add_handle(handle);
        if diag {
            lock::early_error_fmt(format_args!(
                "[hdl] ADD proc={} key={:#x} koid={} rights={:#x}\n",
                self.base.name(),
                key,
                koid,
                rights.bits()
            ));
        }
        key
    }

    /// Add all handles to the process
    pub fn add_handles(&self, handles: Vec<Handle>) -> Vec<HandleValue> {
        let mut inner = self.inner.lock();
        let diag = self.base.name().contains("scenic");
        let entries: Vec<(KoID, Rights)> =
            handles.iter().map(|h| (h.object.id(), h.rights)).collect();
        let values: Vec<HandleValue> = handles.into_iter().map(|h| inner.add_handle(h)).collect();
        // LOCAL ONLY #1052 diag: the plural allocation path (eventpair
        // creation etc.) was previously untraced — the failing semaphore
        // handles were born here.
        if diag {
            for (i, (koid, rights)) in entries.iter().enumerate() {
                lock::early_error_fmt(format_args!(
                    "[hdl] ADDS proc={} key={:#x} koid={} rights={:#x}\n",
                    self.base.name(),
                    values[i],
                    koid,
                    rights.bits()
                ));
            }
        }
        values
    }

    /// Add handles received via transfer (e.g. channel_read).
    ///
    /// Unlike `add_handles`, this does NOT increment handle count
    /// because the handle count was not decremented when the handles
    /// were removed for transfer. Matches Fuchsia semantics where
    /// handle transfers preserve the existing handle count.
    pub fn add_handles_for_transfer(&self, handles: Vec<Handle>) -> Vec<HandleValue> {
        let mut inner = self.inner.lock();
        let diag = self.base.name().contains("scenic");
        let entries: Vec<(KoID, Rights, HandleValue)> = handles
            .iter()
            .map(|h| (h.object.id(), h.rights, 0))
            .collect();
        let values: Vec<HandleValue> = handles
            .into_iter()
            .map(|h| inner.add_handle_for_transfer(h))
            .collect();
        // LOCAL ONLY #1052 diag: handles RECEIVED via channel transfer.
        if diag {
            for (i, (koid, rights, _)) in entries.iter().enumerate() {
                lock::early_error_fmt(format_args!(
                    "[hdl] XFER proc={} key={:#x} koid={} rights={:#x}\n",
                    self.base.name(),
                    values[i],
                    koid,
                    rights.bits()
                ));
            }
        }
        values
    }

    /// Add a single handle received via transfer (the one-handle
    /// variant of [`Process::add_handles_for_transfer`], for the
    /// per-handle reply paths in the channel call syscalls).
    ///
    /// Does not increment the handle count: the in-transit credit
    /// carried by the transferred handle is preserved.
    pub fn add_handle_for_transfer(&self, handle: Handle) -> HandleValue {
        self.inner.lock().add_handle_for_transfer(handle)
    }

    /// Remove a handle from the process
    pub fn remove_handle(&self, handle_value: HandleValue) -> ZxResult<Handle> {
        let handle = self.inner.lock().remove_handle(handle_value)?;
        // LOCAL ONLY D3b diag (#1052): see add_handle.
        if self.base.name().contains("scenic") || self.base.name().contains("component_manager") {
            lock::early_error_fmt(format_args!(
                "[hdl] REM proc={} key={:#x} koid={}\n",
                self.base.name(),
                handle_value,
                handle.object.id()
            ));
        }
        // Run zero-handle hooks AFTER releasing the ProcessInner lock
        // to avoid deadlocks (e.g., Process::on_zero_handles acquires
        // the same lock via self.inner.lock()).
        if handle.object.handle_count() == 0 {
            handle.object.on_zero_handles();
        }
        Ok(handle)
    }

    /// Remove a single handle from the process for transfer into a
    /// channel message (the one-handle variant of
    /// [`Process::remove_handles_for_transfer`], for the
    /// per-disposition loops in `zx_channel_write_etc` /
    /// `zx_channel_call_etc`).
    ///
    /// Does NOT decrement the object's handle count and does NOT run
    /// zero-handle hooks: the handle is in transit, not closed. Using
    /// the close-path `remove_handle` here instead transiently drives
    /// the count to zero while the handle is alive in the in-flight
    /// message — spuriously firing `on_zero_handles` (which destroys
    /// Interrupt objects and unregisters Resource regions) on every
    /// etc-write carrying a MOVE handle. The in-transit credit is
    /// released by `ipc::close_transferred_handles` if the message is
    /// discarded, and preserved by `add_handle_for_transfer` when the
    /// receiver reads it.
    pub fn remove_handle_for_transfer(
        &self,
        handle_value: HandleValue,
    ) -> ZxResult<(Handle, Vec<Sender<()>>)> {
        self.inner.lock().remove_handle_for_transfer(handle_value)
    }

    /// Remove all handles from the process.
    ///
    /// If one or more error happens, return one of them.
    /// All handles are discarded on success or failure.
    pub fn remove_handles(&self, handle_values: &[HandleValue]) -> ZxResult<Vec<Handle>> {
        // Collect under the lock; drop the removed Handles AFTER
        // releasing it (review finding on #849): a Handle can be the
        // last reference to a child Job, whose Drop → terminate →
        // remove_child takes the parent job lock. Dropping it under
        // the process lock is the P → J direction, against
        // `remove_thread`'s declared J → P nesting — an ABBA. The
        // error path previously dropped the collected Handles inside
        // the locked block (the Err arm dropped the Vec before the
        // guard released).
        let (handles, first_err) = {
            let mut inner = self.inner.lock();
            let mut handles = Vec::with_capacity(handle_values.len());
            let mut first_err = None;
            for &hv in handle_values {
                match inner.remove_handle(hv) {
                    Ok(h) => handles.push(h),
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            (handles, first_err)
        };
        // Run zero-handle hooks after releasing the lock (success
        // path only, matching the previous behavior — the error path
        // discards handles without hooks).
        match first_err {
            // The collected Handles drop here — OUTSIDE the lock.
            Some(e) => Err(e),
            None => {
                for h in &handles {
                    if h.object.handle_count() == 0 {
                        h.object.on_zero_handles();
                    }
                }
                Ok(handles)
            }
        }
    }

    /// Remove handles for transfer (e.g. channel_write).
    ///
    /// Unlike `remove_handles`, this does NOT fire cancel tokens and
    /// does NOT decrement handle counts. Handles are "in transit".
    /// Returns (handles, cancel_senders) — the senders must be stored
    /// in the MessagePacket and fired on channel_read.
    /// Matches Fuchsia: writing handles into a channel does not cancel
    /// waits on those handles.
    pub fn remove_handles_for_transfer(
        &self,
        handle_values: &[HandleValue],
    ) -> ZxResult<(Vec<Handle>, Vec<Sender<()>>)> {
        // Collect under the lock; drop after releasing it (same
        // P → J-via-Job-Drop hazard as `remove_handles` — see the
        // comment there).
        let (handles, senders, first_err) = {
            let mut inner = self.inner.lock();
            let diag = self.base.name().contains("scenic");
            let mut handles = Vec::with_capacity(handle_values.len());
            let mut senders = Vec::new();
            let mut first_err = None;
            for &hv in handle_values {
                match inner.remove_handle_for_transfer(hv) {
                    Ok((h, mut queue)) => {
                        // LOCAL ONLY #1052 diag: handles SENT via channel
                        // transfer (the write side of the lifecycle).
                        if diag {
                            lock::early_error_fmt(format_args!(
                                "[hdl] XOUT proc={} key={:#x} koid={} rights={:#x}\n",
                                self.base.name(),
                                hv,
                                h.object.id(),
                                h.rights.bits()
                            ));
                        }
                        handles.push(h);
                        senders.append(&mut queue);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            (handles, senders, first_err)
        };
        match first_err {
            // The collected Handles drop here — OUTSIDE the lock.
            Some(e) => Err(e),
            None => Ok((handles, senders)),
        }
    }

    /// Remove a handle referring to a kernel object of the given type from the process.
    pub fn remove_object<T: KernelObject>(&self, handle_value: HandleValue) -> ZxResult<Arc<T>> {
        let handle = self.remove_handle(handle_value)?;
        let object = handle
            .object
            .downcast_arc::<T>()
            .map_err(|_| ZxError::WRONG_TYPE)?;
        Ok(object)
    }

    /// Get a handle from the process
    fn get_handle(&self, handle_value: HandleValue) -> ZxResult<Handle> {
        self.inner.lock().get_handle(handle_value)
    }

    /// Get a futex from the process, keyed by user-space address.
    pub fn get_futex(&self, user_addr: usize) -> Arc<Futex> {
        let mut inner = self.inner.lock();
        let futex = inner
            .futexes
            .entry(user_addr)
            .or_insert_with(|| Futex::new(user_addr))
            .clone();
        // INV-PROCESS-5: the table key always matches the futex's own
        // user address (a mismatch would route wakes to the wrong
        // futex).
        inv!(
            futex.user_addr() == user_addr,
            "INV-PROCESS-5: futex table key {:#x} maps to futex keyed {:#x}",
            user_addr,
            futex.user_addr()
        );
        futex
    }

    /// Duplicate a handle with new `rights`, return the new handle value.
    ///
    /// The handle must have `Rights::DUPLICATE`.
    /// To duplicate the handle with the same rights use `Rights::SAME_RIGHTS`.
    /// If different rights are desired they must be strictly lesser than of the source handle,
    /// or an `ZxError::ACCESS_DENIED` will be raised.
    pub fn dup_handle_operating_rights(
        &self,
        handle_value: HandleValue,
        operation: impl FnOnce(Rights) -> ZxResult<Rights>,
    ) -> ZxResult<HandleValue> {
        let mut inner = self.inner.lock();
        let mut handle = match inner.handles.get(&handle_value) {
            Some((h, _)) => h.clone(),
            None => return Err(ZxError::BAD_HANDLE),
        };
        handle.rights = operation(handle.rights)?;
        let rights = handle.rights;
        let koid = handle.object.id();
        let new_handle_value = inner.add_handle(handle);
        // LOCAL ONLY #1052 diag: duplicate results (the failing
        // zx_handle_duplicate(SAME_RIGHTS) path).
        if self.base.name().contains("scenic") {
            lock::early_error_fmt(format_args!(
                "[hdl] DUP proc={} from={:#x} key={:#x} koid={} rights={:#x}\n",
                self.base.name(),
                handle_value,
                new_handle_value,
                koid,
                rights.bits()
            ));
        }
        Ok(new_handle_value)
    }

    /// Get the kernel object corresponding to this `handle_value`,
    /// after checking that this handle has the `desired_rights`.
    pub fn get_object_with_rights<T: KernelObject>(
        &self,
        handle_value: HandleValue,
        desired_rights: Rights,
    ) -> ZxResult<Arc<T>> {
        let handle = self.get_handle(handle_value)?;
        // Check type before rights (Fuchsia returns WRONG_TYPE before ACCESS_DENIED).
        let obj = handle
            .object
            .downcast_arc::<T>()
            .map_err(|_| ZxError::WRONG_TYPE)?;
        if !handle.rights.contains(desired_rights) {
            return Err(ZxError::ACCESS_DENIED);
        }
        Ok(obj)
    }

    /// Get the kernel object corresponding to this `handle_value` and this handle's rights.
    pub fn get_object_and_rights<T: KernelObject>(
        &self,
        handle_value: HandleValue,
    ) -> ZxResult<(Arc<T>, Rights)> {
        let (object, rights) = self.get_dyn_object_and_rights(handle_value)?;
        let object = object
            .downcast_arc::<T>()
            .map_err(|_| ZxError::WRONG_TYPE)?;
        Ok((object, rights))
    }

    /// Get the kernel object corresponding to this `handle_value`,
    /// after checking that this handle has the `desired_rights`.
    pub fn get_dyn_object_with_rights(
        &self,
        handle_value: HandleValue,
        desired_rights: Rights,
    ) -> ZxResult<Arc<dyn KernelObject>> {
        let handle = self.get_handle(handle_value)?;
        // check type before rights
        if !handle.rights.contains(desired_rights) {
            return Err(ZxError::ACCESS_DENIED);
        }
        Ok(handle.object)
    }

    /// Get the kernel object corresponding to this `handle_value` and this handle's rights.
    pub fn get_dyn_object_and_rights(
        &self,
        handle_value: HandleValue,
    ) -> ZxResult<(Arc<dyn KernelObject>, Rights)> {
        let handle = self.get_handle(handle_value)?;
        Ok((handle.object, handle.rights))
    }

    /// Get the kernel object corresponding to this `handle_value`
    pub fn get_object<T: KernelObject>(&self, handle_value: HandleValue) -> ZxResult<Arc<T>> {
        let handle = self.get_handle(handle_value)?;
        let object = handle
            .object
            .downcast_arc::<T>()
            .map_err(|_| ZxError::WRONG_TYPE)?;
        Ok(object)
    }

    /// Get a `Resource` handle by value.
    ///
    /// Uses [`KernelObject::as_resource()`] instead of `TypeId`-based
    /// downcasting to avoid LTO-induced `TypeId` instability.
    pub fn get_resource(&self, handle_value: HandleValue) -> ZxResult<Arc<crate::dev::Resource>> {
        let handle = self.get_handle(handle_value)?;
        downcast_arc_to_resource(handle.object)
    }

    /// Get a `Resource` handle with rights check.
    ///
    /// See [`get_resource`](Self::get_resource) for the downcast mechanism.
    pub fn get_resource_with_rights(
        &self,
        handle_value: HandleValue,
        desired_rights: Rights,
    ) -> ZxResult<Arc<crate::dev::Resource>> {
        let handle = self.get_handle(handle_value)?;
        let resource = downcast_arc_to_resource(handle.object)?;
        if !handle.rights.contains(desired_rights) {
            return Err(ZxError::ACCESS_DENIED);
        }
        Ok(resource)
    }

    /// Get the handle's information corresponding to `handle_value`.
    pub fn get_handle_info(&self, handle_value: HandleValue) -> ZxResult<HandleBasicInfo> {
        let handle = self.get_handle(handle_value)?;
        Ok(handle.get_info())
    }

    /// Get handle table entries for ZX_INFO_HANDLE_TABLE.
    /// Returns (obj_type, handle_value, rights, koid, related_koid) for each handle.
    pub fn get_handle_table_entries(&self) -> Vec<(u32, HandleValue, u32, KoID, KoID)> {
        let inner = self.inner.lock();
        inner
            .handles
            .iter()
            .map(|(&hv, (handle, _))| {
                let obj = &handle.object;
                let type_num = obj_type_num(obj.type_name());
                let koid = obj.id();
                let related = obj.related_koid();
                (type_num, hv, handle.rights.bits(), koid, related)
            })
            .collect()
    }

    /// Count active wake sources (interrupt handles) in this process.
    ///
    /// Each Interrupt object handle counts as a potential wake source.
    /// Used by `zx_system_suspend_enter` to populate the wake report.
    pub fn count_wake_sources(&self) -> u32 {
        let inner = self.inner.lock();
        inner
            .handles
            .values()
            .filter(|(handle, _)| handle.object.type_name() == "Interrupt")
            .count() as u32
    }

    /// Add a thread to the process.
    /// Add a thread to the process.
    ///
    /// Takes the process's `Arc` so the lock acquisition goes through
    /// the lockgraph context (#829 Batch 5D-5).
    pub(super) fn add_thread(arc_self: &Arc<Self>, thread: Arc<Thread>) -> ZxResult {
        let ctx = super::task_ctx::TaskCtx::from_process(arc_self.clone());
        let mut locked = ctx.locked();
        let mut inner = locked.lock_and::<super::lock_order::ProcessInnerLock>().0;
        if let Status::Exited(_) = inner.status {
            return Err(ZxError::BAD_STATE);
        }
        // If the process is currently suspended, apply the suspension
        // count to the new thread so it starts suspended.
        //
        // Lock-order note: unlike Process::suspend/resume/exit, calling
        // thread.suspend() here while holding the process lock is safe —
        // the new thread is not yet published to the process list and
        // has not been returned to the caller, so no other CPU can be
        // inside Thread::terminate (or any other path) holding this
        // thread's lock. The direction (process → thread) matches the
        // declared graph order; thread.suspend()'s acquisition is still
        // raw (leaf function) pending the lockdown phase.
        for _ in 0..inner.suspend_count {
            thread.suspend();
        }
        inner.threads.push(Arc::downgrade(&thread));
        // INV-PROCESS-1 (invariants module): the thread's strong
        // back-reference must be this process.
        inv!(
            Arc::ptr_eq(&thread.proc(), arc_self),
            "INV-PROCESS-1: add_thread called with a thread owned by another process"
        );
        Ok(())
    }

    /// Check INV-PROCESS-1 (invariants module): every live thread in
    /// this process's list belongs to exactly this process.
    ///
    /// Called by tests after thread/process operations (enable the
    /// `invariant-checks` feature; compiled out otherwise).
    #[cfg(feature = "invariant-checks")]
    pub fn check_thread_invariants(self: &Arc<Self>) {
        let inner = self.inner.lock();
        for weak in &inner.threads {
            if let Some(thread) = weak.upgrade() {
                assert!(
                    Arc::ptr_eq(&thread.proc(), self),
                    "INV-PROCESS-1: thread {} in process {}'s list has proc {}",
                    thread.id(),
                    self.id(),
                    thread.proc().id()
                );
            }
        }
    }

    /// Remove a thread from the process.
    ///
    /// If no more threads left, exit the process.
    ///
    /// Takes the process's `Arc` so the lock acquisition goes through
    /// the lockgraph context (#829 Batch 5D-5).
    ///
    /// Lock order (graph-checked, review-driven fix): the JOB lock is
    /// taken first and HELD ACROSS the process lock — the declared
    /// Job → Process edge, enforced by the graph when chaining
    /// `JobInnerLock → ProcessInnerLock` through the context. The
    /// kill state is read from the held job guard (via
    /// `JobInner::kill_code`), not through the re-locking accessors.
    ///
    /// Two earlier designs were wrong:
    /// 1. The original code read `Job::is_killed()`/`return_code()`
    ///    (Job.inner) while holding Process.inner — an inversion of
    ///    the declared order, safe only because job-side callers
    ///    collect-then-act by convention.
    /// 2. The first conversion read the job state BEFORE taking the
    ///    process lock. That respects the order but widens a race:
    ///    `Job::kill_with_code` sets killed/return_code under the
    ///    job lock and then calls `Process::exit`; a kill landing
    ///    between the read and the last-thread status write freezes
    ///    the exit code at 0 (exit early-returns once `terminated`
    ///    is set). Holding the job guard across the decision closes
    ///    that window: a kill that has begun is visible here, and a
    ///    kill that begins after this section follows an
    ///    already-decided exit (the same razor-thin corner Fuchsia
    ///    has between a natural death and a racing Kill()).
    ///
    /// Both guards are released before `terminate` (which re-enters
    /// both locks).
    pub(super) fn remove_thread(arc_self: &Arc<Self>, tid: KoID) {
        let ctx = super::task_ctx::TaskCtx::from_process(arc_self.clone());
        let mut locked = ctx.locked();
        let mut terminated = false;
        {
            let (job_inner, mut job_ctx) = locked.lock_and::<super::lock_order::JobInnerLock>();
            let job_return_code = job_inner.kill_code().unwrap_or(0);
            let mut inner = job_ctx.lock_and::<super::lock_order::ProcessInnerLock>().0;
            // Bail if the thread was already removed (e.g., Process::exit
            // removed unstarted threads, then CurrentThread::drop calls
            // terminate → remove_thread again with the same ID).
            if !inner
                .threads
                .iter()
                .any(|t| t.upgrade().is_some_and(|t| t.id() == tid))
            {
                return;
            }
            // Note: we cannot call thread.get_time() here because
            // callers may hold the thread's inner lock (see
            // Thread::terminate). Instead, mark that threads have
            // exited so total_cpu_time() returns at least 1 for
            // started processes.
            if inner.exited_cpu_time == 0 {
                inner.exited_cpu_time = 1;
            }
            inner
                .threads
                .retain(|t| t.upgrade().is_some_and(|t| t.id() != tid));
            if inner.threads.iter().all(|t| t.strong_count() == 0) {
                // If exit() hasn't been called yet, set the exit code
                // before running terminate(). Propagate the kill code
                // (read from the held job guard above) when the last
                // thread dies during a job kill.
                if !matches!(inner.status, Status::Exited(_)) {
                    // INV-PROCESS-2: the last-thread exit write comes
                    // from a live status.
                    inv!(matches!(inner.status, Status::Init | Status::Running));
                    inner.status = Status::Exited(job_return_code);
                }
                // INV-PROCESS-6: when the thread list empties, the
                // process must be Exited.
                inv!(
                    matches!(inner.status, Status::Exited(_)),
                    "INV-PROCESS-6: last thread removed but status is {:?}",
                    inner.status
                );
                terminated = true;
            }
        }
        if terminated {
            Self::terminate(arc_self);
        }
    }

    /// Get information of this process.
    pub fn get_info(&self) -> ProcessInfo {
        use zircon_abi::types::{
            ZX_INFO_PROCESS_FLAG_DEBUGGER_ATTACHED, ZX_INFO_PROCESS_FLAG_EXITED,
            ZX_INFO_PROCESS_FLAG_STARTED,
        };
        let mut info = ProcessInfo::default();
        if self.debug_exceptionate.has_channel() {
            info.flags |= ZX_INFO_PROCESS_FLAG_DEBUGGER_ATTACHED;
        }
        let inner = self.inner.lock();
        match inner.status {
            Status::Init => {}
            Status::Running => {
                info.flags |= ZX_INFO_PROCESS_FLAG_STARTED;
                info.start_time = inner.start_time;
            }
            Status::Exited(ret) => {
                info.return_code = ret;
                info.flags |= ZX_INFO_PROCESS_FLAG_STARTED | ZX_INFO_PROCESS_FLAG_EXITED;
                info.start_time = inner.start_time;
            }
        }
        info
    }

    /// Set the debug address.
    pub fn set_debug_addr(&self, addr: usize) {
        self.inner.lock().debug_addr = addr;
    }

    /// Get the debug address.
    pub fn get_debug_addr(&self) -> usize {
        self.inner.lock().debug_addr
    }

    /// Set the address where the dynamic loader will issue a debug trap on every load of a
    /// shared library to. Setting this property to
    /// zero will disable it.
    pub fn set_dyn_break_on_load(&self, addr: usize) {
        self.inner.lock().dyn_break_on_load = addr;
    }

    /// Get the address where the dynamic loader will issue a debug trap on every load of a
    /// shared library to.
    pub fn get_dyn_break_on_load(&self) -> usize {
        self.inner.lock().dyn_break_on_load
    }

    /// Get an one-shot `Receiver` for receiving cancel message of the given handle.
    pub fn get_cancel_token(&self, handle_value: HandleValue) -> ZxResult<Receiver<()>> {
        self.inner.lock().get_cancel_token(handle_value)
    }

    /// Get KoIDs of Threads.
    pub fn thread_ids(&self) -> Vec<KoID> {
        self.inner
            .lock()
            .threads
            .iter()
            .filter_map(|t| t.upgrade())
            .map(|t| t.id())
            .collect()
    }

    /// Get all live threads in this process.
    pub fn threads(&self) -> Vec<Arc<Thread>> {
        self.inner
            .lock()
            .threads
            .iter()
            .filter_map(|t| t.upgrade())
            .collect()
    }

    /// Get total accumulated CPU time across all threads (nanoseconds).
    /// Includes time from exited threads that have been removed.
    pub fn total_cpu_time(&self) -> u64 {
        // Clone threads and read exited_cpu_time under lock, then release
        // lock before calling Thread::get_time (avoids deadlock with
        // CurrentThread::drop → remove_thread lock order).
        let (threads, exited_time, status) = {
            let inner = self.inner.lock();
            let threads: Vec<Arc<Thread>> =
                inner.threads.iter().filter_map(|t| t.upgrade()).collect();
            (threads, inner.exited_cpu_time, inner.status)
        };
        let live_time: u64 = threads.iter().map(|t| t.get_time()).sum();
        let total = live_time + exited_time;
        if total == 0 && status == Status::Running {
            // Process has been started but threads haven't accumulated
            // measurable CPU time yet
            1
        } else {
            total
        }
    }

    /// Get the total queue time across all threads (live + exited).
    pub fn total_queue_time(&self) -> u64 {
        let (threads, status) = {
            let inner = self.inner.lock();
            let threads: Vec<Arc<Thread>> =
                inner.threads.iter().filter_map(|t| t.upgrade()).collect();
            (threads, inner.status)
        };
        let qt: u128 = threads.iter().map(|t| t.queue_time()).sum();
        let total = qt as u64;
        if total == 0 && !matches!(status, Status::Init) {
            1
        } else {
            total
        }
    }

    /// Wait for process exit and get return code.
    pub async fn wait_for_exit(self: &Arc<Self>) -> i64 {
        let object: Arc<dyn KernelObject> = self.clone();
        object.wait_signal(Signal::PROCESS_TERMINATED).await;
        let code = self.exit_code().expect("process not exited!");
        info!(
            "process {:?}({}) exited with code {:?}",
            self.name(),
            self.id(),
            code
        );
        code
    }
}

impl Task for Process {
    fn kill(self: &Arc<Self>) {
        // #871: self: &Arc<Self> — the lockgraph context gets the Arc
        // directly, no weak self-reference needed.
        Self::exit(self, super::TASK_RETCODE_SYSCALL_KILL);
    }

    fn suspend(self: &Arc<Self>) {
        Self::suspend_checked(self);
    }

    fn resume(self: &Arc<Self>) {
        Self::resume_checked(self);
    }

    fn exceptionate(&self) -> Arc<Exceptionate> {
        self.exceptionate.clone()
    }

    fn debug_exceptionate(&self) -> Arc<Exceptionate> {
        self.debug_exceptionate.clone()
    }
}

impl ProcessInner {
    /// Add a handle to the process
    fn add_handle(&mut self, handle: Handle) -> HandleValue {
        // FIXME: handle value from ptr
        let key = (self.max_handle_id << 2) | 0x3u32;
        info!("add handle: {:#x}, {:?}", key, handle.object);
        self.max_handle_id += 1;
        // INV-PROCESS-3: handle values are unique in the table (an
        // existing key would silently replace the previous handle).
        inv!(
            !self.handles.contains_key(&key),
            "INV-PROCESS-3: handle key {:#x} already present",
            key
        );
        handle.object.inc_handle_count();
        self.handles.insert(key, (handle, Vec::new()));
        // INV-PROCESS-4: the object's handle count is incremented
        // when the handle enters the table. Race-free form only: the
        // count is a global atomic shared across processes, so a
        // before/after snapshot can false-positive under concurrent
        // handle operations from other processes (review finding on
        // #891). The checkable local property: an object with a
        // handle in a table has a positive count (this handle's
        // reference guarantees at least one).
        #[cfg(feature = "invariant-checks")]
        {
            let stored = &self.handles.get(&key).unwrap().0;
            assert!(
                stored.object.handle_count() >= 1,
                "INV-PROCESS-4: handle in table but count is zero"
            );
        }
        key
    }

    /// Whether `thread` is in this process.
    fn contains_thread(&self, thread: &Arc<Thread>) -> bool {
        self.threads
            .iter()
            .any(|t| t.upgrade().is_some_and(|t| Arc::ptr_eq(&t, thread)))
    }

    fn remove_handle(&mut self, handle_value: HandleValue) -> ZxResult<Handle> {
        let (handle, queue) = self
            .handles
            .remove(&handle_value)
            .ok_or(ZxError::BAD_HANDLE)?;
        // INV-PROCESS-4: the count is decremented exactly when the
        // handle leaves the table. Race-free form: this handle's
        // existence holds one reference, so the count must be
        // positive before the decrement — a zero here means an
        // unpaired decrement (review finding on #891).
        inv!(
            handle.object.handle_count() >= 1,
            "INV-PROCESS-4: dec_handle_count on a zero count"
        );
        handle.object.dec_handle_count();
        for sender in queue {
            let _ = sender.send(());
        }
        Ok(handle)
    }

    /// Remove a handle for transfer (e.g. channel_write).
    ///
    /// Unlike `remove_handle`, this does NOT fire cancel tokens and
    /// does NOT decrement the handle count. The handle is "in transit"
    /// — it has left this process's handle table but will be added to
    /// another process's handle table (or closed if the channel is
    /// destroyed with unread messages).
    ///
    /// Matches Fuchsia semantics where writing a handle into a channel
    /// does not cancel waits on that handle.
    fn remove_handle_for_transfer(
        &mut self,
        handle_value: HandleValue,
    ) -> ZxResult<(Handle, Vec<Sender<()>>)> {
        let (handle, queue) = self
            .handles
            .remove(&handle_value)
            .ok_or(ZxError::BAD_HANDLE)?;
        // Do NOT dec_handle_count — the handle is in transit, not closed.
        // Do NOT fire cancel tokens — waits remain valid while in transit.
        // Return the cancel senders so they can be stored in the
        // MessagePacket and fired on channel_read.
        Ok((handle, queue))
    }

    /// Add a handle received via transfer.
    ///
    /// Unlike `add_handle`, this does NOT increment handle count because
    /// the count was not decremented when removed for transfer.
    fn add_handle_for_transfer(&mut self, handle: Handle) -> HandleValue {
        let key = (self.max_handle_id << 2) | 0x3u32;
        info!("add handle (transfer): {:#x}, {:?}", key, handle.object);
        self.max_handle_id += 1;
        // Do NOT inc_handle_count — preserving the count from before transfer.
        self.handles.insert(key, (handle, Vec::new()));
        key
    }

    /// Clear all handles, decrementing each object's handle count.
    /// Returns objects that need on_zero_handles (caller must invoke
    /// them after releasing ProcessInner's lock).
    fn clear_handles(&mut self) -> Vec<Arc<dyn KernelObject>> {
        let mut zero_handles = Vec::new();
        for (handle, _) in self.handles.values() {
            handle.object.dec_handle_count();
            if handle.object.handle_count() == 0 {
                zero_handles.push(handle.object.clone());
            }
        }
        self.handles.clear();
        zero_handles
    }

    fn get_cancel_token(&mut self, handle_value: HandleValue) -> ZxResult<Receiver<()>> {
        let (_, queue) = self
            .handles
            .get_mut(&handle_value)
            .ok_or(ZxError::BAD_HANDLE)?;
        let (sender, receiver) = oneshot::channel();
        queue.push(sender);
        Ok(receiver)
    }

    fn get_handle(&mut self, handle_value: HandleValue) -> ZxResult<Handle> {
        let (handle, _) = self.handles.get(&handle_value).ok_or(ZxError::BAD_HANDLE)?;
        Ok(handle.clone())
    }
}

// ProcessInfo is defined in zircon-abi and re-exported via task mod.rs.
pub use zircon_abi::types::ProcessInfo;

/// Map kernel object type name to Fuchsia `zx_obj_type_t` numeric value.
fn obj_type_num(type_name: &str) -> u32 {
    match type_name {
        "Process" => 1,
        "Thread" => 2,
        "VmObject" => 3,
        "Channel" => 4,
        "Event" => 5,
        "Port" => 6,
        "Interrupt" => 9,
        "Log" | "DebugLog" => 12,
        "Socket" => 14,
        "Resource" => 15,
        "EventPair" => 16,
        "Job" => 17,
        "VmAddressRegion" => 18,
        "Fifo" => 19,
        "BusTransactionInitiator" => 24,
        "Timer" => 22,
        "Stream" => 31,
        "Clock" => 30,
        "ExceptionObject" => 29,
        _ => 0, // ZX_OBJ_TYPE_NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::KernelObject;
    use crate::task::*;

    #[test]
    fn create() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        assert_eq!(proc.related_koid(), root_job.id());
        assert!(Arc::ptr_eq(&root_job, &proc.job()));
        Process::exit(&proc, 0);
    }

    #[test]
    fn handle() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let handle = Handle::new(proc.clone(), Rights::DEFAULT_PROCESS);

        let handle_value = proc.add_handle(handle);
        let _info = proc.get_handle_info(handle_value).unwrap();

        // getting object should success
        let object: Arc<Process> = proc
            .get_object_with_rights(handle_value, Rights::DEFAULT_PROCESS)
            .expect("failed to get object");
        assert!(Arc::ptr_eq(&object, &proc));

        let (object, rights) = proc
            .get_object_and_rights::<Process>(handle_value)
            .expect("failed to get object");
        assert!(Arc::ptr_eq(&object, &proc));
        assert_eq!(rights, Rights::DEFAULT_PROCESS);

        // getting object with an extra rights should fail.
        assert_eq!(
            proc.get_object_with_rights::<Process>(handle_value, Rights::MANAGE_JOB)
                .err(),
            Some(ZxError::ACCESS_DENIED)
        );

        // getting object with invalid type should fail.
        assert_eq!(
            proc.get_object_with_rights::<Job>(handle_value, Rights::DEFAULT_PROCESS)
                .err(),
            Some(ZxError::WRONG_TYPE)
        );

        proc.remove_handle(handle_value).unwrap();

        // getting object with invalid handle should fail.
        assert_eq!(
            proc.get_object_with_rights::<Process>(handle_value, Rights::DEFAULT_PROCESS)
                .err(),
            Some(ZxError::BAD_HANDLE)
        );

        let handle1 = Handle::new(proc.clone(), Rights::DEFAULT_PROCESS);
        let handle2 = Handle::new(proc.clone(), Rights::DEFAULT_PROCESS);

        let handle_values = proc.add_handles(vec![handle1, handle2]);
        let object1: Arc<Process> = proc
            .get_object_with_rights(handle_values[0], Rights::DEFAULT_PROCESS)
            .expect("failed to get object");
        assert!(Arc::ptr_eq(&object1, &proc));

        proc.remove_handles(&handle_values).unwrap();
        assert_eq!(
            proc.get_object_with_rights::<Process>(handle_values[0], Rights::DEFAULT_PROCESS)
                .err(),
            Some(ZxError::BAD_HANDLE)
        );
        Process::exit(&proc, 0);
    }

    #[test]
    fn handle_duplicate() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        // duplicate non-exist handle should fail.
        assert_eq!(
            proc.dup_handle_operating_rights(0, |_| Ok(Rights::empty())),
            Err(ZxError::BAD_HANDLE)
        );

        // duplicate handle with the same rights.
        let rights = Rights::DUPLICATE;
        let handle_value = proc.add_handle(Handle::new(proc.clone(), rights));
        let new_handle_value = proc.dup_handle_operating_rights(handle_value, Ok).unwrap();
        assert_eq!(proc.get_handle(new_handle_value).unwrap().rights, rights);

        // duplicate handle with subset rights.
        let new_handle_value = proc
            .dup_handle_operating_rights(handle_value, |_| Ok(Rights::empty()))
            .unwrap();
        assert_eq!(
            proc.get_handle(new_handle_value).unwrap().rights,
            Rights::empty()
        );

        // duplicate handle which does not have `Rights::DUPLICATE` should fail.
        let handle_value = proc.add_handle(Handle::new(proc.clone(), Rights::empty()));
        assert_eq!(
            proc.dup_handle_operating_rights(handle_value, |handle_rights| {
                if !handle_rights.contains(Rights::DUPLICATE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                Ok(handle_rights)
            }),
            Err(ZxError::ACCESS_DENIED)
        );
        // Clean up self-referential handles to avoid aspace ID leak.
        Process::exit(&proc, 0);
    }

    #[test]
    fn handle_replace() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        // Add a handle with DUPLICATE + READ rights.
        let original_rights = Rights::DUPLICATE | Rights::READ;
        let handle_value = proc.add_handle(Handle::new(proc.clone(), original_rights));

        // Duplicate with reduced rights (READ only).
        let reduced_rights = Rights::READ;
        let new_handle_value = proc
            .dup_handle_operating_rights(handle_value, |_| Ok(reduced_rights))
            .unwrap();

        // Verify the new handle has the reduced rights.
        assert_eq!(
            proc.get_handle(new_handle_value).unwrap().rights,
            reduced_rights
        );

        // Remove the original handle (simulating replace behavior).
        proc.remove_handle(handle_value).unwrap();

        // The old handle should now be gone.
        assert_eq!(
            proc.get_handle(handle_value).err(),
            Some(ZxError::BAD_HANDLE)
        );

        // The new handle should still be valid with reduced rights.
        let handle = proc.get_handle(new_handle_value).unwrap();
        assert_eq!(handle.rights, reduced_rights);

        // The new handle should reference the same object.
        let object: Arc<Process> = handle
            .object
            .downcast_arc::<Process>()
            .expect("wrong object type");
        assert!(Arc::ptr_eq(&object, &proc));
        // Clean up self-referential handles to avoid aspace ID leak.
        Process::exit(&proc, 0);
    }

    #[test]
    fn get_child() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        assert_eq!(proc.get_child(thread.id()).unwrap().id(), thread.id());
        assert_eq!(proc.get_child(proc.id()).err(), Some(ZxError::NOT_FOUND));

        let thread1 = Thread::create(&proc, "thread1").expect("failed to create thread");
        assert_eq!(proc.thread_ids(), vec![thread.id(), thread1.id()]);
        Process::exit(&proc, 0);
    }

    #[test]
    fn properties() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        proc.set_debug_addr(123);
        assert_eq!(proc.get_debug_addr(), 123);

        proc.set_dyn_break_on_load(2);
        assert_eq!(proc.get_dyn_break_on_load(), 2);
        Process::exit(&proc, 0);
    }

    #[test]
    fn exit() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let info = proc.get_info();
        assert_eq!(info.flags, 0);
        assert_eq!(info.return_code, 0);

        Process::exit(&proc, 666);
        let info = proc.get_info();
        assert_eq!(
            info.flags,
            zircon_abi::types::ZX_INFO_PROCESS_FLAG_STARTED
                | zircon_abi::types::ZX_INFO_PROCESS_FLAG_EXITED
        );
        assert_eq!(info.return_code, 666);
        assert_eq!(thread.state(), ThreadState::Dying);
        // TODO: when is the thread dead?

        assert_eq!(
            Thread::create(&proc, "thread1").err(),
            Some(ZxError::BAD_STATE)
        );
    }

    #[test]
    fn contains_thread() {
        let root_job = Job::new_parentless_job();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let proc1 = Process::create(&root_job, "proc1").expect("failed to create process");
        let thread1 = Thread::create(&proc1, "thread1").expect("failed to create thread");

        let inner = proc.inner.lock();
        assert!(inner.contains_thread(&thread) && !inner.contains_thread(&thread1));
        drop(inner);
        Process::exit(&proc, 0);
        Process::exit(&proc1, 0);
    }

    #[test]
    fn check_policy() {
        let root_job = Job::new_parentless_job();
        let policy1 = BasicPolicy {
            condition: PolicyCondition::BadHandle,
            action: PolicyAction::Allow,
        };
        let policy2 = BasicPolicy {
            condition: PolicyCondition::NewChannel,
            action: PolicyAction::Deny,
        };

        assert!(root_job
            .set_policy_basic(SetPolicyOptions::Absolute, &[policy1, policy2])
            .is_ok());
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        assert!(Process::check_policy(&proc, PolicyCondition::BadHandle).is_ok());
        assert!(Process::check_policy(&proc, PolicyCondition::NewProcess).is_ok());
        assert_eq!(
            Process::check_policy(&proc, PolicyCondition::NewChannel).err(),
            Some(ZxError::ACCESS_DENIED)
        );

        let _job = root_job.create_child().unwrap();
        assert_eq!(
            root_job
                .set_policy_basic(SetPolicyOptions::Absolute, &[policy1, policy2])
                .err(),
            Some(ZxError::BAD_STATE)
        );
        Process::exit(&proc, 0);
    }
}

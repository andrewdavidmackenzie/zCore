use crate::context::{Context as ExecuterContext, ContextData};
use alloc::alloc::{Allocator, Global, Layout};
use core::pin::Pin;
use {
    alloc::boxed::Box,
    alloc::sync::Arc,
    core::ptr::NonNull,
    core::task::{Context, Poll},
};

use crate::arch::executor_entry;
use crate::task_collection::TaskCollection;
use crate::ThreadSlotVal;

#[derive(Debug, PartialEq, Eq)]
enum ExecutorState {
    STRONG,
    WEAK, // dropped after executing one future
    KILLED,
    UNUSED,
}

pub struct Executor {
    id: usize,
    task_collection: Arc<TaskCollection>,
    stack_base: usize,
    pub context: ExecuterContext,
    #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
    context_data: ContextData,
    task_id: usize,
    state: ExecutorState,
    /// #909: set by `abandon_current_poll` before the no-save switch
    /// to the runtime context. The faulted poll's frames must never
    /// be resumed: `run_until_idle` retires the executor instead of
    /// downgrading it to a weak executor (which the weak loop would
    /// resume at a context pointing into the consumed stack).
    abandoned: core::sync::atomic::AtomicBool,
    /// #1062: the current-thread slot value frozen with this stack at
    /// its last `sched_yield`. A coroutine switch freezes the whole
    /// kernel stack; without restoring the slot at resume, syscalls
    /// that continue after a resume run with an EMPTY slot, so
    /// `try_handle_page_fault` cannot demand-page their user buffers
    /// and guarded user copies abort with a spurious error (observed:
    /// fsl::GetKoids returning ZX_KOID_INVALID for a valid handle,
    /// killing the Flatland display link).
    saved_thread_slot: spin::Mutex<ThreadSlotVal>,
    /// #1082: whether `stack_base` came from the dedicated stack
    /// arena (true) or the global heap (false — libos / arena
    /// exhausted). Drop must return it the same way it came.
    stack_from_arena: bool,
}

/// Executor coroutine stack size (128 KiB).
const STACK_SIZE: usize = 512 * 1024;
const STACK_LAYOUT: Layout = Layout::new::<[u8; STACK_SIZE]>();

fn executor_alloc_id() -> usize {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static EXECUTOR_ID: AtomicUsize = AtomicUsize::new(1);
    EXECUTOR_ID.fetch_add(1, Ordering::SeqCst)
}

impl Executor {
    pub fn new(task_collection: Arc<TaskCollection>) -> Pin<Box<Self>> {
        // #1082: stacks come from the dedicated arena when the HAL
        // registered one — never aliasing heap allocations. Fall back
        // to the heap (previous behavior) only when unregistered or
        // exhausted.
        let (stack_base, stack_from_arena) = match crate::stack_alloc(STACK_SIZE) {
            0 => {
                let stack: NonNull<u8> = Global
                    .allocate(STACK_LAYOUT)
                    .expect("Alloction Stack Failed.")
                    .cast();
                (stack.as_ptr() as usize, false)
            }
            base => (base, true),
        };
        let mut pin_executor = Pin::new(Box::new(Executor {
            id: executor_alloc_id(),
            task_collection,
            stack_base,
            context: ExecuterContext::default(),
            #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
            context_data: ContextData::default(),
            task_id: 0,
            state: ExecutorState::UNUSED,
            abandoned: core::sync::atomic::AtomicBool::new(false),
            saved_thread_slot: spin::Mutex::new(None),
            stack_from_arena,
        }));

        pin_executor.init_stack_and_context();

        trace!(
            "Executor::new: stack_base={:#x}, stack_top(ctx)={:#x}, pc={:#x}, ttbr0={:#x}",
            pin_executor.stack_base,
            pin_executor.context.get_sp(),
            pin_executor.context.get_pc(),
            pin_executor.context.get_pgbr(),
        );
        pin_executor
    }

    // stack layout: [executor_addr | context ]
    fn init_stack_and_context(&mut self) {
        let mut stack_top = self.stack_base + STACK_SIZE;
        let self_addr = self as *const Self as usize;
        // Push executor address AND maintain 16-byte SP alignment
        // (AArch64 calling convention requires 16-byte aligned SP).
        // push_stack subtracts 8 bytes for one usize, so we push a
        // padding word first, then the real value — keeping SP aligned.
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: stack_top is usize-aligned and the stack was
            // sized for the full initial frame (see new_executor).
            stack_top = unsafe { push_stack(stack_top, 0usize) }; // padding
        }
        // SAFETY: same initial-frame sizing; one usize below top.
        stack_top = unsafe { push_stack(stack_top, self_addr) };
        #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
        {
            self.context_data = ContextData::new(
                executor_entry as *const () as usize,
                stack_top,
                crate::arch::pg_base_register(),
            );
            self.context
                .set_context(&self.context_data as *const _ as usize);
        }
        #[cfg(target_arch = "x86_64")]
        {
            let context_data = ContextData::new(
                executor_entry as *const () as usize,
                stack_top,
                crate::arch::pg_base_register(),
            );
            // SAFETY: stack_top is ContextData-aligned (16) and the
            // stack was sized for the frame plus ContextData.
            stack_top = unsafe { push_stack(stack_top, context_data) };
            self.context.set_context(stack_top);
        }
    }

    pub fn run(&mut self) {
        loop {
            // Shutdown handoff: once a runner future has completed and
            // requested shutdown, return control to the runtime so
            // run_until_idle can observe it. Without this, an executor
            // whose collection still holds parked tasks that never
            // finish parks in WFI and shutdown hangs with the suite
            // fully completed (the aarch64 rust-tests "freeze": every
            // module ran, the exit code was never taken).
            //
            // TODO(test): no direct regression test — the invariant
            // ("shutdown is observed even with parked tasks left")
            // needs a QEMU suite whose runner parks tasks then exits;
            // every rust-tests/product run exercises it today (the
            // lane hanging here IS the regression signal) — see the
            // #976 audit and #1032.
            if crate::runtime::shutdown_requested() {
                return;
            }
            // #943: the deferred-callback drain (see the poll path
            // and the idle branch below) must NOT run here, before the
            // task pick. Its callbacks contend kernel locks held by
            // parked tasks; draining before every pick let a contended
            // drain park each fresh strong executor before it could
            // dispatch the lock holder — first starving take_task
            // entirely (the `[frozen] scan#K weak=0` wedges), then,
            // once kernel-work parks demote, exhausting the executor
            // stack pool (`Alloction Stack Failed`).
            let task_info = self.task_collection.take_task();
            // Work stealing: idle CPUs steal tasks from busy CPUs.
            // Stolen tasks are re-inserted into the local task collection
            // with new waker pages, so the next poll() updates wakers.
            if let Some((key, task, waker_ref, droper)) = task_info {
                let waker_ref = Arc::new(waker_ref);
                let waker = woke::waker_ref(&waker_ref);
                let mut cx = Context::from_waker(&waker);
                waker_ref.mark_borrowed(true);
                self.task_id = task.id();
                crate::cpu_stats(crate::arch::cpu_id() as usize)
                    .last_polled_task
                    .store(task.id() as u64, core::sync::atomic::Ordering::Relaxed);
                let ret = task.poll(&mut cx);
                self.task_id = 0;
                crate::cpu_stats(crate::arch::cpu_id() as usize)
                    .last_polled_task
                    .store(0, core::sync::atomic::Ordering::Relaxed);
                waker_ref.mark_borrowed(false);
                match ret {
                    Poll::Ready(()) => {
                        debug!("task over id = {}", task.id());
                        droper.drop_by_ref();
                    }
                    Poll::Pending => {
                        // If the task yielded voluntarily, store the key
                        // so take_task can re-queue it AFTER scanning
                        // new notifications (fairness: new tasks first).
                        if crate::take_yield_pending() {
                            crate::cpu_stats(crate::arch::cpu_id() as usize)
                                .yields
                                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                            self.task_collection.set_pending_yield(key);
                        }
                    }
                };
                if let ExecutorState::WEAK = self.state {
                    self.state = ExecutorState::KILLED;
                    return;
                }
                // #943: count the dispatch for run_until_idle's
                // ping-pong detector — a dispatched round is progress;
                // only no-dispatch park streaks may demote.
                crate::runtime::note_dispatch();
                // #523/#829 deferred-wake drain, AFTER the dispatch:
                // timer callbacks defer their wakes (they must never
                // wake inline — the IRQ-context waker/IPI ABBA behind
                // the core-tests system freeze); the HAL-registered
                // drain applies them in task context, once per loop
                // iteration (hot while tasks run, timer-tick rate
                // while idle — the #955 interrupt-drain task's own
                // sleep wake arrives this way).
                crate::runtime::run_deferred_drain();
                // #943 review: a drain-context park demoted this
                // executor; after the (resumed) drain returns, a WEAK
                // executor must retire like the poll paths do —
                // otherwise it loops the halt dance forever, staying
                // in weak_executors (the idle-CPU spin + retained
                // stack: only a completed poll or this check kills a
                // weak executor).
                if let ExecutorState::WEAK = self.state {
                    self.state = ExecutorState::KILLED;
                    return;
                }
            } else {
                // #523/#829 deferred-wake drain, idle-path position:
                // with the queue empty, drain before the halt dance so
                // a tick-woken CPU applies pending wakes. A contended
                // drain parks here with task_id == 0 and not-yet-
                // halted — exactly the kernel-work park class that
                // run_until_idle's throttled demote covers: after a
                // bounded no-dispatch streak it demotes, the fresh
                // strong executor dispatches tasks (the lock holder
                // gets polled), and the weak-resume loop returns to
                // the parked drain.
                crate::runtime::run_deferred_drain();
                // #943 review: same retirement as the poll-path drain
                // above — a resumed drain-owner that was demoted must
                // not re-enter the halt dance.
                if let ExecutorState::WEAK = self.state {
                    self.state = ExecutorState::KILLED;
                    return;
                }
                // #523 lost-wake-safe halt dance: mark this CPU
                // halted BEFORE the final pre-halt scan. A wake
                // racing this window either sees halted=true and
                // sends the IPI (breaking the hlt below), or its
                // notified bit is found by the scan itself.
                //
                // TODO(test): covered indirectly — the QEMU
                // park/wake stress (zircon-tests bringup_residuals,
                // #1117) hammers the exact race window this dance
                // closes; a direct test would need to pin the
                // interleaving, which the stress's N×R rounds do
                // statistically. See #976/#1032.
                crate::set_cpu_halted(self.task_collection_cpu(), true);
                // Before going idle, do one more take_task() to catch
                // notifications that arrived during the previous task's
                // poll (the generator's page scan may have passed the
                // notified page before the notification arrived).
                let retry = self.task_collection.take_task();
                if retry.is_some() {
                    crate::set_cpu_halted(self.task_collection_cpu(), false);
                    let (retry_key, task, waker_ref, droper) = retry.unwrap();
                    let waker_ref = Arc::new(waker_ref);
                    let waker = woke::waker_ref(&waker_ref);
                    let mut cx = Context::from_waker(&waker);
                    waker_ref.mark_borrowed(true);
                    self.task_id = task.id();
                    crate::cpu_stats(crate::arch::cpu_id() as usize)
                        .last_polled_task
                        .store(task.id() as u64, core::sync::atomic::Ordering::Relaxed);
                    let ret = task.poll(&mut cx);
                    self.task_id = 0;
                    crate::cpu_stats(crate::arch::cpu_id() as usize)
                        .last_polled_task
                        .store(0, core::sync::atomic::Ordering::Relaxed);
                    waker_ref.mark_borrowed(false);
                    match ret {
                        Poll::Ready(()) => {
                            droper.drop_by_ref();
                        }
                        Poll::Pending => {
                            if crate::take_yield_pending() {
                                self.task_collection.set_pending_yield(retry_key);
                            }
                        }
                    };
                    if let ExecutorState::WEAK = self.state {
                        self.state = ExecutorState::KILLED;
                        return;
                    }
                    // #943: this round dispatched a task too.
                    crate::runtime::note_dispatch();
                    continue;
                }
                // #1045 lost-wake fix: the retry scan above defers-and-
                // restores bits that arrived for mid-poll (borrowed)
                // slots. If the borrowing poll has since returned, those
                // restored bits are actionable — halting now would strand
                // the waiter permanently (its oneshot handler is already
                // consumed). Loop instead of halting so the next scan
                // dispatches them.
                if self.task_collection.has_actionable_notifications() {
                    crate::set_cpu_halted(self.task_collection_cpu(), false);
                    continue;
                }

                let runtime = crate::runtime::get_current_runtime();
                let task_num = runtime.task_num();
                let weak_executor = runtime.weak_executor_num();
                drop(runtime);
                if task_num == 0 {
                    crate::runtime::sched_yield();
                    // #943 review: the halt-dance flag must not
                    // outlive the yield exit — a stale `halted` on the
                    // next idle iteration would misclassify that
                    // iteration's drain park as an idle halt park and
                    // hide it from the demote throttle.
                    crate::set_cpu_halted(self.task_collection_cpu(), false);
                } else if weak_executor != 0 {
                    crate::runtime::sched_yield();
                    crate::set_cpu_halted(self.task_collection_cpu(), false);
                } else {
                    // Work stealing: steal a task from another CPU's
                    // collection. The migration is atomic with respect
                    // to the waker system (see TaskCollection::steal_into).
                    // Only default-priority tasks are migrated; all other
                    // priorities stay on their source CPU.
                    if let Some(tc) = crate::runtime::local_task_collection() {
                        if crate::runtime::steal_task_from_other_cpu_into(tc).is_some() {
                            crate::cpu_stats(crate::arch::cpu_id() as usize)
                                .stolen_tasks
                                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                            // #943 review: leaving the halt dance via
                            // the steal exit — clear the flag (same
                            // rationale as the yield exits above).
                            crate::set_cpu_halted(self.task_collection_cpu(), false);
                            continue;
                        }
                    }
                    crate::arch::wait_for_interrupt();
                    // Woke from hlt (interrupt or spurious): no
                    // longer halted — wakes may IPI us again.
                    crate::set_cpu_halted(self.task_collection_cpu(), false);
                }
            }
        }
    }

    /// #523: the CPU id owning this executor's task collection (for
    /// the halted-flag dance around WFI).
    fn task_collection_cpu(&self) -> u8 {
        crate::arch::cpu_id()
    }

    // Whether a future is currently running.
    // When a supervisor timer interrupt occurs while the executor is
    // running a future, the future has timed out and we need to switch
    // to another executor to run other futures.
    pub fn is_running_future(&self) -> bool {
        self.task_id != 0
    }

    pub fn killed(&self) -> bool {
        self.state == ExecutorState::KILLED
    }

    /// #909: mark this executor as abandoned by a kernel-trap fatal
    /// path (`abandon_current_poll`). `run_until_idle` retires it
    /// (never resumes it) instead of downgrading it to weak.
    pub fn mark_abandoned(&self) {
        self.abandoned
            .store(true, core::sync::atomic::Ordering::Release);
    }

    /// #909: whether this executor was abandoned mid-poll.
    pub fn is_abandoned(&self) -> bool {
        self.abandoned.load(core::sync::atomic::Ordering::Acquire)
    }

    pub fn mark_weak(&mut self) {
        self.state = ExecutorState::WEAK;
    }

    /// #909: mark this executor KILLED — the weak-list retain drops
    /// it (freeing its stack) and the resume loop skips it.
    pub fn mark_killed(&mut self) {
        self.state = ExecutorState::KILLED;
    }

    pub fn id(&self) -> usize {
        self.id
    }

    /// #1062: freeze the current-thread slot value with this
    /// executor's stack (called from `sched_yield` before the
    /// switch-out).
    pub fn set_saved_thread_slot(&self, v: ThreadSlotVal) {
        *self.saved_thread_slot.lock() = v;
    }

    /// #1062: the slot value frozen at the last `sched_yield`
    /// (restored when this stack resumes).
    pub fn saved_thread_slot(&self) -> ThreadSlotVal {
        self.saved_thread_slot.lock().clone()
    }

    pub fn task_id(&self) -> usize {
        self.task_id
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        if self.stack_from_arena && crate::stack_dealloc(self.stack_base, STACK_SIZE) {
            return;
        }
        // SAFETY: `stack_base` was allocated with exactly
        // `STACK_LAYOUT` from `Global` in `new_executor`, and is
        // non-null by the allocator contract.
        unsafe {
            let stack = NonNull::<u8>::new_unchecked(self.stack_base as *mut u8);
            Global.deallocate(stack, STACK_LAYOUT);
        }
    }
}

unsafe impl Send for Executor {}
unsafe impl Sync for Executor {}

/// # Safety
///
/// `stack_top` must be `align_of::<T>()`-aligned and at least
/// `size_of::<T>()` above the stack's low bound — the caller (the
/// executor constructor) sizes the stack for the full initial frame.
pub unsafe fn push_stack<T>(stack_top: usize, val: T) -> usize {
    let stack_top = (stack_top as *mut T).sub(1);
    *stack_top = val;
    stack_top as _
}

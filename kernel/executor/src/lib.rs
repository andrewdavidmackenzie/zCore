#![cfg_attr(not(feature = "libos"), no_std)]
#![feature(allocator_api)]
#![feature(get_mut_unchecked)]
// some interfaces is still under developing
#![allow(dead_code)]
// #1093: the workspace lint policy (warnings = deny, CI.md) surfaced
// ~20 pre-existing clippy::all lints in this crate. They are style
// debt, not bugs — waived here so the policy can land without
// touching scheduler internals; cleanup tracked separately.
// - upper_case_acronyms: STRONG/WEAK/KILLED/UNUSED signal bits are
//   named after the Zircon signal definitions they implement.
// - borrow_interior_mutable_const: the declare_count_helper statics
//   and Lazy-style per-CPU slots are intentional interior mutability.
// - needless_range_loop: several sched scans index multiple
//   collections in lockstep; the indexed form is the clear one.
#![allow(
    clippy::upper_case_acronyms,
    clippy::borrow_interior_mutable_const,
    clippy::declare_interior_mutable_const,
    clippy::needless_range_loop,
    clippy::crate_in_macro_def,
    clippy::unnecessary_unwrap,
    clippy::manual_is_multiple_of,
    clippy::option_map_or_none
)]

cfg_if::cfg_if! {
  if #[cfg(target_arch = "x86_64")] {
      #[path = "arch/x86_64/mod.rs"]
      #[macro_use]
      mod arch;
  } else if #[cfg(target_arch = "riscv64")] {
      #[path = "arch/riscv64/mod.rs"]
      #[macro_use]
      mod arch;
  } else if #[cfg(target_arch = "aarch64")] {
      #[path = "arch/aarch64/mod.rs"]
      #[macro_use]
      mod arch;
  }
}

// In no_std mode, alloc is an explicit extern crate.
// In std mode (libos), alloc is re-exported from std and
// available implicitly, but `extern crate alloc` is still
// valid and required for uniform `alloc::` paths.
extern crate alloc;
#[macro_use]
extern crate log;

cfg_if::cfg_if! {
    if #[cfg(feature = "sched-fair")] {
        #[path = "sched/fair.rs"]
        pub mod sched;
    } else {
        #[path = "sched/priority.rs"]
        pub mod sched;
    }
}

mod context;
mod executor;
pub mod future;
pub mod lock_order;

/// Crate-root re-exports for the most common executor operations.
pub use future::{preempt_yield, yield_now};
mod runtime;
pub mod task_collection;
mod waker_page;

/// #1103/#1146 diagnostics for other crates (the periodic
/// [leakdiag] line): (stale_waker_ops, discarded_dropped_wakes).
/// `stale_waker_ops` counts waker operations rejected by the slot
/// generation check — leaked clones of a previous slot occupant
/// still firing, each naming a registration site that outlives its
/// task. `discarded_dropped_wakes` counts wakes eaten by a dropped
/// bit. Both must be 0 on a healthy kernel.
pub fn waker_page_stats() -> (u64, u64) {
    (
        waker_page::stale_waker_ops(),
        waker_page::discarded_dropped_wakes(),
    )
}

// ── Per-CPU scheduler statistics ────────────────────────────────────

use core::sync::atomic::{AtomicU64, Ordering};

/// Per-CPU scheduler statistics, updated atomically.
pub struct CpuSchedStats {
    /// Number of context switches on this CPU.
    pub context_switches: AtomicU64,
    /// Number of times the timer caused a reschedule.
    pub reschedules: AtomicU64,
    /// Number of preemptions (timer interrupt during task execution).
    pub preempts: AtomicU64,
    /// Number of voluntary yields.
    pub yields: AtomicU64,
    /// Number of tasks stolen from other CPUs.
    pub stolen_tasks: AtomicU64,
    /// #943 watchdog: the task id currently being polled on this CPU
    /// (0 = none). Mirrored from `Executor::run` so the timer-path
    /// watchdog can read it lock-free from IRQ context.
    pub last_polled_task: AtomicU64,
    /// #943 watchdog: this CPU's runtime weak-executor count —
    /// demoted executors may hold kernel locks, so a frozen CPU with
    /// weak executors parked is the mode-A signature.
    pub weak_executors: AtomicU64,
}

impl CpuSchedStats {
    const fn new() -> Self {
        Self {
            context_switches: AtomicU64::new(0),
            reschedules: AtomicU64::new(0),
            preempts: AtomicU64::new(0),
            yields: AtomicU64::new(0),
            stolen_tasks: AtomicU64::new(0),
            last_polled_task: AtomicU64::new(0),
            weak_executors: AtomicU64::new(0),
        }
    }
}

static CPU_STATS: [CpuSchedStats; 64] = {
    const INIT: CpuSchedStats = CpuSchedStats::new();
    [INIT; 64]
};

/// Get the scheduler stats for a CPU.
pub fn cpu_stats(cpu_id: usize) -> &'static CpuSchedStats {
    &CPU_STATS[cpu_id.min(63)]
}

/// Per-CPU yield-pending flag. Set by PreemptYieldFuture::poll,
/// consumed by Executor::run after polling a task. Using per-CPU
/// storage avoids SMP races where a different CPU's executor could
/// consume the flag.
///
/// Index by CPU ID (max 64 CPUs). On single-CPU systems, only [0] is used.
/// #523 hang-hunt: wake→dispatch latency buckets (TSC-derived ns).
pub static DISPATCH_FAST_10US: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
pub static DISPATCH_FAST_100US: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
pub static DISPATCH_SLOW_1MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static DISPATCH_SLOW_10MS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
pub static DISPATCH_SLOW_INF: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static YIELD_PENDING: [core::sync::atomic::AtomicBool; 64] = {
    const FALSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    [FALSE; 64]
};

/// Set the yield-pending flag for the current CPU.
pub fn set_yield_pending() {
    let cpu = arch::cpu_id() as usize;
    if cpu < 64 {
        YIELD_PENDING[cpu].store(true, core::sync::atomic::Ordering::Release);
    }
}

/// Check and clear the yield-pending flag for the current CPU.
pub fn take_yield_pending() -> bool {
    let cpu = arch::cpu_id() as usize;
    if cpu < 64 {
        YIELD_PENDING[cpu].swap(false, core::sync::atomic::Ordering::Acquire)
    } else {
        false
    }
}

/// Per-CPU preemption-pending flag.
///
/// Set by the timer interrupt handler to indicate the current task's
/// time quantum has expired. The syscall return path checks this flag
/// and yields only when set, matching Fuchsia's lazy preemption model
/// where syscalls return directly to userspace unless a timer interrupt
/// has requested a reschedule.
static PREEMPT_PENDING: [core::sync::atomic::AtomicBool; 64] = {
    const FALSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    [FALSE; 64]
};

/// Set preemption-pending for the current CPU (called from timer IRQ).
pub fn set_preempt_pending() {
    let cpu = arch::cpu_id() as usize;
    if cpu < 64 {
        PREEMPT_PENDING[cpu].store(true, core::sync::atomic::Ordering::Release);
    }
}

/// Check and clear preemption-pending for the current CPU.
pub fn take_preempt_pending() -> bool {
    let cpu = arch::cpu_id() as usize;
    if cpu < 64 {
        PREEMPT_PENDING[cpu].swap(false, core::sync::atomic::Ordering::Acquire)
    } else {
        false
    }
}

pub use runtime::{
    abandon_current_poll, change_task_priority, force_wake_task, handle_timeout, init_runtimes,
    is_cpu_online, lost_wake_sweep_once, mark_cpu_online, note_task_retry, request_shutdown,
    run_until_idle, sched_yield, set_deferred_drain_fn, set_task_label, set_task_wait,
    set_task_wait_obj, shutdown_requested, spawn, spawn_with_priority, touch_task_progress,
    watchdog_tick,
};

/// Save the kernel page table address for executor context creation.
/// Must be called once during boot before any timer preemption can
/// occur. On x86_64, this prevents new executors from inheriting a
/// user page table via CR3 during preemption.
#[cfg(target_arch = "x86_64")]
pub fn set_kernel_page_table(phys: usize) {
    arch::set_kernel_page_table(phys);
}

/// Cross-CPU wakeup callback type.
/// Called with the target CPU ID (APIC ID on x86_64) when a task on
/// a remote CPU is woken. The implementation should send an IPI to
/// break the target CPU out of HLT/WFI.
type WakeupFn = fn(cpu_id: u8);

/// Registered cross-CPU wakeup function. None until set by HAL init.
static WAKEUP_FN: spin::Once<WakeupFn> = spin::Once::new();

/// #523: per-CPU "in WFI/hlt" flags. Wakes skip the IPI when the
/// target CPU is running — the executor loop picks the notified bit
/// up at its next scan, and an IPI into a busy CPU saves nothing
/// (dispatch happens at the next loop iteration either way). Under
/// TCG each IPI costs a vCPU-thread kick + interrupt injection
/// (~50-100µs); channel ping-pong workloads issue thousands per
/// second.
static CPU_HALTED: [core::sync::atomic::AtomicBool; 64] = {
    const FALSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    [FALSE; 64]
};

/// Mark this CPU as entering WFI (called just BEFORE the final
/// pre-halt task scan, so a wake racing the flag still sends the IPI
/// or is found by that scan).
pub fn set_cpu_halted(cpu: u8, halted: bool) {
    if (cpu as usize) < 64 {
        CPU_HALTED[cpu as usize].store(halted, Ordering::Release);
    }
}

/// Whether the given CPU is currently halted in WFI.
pub fn is_cpu_halted(cpu: u8) -> bool {
    ((cpu as usize) < 64) && CPU_HALTED[cpu as usize].load(Ordering::Acquire)
}

/// Register the cross-CPU wakeup function. Called once during HAL
/// initialization after the IPI infrastructure is ready.
pub fn set_ipi_wakeup(f: WakeupFn) {
    WAKEUP_FN.call_once(|| f);
}

/// #1062: the per-CPU current-thread slot value, opaque to this
/// crate. Frozen with an executor's stack at `sched_yield` and
/// restored at its resume so that syscalls continuing after a
/// coroutine resume can still demand-page their user buffers
/// (`try_handle_page_fault` needs the thread to find the VMAR).
/// Without this, a syscall resumed after a mid-poll KernelMutex
/// yield ran with an EMPTY slot: every guarded usercopy that touched
/// an unmapped page aborted with a spurious error (observed:
/// fsl::GetKoids returning ZX_KOID_INVALID for a valid handle,
/// killing the Flatland display link — the "reads-as-zeros"
/// corruption family in #1066/#1075's neighborhood).
pub type ThreadSlotVal = Option<alloc::sync::Arc<dyn core::any::Any + Send + Sync>>;

static TAKE_THREAD_SLOT_FN: spin::Once<fn() -> ThreadSlotVal> = spin::Once::new();
static SET_THREAD_SLOT_FN: spin::Once<fn(ThreadSlotVal)> = spin::Once::new();

/// Register the current-thread slot hooks (HAL init; first-writer-wins
/// like the other hooks). `take` returns and CLEARS this CPU's slot;
/// `set` installs a value into it.
pub fn set_thread_slot_hooks(take: fn() -> ThreadSlotVal, set: fn(ThreadSlotVal)) {
    TAKE_THREAD_SLOT_FN.call_once(|| take);
    SET_THREAD_SLOT_FN.call_once(|| set);
}

// #1082: executor stack hooks. Registered by the HAL when a dedicated
// stack arena exists (see hal-impl bitmap::stack_arena_alloc). When
// unregistered (libos, or arches without the arena), executors keep
// allocating stacks from the global heap — behavior unchanged.
static STACK_ALLOC_FN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static STACK_DEALLOC_FN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register the stack hooks (HAL init). `alloc(size)` returns a base
/// pointer or 0 (fall back to the heap); `dealloc(ptr, size)` returns
/// the slot (arena allocations only — heap-fallback frees go through
/// the global allocator at the call site).
pub fn set_stack_hooks(alloc: fn(usize) -> usize, dealloc: fn(usize, usize)) {
    STACK_ALLOC_FN.store(alloc as usize, core::sync::atomic::Ordering::Release);
    STACK_DEALLOC_FN.store(dealloc as usize, core::sync::atomic::Ordering::Release);
}

/// Try the stack arena first; 0 = caller should use the heap.
pub(crate) fn stack_alloc(size: usize) -> usize {
    let ptr = STACK_ALLOC_FN.load(core::sync::atomic::Ordering::Acquire);
    if ptr == 0 {
        return 0;
    }
    // SAFETY: registered by the HAL at boot from a valid `fn(usize)
    // -> usize` that lives for the kernel's lifetime.
    let f: fn(usize) -> usize = unsafe { core::mem::transmute(ptr) };
    f(size)
}

/// Return an arena stack slot (no-op for heap-fallback pointers).
pub(crate) fn stack_dealloc(base: usize, size: usize) -> bool {
    let ptr = STACK_DEALLOC_FN.load(core::sync::atomic::Ordering::Acquire);
    if ptr == 0 {
        return false;
    }
    // SAFETY: registered by the HAL at boot from a valid `fn(usize,
    // usize)` that lives for the kernel's lifetime.
    let f: fn(usize, usize) = unsafe { core::mem::transmute(ptr) };
    f(base, size);
    true
}

#[inline]
pub(crate) fn take_thread_slot() -> ThreadSlotVal {
    TAKE_THREAD_SLOT_FN.get().map_or(None, |f| f())
}

#[inline]
pub(crate) fn set_thread_slot(v: ThreadSlotVal) {
    if let Some(f) = SET_THREAD_SLOT_FN.get() {
        f(v);
    }
}

/// #523: pre-hlt hook (see arch::wait_for_interrupt): clears an
/// abandoned in-service local APIC interrupt before the CPU sleeps.
/// Registered by the HAL; 0 = none.
static PRE_HLT_FN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register the pre-hlt hook. Call once during HAL init.
pub fn set_pre_hlt_hook(f: fn()) {
    PRE_HLT_FN.store(f as usize, Ordering::Release);
}

/// Run the pre-hlt hook if registered (called from wait_for_interrupt).
#[inline]
pub(crate) fn run_pre_hlt_hook() {
    let hook = PRE_HLT_FN.load(Ordering::Acquire);
    if hook != 0 {
        // SAFETY: the pointer was registered from a valid `fn()`
        // (set_pre_hlt_hook stores a function item) that lives for
        // the kernel's lifetime.
        let f: fn() = unsafe { core::mem::transmute(hook) };
        f();
    }
}

/// Send a cross-CPU wakeup if the target CPU differs from the current
/// CPU. Called from `WakerRef::wake_by_ref()`.
pub(crate) fn ipi_wakeup(target_cpu: u8) {
    // Host tests never deliver IPIs (WAKEUP_FN is never registered),
    // and cpu_id() reads arch-specific system state that is an
    // illegal instruction in a host process (SIGILL on aarch64
    // macOS, observed in the executor unit tests). Skip the whole
    // path — same precedent as WakerPage::new_inner's cfg(test)
    // guard. cfg(test) is only set for this crate's own test binary;
    // kernel builds (bare and libos) are unaffected.
    if cfg!(test) {
        return;
    }
    let current = arch::cpu_id();
    if current != target_cpu {
        if let Some(f) = WAKEUP_FN.get() {
            // #523: ALWAYS send the IPI. A conditional variant (only
            // when the target is halted) has an uncloseable lost-wake
            // window: the wake lands while the target's executor is
            // mid-loop (flag clear, no IPI), the loop's scans have
            // already passed the notified bit, and the CPU parks —
            // with a dead timer (frozen-idle) nothing breaks it out.
            // The IPI costs ~50-100µs under TCG; losing it costs the
            // test suite. Correctness wins.
            f(target_cpu);
        }
    }
}

#[macro_export]
macro_rules! run_with_intr_saved_on {
    ($($statements:stmt)*) => {
        let enable = crate::arch::intr_get();
        if !enable {
          crate::arch::intr_on();
        }
        $($statements)*
        if !enable {
          crate::arch::intr_off();
        }
    };
}

#[macro_export]
macro_rules! run_with_intr_saved_off {
    ($($statements:stmt)*) => {
        let enable = crate::arch::intr_get();
        if enable {
            crate::arch::intr_off();
        }
        $($statements)*
        if enable {
            crate::arch::intr_on();
        }
    };
}

//! Thread spawning and per-CPU user-copy fault recovery.

use alloc::sync::Arc;
use core::{any::Any, future::Future};

use crate::{config::MAX_CORE_NUM, utils::PerCpuCell};

#[allow(clippy::declare_interior_mutable_const)]
const DEFAULT_THREAD: PerCpuCell<Option<Arc<dyn Any + Send + Sync>>> = PerCpuCell::new(None);

static CURRENT_THREAD: [PerCpuCell<Option<Arc<dyn Any + Send + Sync>>>; MAX_CORE_NUM] =
    [DEFAULT_THREAD; MAX_CORE_NUM];

// --- Fault-safe user copy recovery state ---
//
// When the kernel copies data to/from user memory, a bad user pointer
// can trigger a page fault. Instead of panicking, the fault handler
// checks `USER_COPY_ACTIVE`. If set, it stores the faulting address
// in `USER_COPY_FAULT_ADDR` and redirects the trap frame's PC to
// `USER_COPY_RECOVERY_PC` so execution resumes at a recovery point
// that returns an error to the syscall.

#[allow(clippy::declare_interior_mutable_const)]
const DEFAULT_BOOL: PerCpuCell<bool> = PerCpuCell::new(false);
#[allow(clippy::declare_interior_mutable_const)]
const DEFAULT_USIZE: PerCpuCell<usize> = PerCpuCell::new(0);

/// Whether the current CPU is inside a guarded user-copy region.
static USER_COPY_ACTIVE: [PerCpuCell<bool>; MAX_CORE_NUM] = [DEFAULT_BOOL; MAX_CORE_NUM];

/// Whether the current CPU is servicing a syscall entered from **user
/// mode** (via the trap handler). When set, user-buffer copies enforce
/// the user/kernel address-space split: kernel-half addresses are
/// rejected as invalid user pointers. In-kernel test code (the
/// baremetal-test runner) calls syscalls directly without a trap and
/// legitimately passes kernel addresses, so the check must not apply.
static USER_SYSCALL: [PerCpuCell<bool>; MAX_CORE_NUM] = [DEFAULT_BOOL; MAX_CORE_NUM];

/// Mark the start of a user-mode syscall on this CPU (called from the
/// user trap handler).
pub fn user_syscall_enter() {
    let idx = super::cpu::cpu_index();
    *USER_SYSCALL[idx].get_mut() = true;
}

/// Mark the end of a user-mode syscall on this CPU.
pub fn user_syscall_leave() {
    let idx = super::cpu::cpu_index();
    *USER_SYSCALL[idx].get_mut() = false;
}

/// Whether the current CPU is inside a user-mode syscall.
pub fn in_user_syscall() -> bool {
    let idx = super::cpu::cpu_index();
    *USER_SYSCALL[idx].get()
}

/// The PC to jump to when a user-copy fault occurs. Set before the
/// copy and read by the trap handler.
static USER_COPY_RECOVERY_PC: [PerCpuCell<usize>; MAX_CORE_NUM] = [DEFAULT_USIZE; MAX_CORE_NUM];

/// The faulting virtual address, filled in by the trap handler when
/// a user-copy fault occurs. Zero means no fault.
static USER_COPY_FAULT_ADDR: [PerCpuCell<usize>; MAX_CORE_NUM] = [DEFAULT_USIZE; MAX_CORE_NUM];

/// Whether the user-copy fault was a permission violation (true) or
/// an unmapped page (false). Set by the trap handler alongside
/// USER_COPY_FAULT_ADDR.
static USER_COPY_FAULT_IS_PERM: [PerCpuCell<bool>; MAX_CORE_NUM] = [DEFAULT_BOOL; MAX_CORE_NUM];

/// Enter a user-copy critical section. Sets the recovery PC so that
/// a page fault during the copy jumps there instead of panicking.
///
/// # Safety
/// `recovery_pc` must be a valid instruction address that, when jumped
/// to, will clean up and return an error. The caller must call
/// `user_copy_leave()` before returning, even on the recovery path.
pub unsafe fn user_copy_enter(recovery_pc: usize) {
    let idx = super::cpu::cpu_index();
    *USER_COPY_FAULT_ADDR[idx].get_mut() = 0;
    *USER_COPY_RECOVERY_PC[idx].get_mut() = recovery_pc;
    // Ensure writes above are visible before enabling the guard.
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    *USER_COPY_ACTIVE[idx].get_mut() = true;
}

/// Leave a user-copy critical section. Returns `(fault_addr, is_permission_fault)`.
/// `fault_addr` is 0 if the copy succeeded.
/// `is_permission_fault` is true if the fault was a protection violation
/// (page present but wrong permissions), false if unmapped.
pub fn user_copy_leave() -> (usize, bool) {
    let idx = super::cpu::cpu_index();
    *USER_COPY_ACTIVE[idx].get_mut() = false;
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    let addr = *USER_COPY_FAULT_ADDR[idx].get_mut();
    let is_perm = *USER_COPY_FAULT_IS_PERM[idx].get_mut();
    (addr, is_perm)
}

/// Called by the page fault handler. If a user-copy is active,
/// records the fault and returns `Some(recovery_pc)` so the trap
/// handler can redirect execution. Otherwise returns `None`.
///
/// This clears `USER_COPY_ACTIVE`. If the fault is resolved (demand-
/// paged), the caller must call `user_copy_rearm` to re-enable the
/// guard for subsequent faults in the same multi-page copy.
pub fn user_copy_check_fault(fault_vaddr: usize) -> Option<usize> {
    user_copy_check_fault_with_perm(fault_vaddr, false)
}

/// Like `user_copy_check_fault` but also records whether the fault
/// was a permission violation (page present, wrong permissions).
pub fn user_copy_check_fault_with_perm(
    fault_vaddr: usize,
    is_permission_fault: bool,
) -> Option<usize> {
    let idx = super::cpu::cpu_index();
    if *USER_COPY_ACTIVE[idx].get() {
        *USER_COPY_FAULT_ADDR[idx].get_mut() = fault_vaddr;
        *USER_COPY_FAULT_IS_PERM[idx].get_mut() = is_permission_fault;
        *USER_COPY_ACTIVE[idx].get_mut() = false;
        Some(*USER_COPY_RECOVERY_PC[idx].get())
    } else {
        None
    }
}

/// Re-arm the user-copy guard after a resolved page fault.
///
/// Called when `try_handle_page_fault` successfully resolves a fault
/// during a guarded copy, so that subsequent faults in the same copy
/// are still caught by the guard.
pub fn user_copy_rearm(recovery_pc: usize) {
    let idx = super::cpu::cpu_index();
    *USER_COPY_ACTIVE[idx].get_mut() = true;
    *USER_COPY_RECOVERY_PC[idx].get_mut() = recovery_pc;
    *USER_COPY_FAULT_ADDR[idx].get_mut() = 0;
}

hal_fn_impl! {
    impl mod crate::hal_fn::thread {
        fn spawn(future: impl Future<Output = ()> + Send + 'static) {
            executor::spawn(future);
        }

        fn spawn_with_priority(future: impl Future<Output = ()> + Send + 'static, priority: usize) -> (usize, u8, usize) {
            executor::spawn_with_priority(future, priority)
        }

        fn change_task_priority(cpu_id: u8, task_key: usize, new_priority: usize) {
            executor::change_task_priority(cpu_id, task_key, new_priority);
        }

        fn force_wake_task(cpu_id: u8, task_key: usize, task_id: usize) {
            executor::force_wake_task(cpu_id, task_key, task_id);
        }

        fn set_task_label(cpu_id: u8, task_key: usize, task_id: usize, label: usize) {
            executor::set_task_label(cpu_id, task_key, task_id, label);
        }

        fn set_task_wait(cpu_id: u8, task_key: usize, task_id: usize, kind: u16) {
            executor::set_task_wait(cpu_id, task_key, task_id, kind);
        }

        fn touch_task_progress(cpu_id: u8, task_key: usize, task_id: usize, syscall_num: usize) {
            executor::touch_task_progress(cpu_id, task_key, task_id, syscall_num);
        }

        fn note_task_retry(cpu_id: u8, task_key: usize, task_id: usize) {
            executor::note_task_retry(cpu_id, task_key, task_id);
        }

        fn set_task_wait_obj(cpu_id: u8, task_key: usize, task_id: usize, koid: u64) {
            executor::set_task_wait_obj(cpu_id, task_key, task_id, koid);
        }

        fn set_current_thread(thread: Option<Arc<dyn Any + Send + Sync>>) {
            let idx = super::cpu::cpu_index();
            *CURRENT_THREAD[idx].get_mut() = thread;
        }

        fn get_current_thread() -> Option<Arc<dyn Any + Send + Sync>> {
            let idx = super::cpu::cpu_index();
            if let Some(arc_thread) = CURRENT_THREAD[idx].get().as_ref() {
                Some(arc_thread.clone())
            } else {
                None
            }
        }
    }
}

/// #1062: take (return AND clear) this CPU's current-thread slot —
/// the executor's `sched_yield` switch-out hook. The slot value is
/// frozen with the yielding executor's stack and restored at its
/// resume so post-resume syscalls can still demand-page user buffers.
pub fn take_current_thread_slot() -> Option<alloc::sync::Arc<dyn core::any::Any + Send + Sync>> {
    let idx = super::cpu::cpu_index();
    let t = CURRENT_THREAD[idx].get().clone();
    *CURRENT_THREAD[idx].get_mut() = None;
    t
}

/// #1062: restore this CPU's current-thread slot — the executor's
/// resume hook (counterpart of [`take_current_thread_slot`]).
pub fn restore_current_thread_slot(
    thread: Option<alloc::sync::Arc<dyn core::any::Any + Send + Sync>>,
) {
    let idx = super::cpu::cpu_index();
    *CURRENT_THREAD[idx].get_mut() = thread;
}

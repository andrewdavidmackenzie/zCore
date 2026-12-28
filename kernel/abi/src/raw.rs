//! Inline syscall wrappers for Zircon userspace programs.
//!
//! These use hardware trap instructions to enter the kernel:
//! - `svc #0` on aarch64 (syscall number in x16)
//! - `syscall` on x86_64 (syscall number in rax)
//!
//! # Safety
//!
//! All `unsafe` functions in this module require that pointer arguments
//! are valid (non-dangling, properly aligned, pointing to sufficient
//! memory) for the duration of the syscall. The kernel validates user
//! pointers and returns an error for invalid addresses rather than
//! causing undefined behavior.
#![allow(clippy::missing_safety_doc)]
#![allow(clippy::too_many_arguments)]
//! - `ecall` on riscv64 (syscall number in a7)
//!
//! # Safety
//! All functions are unsafe because they perform raw syscalls with
//! unchecked arguments.

use crate::errors::{ZxStatus, ZX_ERR_BUFFER_TOO_SMALL, ZX_ERR_INVALID_ARGS};

/// Raw syscall with 0 arguments.
#[inline(always)]
/// Raw-value syscall: like [`syscall0`], but returns the full 64-bit
/// value from the kernel without truncating to `zx_status_t`. Used by
/// syscalls that return raw values (timestamps, tick counts) rather
/// than status codes.
pub unsafe fn syscall0_i64(num: u32) -> i64 {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        lateout("a0") ret,
        options(nostack),
    );
    ret
}

pub unsafe fn syscall0(num: u32) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 1 argument.
#[inline(always)]
pub unsafe fn syscall1(num: u32, a0: u64) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        in("rdi") a0,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        in("a0") a0,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 2 arguments.
#[inline(always)]
pub unsafe fn syscall2(num: u32, a0: u64, a1: u64) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0,
        in("x1") a1,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        in("rdi") a0,
        in("rsi") a1,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        in("a0") a0,
        in("a1") a1,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 3 arguments.
#[inline(always)]
pub unsafe fn syscall3(num: u32, a0: u64, a1: u64, a2: u64) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0,
        in("x1") a1,
        in("x2") a2,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        in("rdi") a0,
        in("rsi") a1,
        in("rdx") a2,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        in("a0") a0,
        in("a1") a1,
        in("a2") a2,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 4 arguments.
///
/// Note: on x86_64, the 4th argument uses `r10` (not `rcx`) because the
/// `syscall` instruction clobbers `rcx` (stores RIP). This matches the
/// real Zircon/Linux syscall ABI. These wrappers are for bare-metal use
/// only (behind the `userspace` feature), not for libos mode.
#[inline(always)]
pub unsafe fn syscall4(num: u32, a0: u64, a1: u64, a2: u64, a3: u64) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0,
        in("x1") a1,
        in("x2") a2,
        in("x3") a3,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        in("rdi") a0,
        in("rsi") a1,
        in("rdx") a2,
        in("r10") a3,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        in("a0") a0,
        in("a1") a1,
        in("a2") a2,
        in("a3") a3,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 5 arguments.
#[inline(always)]
pub unsafe fn syscall5(num: u32, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0, in("x1") a1, in("x2") a2, in("x3") a3, in("x4") a4,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        in("rdi") a0, in("rsi") a1, in("rdx") a2, in("r10") a3, in("r8") a4,
        lateout("rax") ret,
        out("rcx") _, out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        in("a0") a0, in("a1") a1, in("a2") a2, in("a3") a3, in("a4") a4,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 6 arguments.
#[inline(always)]
pub unsafe fn syscall6(num: u32, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0, in("x1") a1, in("x2") a2, in("x3") a3, in("x4") a4, in("x5") a5,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "syscall",
        in("eax") num,
        in("rdi") a0, in("rsi") a1, in("rdx") a2, in("r10") a3, in("r8") a4, in("r9") a5,
        lateout("rax") ret,
        out("rcx") _, out("r11") _,
        options(nostack),
    );
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        in("a0") a0, in("a1") a1, in("a2") a2, in("a3") a3, in("a4") a4, in("a5") a5,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 7 arguments.
///
/// On x86_64 the 7th argument is passed on the stack (the `syscall`
/// instruction only provides 6 register arguments). On aarch64 and
/// riscv64, registers x6/a6 are used.
#[inline(always)]
pub unsafe fn syscall7(
    num: u32,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    a6: u64,
) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0, in("x1") a1, in("x2") a2, in("x3") a3,
        in("x4") a4, in("x5") a5, in("x6") a6,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    {
        // x86_64 syscall ABI: 6 args in registers (rdi, rsi, rdx, r10,
        // r8, r9), 7th arg in r12. The kernel handler reads r12 directly.
        core::arch::asm!(
            "syscall",
            in("eax") num,
            in("rdi") a0, in("rsi") a1, in("rdx") a2,
            in("r10") a3, in("r8") a4, in("r9") a5,
            in("r12") a6,
            lateout("rax") ret,
            out("rcx") _, out("r11") _,
        );
    }
    #[cfg(target_arch = "riscv64")]
    core::arch::asm!(
        "ecall",
        in("a7") num as u64,
        in("a0") a0, in("a1") a1, in("a2") a2, in("a3") a3,
        in("a4") a4, in("a5") a5, in("a6") a6,
        lateout("a0") ret,
        options(nostack),
    );
    ret as ZxStatus
}

/// Raw syscall with 8 arguments.
///
/// On x86_64 args 7 and 8 are passed in r12 and r13.
/// On aarch64 and riscv64, registers x7/a7 are used (note: a7 is also
/// the syscall number register on riscv64, loaded before the args).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub unsafe fn syscall8(
    num: u32,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    a6: u64,
    a7: u64,
) -> ZxStatus {
    let ret: i64;
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "svc #0",
        in("x16") num as u64,
        in("x0") a0, in("x1") a1, in("x2") a2, in("x3") a3,
        in("x4") a4, in("x5") a5, in("x6") a6, in("x7") a7,
        lateout("x0") ret,
        options(nostack),
    );
    #[cfg(target_arch = "x86_64")]
    {
        // x86_64 Zircon syscall ABI: first 6 args in registers
        // (rdi, rsi, rdx, r10, r8, r9), 7th and 8th in r12, r13.
        //
        // The Fuchsia vDSO loads args 7-8 from the C stack into
        // r12/r13 before the `syscall` instruction. The kernel
        // reads r12 and r13 from the saved trap frame.
        core::arch::asm!(
            "syscall",
            in("eax") num,
            in("rdi") a0, in("rsi") a1, in("rdx") a2,
            in("r10") a3, in("r8") a4, in("r9") a5,
            in("r12") a6, in("r13") a7,
            lateout("rax") ret,
            out("rcx") _, out("r11") _,
        );
    }
    #[cfg(target_arch = "riscv64")]
    {
        // riscv64: a7 is both the syscall number and the 8th argument register.
        // Load the syscall number first, then the 8th arg overwrites a7 --
        // but ecall reads the syscall number from a7 at the point of the trap.
        // To avoid the conflict, we store the syscall number in a7 last.
        // Actually, on riscv64 the Zircon ABI uses a7 for syscall number
        // and only supports 7 register arguments (a0-a6).
        // 8-arg syscalls on riscv64 would need a stack-based convention.
        // For now, this is a compile error -- no 8-arg riscv64 syscalls needed yet.
        compile_error!("8-argument syscalls not yet supported on riscv64");
    }
    ret as ZxStatus
}

// --- Typed wrappers for common syscalls ---

/// Write a debug message to the kernel log.
///
pub fn zx_debug_write(buf: &[u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_DEBUG_WRITE,
            buf.as_ptr() as u64,
            buf.len() as u64,
        )
    }
}

/// Write a debug message to the kernel log (safe wrapper, bytes).
pub fn debug_write(msg: &[u8]) -> ZxStatus {
    zx_debug_write(msg)
}

/// Write a debug message to the kernel log (safe wrapper, str).
pub fn debug_print(msg: &str) -> ZxStatus {
    debug_write(msg.as_bytes())
}

/// Read from the debug serial port (safe wrapper).
///
/// Requires a resource handle with root access. Blocks until data
/// is available. Returns the number of bytes read.
pub fn debug_read(resource: HandleValue, buf: &mut [u8]) -> Result<usize, ZxStatus> {
    let mut actual: u32 = 0;
    let status = zx_debug_read(resource, buf, &mut actual);
    if status == 0 {
        Ok(actual as usize)
    } else {
        Err(status)
    }
}

/// Execute a program from the rootfs (safe wrapper).
///
/// Takes a path to a binary in the rootfs. The kernel reads it,
/// detects the flavour from the ELF header, spawns it, waits for it
/// to terminate, and returns its exit code: 0 = clean exit, positive
/// = the child's nonzero exit code, negative = zx_status_t error
/// from the spawn.
pub fn debug_exec(path: &str) -> ZxStatus {
    zx_debug_exec(path.as_bytes())
}

/// Raw debug exec syscall.
pub fn zx_debug_exec(path: &[u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_DEBUG_EXEC,
            path.as_ptr() as u64,
            path.len() as u64,
        )
    }
}

/// Raw debug read syscall.
pub fn zx_debug_read(resource: HandleValue, buf: &mut [u8], actual: &mut u32) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_DEBUG_READ,
            resource as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            actual as *mut u32 as u64,
        )
    }
}

/// Exit the current process (safe wrapper).
pub fn process_exit(retcode: i64) -> ! {
    unsafe {
        syscall1(crate::consts::SYS_PROCESS_EXIT, retcode as u64);
        core::hint::unreachable_unchecked()
    }
}

/// Exit the current process.
pub fn zx_process_exit(retcode: i64) -> ! {
    // SAFETY: no pointer arguments; the register-level invocation's
    // only contract is the syscall number, which is a constant here.
    unsafe {
        syscall1(crate::consts::SYS_PROCESS_EXIT, retcode as u64);
    }
    // SAFETY: the preceding syscall never returns.
    unsafe { core::hint::unreachable_unchecked() }
}

/// Exit the current thread.
pub fn zx_thread_exit() -> ! {
    // SAFETY: no pointer arguments.
    unsafe {
        syscall0(crate::consts::SYS_THREAD_EXIT);
    }
    // SAFETY: the preceding syscall never returns.
    unsafe { core::hint::unreachable_unchecked() }
}

// --- Handle type alias ---

/// Zircon handle value (matches `zx_handle_t`).
pub type HandleValue = u32;

/// Invalid handle sentinel.
pub const ZX_HANDLE_INVALID: HandleValue = 0;

// --- Channel syscalls ---

/// Read a message from a channel.
///
/// # Safety
/// All pointers must be valid for the specified sizes.
#[allow(clippy::too_many_arguments)]
pub fn zx_channel_read(
    handle: HandleValue,
    options: u32,
    bytes: &mut [u8],
    handles: &mut [HandleValue],
    actual_bytes: Option<&mut u32>,
    actual_handles: Option<&mut u32>,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall8(
            crate::consts::SYS_CHANNEL_READ,
            handle as u64,
            options as u64,
            bytes.as_mut_ptr() as u64,
            handles.as_mut_ptr() as u64,
            bytes.len() as u64,
            handles.len() as u64,
            actual_bytes.map_or(core::ptr::null_mut(), |p| p as *mut u32) as u64,
            actual_handles.map_or(core::ptr::null_mut(), |p| p as *mut u32) as u64,
        )
    }
}

/// Create a channel pair.
///
pub fn zx_channel_create(options: u32, out0: &mut HandleValue, out1: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_CHANNEL_CREATE,
            options as u64,
            out0 as *mut HandleValue as u64,
            out1 as *mut HandleValue as u64,
        )
    }
}

/// Write a message to a channel.
///
pub fn zx_channel_write(
    handle: HandleValue,
    options: u32,
    bytes: &[u8],
    handles: &[HandleValue],
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_CHANNEL_WRITE,
            handle as u64,
            options as u64,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            handles.as_ptr() as u64,
            handles.len() as u64,
        )
    }
}

/// Read a message from a channel (extended version with handle info).
///
pub fn zx_channel_read_etc(
    handle: HandleValue,
    options: u32,
    bytes: &mut [u8],
    handles: &mut [crate::types::HandleInfo],
    actual_bytes: Option<&mut u32>,
    actual_handles: Option<&mut u32>,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall8(
            crate::consts::SYS_CHANNEL_READ_ETC,
            handle as u64,
            options as u64,
            bytes.as_mut_ptr() as u64,
            bytes.len() as u64,
            handles.as_mut_ptr() as u64,
            handles.len() as u64,
            actual_bytes.map_or(core::ptr::null_mut(), |p| p as *mut u32) as u64,
            actual_handles.map_or(core::ptr::null_mut(), |p| p as *mut u32) as u64,
        )
    }
}

/// Write a message to a channel (extended version with handle dispositions).
///
pub fn zx_channel_write_etc(
    handle: HandleValue,
    options: u32,
    bytes: &[u8],
    handles: &mut [crate::types::HandleDisposition],
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_CHANNEL_WRITE_ETC,
            handle as u64,
            options as u64,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            handles.as_mut_ptr() as u64,
            handles.len() as u64,
        )
    }
}

/// Send a message to a channel and wait for a reply (no-retry step).
///
/// # Safety
/// `args` must describe valid buffers for the whole transfer: the
/// kernel reads `wr_num_bytes` bytes from `wr_bytes` and
/// `wr_num_handles` handles from `wr_handles`, and writes up to
/// `rd_num_bytes` bytes to `rd_bytes` and `rd_num_handles` handles
/// to `rd_handles`. Those pointers and counts come from the struct
/// as-is — this wrapper cannot validate them, which is why it (like
/// the raw ABI) is `unsafe` (#536 review). The safe surface for
/// this operation is the `zx` crate's channel types.
///
/// Note: the kernel dispatcher currently only passes 6 arguments, so
/// `read_status` is not yet propagated to the handler.
// TODO: propagate read_status through the dispatcher and handler
pub unsafe fn zx_channel_call_noretry(
    handle: HandleValue,
    options: u32,
    deadline: i64,
    args: &crate::types::ChannelCallArgs,
    actual_bytes: &mut u32,
    actual_handles: &mut u32,
    _read_status: &mut ZxStatus,
) -> ZxStatus {
    syscall6(
        crate::consts::SYS_CHANNEL_CALL_NORETRY,
        handle as u64,
        options as u64,
        deadline as u64,
        args as *const crate::types::ChannelCallArgs as u64,
        actual_bytes as *mut u32 as u64,
        actual_handles as *mut u32 as u64,
    )
}

// --- Process/Thread syscalls ---

/// Create a new process.
///
pub fn zx_process_create(
    job: HandleValue,
    name: &[u8],
    options: u32,
    proc_handle: &mut HandleValue,
    vmar_handle: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_PROCESS_CREATE,
            job as u64,
            name.as_ptr() as u64,
            name.len() as u64,
            options as u64,
            proc_handle as *mut HandleValue as u64,
            vmar_handle as *mut HandleValue as u64,
        )
    }
}

/// Create a new thread.
///
pub fn zx_thread_create(
    proc_handle: HandleValue,
    name: &[u8],
    options: u32,
    thread_handle: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_THREAD_CREATE,
            proc_handle as u64,
            name.as_ptr() as u64,
            name.len() as u64,
            options as u64,
            thread_handle as *mut HandleValue as u64,
        )
    }
}

/// Start a process's first thread.
///
pub fn zx_process_start(
    proc_handle: HandleValue,
    thread_handle: HandleValue,
    entry: usize,
    stack: usize,
    arg1_handle: HandleValue,
    arg2: usize,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_PROCESS_START,
            proc_handle as u64,
            thread_handle as u64,
            entry as u64,
            stack as u64,
            arg1_handle as u64,
            arg2 as u64,
        )
    }
}

// --- VMO syscalls ---

/// Create a VMO.
///
pub fn zx_vmo_create(size: u64, options: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_VMO_CREATE,
            size,
            options as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Read from a VMO.
///
pub fn zx_vmo_read(handle: HandleValue, buf: &mut [u8], offset: u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_VMO_READ,
            handle as u64,
            buf.as_mut_ptr() as u64,
            offset,
            buf.len() as u64,
        )
    }
}

/// Write to a VMO.
///
pub fn zx_vmo_write(handle: HandleValue, buf: &[u8], offset: u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_VMO_WRITE,
            handle as u64,
            buf.as_ptr() as u64,
            offset,
            buf.len() as u64,
        )
    }
}

/// Get the size of a VMO.
///
pub fn zx_vmo_get_size(handle: HandleValue, size: &mut usize) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_VMO_GET_SIZE,
            handle as u64,
            size as *mut usize as u64,
        )
    }
}

/// Replace a VMO handle with one that has execute rights.
///
pub fn zx_vmo_replace_as_executable(
    handle: HandleValue,
    vmex_resource: HandleValue,
    out: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_VMO_REPLACE_AS_EXECUTABLE,
            handle as u64,
            vmex_resource as u64,
            out as *mut HandleValue as u64,
        )
    }
}

// --- VMAR syscalls ---

/// Map a VMO into a VMAR.
///
/// # Safety
/// The caller must uphold the address-space contract that a safe
/// wrapper cannot check (#536 review): with
/// `ZX_VM_SPECIFIC_OVERWRITE` (or overlapping mappings) this can
/// replace live mappings in the caller's own address space —
/// including stack or heap — so the caller must guarantee the target
/// range is either unmapped or owned memory it is prepared to
/// replace. `mapped_addr` is written by the kernel on success, which
/// the `&mut` reference guarantees.
pub unsafe fn zx_vmar_map(
    vmar_handle: HandleValue,
    options: u32,
    vmar_offset: usize,
    vmo_handle: HandleValue,
    vmo_offset: usize,
    len: usize,
    mapped_addr: &mut usize,
) -> ZxStatus {
    syscall7(
        crate::consts::SYS_VMAR_MAP,
        vmar_handle as u64,
        options as u64,
        vmar_offset as u64,
        vmo_handle as u64,
        vmo_offset as u64,
        len as u64,
        mapped_addr as *mut usize as u64,
    )
}

// --- Object syscalls ---

/// Wait for a signal on an object.
///
pub fn zx_object_wait_one(
    handle: HandleValue,
    signals: u32,
    deadline: i64,
    observed: Option<&mut u32>,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_OBJECT_WAIT_ONE,
            handle as u64,
            signals as u64,
            deadline as u64,
            observed.map_or(core::ptr::null_mut(), |p| p as *mut u32) as u64,
        )
    }
}

/// Wait for signals on multiple objects.
///
pub fn zx_object_wait_many(items: &mut [crate::types::WaitItem], deadline: i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_OBJECT_WAIT_MANY,
            items.as_mut_ptr() as u64,
            items.len() as u64,
            deadline as u64,
        )
    }
}

/// Subscribe for signals on an object, delivering via a port.
pub fn zx_object_wait_async(
    handle: HandleValue,
    port: HandleValue,
    key: u64,
    signals: u32,
    options: u32,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_OBJECT_WAIT_ASYNC,
            handle as u64,
            port as u64,
            key,
            signals as u64,
            options as u64,
        )
    }
}

/// Get information about an object.
///
pub fn zx_object_get_info(
    handle: HandleValue,
    topic: u32,
    buffer: &mut [u8],
    actual: &mut usize,
    avail: &mut usize,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_OBJECT_GET_INFO,
            handle as u64,
            topic as u64,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
            actual as *mut usize as u64,
            avail as *mut usize as u64,
        )
    }
}

/// Get a child object by KOID.
///
pub fn zx_object_get_child(
    handle: HandleValue,
    koid: u64,
    rights: u32,
    out: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_OBJECT_GET_CHILD,
            handle as u64,
            koid,
            rights as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Get a property of an object.
///
pub fn zx_object_get_property(handle: HandleValue, property: u32, value: &mut [u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_OBJECT_GET_PROPERTY,
            handle as u64,
            property as u64,
            value.as_mut_ptr() as u64,
            value.len() as u64,
        )
    }
}

/// Set a property of an object.
///
pub fn zx_object_set_property(handle: HandleValue, property: u32, value: &[u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_OBJECT_SET_PROPERTY,
            handle as u64,
            property as u64,
            value.as_ptr() as u64,
            value.len() as u64,
        )
    }
}

// --- Handle syscalls ---

/// Close a handle.
///
/// This stays a safe wrapper deliberately (raised and resolved in
/// the #536 review): like `close(2)` — which Rust's `libc` binding
/// also marks safe — closing an arbitrary handle value cannot
/// violate the calling process's memory safety. The kernel validates
/// every value against the caller's handle table; an unknown or
/// already-closed value yields `ZX_ERR_BAD_HANDLE`. The Rust-side
/// ownership discipline ("each value owned by at most one owner")
/// is enforced where it lives: `zx::Handle::from_raw` is `unsafe`
/// and `zx::Handle::from_syscall` is `pub(crate)`, so safe code
/// cannot construct a second owner for a live `Handle`.
pub fn zx_handle_close(handle: HandleValue) -> ZxStatus {
    // SAFETY: no pointer arguments; the kernel validates the handle
    // value against the caller's handle table.
    unsafe { syscall1(crate::consts::SYS_HANDLE_CLOSE, handle as u64) }
}

/// Close multiple handles.
///
pub fn zx_handle_close_many(handles: &[HandleValue]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_HANDLE_CLOSE_MANY,
            handles.as_ptr() as u64,
            handles.len() as u64,
        )
    }
}

/// Duplicate a handle with reduced rights.
///
pub fn zx_handle_duplicate(handle: HandleValue, rights: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_HANDLE_DUPLICATE,
            handle as u64,
            rights as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Replace a handle with one that has different rights.
///
pub fn zx_handle_replace(handle: HandleValue, rights: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_HANDLE_REPLACE,
            handle as u64,
            rights as u64,
            out as *mut HandleValue as u64,
        )
    }
}

// --- Socket syscalls ---

/// Create a socket pair.
///
pub fn zx_socket_create(options: u32, out0: &mut HandleValue, out1: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_SOCKET_CREATE,
            options as u64,
            out0 as *mut HandleValue as u64,
            out1 as *mut HandleValue as u64,
        )
    }
}

/// Write data to a socket.
///
pub fn zx_socket_write(
    handle: HandleValue,
    options: u32,
    buffer: &[u8],
    actual: &mut usize,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_SOCKET_WRITE,
            handle as u64,
            options as u64,
            buffer.as_ptr() as u64,
            buffer.len() as u64,
            actual as *mut usize as u64,
        )
    }
}

/// Read data from a socket.
///
pub fn zx_socket_read(
    handle: HandleValue,
    options: u32,
    buffer: &mut [u8],
    actual: Option<&mut usize>,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_SOCKET_READ,
            handle as u64,
            options as u64,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
            actual.map_or(core::ptr::null_mut(), |p| p as *mut usize) as u64,
        )
    }
}

// --- Event syscalls ---

/// Create an event object.
///
pub fn zx_event_create(options: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_EVENT_CREATE,
            options as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Create an event pair.
///
pub fn zx_eventpair_create(
    options: u32,
    out0: &mut HandleValue,
    out1: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_EVENTPAIR_CREATE,
            options as u64,
            out0 as *mut HandleValue as u64,
            out1 as *mut HandleValue as u64,
        )
    }
}

// --- FIFO syscalls ---

/// Create a FIFO pair.
///
pub fn zx_fifo_create(
    elem_count: usize,
    elem_size: usize,
    options: u32,
    out0: &mut HandleValue,
    out1: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_FIFO_CREATE,
            elem_count as u64,
            elem_size as u64,
            options as u64,
            out0 as *mut HandleValue as u64,
            out1 as *mut HandleValue as u64,
        )
    }
}

// --- Clock syscalls ---

/// Get the current time for a clock.
/// Get the time for a clock ID (deprecated in upstream Zircon).
///
/// `clock_id`: 0 = monotonic, 1 = UTC, 2 = thread.
///
/// Kept for petal shell's `uptime` command. Upstream Zircon replaced
/// this with the vDSO-only `zx_clock_get_monotonic()`.
///
pub fn zx_clock_get(clock_id: u32, time: &mut i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_CLOCK_GET,
            clock_id as u64,
            time as *mut i64 as u64,
        )
    }
}

// --- Timer syscalls ---

/// Create a timer.
///
pub fn zx_timer_create(options: u32, clock_id: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_TIMER_CREATE,
            options as u64,
            clock_id as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Set a timer deadline.
pub fn zx_timer_set(handle: HandleValue, deadline: i64, slack: u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_TIMER_SET,
            handle as u64,
            deadline as u64,
            slack,
        )
    }
}

/// Cancel a pending timer.
pub fn zx_timer_cancel(handle: HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall1(crate::consts::SYS_TIMER_CANCEL, handle as u64) }
}

// --- Object syscalls (additional) ---

/// Signal an object.
pub fn zx_object_signal(handle: HandleValue, clear_mask: u32, set_mask: u32) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_OBJECT_SIGNAL,
            handle as u64,
            clear_mask as u64,
            set_mask as u64,
        )
    }
}

/// Signal an object's peer.
pub fn zx_object_signal_peer(handle: HandleValue, clear_mask: u32, set_mask: u32) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_OBJECT_SIGNAL_PEER,
            handle as u64,
            clear_mask as u64,
            set_mask as u64,
        )
    }
}

// --- Thread syscalls (additional) ---

/// Start a thread.
///
/// # Safety
/// `entry` becomes the new thread's program counter and `stack` its
/// stack pointer — arbitrary values let safe code hijack the
/// process's control flow (#536 review). The caller must guarantee
/// `entry` is a valid thread entry point and `stack` points to a
/// correctly aligned, mapped stack region of sufficient size.
pub unsafe fn zx_thread_start(
    handle: HandleValue,
    entry: usize,
    stack: usize,
    arg1: usize,
    arg2: usize,
) -> ZxStatus {
    syscall5(
        crate::consts::SYS_THREAD_START,
        handle as u64,
        entry as u64,
        stack as u64,
        arg1 as u64,
        arg2 as u64,
    )
}

// --- Nanosleep ---

/// Sleep for a specified duration.
pub fn zx_nanosleep(deadline: i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall1(crate::consts::SYS_NANOSLEEP, deadline as u64) }
}

// --- VMAR syscalls (additional) ---

/// Unmap a region from a VMAR.
///
/// # Safety
/// `addr`/`len` name an arbitrary range in the caller's address
/// space: unmapping live stack or heap memory is a
/// safe-wrapper-inexpressible contract violation (#536 review). The
/// caller must guarantee the range covers only mappings it owns and
/// that no live references into the range survive the unmap.
pub unsafe fn zx_vmar_unmap(handle: HandleValue, addr: usize, len: usize) -> ZxStatus {
    syscall3(
        crate::consts::SYS_VMAR_UNMAP,
        handle as u64,
        addr as u64,
        len as u64,
    )
}

/// Set protection flags on a VMAR region.
///
/// # Safety
/// `addr`/`len` name an arbitrary range in the caller's address
/// space: removing `WRITE` (or all) permissions from live memory
/// turns subsequent safe accesses into faults (#536 review). The
/// caller must guarantee the range covers only mappings it owns and
/// that the new permissions match how the memory is used.
pub unsafe fn zx_vmar_protect(
    handle: HandleValue,
    options: u32,
    addr: usize,
    len: usize,
) -> ZxStatus {
    syscall4(
        crate::consts::SYS_VMAR_PROTECT,
        handle as u64,
        options as u64,
        addr as u64,
        len as u64,
    )
}

/// Allocate a sub-region in a VMAR.
///
pub fn zx_vmar_allocate(
    parent_vmar: HandleValue,
    options: u32,
    offset: usize,
    size: usize,
    child_vmar: &mut HandleValue,
    child_addr: &mut usize,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_VMAR_ALLOCATE,
            parent_vmar as u64,
            options as u64,
            offset as u64,
            size as u64,
            child_vmar as *mut HandleValue as u64,
            child_addr as *mut usize as u64,
        )
    }
}

// --- Port syscalls ---

/// Create a port.
///
pub fn zx_port_create(options: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_PORT_CREATE,
            options as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Wait for a packet on a port.
///
pub fn zx_port_wait(
    handle: HandleValue,
    deadline: i64,
    packet: &mut crate::types::PortPacket,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_PORT_WAIT,
            handle as u64,
            deadline as u64,
            packet as *mut _ as u64,
        )
    }
}

/// Queue a packet to a port.
///
pub fn zx_port_queue(handle: HandleValue, packet: &crate::types::PortPacket) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_PORT_QUEUE,
            handle as u64,
            packet as *const _ as u64,
        )
    }
}

// --- Futex syscalls ---

/// Wait on a futex.
pub fn zx_futex_wait(
    value_ptr: &i32,
    current_value: i32,
    new_futex_owner: HandleValue,
    deadline: i64,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_FUTEX_WAIT,
            value_ptr as *const i32 as u64,
            current_value as u64,
            new_futex_owner as u64,
            deadline as u64,
        )
    }
}

/// Wake `wake_count` waiters on a futex. `value_ptr` is the address of
/// the futex word (a single i32 — the pointer value itself is the key).
pub fn zx_futex_wake(value_ptr: &i32, wake_count: u32) -> ZxStatus {
    // SAFETY: `value_ptr` is a live reference to a single i32; the
    // kernel reads only that word per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_FUTEX_WAKE,
            value_ptr as *const i32 as u64,
            wake_count as u64,
        )
    }
}

/// Wake `wake_count` waiters and requeue `requeue_count` others to a
/// different futex word.
pub fn zx_futex_requeue(
    value_ptr: &i32,
    wake_count: u32,
    current_value: i32,
    requeue_ptr: &i32,
    requeue_count: u32,
    new_requeue_owner: HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_FUTEX_REQUEUE,
            value_ptr as *const i32 as u64,
            wake_count as u64,
            current_value as u64,
            requeue_ptr as *const i32 as u64,
            requeue_count as u64,
            new_requeue_owner as u64,
        )
    }
}

// --- CPRNG ---

/// Draw random bytes.
///
pub fn zx_cprng_draw_once(buffer: &mut [u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_CPRNG_DRAW_ONCE,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
        )
    }
}

// --- Task syscalls ---

/// Kill a task (job, process, or thread).
pub fn zx_task_kill(handle: HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall1(crate::consts::SYS_TASK_KILL, handle as u64) }
}

// --- Debuglog syscalls ---

/// Read from the kernel debug log.
///
pub fn zx_debuglog_read(handle: HandleValue, options: u32, buffer: &mut [u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_DEBUGLOG_READ,
            handle as u64,
            options as u64,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
        )
    }
}

/// Create a debuglog handle.
///
pub fn zx_debuglog_create(resource: HandleValue, options: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_DEBUGLOG_CREATE,
            resource as u64,
            options as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Write to a debuglog.
///
pub fn zx_debuglog_write(handle: HandleValue, options: u32, buffer: &[u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_DEBUGLOG_WRITE,
            handle as u64,
            options as u64,
            buffer.as_ptr() as u64,
            buffer.len() as u64,
        )
    }
}

// --- VMO syscalls (additional) ---

/// Set the size of a VMO.
pub fn zx_vmo_set_size(handle: HandleValue, size: u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall2(crate::consts::SYS_VMO_SET_SIZE, handle as u64, size) }
}

/// Create a child VMO (clone/snapshot).
///
pub fn zx_vmo_create_child(
    handle: HandleValue,
    options: u32,
    offset: u64,
    size: u64,
    out: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_VMO_CREATE_CHILD,
            handle as u64,
            options as u64,
            offset,
            size,
            out as *mut HandleValue as u64,
        )
    }
}

// --- Pager syscalls ---

/// Create a pager object.
///
pub fn zx_pager_create(options: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_PAGER_CREATE,
            options as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Create a VMO backed by a pager.
///
pub fn zx_pager_create_vmo(
    pager: HandleValue,
    options: u32,
    port: HandleValue,
    key: u64,
    size: u64,
    out: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_PAGER_CREATE_VMO,
            pager as u64,
            options as u64,
            port as u64,
            key,
            size,
            out as *mut HandleValue as u64,
        )
    }
}

/// Detach a VMO from its pager.
pub fn zx_pager_detach_vmo(pager: HandleValue, pager_vmo: HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_PAGER_DETACH_VMO,
            pager as u64,
            pager_vmo as u64,
        )
    }
}

/// Supply pages to a pager-backed VMO.
pub fn zx_pager_supply_pages(
    pager: HandleValue,
    pager_vmo: HandleValue,
    offset: u64,
    length: u64,
    aux_vmo: HandleValue,
    aux_offset: u64,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_PAGER_SUPPLY_PAGES,
            pager as u64,
            pager_vmo as u64,
            offset,
            length,
            aux_vmo as u64,
            aux_offset,
        )
    }
}

/// Perform an operation on a range of a pager-backed VMO.
pub fn zx_pager_op_range(
    pager: HandleValue,
    op: u32,
    pager_vmo: HandleValue,
    offset: u64,
    length: u64,
    data: u64,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_PAGER_OP_RANGE,
            pager as u64,
            op as u64,
            pager_vmo as u64,
            offset,
            length,
            data,
        )
    }
}

// --- Ktrace syscalls ---

/// Read kernel trace data.
///
pub fn zx_ktrace_read(
    handle: HandleValue,
    data: &mut [u8],
    offset: u32,
    actual: &mut usize,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_KTRACE_READ,
            handle as u64,
            data.as_mut_ptr() as u64,
            offset as u64,
            data.len() as u64,
            actual as *mut usize as u64,
        )
    }
}

/// Control kernel tracing (start/stop/configure).
///
pub fn zx_ktrace_control(
    handle: HandleValue,
    action: u32,
    options: u32,
    ptr: &mut [u8],
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_KTRACE_CONTROL,
            handle as u64,
            action as u64,
            options as u64,
            ptr.as_mut_ptr() as u64,
        )
    }
}

// zx_ktrace_write removed — deprecated in Zircon.

// ── Process memory access ────────────────────────────────────────────

/// Read from another process's address space.
///
/// `handle` must have `ZX_RIGHT_READ | ZX_RIGHT_WRITE` on the target process.
pub fn zx_process_read_memory(
    handle: HandleValue,
    vaddr: usize,
    buffer: &mut [u8],
    actual: &mut usize,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall5(
            crate::consts::SYS_PROCESS_READ_MEMORY,
            handle as u64,
            vaddr as u64,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
            actual as *mut usize as u64,
        )
    }
}

/// Write to another process's address space.
///
/// `handle` must have `ZX_RIGHT_READ | ZX_RIGHT_WRITE` on the target process.
///
/// # Safety
/// When `handle` refers to the caller's own process, `vaddr` can
/// name any live object — overwriting heap metadata or a live
/// structure turns later safe code into undefined behavior (#536
/// review). The caller must guarantee the target range is memory it
/// is entitled to modify (a foreign process's memory, or its own
/// scratch memory — never live Rust objects).
pub unsafe fn zx_process_write_memory(
    handle: HandleValue,
    vaddr: usize,
    buffer: &[u8],
    actual: &mut usize,
) -> ZxStatus {
    syscall5(
        crate::consts::SYS_PROCESS_WRITE_MEMORY,
        handle as u64,
        vaddr as u64,
        buffer.as_ptr() as u64,
        buffer.len() as u64,
        actual as *mut usize as u64,
    )
}

// ── Exception channel ────────────────────────────────────────────────

/// Create an exception channel for a task (process, thread, or job).
///
/// `options`: 0 for normal, `ZX_EXCEPTION_CHANNEL_DEBUGGER` (1) for debugger.
pub fn zx_task_create_exception_channel(
    handle: HandleValue,
    options: u32,
    out: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_TASK_CREATE_EXCEPTION_CHANNEL,
            handle as u64,
            options as u64,
            out as *mut HandleValue as u64,
        )
    }
}

// ── System info (zCore extension) ──────────────────────────────────

/// Get the system page size.
///
/// In Fuchsia this is a vDSO function, but petal binaries are
/// statically linked and cannot call vDSO symbols.  zCore exposes
/// this as a lightweight syscall so every userspace program can
/// obtain the page size at runtime without hardcoding it.
pub fn zx_system_get_page_size() -> usize {
    // Raw-value syscall: 64-bit return (page size is small, but keep
    // the raw path for correctness).
    unsafe { syscall0_i64(crate::consts::SYS_SYSTEM_GET_PAGE_SIZE) as usize }
}

// ── Missing syscall stubs for petal test ports ──────────────────────
// These are needed by the 62 syscall-layer test modules being ported
// from zircon-tests to petal user-mode binaries (#821).

/// Read from a FIFO.
///
/// The kernel's `count` parameter is a number of ELEMENTS: it
/// accesses `count * elem_size` bytes at `data`. This wrapper
/// derives the count from the slice length (floor division), so the
/// kernel can never touch bytes beyond `data` (#536 review: the byte
/// length was passed as the element count, making the kernel handle
/// `len * elem_size` bytes). A zero `elem_size` or a length that is
/// not a multiple of `elem_size` floors to fewer elements — an empty
/// or short slice yields count 0, which the kernel rejects with
/// `ZX_ERR_OUT_OF_RANGE` before any rights check.
pub fn zx_fifo_read(
    handle: HandleValue,
    elem_size: usize,
    data: &mut [u8],
    actual_count: &mut usize,
) -> ZxStatus {
    let count = fifo_element_count(elem_size, data.len());
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within
    // `count * elem_size <= data.len()` bytes of `data`.
    unsafe {
        syscall5(
            crate::consts::SYS_FIFO_READ,
            handle as u64,
            elem_size as u64,
            data.as_mut_ptr() as u64,
            count as u64,
            actual_count as *mut usize as u64,
        )
    }
}

/// Write to a FIFO.
///
/// See [`zx_fifo_read`]: the element count is derived from the slice
/// length, bounding the kernel's read to `data`.
pub fn zx_fifo_write(
    handle: HandleValue,
    elem_size: usize,
    data: &[u8],
    actual_count: &mut usize,
) -> ZxStatus {
    let count = fifo_element_count(elem_size, data.len());
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within
    // `count * elem_size <= data.len()` bytes of `data`.
    unsafe {
        syscall5(
            crate::consts::SYS_FIFO_WRITE,
            handle as u64,
            elem_size as u64,
            data.as_ptr() as u64,
            count as u64,
            actual_count as *mut usize as u64,
        )
    }
}

/// Derive a FIFO element count from a byte length: floor division
/// that never lets the kernel access past the caller's slice. A zero
/// element size yields 0 (the kernel returns `ZX_ERR_OUT_OF_RANGE`).
fn fifo_element_count(elem_size: usize, len: usize) -> usize {
    len.checked_div(elem_size).unwrap_or(0)
}

/// Create a job.
pub fn zx_job_create(parent: HandleValue, options: u32, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_JOB_CREATE,
            parent as u64,
            options as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Set job policy.
///
/// The kernel's `count` parameter is a number of fixed-size POLICY
/// RECORDS whose size depends on the topic (see `sys_job_set_policy`):
///
/// | topic | record | size |
/// |---|---|---|
/// | `ZX_JOB_POL_BASE_V1` (0) | `BasicPolicyRaw` | 8 bytes |
/// | `ZX_JOB_POL_TIMER_SLACK` (1) | `TimerSlackPolicy` | 16 bytes |
/// | `ZX_JOB_POL_BASE_V2` (0x0100_0000) | `BasicPolicyV2Raw` | 12 bytes |
///
/// This wrapper derives the count from the slice length (floor
/// division by the topic's record size), so the kernel can never
/// read past `policy` (#536 review: the byte length was passed as
/// the record count, making the kernel read `len` records —
/// `len * record_size` bytes). Records must be packed at the
/// topic's record size; trailing bytes shorter than one record are
/// ignored, so a single 16-byte V2 slot works, but multiple padded
/// slots do not. An unknown topic is rejected here with
/// `ZX_ERR_INVALID_ARGS`, matching the kernel.
pub fn zx_job_set_policy(handle: HandleValue, options: u32, topic: u32, policy: &[u8]) -> ZxStatus {
    // Topic constants matching the kernel's `sys_job_set_policy`.
    const JOB_POL_BASE_V1: u32 = 0;
    const JOB_POL_TIMER_SLACK: u32 = 1;
    const JOB_POL_BASE_V2: u32 = 0x0100_0000;
    let record_size = match topic {
        JOB_POL_BASE_V1 => 8,
        JOB_POL_TIMER_SLACK => 16,
        JOB_POL_BASE_V2 => 12,
        _ => return ZX_ERR_INVALID_ARGS,
    };
    let count = policy.len() / record_size;
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel reads at most
    // `count * record_size <= policy.len()` bytes of `policy`.
    unsafe {
        syscall5(
            crate::consts::SYS_JOB_SET_POLICY,
            handle as u64,
            options as u64,
            topic as u64,
            policy.as_ptr() as u64,
            count as u64,
        )
    }
}

/// Set a process as critical to a job.
pub fn zx_job_set_critical(job: HandleValue, options: u32, process: HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_JOB_SET_CRITICAL,
            job as u64,
            options as u64,
            process as u64,
        )
    }
}

/// Create a counter.
pub fn zx_counter_create(options: u64, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_COUNTER_CREATE,
            options,
            out as *mut HandleValue as u64,
        )
    }
}

/// Add to a counter.
pub fn zx_counter_add(handle: HandleValue, value: i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall2(crate::consts::SYS_COUNTER_ADD, handle as u64, value as u64) }
}

/// Read a counter value.
pub fn zx_counter_read(handle: HandleValue, value: &mut i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_COUNTER_READ,
            handle as u64,
            value as *mut i64 as u64,
        )
    }
}

/// Write a counter value.
pub fn zx_counter_write(handle: HandleValue, value: i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_COUNTER_WRITE,
            handle as u64,
            value as u64,
        )
    }
}

/// Create a clock.
pub fn zx_clock_create(options: u64, args: Option<&[u8]>, out: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_CLOCK_CREATE,
            options,
            args.map_or(core::ptr::null(), |a| a.as_ptr()) as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Read a clock.
pub fn zx_clock_read(handle: HandleValue, now: &mut i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_CLOCK_READ,
            handle as u64,
            now as *mut i64 as u64,
        )
    }
}

/// Get clock details.
///
/// The kernel unconditionally writes its 64-byte details blob (see
/// `Clock::get_details`); the syscall carries no length argument.
/// This wrapper rejects shorter slices before the syscall (#536
/// review: the kernel could otherwise write past the slice).
pub fn zx_clock_get_details(handle: HandleValue, options: u64, details: &mut [u8]) -> ZxStatus {
    const CLOCK_DETAILS_SIZE: usize = 64;
    if details.len() < CLOCK_DETAILS_SIZE {
        return ZX_ERR_BUFFER_TOO_SMALL;
    }
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel writes at most
    // CLOCK_DETAILS_SIZE <= details.len() bytes.
    unsafe {
        syscall3(
            crate::consts::SYS_CLOCK_GET_DETAILS,
            handle as u64,
            options,
            details.as_mut_ptr() as u64,
        )
    }
}

/// Update a clock.
///
/// The kernel reads a fixed 32-byte `zx_clock_update_args_v2_t`
/// regardless of the slice length. This wrapper rejects shorter
/// slices before the syscall (#536 review: the kernel could
/// otherwise read past the slice).
pub fn zx_clock_update(handle: HandleValue, options: u64, args: &[u8]) -> ZxStatus {
    const CLOCK_UPDATE_ARGS_SIZE: usize = 32;
    if args.len() < CLOCK_UPDATE_ARGS_SIZE {
        return ZX_ERR_INVALID_ARGS;
    }
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel reads at most
    // CLOCK_UPDATE_ARGS_SIZE <= args.len() bytes.
    unsafe {
        syscall3(
            crate::consts::SYS_CLOCK_UPDATE,
            handle as u64,
            options,
            args.as_ptr() as u64,
        )
    }
}

/// Adjust a clock.
pub fn zx_clock_adjust(resource: HandleValue, clock_id: u32, offset: i64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_CLOCK_ADJUST,
            resource as u64,
            clock_id as u64,
            offset as u64,
        )
    }
}

/// Get monotonic time via kernel (not vDSO).
pub fn zx_clock_get_monotonic_via_kernel() -> i64 {
    // Raw-value syscall: use the 64-bit return path — a ZxStatus
    // (i32) return would truncate and sign-extend the timestamp.
    // SAFETY: no pointer arguments.
    unsafe { syscall0_i64(crate::consts::SYS_CLOCK_GET_MONOTONIC_VIA_KERNEL) }
}

/// Add entropy to the CPRNG.
pub fn zx_cprng_add_entropy(buffer: &[u8]) -> ZxStatus {
    // SAFETY: `buffer` is a live slice; the kernel reads only within
    // its extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_CPRNG_ADD_ENTROPY,
            buffer.as_ptr() as u64,
            buffer.len() as u64,
        )
    }
}

/// Send a debug command.
pub fn zx_debug_send_command(resource: HandleValue, buffer: &[u8]) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_DEBUG_SEND_COMMAND,
            resource as u64,
            buffer.as_ptr() as u64,
            buffer.len() as u64,
        )
    }
}

/// Check if a handle is valid.
pub fn zx_handle_check_valid(handle: HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall1(crate::consts::SYS_HANDLE_CHECK_VALID, handle as u64) }
}

/// Create a profile.
///
/// `profile_info` must be a full `zx_profile_info_t` — the kernel
/// reads a fixed 96-byte record (`PROFILE_INFO_SIZE`) regardless of
/// the slice length, so the parameter is a fixed-size array
/// reference (#536 review: a `&[u8]` of any length let a short slice
/// make the kernel read past its end).
pub fn zx_profile_create(
    root_job: HandleValue,
    options: u32,
    profile_info: &[u8; crate::types::PROFILE_INFO_SIZE],
    out: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or fixed-size array; the kernel reads exactly
    // PROFILE_INFO_SIZE bytes, which the parameter type guarantees.
    unsafe {
        syscall4(
            crate::consts::SYS_PROFILE_CREATE,
            root_job as u64,
            options as u64,
            profile_info.as_ptr() as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Set a profile on a thread.
pub fn zx_object_set_profile(handle: HandleValue, profile: HandleValue, options: u32) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_OBJECT_SET_PROFILE,
            handle as u64,
            profile as u64,
            options as u64,
        )
    }
}

/// Cancel port notifications.
pub fn zx_port_cancel(port: HandleValue, source: HandleValue, key: u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_PORT_CANCEL,
            port as u64,
            source as u64,
            key,
        )
    }
}

/// Cancel port notifications by key.
pub fn zx_port_cancel_key(port: HandleValue, options: u32, key: u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_PORT_CANCEL_KEY,
            port as u64,
            options as u64,
            key,
        )
    }
}

/// Shutdown a socket.
pub fn zx_socket_shutdown(handle: HandleValue, options: u32) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_SOCKET_SHUTDOWN,
            handle as u64,
            options as u64,
        )
    }
}

/// Set socket disposition.
pub fn zx_socket_set_disposition(
    handle: HandleValue,
    disposition: u32,
    disposition_peer: u32,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall3(
            crate::consts::SYS_SOCKET_SET_DISPOSITION,
            handle as u64,
            disposition as u64,
            disposition_peer as u64,
        )
    }
}

/// Suspend a task, returning a suspend token.
pub fn zx_task_suspend_token(handle: HandleValue, token: &mut HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_TASK_SUSPEND_TOKEN,
            handle as u64,
            token as *mut HandleValue as u64,
        )
    }
}

/// VMO op_range.
pub fn zx_vmo_op_range(
    handle: HandleValue,
    op: u32,
    offset: u64,
    size: u64,
    buffer: &mut [u8],
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_VMO_OP_RANGE,
            handle as u64,
            op as u64,
            offset,
            size,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
        )
    }
}

/// Get VMO stream size.
pub fn zx_vmo_get_stream_size(handle: HandleValue, size: &mut u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall2(
            crate::consts::SYS_VMO_GET_STREAM_SIZE,
            handle as u64,
            size as *mut u64 as u64,
        )
    }
}

/// Set VMO stream size.
pub fn zx_vmo_set_stream_size(handle: HandleValue, size: u64) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall2(crate::consts::SYS_VMO_SET_STREAM_SIZE, handle as u64, size) }
}

/// Transfer data between VMOs.
pub fn zx_vmo_transfer_data(
    dst_vmo: HandleValue,
    options: u32,
    offset: u64,
    length: u64,
    src_vmo: HandleValue,
    src_offset: u64,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_VMO_TRANSFER_DATA,
            dst_vmo as u64,
            options as u64,
            offset,
            length,
            src_vmo as u64,
            src_offset,
        )
    }
}

/// Create a physical VMO.
pub fn zx_vmo_create_physical(
    resource: HandleValue,
    paddr: u64,
    size: u64,
    out: &mut HandleValue,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_VMO_CREATE_PHYSICAL,
            resource as u64,
            paddr,
            size,
            out as *mut HandleValue as u64,
        )
    }
}

/// Map a clock VMO into a VMAR.
pub fn zx_vmar_map_clock(
    vmar: HandleValue,
    options: u32,
    offset: u64,
    clock: HandleValue,
    size: u64,
    mapped_addr: &mut usize,
) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall6(
            crate::consts::SYS_VMAR_MAP_CLOCK,
            vmar as u64,
            options as u64,
            offset,
            clock as u64,
            size,
            mapped_addr as *mut usize as u64,
        )
    }
}

/// Create a sampler.
///
/// The kernel reads a fixed 16-byte `zx_sampler_config_t` (period
/// then buffer size, both u64) regardless of the slice length.
/// This wrapper rejects shorter slices before the syscall (#536
/// review: the kernel could otherwise read past the slice).
pub fn zx_sampler_create(
    resource: HandleValue,
    options: u32,
    config: &[u8],
    out: &mut HandleValue,
) -> ZxStatus {
    const SAMPLER_CONFIG_SIZE: usize = 16;
    if config.len() < SAMPLER_CONFIG_SIZE {
        return ZX_ERR_INVALID_ARGS;
    }
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel reads at most
    // SAMPLER_CONFIG_SIZE <= config.len() bytes.
    unsafe {
        syscall4(
            crate::consts::SYS_SAMPLER_CREATE,
            resource as u64,
            options as u64,
            config.as_ptr() as u64,
            out as *mut HandleValue as u64,
        )
    }
}

/// Start a sampler.
pub fn zx_sampler_start(handle: HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall1(crate::consts::SYS_SAMPLER_START, handle as u64) }
}

/// Stop a sampler.
pub fn zx_sampler_stop(handle: HandleValue) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe { syscall1(crate::consts::SYS_SAMPLER_STOP, handle as u64) }
}

/// Read sampler data.
pub fn zx_sampler_read(handle: HandleValue, buffer: &mut [u8], actual: &mut usize) -> ZxStatus {
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel accesses only within its
    // extent per the syscall contract.
    unsafe {
        syscall4(
            crate::consts::SYS_SAMPLER_READ,
            handle as u64,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
            actual as *mut usize as u64,
        )
    }
}

/// Get system performance info.
///
/// The kernel writes `count` records into `info` with no length
/// argument: 12-byte `zx_cpu_performance_info_t` records for the
/// scale topics, 24-byte `zx_cpu_perf_limit_t` records for
/// `ZX_CPU_PERF_LIMIT` (topic 3). This wrapper validates that the
/// slice covers the full `count * record_size` extent before the
/// syscall (#536 review): without the check, the kernel can write
/// past a short slice.
pub fn zx_system_get_performance_info(
    resource: HandleValue,
    topic: u32,
    count: usize,
    info: &mut [u8],
    output_count: &mut usize,
) -> ZxStatus {
    // Topic constant matching the kernel's sys_system_get_performance_info.
    const ZX_CPU_PERF_LIMIT: u32 = 3;
    let record_size: usize = if topic == ZX_CPU_PERF_LIMIT { 24 } else { 12 };
    match count.checked_mul(record_size) {
        Some(needed) if info.len() >= needed => {}
        // Undersized (or overflow-sized) buffer: refuse before the
        // kernel can write past the slice.
        _ => return ZX_ERR_BUFFER_TOO_SMALL,
    }
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel writes at most
    // `count * record_size <= info.len()` bytes of `info`.
    unsafe {
        syscall5(
            crate::consts::SYS_SYSTEM_GET_PERFORMANCE_INFO,
            resource as u64,
            topic as u64,
            count as u64,
            info.as_mut_ptr() as u64,
            output_count as *mut usize as u64,
        )
    }
}

/// Set system performance info.
///
/// The kernel's `count` parameter is a number of ENTRIES (12-byte
/// `zx_cpu_performance_info_t` records; 24-byte
/// `zx_cpu_perf_limit_t` records for topic 3), bounded by the online
/// CPU count. This wrapper derives the count from the slice length
/// (floor division), so the kernel can never read past `info`
/// (#536 review: the byte length was passed as the entry count). An
/// empty slice yields count 0, which the kernel rejects with
/// `ZX_ERR_OUT_OF_RANGE`.
pub fn zx_system_set_performance_info(resource: HandleValue, topic: u32, info: &[u8]) -> ZxStatus {
    // Topic constant matching the kernel's sys_system_set_performance_info.
    const ZX_CPU_PERF_LIMIT: u32 = 3;
    let entry_size: usize = if topic == ZX_CPU_PERF_LIMIT { 24 } else { 12 };
    let count = info.len() / entry_size;
    // SAFETY: every pointer argument is derived from a live
    // reference or slice; the kernel reads at most
    // `count * entry_size <= info.len()` bytes of `info`.
    unsafe {
        syscall4(
            crate::consts::SYS_SYSTEM_SET_PERFORMANCE_INFO,
            resource as u64,
            topic as u64,
            info.as_ptr() as u64,
            count as u64,
        )
    }
}

/// Channel call (finish phase).
///
/// # Safety
/// The kernel reads a full `ChannelCallArgs` (48 bytes) from `args`
/// — the slice must be at least that large and hold a struct with
/// the ABI layout. The struct's buffer pointers may also be used to
/// complete the transfer per the syscall contract, so this wrapper
/// (like the raw ABI) is `unsafe` (#536 review).
pub unsafe fn zx_channel_call_finish(
    deadline: i64,
    args: &[u8],
    actual_bytes: &mut u32,
    actual_handles: &mut u32,
) -> ZxStatus {
    syscall4(
        crate::consts::SYS_CHANNEL_CALL_FINISH,
        deadline as u64,
        args.as_ptr() as u64,
        actual_bytes as *mut u32 as u64,
        actual_handles as *mut u32 as u64,
    )
}

/// Channel call etc (no-retry phase).
///
/// # Safety
/// The kernel reads a full `ChannelCallEtcArgs` (48 bytes) from
/// `args` and dereferences its embedded `wr_bytes`/`wr_handles`/
/// `rd_bytes`/`rd_handles` pointers with the struct's counts. The
/// slice must be at least that large, hold the ABI layout, and
/// describe valid buffers — this wrapper cannot check any of that,
/// which is why it (like the raw ABI) is `unsafe` (#536 review).
pub unsafe fn zx_channel_call_etc_noretry(
    handle: HandleValue,
    options: u32,
    deadline: i64,
    args: &[u8],
    actual_bytes: &mut u32,
    actual_handles: &mut u32,
) -> ZxStatus {
    syscall6(
        crate::consts::SYS_CHANNEL_CALL_ETC_NORETRY,
        handle as u64,
        options as u64,
        deadline as u64,
        args.as_ptr() as u64,
        actual_bytes as *mut u32 as u64,
        actual_handles as *mut u32 as u64,
    )
}

/// Channel call etc (finish phase).
///
/// # Safety
/// `args` must be a slice of at least `size_of::<ChannelCallEtcArgs>()`
/// bytes holding the ABI-layout struct: today's kernel only inspects
/// the thread state, but the syscall contract lets it read the full
/// struct (with embedded pointers) to complete the transfer, so this
/// wrapper (like the raw ABI) is `unsafe` (#536 review).
pub unsafe fn zx_channel_call_etc_finish(
    deadline: i64,
    args: &[u8],
    actual_bytes: &mut u32,
    actual_handles: &mut u32,
) -> ZxStatus {
    syscall4(
        crate::consts::SYS_CHANNEL_CALL_ETC_FINISH,
        deadline as u64,
        args.as_ptr() as u64,
        actual_bytes as *mut u32 as u64,
        actual_handles as *mut u32 as u64,
    )
}

/// Raw, pointer-shaped syscall bindings for the adversarial-input
/// tests (#913/#536): safe wrappers cannot express deliberately-invalid
/// pointer arguments (NULL buffers with nonzero counts, etc.) that the
/// kernel must reject. Test-only surface — not for normal use.
pub mod raw {
    use super::*;

    /// VMO op_range.
    pub unsafe fn zx_vmo_op_range(
        handle: HandleValue,
        op: u32,
        offset: u64,
        size: u64,
        buffer: *mut u8,
        buffer_size: usize,
    ) -> ZxStatus {
        syscall6(
            crate::consts::SYS_VMO_OP_RANGE,
            handle as u64,
            op as u64,
            offset,
            size,
            buffer as u64,
            buffer_size as u64,
        )
    }

    /// Write a message to a channel (extended version with handle dispositions).
    ///
    /// # Safety
    /// All pointers must be valid for the specified sizes.
    pub unsafe fn zx_channel_write_etc(
        handle: HandleValue,
        options: u32,
        bytes: *const u8,
        num_bytes: u32,
        handles: *mut crate::types::HandleDisposition,
        num_handles: u32,
    ) -> ZxStatus {
        syscall6(
            crate::consts::SYS_CHANNEL_WRITE_ETC,
            handle as u64,
            options as u64,
            bytes as u64,
            num_bytes as u64,
            handles as u64,
            num_handles as u64,
        )
    }

    /// Read from a FIFO.
    pub unsafe fn zx_fifo_read(
        handle: HandleValue,
        elem_size: usize,
        data: *mut u8,
        count: usize,
        actual_count: *mut usize,
    ) -> ZxStatus {
        syscall5(
            crate::consts::SYS_FIFO_READ,
            handle as u64,
            elem_size as u64,
            data as u64,
            count as u64,
            actual_count as u64,
        )
    }

    /// Draw random bytes.
    ///
    /// # Safety
    /// `buffer` must point to `buffer_size` valid bytes.
    pub unsafe fn zx_cprng_draw_once(buffer: *mut u8, buffer_size: usize) -> ZxStatus {
        syscall2(
            crate::consts::SYS_CPRNG_DRAW_ONCE,
            buffer as u64,
            buffer_size as u64,
        )
    }

    /// Read data from a socket.
    ///
    /// # Safety
    /// `buffer` must point to `buffer_size` valid bytes.
    pub unsafe fn zx_socket_read(
        handle: HandleValue,
        options: u32,
        buffer: *mut u8,
        buffer_size: usize,
        actual: *mut usize,
    ) -> ZxStatus {
        syscall5(
            crate::consts::SYS_SOCKET_READ,
            handle as u64,
            options as u64,
            buffer as u64,
            buffer_size as u64,
            actual as u64,
        )
    }

    /// Write to a FIFO.
    pub unsafe fn zx_fifo_write(
        handle: HandleValue,
        elem_size: usize,
        data: *const u8,
        count: usize,
        actual_count: *mut usize,
    ) -> ZxStatus {
        syscall5(
            crate::consts::SYS_FIFO_WRITE,
            handle as u64,
            elem_size as u64,
            data as u64,
            count as u64,
            actual_count as u64,
        )
    }

    /// Read from the kernel debug log.
    ///
    /// # Safety
    /// `buffer` must point to valid memory.
    pub unsafe fn zx_debuglog_read(
        handle: HandleValue,
        options: u32,
        buffer: *mut u8,
        buffer_size: usize,
    ) -> ZxStatus {
        syscall4(
            crate::consts::SYS_DEBUGLOG_READ,
            handle as u64,
            options as u64,
            buffer as u64,
            buffer_size as u64,
        )
    }

    /// Read a counter value.
    pub unsafe fn zx_counter_read(handle: HandleValue, value: *mut i64) -> ZxStatus {
        syscall2(crate::consts::SYS_COUNTER_READ, handle as u64, value as u64)
    }

    pub unsafe fn zx_channel_read(
        handle: HandleValue,
        options: u32,
        bytes: *mut u8,
        handles: *mut HandleValue,
        num_bytes: u32,
        num_handles: u32,
        actual_bytes: *mut u32,
        actual_handles: *mut u32,
    ) -> ZxStatus {
        syscall8(
            crate::consts::SYS_CHANNEL_READ,
            handle as u64,
            options as u64,
            bytes as u64,
            handles as u64,
            num_bytes as u64,
            num_handles as u64,
            actual_bytes as u64,
            actual_handles as u64,
        )
    }

    /// Write a message to a channel.
    ///
    /// # Safety
    /// All pointers must be valid for the specified sizes.
    pub unsafe fn zx_channel_write(
        handle: HandleValue,
        options: u32,
        bytes: *const u8,
        num_bytes: u32,
        handles: *const HandleValue,
        num_handles: u32,
    ) -> ZxStatus {
        syscall6(
            crate::consts::SYS_CHANNEL_WRITE,
            handle as u64,
            options as u64,
            bytes as u64,
            num_bytes as u64,
            handles as u64,
            num_handles as u64,
        )
    }

    /// Get information about an object.
    ///
    /// # Safety
    /// `buffer` must point to `buffer_size` valid bytes. Output pointers must be valid.
    pub unsafe fn zx_object_get_info(
        handle: HandleValue,
        topic: u32,
        buffer: *mut u8,
        buffer_size: usize,
        actual: *mut usize,
        avail: *mut usize,
    ) -> ZxStatus {
        syscall6(
            crate::consts::SYS_OBJECT_GET_INFO,
            handle as u64,
            topic as u64,
            buffer as u64,
            buffer_size as u64,
            actual as u64,
            avail as u64,
        )
    }

    /// Get a property of an object.
    ///
    /// # Safety
    /// `value` must point to `value_size` valid bytes.
    pub unsafe fn zx_object_get_property(
        handle: HandleValue,
        property: u32,
        value: *mut u8,
        value_size: usize,
    ) -> ZxStatus {
        syscall4(
            crate::consts::SYS_OBJECT_GET_PROPERTY,
            handle as u64,
            property as u64,
            value as u64,
            value_size as u64,
        )
    }

    /// Set system performance info.
    pub unsafe fn zx_system_set_performance_info(
        resource: HandleValue,
        topic: u32,
        info: *const u8,
        count: usize,
    ) -> ZxStatus {
        syscall4(
            crate::consts::SYS_SYSTEM_SET_PERFORMANCE_INFO,
            resource as u64,
            topic as u64,
            info as u64,
            count as u64,
        )
    }

    /// Write a debug message to the kernel log.
    ///
    /// # Safety
    /// `buf` must point to `len` valid bytes.
    pub unsafe fn zx_debug_write(buf: *const u8, len: usize) -> ZxStatus {
        syscall2(crate::consts::SYS_DEBUG_WRITE, buf as u64, len as u64)
    }

    /// Send a debug command.
    pub unsafe fn zx_debug_send_command(
        resource: HandleValue,
        buffer: *const u8,
        buffer_size: usize,
    ) -> ZxStatus {
        syscall3(
            crate::consts::SYS_DEBUG_SEND_COMMAND,
            resource as u64,
            buffer as u64,
            buffer_size as u64,
        )
    }

    /// Raw debug read syscall.
    pub unsafe fn zx_debug_read(
        resource: HandleValue,
        buf: *mut u8,
        buf_size: u32,
        actual: *mut u32,
    ) -> ZxStatus {
        syscall4(
            crate::consts::SYS_DEBUG_READ,
            resource as u64,
            buf as u64,
            buf_size as u64,
            actual as u64,
        )
    }

    /// Read from a VMO.
    ///
    /// # Safety
    /// `buf` must be valid for `buf_size` bytes.
    pub unsafe fn zx_vmo_read(
        handle: HandleValue,
        buf: *mut u8,
        offset: u64,
        buf_size: usize,
    ) -> ZxStatus {
        syscall4(
            crate::consts::SYS_VMO_READ,
            handle as u64,
            buf as u64,
            offset,
            buf_size as u64,
        )
    }

    /// Write to a VMO.
    ///
    /// # Safety
    /// `buf` must be valid for `buf_size` bytes.
    pub unsafe fn zx_vmo_write(
        handle: HandleValue,
        buf: *const u8,
        offset: u64,
        buf_size: usize,
    ) -> ZxStatus {
        syscall4(
            crate::consts::SYS_VMO_WRITE,
            handle as u64,
            buf as u64,
            offset,
            buf_size as u64,
        )
    }

    /// Write data to a socket.
    ///
    /// # Safety
    /// `buffer` must point to `buffer_size` valid bytes.
    pub unsafe fn zx_socket_write(
        handle: HandleValue,
        options: u32,
        buffer: *const u8,
        buffer_size: usize,
        actual: *mut usize,
    ) -> ZxStatus {
        syscall5(
            crate::consts::SYS_SOCKET_WRITE,
            handle as u64,
            options as u64,
            buffer as u64,
            buffer_size as u64,
            actual as u64,
        )
    }

    /// Add entropy to the CPRNG.
    pub unsafe fn zx_cprng_add_entropy(buffer: *const u8, buffer_size: usize) -> ZxStatus {
        syscall2(
            crate::consts::SYS_CPRNG_ADD_ENTROPY,
            buffer as u64,
            buffer_size as u64,
        )
    }

    /// Queue a packet to a port.
    ///
    /// # Safety
    /// `packet` must point to a valid `zx_port_packet_t`.
    pub unsafe fn zx_port_queue(handle: HandleValue, packet: *const u8) -> ZxStatus {
        syscall2(crate::consts::SYS_PORT_QUEUE, handle as u64, packet as u64)
    }

    /// Create a channel pair.
    ///
    /// # Safety
    /// `out0` and `out1` must be valid pointers.
    pub unsafe fn zx_channel_create(
        options: u32,
        out0: *mut HandleValue,
        out1: *mut HandleValue,
    ) -> ZxStatus {
        syscall3(
            crate::consts::SYS_CHANNEL_CREATE,
            options as u64,
            out0 as u64,
            out1 as u64,
        )
    }

    /// Wait on a futex.
    pub unsafe fn zx_futex_wait(
        value_ptr: *const i32,
        current_value: i32,
        new_futex_owner: HandleValue,
        deadline: i64,
    ) -> ZxStatus {
        syscall4(
            crate::consts::SYS_FUTEX_WAIT,
            value_ptr as u64,
            current_value as u64,
            new_futex_owner as u64,
            deadline as u64,
        )
    }

    /// Get system performance info.
    pub unsafe fn zx_system_get_performance_info(
        resource: HandleValue,
        topic: u32,
        count: usize,
        info: *mut u8,
        output_count: *mut usize,
    ) -> ZxStatus {
        syscall5(
            crate::consts::SYS_SYSTEM_GET_PERFORMANCE_INFO,
            resource as u64,
            topic as u64,
            count as u64,
            info as u64,
            output_count as u64,
        )
    }
}

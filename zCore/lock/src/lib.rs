#![no_std]

//! Low-level lock primitives.
//!
//! # Lock types
//!
//! - [`KernelMutex`] / [`KernelMutexGuard`]: Adaptive spin-then-yield
//!   mutex for kernel object state accessed from task context only.
//!   The holder may be preempted; waiters yield via the registered
//!   yield function (see [`set_yield_fn`]). Interrupt handlers must
//!   NOT acquire it.
//!
//! - [`Mutex`] / [`MutexGuard`]: Interrupt-disabling spinlock (ticket
//!   variant on bare-metal). Use ONLY for locks accessed from
//!   interrupt context (timer, console, heap allocator) or that must
//!   not be preempted while held. Everything else should use
//!   `KernelMutex` — see the lock-ordering work in #829.

pub mod lockgraph;
pub mod mutex;

/// #967: a lock-free error-report sink for contexts that cannot take
/// the logging path (a spinlock re-entry report may itself be on the
/// console lock). Registered by the HAL at boot with the early
/// console; unregistered (unit tests, libos without wiring) = no-op.
static EARLY_ERROR_FN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register the lock-free error sink (the early console). Call once
/// during kernel init.
pub fn set_early_error_fn(f: fn(&str)) {
    EARLY_ERROR_FN.store(f as usize, core::sync::atomic::Ordering::Release);
}

#[doc(hidden)]
pub fn early_error(msg: &str) {
    let ptr = EARLY_ERROR_FN.load(core::sync::atomic::Ordering::Acquire);
    if ptr != 0 {
        // SAFETY: stored from a valid `fn(&str)` registered once at
        // boot that lives for the kernel's lifetime.
        let f: fn(&str) = unsafe { core::mem::transmute(ptr) };
        f(msg);
    }
}

/// Formatting variant of [`early_error`] for IRQ-context diagnostics.
///
/// Formats into a stack buffer (no allocation, no logging/lock path)
/// and writes through the registered early sink. Long messages are
/// truncated. Use this from interrupt context and from code holding a
/// lock whose holder may be the console writer — a blocking logger
/// there can wedge the CPU with interrupts disabled.
#[doc(hidden)]
pub fn early_error_fmt(args: core::fmt::Arguments<'_>) {
    struct Buf {
        bytes: [u8; 320],
        len: usize,
    }
    impl core::fmt::Write for Buf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let n = s.len().min(self.bytes.len() - self.len);
            self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }
    let mut b = Buf {
        bytes: [0u8; 320],
        len: 0,
    };
    let _ = core::fmt::write(&mut b, args);
    if let Ok(s) = core::str::from_utf8(&b.bytes[..b.len]) {
        early_error(s);
    }
}
pub use mutex::{set_cpu_id_fn, set_yield_fn, KernelMutex, KernelMutexGuard};

#[cfg(all(target_os = "none", target_arch = "x86_64"))]
pub use interrupt::set_gs_depth_ready;

#[cfg(target_os = "none")]
pub use interrupt::{preemptible_poll, set_preemptible_poll};

cfg_if::cfg_if! {
    if #[cfg(all(target_os = "none", feature = "ticket"))] {
        extern crate alloc;
        mod interrupt;
        pub mod rwlock;
        pub use rwlock::*;
        pub mod ticket;
        /// Interrupt-disabling spinlock. Disables interrupts on acquire,
        /// restores on drop. Use only for locks accessed from interrupt
        /// handlers (timer, console, allocator) or that must not be
        /// preempted while held. For kernel object state, use
        /// [`KernelMutex`] instead.
        pub use ticket::{InterruptSpinLock as IrqLock, InterruptSpinLockGuard as IrqLockGuard};
    } else if #[cfg(target_os = "none")] {
        extern crate alloc;
        mod interrupt;
        pub mod rwlock;
        pub use rwlock::*;
        pub mod spin;
        /// Interrupt-disabling spinlock. See ticket variant docs.
        pub use spin::{SpinMutex as IrqLock, SpinMutexGuard as IrqLockGuard};
    } else {
        pub use spin::*;
        /// Host-mode alias: on host, the spin crate's Mutex is used
        /// (no irq-disable needed). The name is consistent with the
        /// bare-metal IrqLock for callers.
        pub use spin::{Mutex as IrqLock, MutexGuard as IrqLockGuard};
    }
}

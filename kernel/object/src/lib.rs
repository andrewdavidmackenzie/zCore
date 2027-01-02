//! Zircon kernel objects
//!
//! # Feature flags
//!
//! - `elf`: Enables `object::util::elf_loader`.
//! - `hypervisor`: Enables `object::hypervisor` (`Guest` and `Vcpu`).

#![cfg_attr(not(test), no_std)]
// The `impl_downcast!` macro from `downcast-rs` triggers this lint; we cannot fix upstream.
#![allow(clippy::multiple_bound_locations)]
// #![deny(missing_docs)] // effectively unenforced

extern crate alloc;

#[macro_use]
extern crate log;

/// #1103/#1146: the combined wake-loss probe for the executor's
/// lost-wake responder. A koid of a port OR channel that is READABLE
/// with work still queued — while a task is parked on it with no
/// pending notify — is a demonstrated lost wake: the waiter's
/// `wait_signal(READABLE)` oneshot fired into a stale or recycled
/// waker slot (or was lost at registration). Registered into the
/// executor at boot (`kernel/src/main.rs`).
pub fn probe_lost_wake(koid: u64) -> bool {
    signal::port::probe_lost_wake_port(koid) || ipc::probe_lost_wake_channel(koid)
}

pub mod debuglog;
pub mod dev;
mod error;
/// Kernel-object invariants and the `inv!` assert macro (#888).
#[macro_use]
pub mod invariants;
#[cfg(feature = "hypervisor")]
pub mod hypervisor;
pub mod ipc;
pub mod kobject;
pub mod mutex;
pub mod signal;
pub mod task;
pub mod util;
pub mod vm;
pub mod wake_diag;

pub use self::error::*;

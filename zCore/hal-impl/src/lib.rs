//! Hardware Abstraction Layer

#![cfg_attr(not(feature = "libos"), no_std)]
#![cfg_attr(feature = "libos", feature(thread_id_value))]
// #![feature(core_intrinsics)]
#![allow(clippy::uninit_vec)]
#![allow(static_mut_refs)]
#![deny(warnings)]
// JUST FOR DEBUG
#![allow(dead_code)]

extern crate alloc;
#[macro_use]
extern crate log;

use cfg_if::cfg_if;

#[macro_use]
mod macros;

mod common;
pub mod config;
mod hal_fn;
mod kernel_handler;
mod utils;

pub mod device_registry;
pub mod heap;

cfg_if! {
    if #[cfg(feature = "libos")] {
        #[path = "libos/mod.rs"]
        mod imp;
    } else {
        #[path = "bare/mod.rs"]
        mod imp;
    }
}

pub(crate) use config::KCONFIG;
pub(crate) use kernel_handler::KHANDLER;

#[cfg(target_arch = "aarch64")]
pub use common::aarch64_exception::*;
/// Physical-frame handle from the common frame allocator (bare metal).
pub use common::mem::PhysFrame;
pub use common::vm::{clear_active_page_table, set_active_page_table, switch_to_kernel_page_table};
pub use common::{addr, console, context, defs::*, ipi::*, user};
pub use config::KernelConfig;
pub use imp::{
    boot::{primary_init, primary_init_early, secondary_init},
    *,
};
pub use kernel_handler::KernelHandler;
pub use kernel_handler::KernelTrapInfo;
pub use kernel_handler::KernelTrapOutcome;
pub use utils::{lazy_init::LazyInit, mpsc_queue::MpscQueue};

/// LibOS-specific frame allocation functions (mock physical memory).
#[cfg(feature = "libos")]
pub mod libos_frame {
    pub use crate::imp::mem::{frame_alloc, frame_alloc_contiguous, frame_dealloc};
}

/// Host-mode COW fault handler (signal-based page fault handling).
#[cfg(feature = "libos")]
pub mod cow {
    pub use crate::imp::cow_handler::{install_cow_handler, register_cow_callback};
}

/// Get per-CPU scheduler statistics.
pub fn cpu_sched_stats(cpu_id: usize) -> (u64, u64, u64, u64) {
    let stats = executor::cpu_stats(cpu_id);
    (
        stats
            .context_switches
            .load(core::sync::atomic::Ordering::Relaxed),
        stats
            .reschedules
            .load(core::sync::atomic::Ordering::Relaxed),
        stats.preempts.load(core::sync::atomic::Ordering::Relaxed),
        stats.yields.load(core::sync::atomic::Ordering::Relaxed),
    )
}

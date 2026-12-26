//! Hardware Abstraction Layer

#![cfg_attr(not(feature = "libos"), no_std)]
#![cfg_attr(feature = "libos", feature(thread_id_value))]
// #![feature(core_intrinsics)]
#![allow(clippy::uninit_vec)]
#![allow(static_mut_refs)]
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

/// #1107 (CodeRabbit): settle arch modes derivable from the raw
/// #1062: heap lock ticket state for diagnostics. On bare-metal,
/// reads the real lock; on libos, returns a stub (no heap lock).
#[cfg(all(target_os = "none", not(feature = "libos")))]
pub fn heap_lock_state() -> (usize, usize, usize) {
    imp::memory::heap_lock_state()
}

#[cfg(any(not(target_os = "none"), feature = "libos"))]
pub fn heap_lock_state() -> (usize, usize, usize) {
    (0, 0, usize::MAX)
}

/// (compile-time) cmdline BEFORE the first timestamped log line.
///
/// The logger reads `timer_now()` per message, and `memory::init()`
/// logs immediately after `logging::init` — long before
/// `primary_init_early` parses the DTB. On aarch64 the generic-timer
/// counter mode (`timer=virtual`) determines WHICH counter
/// `timer_now()` reads (CNTPCT vs CNTVCT — different clock domains
/// under HVF, see `bare/arch/aarch64/timer.rs`); letting the mode flip
/// at DTB-parse time would put early timestamps and later ones in
/// different domains. The pre-scan here settles the mode up front from
/// the compile-time cmdline; `parse_dtb` remains authoritative (its
/// flag stores are idempotent) for DTB-provided tokens.
pub fn early_cmdline_init(cmdline: &str) {
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    {
        if cmdline.split_whitespace().any(|t| t == "timer=virtual") {
            imp::arch::timer::set_virtual_timer();
        }
        if cmdline.split_whitespace().any(|t| t == "gic=v3") {
            imp::arch::drivers::set_gic_v3(true);
        }
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    let _ = cmdline;
}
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

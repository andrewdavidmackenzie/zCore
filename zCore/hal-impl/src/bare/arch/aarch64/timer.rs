//! ARM Generic Timer — one-shot mode using CVAL (absolute comparator).
//!
//! QEMU virt: uses the physical timer (CNTP, PPI 14 = IRQ 30).
//! RPi 400 / Jolla C2: uses the virtual timer (CNTV, PPI 11 = IRQ 27).
//! The physical counter (CNTPCT_EL0) is used for reading wall time on both.
//!
//! Instead of periodic TVAL-based triggering, we write the exact deadline
//! to CVAL (comparator value register). The timer fires when the counter
//! reaches the comparator, matching Fuchsia's one-shot model.

use core::time::Duration;
use cortex_a::{asm::barrier, registers::*};
use tock_registers::interfaces::{Readable, Writeable};

pub fn timer_now() -> Duration {
    unsafe { barrier::isb(barrier::SY) }
    let cnt = CNTPCT_EL0.get();
    let freq = CNTFRQ_EL0.get();
    let secs = cnt / freq;
    let rem = cnt % freq;
    Duration::new(secs, (rem * 1_000_000_000 / freq) as u32)
}

/// Convert a monotonic `Duration` to a counter tick value.
fn duration_to_cntpct(d: Duration) -> u64 {
    let freq = CNTFRQ_EL0.get();
    // d.as_nanos() * freq / 1_000_000_000
    (d.as_nanos() * freq as u128 / 1_000_000_000) as u64
}

/// Program the ARM generic timer to fire at `deadline` (monotonic).
///
/// Writes the absolute comparator value (CVAL) so the timer fires
/// when the counter reaches the deadline. If the deadline is in the
/// past, the timer fires immediately.
/// Whether to use the virtual timer. Selected by the `timer=virtual`
/// kernel command line (needed under a hypervisor, where EL1 physical timer
/// writes trap); hardware boards always use it. Default is the physical
/// timer, which is required on bare-metal EL1 with no EL2 (CNTV_* is
/// undefined there).
pub fn using_virtual_timer() -> bool {
    #[cfg(any(feature = "board-raspi400", feature = "board-jollac2"))]
    {
        true
    }
    #[cfg(not(any(feature = "board-raspi400", feature = "board-jollac2")))]
    {
        VIRTUAL_TIMER.load(core::sync::atomic::Ordering::Relaxed)
    }
}

/// Enable the virtual timer for this boot (from `timer=virtual`).
pub fn set_virtual_timer() {
    #[cfg(not(any(feature = "board-raspi400", feature = "board-jollac2")))]
    {
        // See using_virtual_timer: the flag lives in that function's scope,
        // so store through a module-level atomic instead.
        VIRTUAL_TIMER.store(true, core::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(not(any(feature = "board-raspi400", feature = "board-jollac2")))]
static VIRTUAL_TIMER: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn set_oneshot_timer(deadline: Duration) {
    let cval = duration_to_cntpct(deadline);
    if using_virtual_timer() {
        CNTV_CVAL_EL0.set(cval);
    } else {
        CNTP_CVAL_EL0.set(cval);
    }
}

pub fn init() {
    let backstop = timer_now() + Duration::from_millis(10);

    // Enable EL0 reads of the physical and virtual counters
    // (CNTKCTL_EL1.EL0PCTEN | EL0VCTEN). Fuchsia's vDSO reads the
    // counters directly from user mode for its fasttime clock paths
    // (`mrs CNTVCT_EL0`); without these bits every such read traps
    // to EL1 as an unknown exception (#523 aarch64 phase C).
    unsafe {
        let mut cntkctl: u64;
        core::arch::asm!("mrs {}, cntkctl_el1", out(reg) cntkctl);
        cntkctl |= 0x3;
        core::arch::asm!("msr cntkctl_el1, {}", in(reg) cntkctl);
    }

    if using_virtual_timer() {
        CNTV_CTL_EL0.write(CNTV_CTL_EL0::ENABLE::SET);
        set_oneshot_timer(backstop);
        info!(
            "timer: virtual timer enabled (one-shot), CNTFRQ={}",
            CNTFRQ_EL0.get()
        );
    } else {
        CNTP_CTL_EL0.write(CNTP_CTL_EL0::ENABLE::SET);
        set_oneshot_timer(backstop);
    }
}

/// The ARM generic timer frequency (CNTFRQ_EL0) in Hz — the rate of
/// the ticks the vDSO's fasttime paths read from user mode.
pub fn frequency() -> u32 {
    CNTFRQ_EL0.get() as u32
}

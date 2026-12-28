use core::time::Duration;

use crate::imp::timer::MAX_TIMER_INTERVAL;
use ::drivers::irq::x86::Apic;

/// MSR address for IA32_TSC_DEADLINE.
const IA32_TSC_DEADLINE: u32 = 0x6E0;

/// Whether this CPU supports TSC Deadline mode (cached after first check).
static TSC_DEADLINE_SUPPORTED: spin::Once<bool> = spin::Once::new();

pub(crate) fn has_tsc_deadline() -> bool {
    *TSC_DEADLINE_SUPPORTED.call_once(|| {
        raw_cpuid::CpuId::new()
            .get_feature_info()
            .is_some_and(|f| f.has_tsc_deadline())
    })
}

/// Convert a monotonic `Duration` to a TSC cycle count.
fn duration_to_tsc(d: Duration) -> u64 {
    let freq = super::cpu::cpu_frequency() as u64;
    // d.as_nanos() * freq_mhz / 1000 = TSC cycles
    // Use u128 to avoid overflow.
    (d.as_nanos() * freq as u128 / 1000) as u64
}

pub fn timer_now() -> Duration {
    let cycle = unsafe { core::arch::x86_64::_rdtsc() };
    Duration::from_nanos(cycle * 1000 / super::cpu::cpu_frequency() as u64)
}

pub fn init() {
    // Configure the local APIC timer. Per-CPU — each core must call
    // this independently (BSP via drivers.rs, APs via timer_enable).
    use x2apic::lapic::{TimerDivide, TimerMode};

    if has_tsc_deadline() {
        // TSC Deadline mode: the APIC fires when RDTSC reaches the
        // value written to IA32_TSC_DEADLINE MSR. No divide or
        // initial count needed.
        Apic::with_local_apic(|lapic| lapic.set_timer_mode(TimerMode::TscDeadline));
        Apic::with_local_apic(|lapic| lapic.enable_timer());
        // Arm with a 10ms backstop so we get periodic preemption.
        set_oneshot_timer(timer_now() + Duration::from_millis(10));
    } else {
        // Fallback: APIC one-shot mode with divide-by-1.
        // We'll reprogram the initial count on each set_oneshot_timer.
        Apic::with_local_apic(|lapic| lapic.set_timer_mode(TimerMode::OneShot));
        Apic::with_local_apic(|lapic| lapic.set_timer_divide(TimerDivide::Div1));
        Apic::with_local_apic(|lapic| lapic.enable_timer());
        set_oneshot_timer(timer_now() + Duration::from_millis(10));
    }
    // The TSC frequency is calibrated lazily by the first
    // timer_now() call above; report it once from here (safe: not
    // inside the logger's timestamp path).
    super::cpu::report_tsc_detection();
}

/// Is this CPU's one-shot tick still armed (i.e. has it not fired
/// since it was programmed)?
///
/// A lost tick matters because the timer is one-shot: if an interrupt
/// is accepted but its handler never runs (the QEMU TCG halted-vCPU
/// delivery race), `timer_tick` never re-arms it and the CPU keeps
/// running tasks with no preemption at all. See
/// `ensure_periodic_timer_armed`.
pub fn timer_armed() -> bool {
    if has_tsc_deadline() {
        // The deadline MSR keeps the last written target after it
        // fires, so "armed" means the target is still in the future.
        let deadline =
            unsafe { x86_64::registers::model_specific::Msr::new(IA32_TSC_DEADLINE).read() };
        deadline != 0 && unsafe { core::arch::x86_64::_rdtsc() } < deadline
    } else {
        Apic::with_local_apic(|lapic| lapic.timer_current() != 0)
    }
}

/// Re-arm this CPU's periodic tick if it has expired.
///
/// Called around every `hlt` (#967). The timer is one-shot and only
/// re-armed from its own handler, so any lost timer interrupt
/// (delivered-but-never-vectored under QEMU TCG, or an EOI of an
/// abandoned in-service bit by the hlt recovery hook) permanently
/// kills preemption on that CPU: the next CPU-bound user thread then
/// spins forever and the test suite hangs (`ProcessTest.SuspendTwice`
/// was caught live with the QEMU monitor showing LVTT one-shot,
/// `current_count = 0`, while a user thread ran).
///
/// Idempotent: an already-armed tick is left untouched, so an idle
/// CPU that keeps re-entering `hlt` does not postpone its tick.
pub fn ensure_periodic_timer_armed() {
    // Mask interrupts across the check and the re-arm. If a timer
    // interrupt landed between them, its handler would arm the next
    // tick and this write would then postpone that live tick
    // (delaying software timers due before it). Restore the prior
    // state — callers may already be in an interrupt-disabled
    // section (e.g. the pre-hlt hook under an IrqLock).
    let irq_was_enabled = crate::interrupt::intr_get();
    crate::interrupt::intr_off();
    if !timer_armed() {
        set_oneshot_timer(timer_now() + MAX_TIMER_INTERVAL);
    }
    if irq_was_enabled {
        crate::interrupt::intr_on();
    }
}

/// Program the APIC timer to fire at `deadline` (monotonic).
///
/// If `deadline` is in the past, the timer fires immediately (or on
/// the next cycle). This is the platform-specific one-shot primitive
/// that matches Fuchsia's `platform_set_oneshot_timer`.
pub fn set_oneshot_timer(deadline: Duration) {
    if has_tsc_deadline() {
        let tsc_target = duration_to_tsc(deadline);
        unsafe {
            // MFENCE + CPUID serialize prior stores before arming.
            core::arch::x86_64::_mm_mfence();
            core::arch::x86_64::__cpuid(0);
            x86_64::registers::model_specific::Msr::new(IA32_TSC_DEADLINE).write(tsc_target);
        }
    } else {
        // OneShot mode: compute remaining cycles from now.
        let now = timer_now();
        let remaining = if deadline > now {
            duration_to_tsc(deadline) - duration_to_tsc(now)
        } else {
            1 // Fire immediately
        };
        // Clamp to u32::MAX (APIC initial count is 32-bit).
        let count = remaining.min(u32::MAX as u64) as u32;
        Apic::with_local_apic(|lapic| lapic.set_timer_initial(count));
    }
}

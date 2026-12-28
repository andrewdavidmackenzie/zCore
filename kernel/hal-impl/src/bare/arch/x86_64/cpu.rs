//! CPU information.

use core::sync::atomic::{AtomicUsize, Ordering};
use raw_cpuid::CpuId;

/// Number of online CPUs, set during SMP initialization from ACPI
/// discovery. Starts at 1 (BSP only) and is updated by
/// `set_num_cpus` after APs are enumerated.
static NUM_CPUS: AtomicUsize = AtomicUsize::new(1);

/// Set the online CPU count. Called from SMP init after ACPI
/// enumerates application processors. Capped at MAX_CORE_NUM
/// from the build-time config.
pub fn set_num_cpus(count: usize) {
    NUM_CPUS.store(count.min(crate::config::MAX_CORE_NUM), Ordering::Relaxed);
}

hal_fn_impl! {
    impl mod crate::hal_fn::cpu {
        fn cpu_id() -> u8 {
            CpuId::new()
                .get_feature_info()
                .unwrap()
                .initial_local_apic_id()
        }

        fn cpu_index() -> usize {
            let apic_id = CpuId::new()
                .get_feature_info()
                .unwrap()
                .initial_local_apic_id();
            super::smp::apic_id_to_logical(apic_id) as usize
        }

        fn cpu_frequency() -> u16 {
            static CPU_FREQ_MHZ: spin::Once<u16> = spin::Once::new();
            // No logging here: the logger itself timestamps with
            // timer_now() -> cpu_frequency(), so logging from this
            // path would re-enter the Once (or the logger lock).
            // `report_tsc_detection` prints the result from boot init.
            *CPU_FREQ_MHZ.call_once(detect_tsc_mhz)
        }

        fn num_cpus() -> usize {
            NUM_CPUS.load(Ordering::Relaxed)
        }

        fn cpu_is_online(cpu: usize) -> bool {
            // #1097: the executor's online set is keyed by hardware
            // CPU id (APIC ID on x86_64) and marked by BSP/AP bring-up
            // completion; the syscall layer passes the dense record
            // index. Translate through the SMP map so sparse APIC IDs
            // report correctly (contiguous IDs behave identically).
            match super::smp::logical_to_apic(cpu) {
                Some(apic) => executor::is_cpu_online(apic),
                None => false,
            }
        }

        fn reset() -> ! {
            info!("shutdown...");
            loop {
                use ::drivers::io::{Io, Pmio};
                Pmio::<u16>::new(0x604).write(0x2000);
                super::interrupt::wait_for_interrupt();
            }
        }
    }
}

/// TSC frequency in MHz, from the best source the platform offers.
///
/// The kernel's whole notion of time (elapsed durations *and* timer
/// deadlines) is scaled by this value, so a wrong number silently
/// slows or speeds every sleep, timeout and monotonic-clock reading.
/// The CPUID base frequency is the *nominal* CPU clock, not the TSC
/// rate: under QEMU/TCG the TSC ticks at the host rate (2.712 GHz on
/// an i7-10850H), and assuming 4 GHz made the guest clock run 1.475x
/// slow (measured against host timestamps).
///
/// Preference order lives in `tsc::choose_mhz`: CPUID leaf 0x15
/// (TSC/crystal ratio), 8254 PIT calibration, CPUID leaf 0x16
/// (nominal base frequency), then a conservative fallback.
fn detect_tsc_mhz() -> u16 {
    let l15 = core::arch::x86_64::__cpuid_count(0x15, 0);
    let cpuid15 = crate::common::tsc::mhz_from_cpuid15(l15.eax, l15.ebx, l15.ecx);
    let pit = calibrate_mhz_with_pit();
    let l16 = core::arch::x86_64::__cpuid_count(0x16, 0);
    let cpuid16 = crate::common::tsc::mhz_from_cpuid16_base(l16.eax as u16);

    // Record the sources for `report_tsc_detection`: it must not log
    // from inside this function, because the logger timestamps with
    // timer_now() -> cpu_frequency() and would re-enter the Once.
    let record = |cell: &core::sync::atomic::AtomicU32, v: Option<u32>| {
        cell.store(v.unwrap_or(u32::MAX), core::sync::atomic::Ordering::Relaxed);
    };
    record(&CPUID15_MHZ, cpuid15);
    record(&PIT_MHZ, pit);
    record(&CPUID16_MHZ, cpuid16);

    crate::common::tsc::choose_mhz(cpuid15, pit, cpuid16).0 as u16
}

/// MHz reported by each detection source (`u32::MAX` = unavailable).
static CPUID15_MHZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);
static PIT_MHZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);
static CPUID16_MHZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);

/// Report the detected TSC frequency once (called from timer init,
/// outside the logger's timestamp path).
pub fn report_tsc_detection() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if REPORTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let cpuid15 = source_mhz(&CPUID15_MHZ);
    let pit = source_mhz(&PIT_MHZ);
    let cpuid16 = source_mhz(&CPUID16_MHZ);
    let (mhz, source) = crate::common::tsc::choose_mhz(cpuid15, pit, cpuid16);
    if source == crate::common::tsc::Source::Fallback {
        warn!(
            "[tsc] no usable TSC-frequency source (cpuid15={cpuid15:?} pit={pit:?} cpuid16={cpuid16:?}); assuming {mhz} MHz"
        );
    } else {
        info!(
            "[tsc] {} MHz (cpuid15={cpuid15:?} pit={pit:?} cpuid16={cpuid16:?})",
            mhz
        );
    }
    if let (Some(a), Some(b)) = (cpuid15, pit) {
        if crate::common::tsc::sources_disagree(a, b) {
            warn!("[tsc] cpuid15 ({a} MHz) and PIT ({b} MHz) disagree by >10%");
        }
    }
}

fn source_mhz(cell: &core::sync::atomic::AtomicU32) -> Option<u32> {
    let v = cell.load(core::sync::atomic::Ordering::Relaxed);
    (v != u32::MAX).then_some(v)
}

/// Calibrate the TSC against the 8254 PIT, which counts an independent
/// 1.193182 MHz clock (150x slower than the TSC, so a full 0xFFFF-tick
/// period gives ~0.1% resolution).
///
/// Channel 2 is used (the PC speaker channel): it is otherwise unused
/// by the kernel, and its output state is readable through port 0x61
/// bit 5.
fn calibrate_mhz_with_pit() -> Option<u32> {
    use ::drivers::io::{Io, Pmio};
    const COUNT: u32 = 0xFFFF;
    // ~1.1 s at 2.7 GHz: the measured period is ~55 ms, so anything
    // this long means the PIT is unusable (OUT2 never asserted).
    const BAIL_CYCLES: u64 = 3_000_000_000;

    let mut port61 = Pmio::<u8>::new(0x61);
    let mut port43 = Pmio::<u8>::new(0x43);
    let mut port42 = Pmio::<u8>::new(0x42);

    // Speaker off (bit 1 = 0), channel-2 gate on (bit 0 = 1).
    // Restore the port state afterwards: gating the speaker timer on
    // permanently would leave the PIT driving OUT2.
    let saved61 = port61.read();
    port61.write((saved61 & 0xFD) | 0x01);
    // Channel 2, mode 0 (interrupt on terminal count), lobyte/hibyte.
    port43.write(0xB0);
    port42.write((COUNT & 0xFF) as u8);
    port42.write((COUNT >> 8) as u8);

    let start = unsafe { core::arch::x86_64::_rdtsc() };
    loop {
        // OUT2 goes high when the count reaches zero.
        if port61.read() & 0x20 != 0 {
            break;
        }
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        if now.wrapping_sub(start) > BAIL_CYCLES {
            return None;
        }
    }
    let end = unsafe { core::arch::x86_64::_rdtsc() };
    port61.write(saved61);
    crate::common::tsc::mhz_from_pit_cycles(end.wrapping_sub(start), COUNT)
}

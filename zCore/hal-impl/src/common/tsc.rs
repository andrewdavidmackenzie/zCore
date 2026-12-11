//! TSC frequency derivation.
//!
//! The kernel converts RDTSC cycles to `Duration` through a single
//! `cpu_frequency()` value, and converts deadlines back through the
//! same value. If that value is wrong, every elapsed-time reading is
//! scaled by the same factor and every sleep/timeout is scaled by its
//! inverse — the clock is self-consistent but wrong against wall time.
//!
//! zCore used to take the CPUID processor base frequency (bounded
//! below by 4 GHz). That is the *nominal* frequency, not the TSC
//! rate: under QEMU/TCG the TSC advances with the host TSC
//! (~2.7 GHz on an i7-10850H), so guest time ran 1.475x slow
//! (measured against host timestamps, #523 D2).
//!
//! Prefer the architectural source (CPUID leaf 0x15: TSC/crystal
//! ratio), then calibrate against the 8254 PIT, then fall back to the
//! leaf 0x16 base frequency.
//!
//! This module is target-independent so the arithmetic is unit-tested
//! on the host in libos mode.

/// Plausibility window for a TSC frequency: 100 MHz .. 20 GHz.
/// Anything outside is treated as a bogus CPUID/PIT reading.
pub const MIN_TSC_HZ: u64 = 100_000_000;
pub const MAX_TSC_HZ: u64 = 20_000_000_000;

/// The 8254 PIT input clock: 14.31818 MHz / 12.
pub const PIT_HZ: u64 = 1_193_182;

fn hz_to_mhz(hz: u64) -> Option<u32> {
    if !(MIN_TSC_HZ..=MAX_TSC_HZ).contains(&hz) {
        return None;
    }
    // Round to the nearest MHz: both sources have sub-MHz error, and
    // truncation would bias the derived period.
    Some((hz / 1_000_000) as u32 + u32::from(hz % 1_000_000 >= 500_000))
}

/// TSC frequency in MHz from CPUID leaf 0x15 (TSC/core-crystal-clock
/// ratio): `TSC_hz = crystal_clock_hz * ebx / eax`.
///
/// Returns `None` when the leaf is not implemented (`eax`/`ebx`/`ecx`
/// zero) or the result is implausible.
pub fn mhz_from_cpuid15(eax: u32, ebx: u32, ecx: u32) -> Option<u32> {
    if eax == 0 || ebx == 0 || ecx == 0 {
        return None;
    }
    let hz = (ecx as u64).checked_mul(ebx as u64)? / eax as u64;
    hz_to_mhz(hz)
}

/// TSC frequency in MHz from a PIT-measured cycle count: the PIT
/// counted `count` ticks of `PIT_HZ` while the TSC advanced `cycles`.
pub fn mhz_from_pit_cycles(cycles: u64, count: u32) -> Option<u32> {
    if cycles == 0 || count == 0 {
        return None;
    }
    let hz = (cycles as u128 * PIT_HZ as u128 / count as u128) as u64;
    hz_to_mhz(hz)
}

/// TSC frequency in MHz from CPUID leaf 0x16 (processor frequency
/// information; the base frequency in MHz). Used only when the TSC
/// cannot be measured directly.
pub fn mhz_from_cpuid16_base(base_mhz: u16) -> Option<u32> {
    let hz = base_mhz as u64 * 1_000_000;
    hz_to_mhz(hz)
}

/// The value used when no source is usable. Keeping the clock
/// monotonic matters more than its absolute accuracy; 1 GHz is a
/// conservative midpoint rather than the old 4 GHz desktop base
/// frequency, which was wrong on every target measured.
pub const FALLBACK_MHZ: u32 = 1000;

/// Which source supplied the TSC frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Cpuid15,
    Pit,
    Cpuid16,
    Fallback,
}

/// Pick the TSC frequency from the available sources.
///
/// Preference order: the architectural TSC/crystal ratio (exact and
/// free), the PIT calibration (independent 1.193182 MHz clock), the
/// nominal base frequency (a guess at the same clock the TSC runs at),
/// then the conservative fallback.
pub fn choose_mhz(cpuid15: Option<u32>, pit: Option<u32>, cpuid16: Option<u32>) -> (u32, Source) {
    if let Some(mhz) = cpuid15 {
        (mhz, Source::Cpuid15)
    } else if let Some(mhz) = pit {
        (mhz, Source::Pit)
    } else if let Some(mhz) = cpuid16 {
        (mhz, Source::Cpuid16)
    } else {
        (FALLBACK_MHZ, Source::Fallback)
    }
}

/// Whether two independent measurements disagree enough to be worth
/// reporting (>10%). A disagreement means the clock source is suspect.
pub fn sources_disagree(a: u32, b: u32) -> bool {
    let hi = a.max(b);
    let lo = a.min(b);
    hi - lo > hi / 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpuid15_absent_returns_none() {
        assert_eq!(mhz_from_cpuid15(0, 0, 0), None);
        assert_eq!(mhz_from_cpuid15(1, 1, 0), None);
    }

    #[test]
    fn cpuid15_ratio_computes_tsc_mhz() {
        // 24 MHz crystal, ratio 1000/8 -> 3 GHz.
        assert_eq!(mhz_from_cpuid15(8, 1000, 24_000_000), Some(3000));
        // Crystal reported in Hz with a 1:1 ratio.
        assert_eq!(mhz_from_cpuid15(1, 1, 2_712_000_000), Some(2712));
    }

    #[test]
    fn cpuid15_implausible_is_rejected() {
        assert_eq!(mhz_from_cpuid15(1, 1, 1), None); // 1 Hz
        assert_eq!(mhz_from_cpuid15(1, u32::MAX, u32::MAX), None);
    }

    #[test]
    fn pit_calibration_matches_known_counts() {
        // A 2.712 GHz TSC over a full 0xFFFF-tick PIT period
        // (54.93 ms) advances ~148.96 M cycles.
        let count = 0xFFFFu32;
        let cycles = (2_712_000_000u128 * count as u128 / PIT_HZ as u128) as u64;
        assert_eq!(mhz_from_pit_cycles(cycles, count), Some(2712));
    }

    #[test]
    fn pit_calibration_rejects_degenerate_input() {
        assert_eq!(mhz_from_pit_cycles(0, 0xFFFF), None);
        assert_eq!(mhz_from_pit_cycles(1_000_000, 0), None);
        assert_eq!(mhz_from_pit_cycles(10, 0xFFFF), None); // 150 Hz
    }

    #[test]
    fn cpuid16_base_is_accepted_when_plausible() {
        assert_eq!(mhz_from_cpuid16_base(2700), Some(2700));
        assert_eq!(mhz_from_cpuid16_base(0), None);
    }

    #[test]
    fn choose_prefers_architectural_then_pit_then_nominal() {
        assert_eq!(
            choose_mhz(Some(2712), Some(3000), Some(4000)),
            (2712, Source::Cpuid15)
        );
        assert_eq!(
            choose_mhz(None, Some(2712), Some(4000)),
            (2712, Source::Pit)
        );
        assert_eq!(choose_mhz(None, None, Some(2700)), (2700, Source::Cpuid16));
        assert_eq!(
            choose_mhz(None, None, None),
            (FALLBACK_MHZ, Source::Fallback)
        );
    }

    #[test]
    fn disagreement_is_relative() {
        assert!(!sources_disagree(2712, 2715));
        assert!(!sources_disagree(2712, 2980)); // 9.9%
        assert!(sources_disagree(2712, 4000)); // 32%
    }
}

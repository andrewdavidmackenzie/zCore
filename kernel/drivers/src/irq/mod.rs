//! Interrupt controller drivers.
//!
//! Each controller is gated by its own feature flag.

// #1108: a board must enable exactly ONE GIC backend. Both features
// at once is a board-config error that would otherwise fail silently
// at runtime (the v2 driver registers against v3 hardware, or
// is_gic_v3's feature-derived default picks the wrong one). Fail the
// build instead — the board's drivers list (the feature source) is
// where the fix belongs.
#[cfg(all(feature = "gic-400", feature = "gic-v3"))]
compile_error!(
    "board enables both gic-400 and gic-v3 — a board's drivers list must name exactly one GIC backend"
);

#[cfg(feature = "riscv-intc")]
mod riscv_intc;
#[cfg(feature = "riscv-plic")]
mod riscv_plic;

/// RISC-V interrupt controller implementations.
#[cfg(any(feature = "riscv-intc", feature = "riscv-plic"))]
pub mod riscv {
    #[cfg(feature = "riscv-intc")]
    pub use super::riscv_intc::{Intc, ScauseIntCode};
    #[cfg(feature = "riscv-plic")]
    pub use super::riscv_plic::Plic;
}

#[cfg(feature = "apic")]
mod x86_apic;
/// x86 Advanced Programmable Interrupt Controller.
#[cfg(feature = "apic")]
pub mod x86 {
    pub use super::x86_apic::Apic;
}

/// ARM Generic Interrupt Controller (GIC-400).
#[cfg(feature = "gic-400")]
pub mod gic_400;

#[cfg(feature = "gic-v3")]
pub mod gic_v3;

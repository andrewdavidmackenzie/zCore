//! Trap/switch machinery — absorbed from the vendored `trapframe`
//! crate (#1112).
//!
//! The rcore-os `trapframe` crate is structural for zCore: it carries
//! four behavioral patches the kernel depends on (FPU/SIMD
//! save-restore #826; eret ELR/SPSR masking #1051; `run_user`
//! `daifset` #1082; the `switch_no_save` abandon primitive #1082).
//! These encode zCore's own trap/switch discipline and are not
//! upstreamable, so the code lives here, in-tree, where normal
//! review and style tooling see every change.
//!
//! Compiled on **all targets** (bare-metal and libos): the
//! `UserContext`/`GeneralRegs` types are used by `common::context`
//! in every configuration, while the asm entry points are selected
//! per target inside each arch module.
//!
//! The vendored crate allowed `upper_case_acronyms` (`TSS`, `GDT`
//! are hardware names) — kept verbatim.
#![allow(clippy::upper_case_acronyms)]

#[cfg(target_arch = "x86_64")]
#[path = "x86_64/mod.rs"]
mod arch;

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
#[path = "riscv/mod.rs"]
mod arch;

#[cfg(target_arch = "aarch64")]
#[path = "aarch64/mod.rs"]
mod arch;

pub use arch::*;

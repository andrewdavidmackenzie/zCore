use core::arch::{asm, global_asm};

mod context;

pub use context::*;

global_asm!(include_str!("switch.S"));
global_asm!(include_str!("executor_entry.S"));

extern "C" {
    pub fn switch(old: *const ContextData, new: *const ContextData);
    pub fn executor_entry();
}

pub(crate) fn cpu_id() -> u8 {
    let mut cpu_id;
    // SAFETY: reads this CPU's tp (thread pointer) register — no
    // memory effect.
    unsafe {
        asm!("mv {0}, tp", out(reg) cpu_id, options(nomem, nostack));
    }
    cpu_id
}

pub(crate) fn pg_base_addr() -> usize {
    riscv::register::satp::read().ppn() << 12
}

pub(crate) fn pg_base_register() -> usize {
    riscv::register::satp::read().bits()
}

use riscv::{asm, register::sstatus};

// FIXME: somethings may go wrong if an interrupt happened between sstatus::set_sie() and asm::wfi()
pub(crate) fn wait_for_interrupt() {
    let enable = sstatus::read().sie();
    // SAFETY: the three operations below touch only this CPU's
    // sstatus.SIE bit and execute wfi — no memory effect; the
    // save/restore keeps the caller's interrupt state.
    if !enable {
        unsafe { sstatus::set_sie() };
    }
    unsafe {
        asm::wfi();
    }
    if !enable {
        unsafe { sstatus::clear_sie() };
    }
}

pub(crate) fn intr_on() {
    // SAFETY: writes this CPU's sstatus.SIE bit.
    unsafe { sstatus::set_sie() };
}

pub(crate) fn intr_off() {
    // SAFETY: clears this CPU's sstatus.SIE bit.
    unsafe { sstatus::clear_sie() };
}

pub(crate) fn intr_get() -> bool {
    sstatus::read().sie()
}

// pub(crate) fn is_handling_intr() -> bool {
//     sstatus::read().spp() == sstatus::SPP::Supervisor
// }

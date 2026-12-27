mod drivers;
pub(crate) mod trap;

pub mod config;
pub mod cpu;
pub mod interrupt;
pub mod mem;
pub mod sbi;
pub mod timer;
pub mod vm;

use crate::{mem::phys_to_virt, utils::init_once::InitOnce, PhysAddr};
use ::drivers::utils::devicetree::Devicetree;
use alloc::{string::String, vec::Vec};
use core::ops::Range;

static CMDLINE: InitOnce<String> = InitOnce::new_with_default(String::new());
static INITRD_REGION: InitOnce<Option<Range<PhysAddr>>> = InitOnce::new_with_default(None);
static MEMORY_REGIONS: InitOnce<Vec<Range<PhysAddr>>> = InitOnce::new_with_default(Vec::new());

pub const fn timer_interrupt_vector() -> usize {
    trap::SUPERVISOR_TIMER_INT_VEC
}

pub fn cmdline() -> String {
    CMDLINE.clone()
}

pub fn init_ram_disk() -> Option<&'static mut [u8]> {
    INITRD_REGION.as_ref().map(|range| unsafe {
        core::slice::from_raw_parts_mut(
            phys_to_virt(range.start) as *mut u8,
            range.end.0 - range.start.0,
        )
    })
}

pub fn primary_init_early() {
    let dt = Devicetree::from(phys_to_virt(PhysAddr::new(crate::KCONFIG.dtb_paddr))).unwrap();
    if let Some(cmdline) = dt.bootargs() {
        info!("Load kernel cmdline from DTB: {:?}", cmdline);
        CMDLINE.init_once_by(cmdline.into());
    }
    if let Some(time_freq) = dt.timebase_frequency() {
        info!("Load CPU clock frequency from DTB: {} Hz", time_freq);
        super::cpu::CPU_FREQ_MHZ.init_once_by((time_freq / 1_000_000) as u16);
    }
    if let Some(initrd_region) = dt.initrd_region() {
        info!("Load initrd regions from DTB: {:#x?}", initrd_region);
        INITRD_REGION.init_once_by(Some(initrd_region));
    }
    if let Ok(regions) = dt.memory_regions() {
        info!("Load memory regions from DTB: {:#x?}", regions);
        MEMORY_REGIONS.init_once_by(regions);
    }
}

pub fn primary_init() {
    vm::init();
    drivers::init().unwrap();
    // Initialize per-CPU executor runtimes (must happen before any spawn).
    let num = crate::config::MAX_CORE_NUM.min(255);
    let cpu_ids: alloc::vec::Vec<u8> = (0..num as u8).collect();
    executor::init_runtimes(&cpu_ids);
    // #1097: the primary is online the moment its runtime exists —
    // per-CPU info records derive their online flag from this.
    executor::mark_cpu_online(crate::cpu::cpu_id());
    // Register the executor's context switch as the KernelMutex yield
    // function so contending tasks yield to the lock holder instead of
    // spinning (see #829). Must run after the runtimes exist.
    lock::set_yield_fn(executor::sched_yield);
    // The current-thread slot must follow the coroutine. A sched_yield
    // freezes the whole kernel stack; without save/restore the slot is
    // empty (or another task's) when the stack resumes, so
    // try_handle_page_fault cannot demand-page user buffers for
    // post-resume syscalls and guarded user copies abort with a
    // spurious error (see executor::set_thread_slot_hooks).
    executor::set_thread_slot_hooks(
        crate::thread::take_current_thread_slot,
        crate::thread::restore_current_thread_slot,
    );
    // #967: lock-free error sink for the spinlock re-entry tripwire.
    lock::set_early_error_fn(crate::hal_fn::console::console_write_early);
    // #967: CPU-id for the KernelMutex holder + spinlock re-entry
    // diagnostics (matching x86_64's registration — without this,
    // current_cpu() returns usize::MAX and the re-entry tripwire is
    // silently disabled on this architecture).
    lock::set_cpu_id_fn(super::cpu::cpu_index);
}

pub fn timer_init() {
    timer::init();
}

pub fn secondary_init() {
    vm::init();
    info!("cpu {} drivers init ...", crate::cpu::cpu_id());
    drivers::intc_init().unwrap();
    let plic = crate::device_registry::all_irq()
        .find("riscv-plic")
        .expect("IRQ device 'riscv-plic' not initialized!");
    info!(
        "cpu {} enable plic: {:?}",
        crate::cpu::cpu_id(),
        plic.name()
    );
    plic.init_hart();
    // #1097: this AP completed bring-up — mark it online so per-CPU
    // info records report it accurately. Must run after every bring-up
    // failure path (PLIC lookup + init) per mark_cpu_online's contract.
    executor::mark_cpu_online(crate::cpu::cpu_id());
}
pub mod platform;

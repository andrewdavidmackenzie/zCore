//! Interrupts management.
use crate::DeviceResult;
use alloc::vec::Vec;
use hal::DeviceError;
use riscv::{asm, register::sstatus};

hal_fn_impl! {
    impl mod crate::hal_fn::interrupt {
        fn wait_for_interrupt() {
            // SAFETY: the three operations touch only this CPU's
            // sstatus.SIE bit and execute wfi; the save/restore keeps
            // the caller's interrupt state.
            let enable = sstatus::read().sie();
            if !enable {
                unsafe { sstatus::set_sie() };
            }
            unsafe { asm::wfi(); }
            if !enable {
                unsafe { sstatus::clear_sie() };
            }
        }

        fn handle_irq(cause: usize) {
            trace!("Handle irq cause: {}", cause);
            let irq = crate::device_registry::all_irq()
                .find(alloc::format!("riscv-intc-cpu{}", crate::cpu::cpu_id()).as_str())
                .expect("IRQ device 'riscv-intc' not initialized!");
            irq.handle_irq(cause)
        }

        fn intr_on() {
            // SAFETY: writes this CPU's sstatus.SIE bit.
            unsafe { sstatus::set_sie() };
        }

        fn intr_off() {
            // SAFETY: clears this CPU's sstatus.SIE bit.
            unsafe { sstatus::clear_sie() };
        }

        fn intr_get() -> bool {
            sstatus::read().sie()
        }

        #[allow(deprecated)]
        fn send_ipi(cpuid: usize, reason: usize) -> DeviceResult {
            trace!("ipi [{}] => [{}]", super::cpu::cpu_id(), cpuid);
            let queue = crate::common::ipi::ipi_queue(cpuid);
            let idx = queue.alloc_entry();
            if let Some(idx) = idx {
                let entry = queue.entry_at(idx);
                *entry = reason;
                queue.commit_entry(idx);
                sbi_rt::send_ipi(sbi_rt::HartMask::from_mask_base(1 << cpuid, 0));
                return Ok(());
            }
            Err(DeviceError::NotSupported)
        }

        fn ipi_reason() -> Vec<usize> {
            crate::common::ipi::ipi_reason()
        }
    }
}

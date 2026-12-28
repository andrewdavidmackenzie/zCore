//! CPU information.
use crate::utils::init_once::InitOnce;

pub(super) static CPU_FREQ_MHZ: InitOnce<u16> = InitOnce::new_with_default(1000); // 1GHz

hal_fn_impl! {
    impl mod crate::hal_fn::cpu {
        fn cpu_id() -> u8 {
            let mut cpu_id;
            unsafe { core::arch::asm!("mv {0}, tp", out(reg) cpu_id) };
            cpu_id
        }

        fn cpu_index() -> usize {
            // On riscv, hart ID from tp register is contiguous.
            let mut hart_id: usize;
            unsafe { core::arch::asm!("mv {0}, tp", out(reg) hart_id) };
            hart_id
        }

        fn cpu_is_online(cpu: usize) -> bool {
            // #1097: marked by primary/secondary bring-up completion.
            executor::is_cpu_online(cpu as u8)
        }

        fn cpu_frequency() -> u16 {
            *CPU_FREQ_MHZ
        }

        fn reset() -> ! {
            info!("shutdown...");
            sbi_rt::system_reset(sbi_rt::Shutdown, sbi_rt::NoReason);
            // #538: if the SBI reset request fails, halt this CPU —
            // spinning is quieter than a panic on the shutdown path.
            loop {
                unsafe { core::arch::asm!("wfi") };
            }
        }
    }
}

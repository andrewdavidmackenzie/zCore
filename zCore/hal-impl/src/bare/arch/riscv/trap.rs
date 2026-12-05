use crate::thread::{get_current_thread, set_current_thread};
use crate::MMUFlags;
use hal::TrapReason;
use riscv::register::scause;
use trapframe::TrapFrame;

/// Get [`TrapReason`] from riscv scause register.
pub fn trap_reason_from(scause: scause::Scause) -> TrapReason {
    use riscv::register::scause::{Exception, Trap};
    let stval = riscv::register::stval::read();
    match scause.cause() {
        Trap::Exception(Exception::UserEnvCall) => TrapReason::Syscall,
        Trap::Exception(Exception::Breakpoint) => TrapReason::SoftwareBreakpoint,
        Trap::Exception(Exception::IllegalInstruction) => TrapReason::UndefinedInstruction,
        Trap::Exception(Exception::InstructionMisaligned)
        | Trap::Exception(Exception::StoreMisaligned) => TrapReason::UnalignedAccess,
        Trap::Exception(Exception::LoadPageFault) => TrapReason::PageFault(stval, MMUFlags::READ),
        Trap::Exception(Exception::StorePageFault) => TrapReason::PageFault(stval, MMUFlags::WRITE),
        Trap::Exception(Exception::InstructionPageFault) => {
            TrapReason::PageFault(stval, MMUFlags::EXECUTE)
        }
        Trap::Interrupt(_) => TrapReason::Interrupt(scause.code()),
        _ => TrapReason::GeneralFault(scause.code()),
    }
}
pub(super) const SUPERVISOR_TIMER_INT_VEC: usize = 5; // scause::Interrupt::SupervisorTimer

fn breakpoint(sepc: &mut usize) {
    info!("Exception::Breakpoint: A breakpoint set @0x{:x} ", sepc);

    // sepc holds the address of the ebreak instruction that triggered the exception.
    // Advance past it to prevent an infinite breakpoint loop when sret returns.
    *sepc += 2
}

pub(super) fn super_timer() {
    crate::timer::timer_tick();
    // timer_tick() now reprograms the hardware via update_platform_timer().
    // On a supervisor timer interrupt, the instruction at sepc has not yet executed, so no sepc adjustment is needed.
}

pub(super) fn super_soft() {
    // Clear the supervisor software interrupt pending bit directly
    // via the SIP CSR (replaces deprecated sbi_rt::legacy::clear_ipi).
    unsafe {
        core::arch::asm!("csrc sip, {}", in(reg) 1 << 1); // bit 1 = SSIP
    }
    // #967: the soft interrupt is the IPI vector — apply any
    // in-flight TLB shootdown and ack (strictly lock-free; senders
    // may hold VMO/page-table locks while waiting). Replaces the old
    // debug-only drain of the reason queue (the handler keys off
    // PENDING_ACK and never touches the queue).
    crate::common::vm::handle_tlb_ipi();
}

#[no_mangle]
pub extern "C" fn trap_handler(tf: &mut TrapFrame) {
    let scause = scause::read();
    trace!("kernel trap happened: {:?}", trap_reason_from(scause));
    trace!(
        "sepc = 0x{:x} pgtoken = 0x{:x}",
        tf.sepc,
        crate::vm::current_vmtoken()
    );
    match trap_reason_from(scause) {
        TrapReason::SoftwareBreakpoint => breakpoint(&mut tf.sepc),
        TrapReason::PageFault(vaddr, flags) => {
            if let Some(recovery_pc) = crate::thread::user_copy_check_fault(vaddr) {
                if crate::KHANDLER.try_handle_page_fault(vaddr, flags) {
                    crate::thread::user_copy_rearm(recovery_pc);
                } else {
                    tf.sepc = recovery_pc;
                }
                return;
            }
            // #943: unresolvable kernel-mode fault — this arch has no
            // abandon machinery yet; keep the terminal panic (the
            // dispatcher contract still requires handling the false).
            if !crate::KHANDLER.handle_page_fault(vaddr, flags) {
                panic!("unresolvable kernel page fault at {:#x}", vaddr);
            }
        }
        TrapReason::Interrupt(vector) => {
            crate::interrupt::handle_irq(vector);
            if vector == SUPERVISOR_TIMER_INT_VEC {
                executor::set_preempt_pending();
                let current_thread = get_current_thread();
                set_current_thread(None);
                executor::handle_timeout();
                set_current_thread(current_thread);
            }
        }
        other => panic!("Undefined trap: {:x?} {:#x?}", other, tf),
    }
}

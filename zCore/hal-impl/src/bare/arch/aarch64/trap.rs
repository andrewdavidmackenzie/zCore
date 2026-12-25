use crate::{Info, Kind, MMUFlags, Source};
use cortex_a::registers::FAR_EL1;
use hal::TrapReason;
use tock_registers::interfaces::Readable;
use trapframe::TrapFrame;

/// Read ESR_EL1 — the syndrome of the exception currently being
/// handled. The loader's user-mode breakpoint path uses it to
/// distinguish the vDSO's post-syscall `brk #0` markers (imm == 0)
/// from debugger-visible breakpoints.
pub fn current_esr() -> usize {
    use cortex_a::registers::ESR_EL1;
    ESR_EL1.get() as usize
}

/// Read FAR_EL1 — the fault address of the exception currently being
/// handled. Valid only in the synchronous-exception path, before any
/// nested trap overwrites it.
pub fn current_far() -> usize {
    FAR_EL1.get() as usize
}

/// Get [`TrapReason`] from aarch64 ESR value.
pub fn trap_reason_from(esr: usize) -> TrapReason {
    use crate::{Fault, Syndrome};
    use cortex_a::registers::ESR_EL1;

    let info = Info {
        source: Source::from(esr & 0xffff),
        kind: Kind::from((esr >> 16) & 0xffff),
    };
    let esr = ESR_EL1.get() as u32;
    // Guest hardware watchpoint exceptions: EC 0x34 (lower EL) /
    // 0x35 (same EL). Deliver them as HardwareBreakpoint (the FAR is
    // the watched address, preserved for the report).
    if matches!((esr >> 26) & 0x3f, 0x34 | 0x35) {
        return TrapReason::HardwareBreakpoint;
    }
    match info.kind {
        Kind::Synchronous => match Syndrome::from(esr) {
            Syndrome::Breakpoint | Syndrome::Brk(_) => TrapReason::SoftwareBreakpoint,
            Syndrome::Svc(_) => TrapReason::Syscall,
            Syndrome::DataAbort {
                kind: _,
                level: _,
                is_write,
            } => {
                let mut flags = MMUFlags::READ | MMUFlags::USER;
                if is_write {
                    flags |= MMUFlags::WRITE;
                }
                TrapReason::PageFault(FAR_EL1.get() as _, flags)
            }
            Syndrome::InstructionAbort {
                kind: Fault::Translation | Fault::AccessFlag | Fault::Permission,
                level: _,
            } => TrapReason::PageFault(FAR_EL1.get() as _, MMUFlags::EXECUTE | MMUFlags::USER),
            Syndrome::InstructionAbort { .. } => TrapReason::GeneralFault(esr as usize),
            Syndrome::PCAlignmentFault | Syndrome::SpAlignmentFault => TrapReason::UnalignedAccess,
            _ => TrapReason::GeneralFault(esr as usize),
        },
        Kind::Irq => TrapReason::Interrupt(super::drivers::get_irq_num()),
        _ => TrapReason::GeneralFault(esr as usize),
    }
}

#[no_mangle]
pub extern "C" fn trap_handler(tf: &mut TrapFrame) {
    let info = Info {
        source: Source::from(tf.trap_num & 0xffff),
        kind: Kind::from((tf.trap_num >> 16) & 0xffff),
    };
    trace!("Exception from {:?}", info.source);
    match info.kind {
        Kind::Synchronous => {
            // #829/#862 (mirror of the x86_64 trap handler): if
            // interrupts were ENABLED at exception entry, re-enable
            // them before dispatching the fault handler. Exception
            // entry masks DAIF; running the whole fault path (VMAR
            // lookups, VMO locks, page commits) with interrupts off
            // turns any KernelMutex contention into the
            // spinlock→KernelMutex nesting panic — the tripwire that
            // froze the aarch64 core-tests run mid-suite (vmar.rs
            // handle_page_fault's inner.lock()). SPSR bit 7 is the
            // saved I mask; eret restores the full PSTATE on return.
            let irq_masked_at_entry = (tf.spsr >> 7) & 1 == 1;
            if !irq_masked_at_entry {
                crate::interrupt::intr_on();
            }
            sync_handler(tf);
        }
        Kind::Irq | Kind::Fiq => {
            let irq_num = super::drivers::get_irq_num();
            crate::interrupt::handle_irq(irq_num);
            // Timer IRQ: expire deadline wakeups and preempt the executor,
            // matching what riscv64 and x86_64 do in their trap handlers.
            if irq_num == super::timer_interrupt_vector() {
                crate::timer::timer_tick();
                executor::set_preempt_pending();
                executor::handle_timeout();
            }
        }
        _ => {
            panic!(
                "Unsupported exception type: {:?}, TrapFrame: {:?}",
                info.kind, tf
            );
        }
    }
    trace!("Exception end");
}

fn breakpoint(elr: &mut usize) {
    info!("Exception::Breakpoint: A breakpoint set @0x{:x} ", elr);
    *elr += 4;
}

fn sync_handler(tf: &mut TrapFrame) {
    match trap_reason_from(tf.trap_num) {
        TrapReason::PageFault(vaddr, flags) => {
            if let Some(recovery_pc) = crate::thread::user_copy_check_fault(vaddr) {
                if crate::KHANDLER.try_handle_page_fault(vaddr, flags) {
                    crate::thread::user_copy_rearm(recovery_pc);
                } else {
                    tf.elr = recovery_pc;
                }
                return;
            }
            // #943: unresolvable kernel-mode fault — this arch has no
            // abandon machinery yet; keep the terminal panic (the
            // dispatcher contract still requires handling the false).
            if !crate::KHANDLER.handle_page_fault(vaddr, flags) {
                // #1058: print the faulting PC + ESR so the fault site
                // is symbolizable from the serial log alone (FAR only
                // names the data address, not the instruction). This
                // is what cracked the boot-stack overflow: the fault
                // ELR pointed into log's GlobalLogger::log while FAR
                // was 0x3c — a NULL-ish deref through a corrupted
                // vtable, not a bad FAR.
                use cortex_a::registers::{ELR_EL1, ESR_EL1};
                panic!(
                    "unresolvable kernel page fault at {:#x} (elr={:#x} esr={:#x})",
                    vaddr,
                    ELR_EL1.get(),
                    ESR_EL1.get()
                );
            }
        }
        TrapReason::SoftwareBreakpoint => breakpoint(&mut tf.elr),
        other => error!(
            "Unsupported trap in kernel: {:?}, FAR_EL1: {:#x?}",
            other,
            FAR_EL1.get()
        ),
    }
}

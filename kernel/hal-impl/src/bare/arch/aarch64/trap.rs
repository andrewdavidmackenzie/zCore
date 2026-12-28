use crate::trapframe::TrapFrame;
use crate::{Info, Kind, MMUFlags, Source};
use cortex_a::registers::FAR_EL1;
use hal::TrapReason;
use tock_registers::interfaces::Readable;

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
    // #1102 (CodeRabbit review): only classify the fault as USER for
    // LOWER-EL (user-mode) traps. The old unconditional USER made the
    // kernel handler return "handled" for unresolvable CURRENT-EL
    // (kernel-mode) faults during a thread poll — eret retried the
    // faulting instruction forever and the kernel-trap-fatal path
    // (stage death + abandon the poll) was unreachable. Preserving
    // USER for lower-EL keeps the loader-level exception delivery
    // (FatalPageFault through the exception channel) intact.
    let from_user = matches!(info.source, Source::LowerAArch64 | Source::LowerAArch32);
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
                let mut flags = MMUFlags::READ;
                if from_user {
                    flags |= MMUFlags::USER;
                }
                if is_write {
                    flags |= MMUFlags::WRITE;
                }
                TrapReason::PageFault(FAR_EL1.get() as _, flags)
            }
            Syndrome::InstructionAbort {
                kind: Fault::Translation | Fault::AccessFlag | Fault::Permission,
                level: _,
            } => {
                let mut flags = MMUFlags::EXECUTE;
                if from_user {
                    flags |= MMUFlags::USER;
                }
                TrapReason::PageFault(FAR_EL1.get() as _, flags)
            }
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
            // #1084: classify permission vs translation faults for the
            // guarded copy — x86_64 uses error_code bit 0 (the PRESENT
            // bit); aarch64 uses the ESR's DFSC: 0b0011xx = permission
            // fault (page PRESENT, wrong perms — a protect-then-write),
            // 0b0001xx = translation fault (unmapped). Without this,
            // EVERY guarded-copy fault arrived as InvalidPointer →
            // INVALID_ARGS → sys_vmo_read maps it to NOT_FOUND, so
            // ProtectTestCase's post-protect writes returned NOT_FOUND
            // instead of ACCESS_DENIED (4 baseline failures on master).
            // Valid in the synchronous path before any nested trap.
            let dfsc = (cortex_a::registers::ESR_EL1.get() as usize) & 0x3f;
            let is_permission_fault = (0x0c..=0x0f).contains(&dfsc);
            if let Some(recovery_pc) =
                crate::thread::user_copy_check_fault_with_perm(vaddr, is_permission_fault)
            {
                if crate::KHANDLER.try_handle_page_fault(vaddr, flags) {
                    crate::thread::user_copy_rearm(recovery_pc);
                } else {
                    tf.elr = recovery_pc;
                }
                return;
            }
            // #1082/#909 port: unresolvable kernel-mode fault. This
            // arch previously had NO abandon machinery — the terminal
            // panic spun with IRQs RE-ENABLED (the #829 trap-entry fix
            // re-arms them), so the timer preempted the panicking
            // executor MID-PANIC: it was demoted to a weak executor,
            // suspended holding its locks, its task left borrowed=1
            // forever — then the weak loop resumed it at its pre-fault
            // yield point, re-executing stale code through stale
            // pointers (a task executing with SP ~30 MB below its
            // executor stack — inside the general heap — its frame
            // writes corrupting free-list nodes and live objects:
            // the multi-CPU allocator faults and the ~30-50% TCG
            // boot-death rate). Instead: stage the current thread's
            // death via the arch-neutral kernel-trap machinery
            // (handle_kernel_trap_fatal → queue_reap → the reaper
            // task), then ABANDON the faulted poll so the CPU returns
            // to the runtime loop and keeps scheduling.
            if !crate::KHANDLER.handle_page_fault(vaddr, flags) {
                // #1058: print the faulting PC + ESR so the fault site
                // is symbolizable from the serial log alone (FAR only
                // names the data address, not the instruction). Lock-free
                // early sink — survives multi-CPU UART interleaving.
                use cortex_a::registers::{ELR_EL1, ESR_EL1};
                lock::early_error_fmt(format_args!(
                    "[kfault] cpu={} elr={:#x} far={:#x} esr={:#x} sp={:#x}\n",
                    super::cpu::cpu_index(),
                    ELR_EL1.get(),
                    vaddr,
                    ESR_EL1.get(),
                    tf.sp
                ));
                // Let the kernel stage the current thread's death so
                // the rest of the system observes it (waiters woken,
                // crashsvc runs). Lock-free — safe in interrupt
                // context.
                use hal::kernel_handler::{KernelTrapInfo, KernelTrapOutcome};
                let outcome = crate::KHANDLER.handle_kernel_trap_fatal(&KernelTrapInfo {
                    trap_num: ESR_EL1.get() as usize,
                    error_code: 0,
                    rip: ELR_EL1.get() as usize,
                    rsp: tf.sp,
                    cpu: super::cpu::cpu_index(),
                    reason: "unresolvable kernel page fault",
                });
                match outcome {
                    KernelTrapOutcome::Redirect => {
                        // abandon_current_poll requires interrupts
                        // disabled (the runtime-lock discipline); trap
                        // entry may have re-enabled them above.
                        crate::interrupt::intr_off();
                        if executor::abandon_current_poll() {
                            unreachable!()
                        }
                        // Could not abandon (runtime lock held by the
                        // faulted code, no running poll) — halt below.
                    }
                    KernelTrapOutcome::Halt => {}
                }
                // Terminal state for THIS CPU only: interrupts on
                // (IPIs still serviced), sleep forever. Every other
                // CPU keeps running and the reaper completes the
                // staged death.
                crate::interrupt::intr_on();
                loop {
                    cortex_a::asm::wfi();
                }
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

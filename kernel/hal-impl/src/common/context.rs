//! User context.

use cfg_if::cfg_if;
use core::fmt;
// #1112: trapframe absorbed in-tree — the types live in
// kernel/hal-impl/src/trapframe/ and compile on all targets.
pub use crate::trapframe::GeneralRegs;
use crate::trapframe::UserContext as UserContextInner;

cfg_if! {
    if #[cfg(all(feature = "libos", any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_os = "linux"),
    )))] {
        pub use crate::trapframe::syscall_fn_entry as syscall_entry;
    } else if #[cfg(all(feature = "libos", target_arch = "aarch64", target_os = "macos"))] {
        pub use crate::imp::aarch64_macos_fncall::syscall_fn_entry as syscall_entry;
    } else {
        pub use dummpy_syscall_entry as syscall_entry;
        pub fn dummpy_syscall_entry() {
            unreachable!("dummpy_syscall_entry")
        }
    }
}

// Re-export from hal crate.
pub use hal::{TrapReason, UserContextField};

cfg_if! {
    if #[cfg(not(feature = "libos"))] {
        /// Timer interrupt vector; runtime-selected because a hypervisor
        /// (HVF) forces the virtual timer (different PPI: 27 vs 30).
        pub fn timer_interrupt_vec() -> usize {
            crate::timer_interrupt_vector()
        }
    } else {
        /// Dummy value -- libos mode has no hardware timer interrupts.
        pub fn timer_interrupt_vec() -> usize {
            usize::MAX
        }
    }
}

// TrapReason constructors moved to per-arch modules:
//   bare/arch/x86_64/trap.rs::trap_reason_from()
//   bare/arch/aarch64/trap.rs::trap_reason_from()
//   bare/arch/riscv/trap.rs::trap_reason_from()

// Unused after move -- remove the old functions.
// The trap_reason() method below uses cfg_if to call the per-arch
// versions directly via crate::imp::arch::trap::trap_reason_from().

/// User context saved on trap.
///
/// On x86_64, includes FPU/SSE vector registers (saved/restored via
/// FXSAVE/FXRSTOR around user-mode transitions).
/// x86_64 debug registers (DR0-DR3, DR6, DR7).
/// Matches `zx_x86_64_thread_state_debug_regs_t`.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, zerocopy::FromBytes, zerocopy::IntoBytes, zerocopy::Immutable)]
#[repr(C)]
pub struct DebugRegs {
    pub dr: [u64; 4],
    pub dr6: u64,
    pub dr7: u64,
}

#[cfg(target_arch = "x86_64")]
impl Default for DebugRegs {
    fn default() -> Self {
        Self {
            dr: [0; 4],
            // DR6 default: "no breakpoint event detected" — bits 0-3 clear,
            // bits 4-11 reserved (set to 1), bits 12-15 clear (no events).
            // Matches hardware reset value and Fuchsia's expected default.
            dr6: 0xFFFF_0FF0,
            dr7: 0,
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct UserContext {
    inner: UserContextInner,
    #[cfg(target_arch = "x86_64")]
    pub vector_regs: VectorRegs,
    #[cfg(target_arch = "x86_64")]
    pub debug_regs: DebugRegs,
    /// #967/#799: debug registers were written while the thread's user
    /// excursion was in flight (`zx_thread_write_state(DEBUG_REGS)`
    /// from another thread, e.g. while suspended at a syscall
    /// boundary) — the hardware DRs must be reloaded at the next
    /// kernel→user transition. Without this, a watchpoint armed
    /// mid-excursion never takes effect and tests waiting for its
    /// exception hang forever (the deterministic
    /// Threads.DebugRegistersWatchpointSyscallPanicRepro full-suite
    /// CI hang).
    pub debug_dirty: bool,
}

impl UserContext {
    /// Create an empty user context.
    pub fn new() -> Self {
        Self {
            inner: UserContextInner::default(),
            #[cfg(target_arch = "x86_64")]
            vector_regs: VectorRegs::default(),
            #[cfg(target_arch = "x86_64")]
            debug_regs: DebugRegs::default(),
            debug_dirty: false,
        }
    }

    /// #967/#799: disarm hardware watchpoints when entering the kernel
    /// from user mode (syscall boundary). Kernel code — including the
    /// guarded user-buffer copies, which write through the watched
    /// USER linear addresses — must not trigger a user watchpoint as a
    /// kernel-mode #DB (zCore does not implement kernel-mode debug
    /// exception delivery; Fuchsia delivers those to user, tracked in
    /// zCore's #799).
    ///
    /// x86_64 only; other architectures have no debug-register
    /// semantics here.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    pub fn debug_regs_enter_kernel() {
        // SAFETY: register write only. The zero arrives via an input
        // operand — `xor` would clobber condition flags, so
        // `preserves_flags` must not be claimed.
        unsafe {
            core::arch::asm!(
                "mov dr7, {0}",
                in(reg) 0u64,
                options(nostack)
            );
        }
    }

    /// Non-bare-metal-x86_64 stub — no debug-register semantics (the
    /// libos host process cannot execute privileged `mov dr7`).
    #[cfg(not(all(target_arch = "x86_64", not(feature = "libos"))))]
    pub fn debug_regs_enter_kernel() {}

    #[cfg(not(all(target_arch = "x86_64", not(feature = "libos"))))]
    pub fn debug_regs_leave_kernel(&mut self) {}

    /// #967/#799: re-arm hardware watchpoints at the kernel→user
    /// transition (syscall return), reloading DR0-DR3/DR6/DR7 from
    /// this context. Loads whenever breakpoints are enabled or a
    /// `write_state(DEBUG_REGS)` marked them dirty mid-excursion;
    /// clears the dirty flag.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    pub fn debug_regs_leave_kernel(&mut self) {
        if self.debug_dirty || self.debug_regs.dr7 & 0xFF != 0 {
            let dr = &self.debug_regs;
            // SAFETY: loads DR0-DR3/DR6/DR7 from this context's own
            // debug_regs — register writes only.
            unsafe {
                core::arch::asm!(
                    "mov dr0, {0}",
                    "mov dr1, {1}",
                    "mov dr2, {2}",
                    "mov dr3, {3}",
                    "mov dr6, {4}",
                    "mov dr7, {5}",
                    in(reg) dr.dr[0],
                    in(reg) dr.dr[1],
                    in(reg) dr.dr[2],
                    in(reg) dr.dr[3],
                    in(reg) dr.dr6,
                    in(reg) dr.dr7,
                    options(nostack)
                );
            }
            self.debug_dirty = false;
        }
    }

    /// Initialize the context for entry into userspace.
    /// Note: if the number of args < 3, please fill with zeros
    /// Eg: ctx.setup_uspace(pc_, sp_, &[arg1, arg2, 0])
    pub fn setup_uspace(&mut self, pc: usize, sp: usize, args: &[usize; 3]) {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                self.inner.general.rip = pc;
                self.inner.general.rsp = sp;
                self.inner.general.rdi = args[0];
                self.inner.general.rsi = args[1];
                self.inner.general.rdx = args[2];
                // IOPL = 0, IF = 1, reserved bit 1 = 1.
                // Matches Fuchsia: user threads run at IOPL 0.
                self.inner.general.rflags = 0x200 | 0x2;
            } else if #[cfg(target_arch = "aarch64")] {
                self.inner.elr = pc;
                self.inner.sp = sp;
                self.inner.general.x0 = args[0];
                self.inner.general.x1 = args[1];
                self.inner.general.x2 = args[2];
                // Mask SError exceptions (currently unhandled).
                // TODO
                self.inner.spsr = 1 << 8;
            } else if #[cfg(target_arch = "riscv64")] {
                self.inner.sepc = pc;
                self.inner.general.sp = sp;
                self.inner.general.a0 = args[0];
                self.inner.general.a1 = args[1];
                self.inner.general.a2 = args[2];
                // SUM = 1, FS = 0b11, SPIE = 1
                self.inner.sstatus = 1 << 18 | 0b11 << 13 | 1 << 5;
            }
        }
    }

    /// Setup return addr
    pub fn set_ra(&mut self, _ra: usize) {
        cfg_if! {
            if #[cfg(target_arch = "riscv64")] {
                self.inner.general.ra = _ra;
            } else if #[cfg(target_arch = "x86_64")] {
                error!("Please set return addr via stack!");
            } else if #[cfg(target_arch = "aarch64")] {
                self.inner.general.x30 = _ra;
            } else {
                unimplemented!("Unsupported arch!");
            }
        }
    }

    /// Switch to user mode.
    ///
    /// On x86_64 (bare metal), saves/restores FPU/SSE state via
    /// FXRSTOR/FXSAVE around the user-mode transition. The kernel
    /// is compiled with SSE disabled, so only user FPU state needs
    /// to be managed.
    pub fn enter_uspace(&mut self) {
        cfg_if! {
            if #[cfg(all(feature = "libos", any(
                target_arch = "x86_64",
                all(target_arch = "aarch64", target_os = "linux"),
            )))] {
                self.inner.run_fncall()
            } else if #[cfg(all(feature = "libos", target_arch = "aarch64", target_os = "macos"))] {
                // Use vendored fncall for aarch64 macOS (trapframe doesn't support it)
                use crate::imp::aarch64_macos_fncall::UserContextFnCall;
                self.inner.run_fncall_macos()
            } else if #[cfg(target_arch = "x86_64")] {
                // Restore user FPU/SSE state before entering user mode.
                // With XSAVE available, XRSTOR also restores the AVX
                // YMM high halves — FXRSTOR loses them (#907).
                // SAFETY: XRSTOR64 from this context's own
                // VectorRegs buffer (the extent XCR0's mask permits);
                // register/state restore, no arbitrary memory access.
                unsafe {
                    if XSAVE_SUPPORTED.load(Ordering::Acquire) {
                        core::arch::asm!(
                            "xrstor64 [{}]",
                            in(reg) &self.vector_regs as *const VectorRegs,
                            in("eax") XCR0_X87_SSE_AVX,
                            in("edx") 0u32,
                            options(nostack),
                        );
                    } else {
                        core::arch::asm!(
                            "fxrstor [{}]",
                            in(reg) &self.vector_regs as *const VectorRegs,
                            options(nostack),
                        );
                    }
                }
                // Zero x86_64 segment selectors (ds, es) before returning
                // to user mode. Fuchsia's kernel clears ds/es/fs/gs on
                // every context switch to prevent leaking values.
                //
                // We zero ds and es here. For fs and gs, we cannot use
                // `mov fs/gs, 0` because that also zeroes fs/gs BASE,
                // which would break the swapgs flow in trapframe's
                // syscall_return (kernel gs base would be lost).
                // Instead, fs and gs selectors are zeroed inside
                // trapframe's syscall_return AFTER swapgs saves the
                // kernel gs base.
                //
                // TODO: patch trapframe to zero fs/gs selectors after
                // wrfsbase/wrgsbase, before iret/sysret.
                // SAFETY: segment-selector zeroing writes (Fuchsia's
                // context-switch hygiene) — no memory operands.
                unsafe {
                    // Zero DS, ES, FS, GS segment selectors before entering
                    // user mode. Fuchsia zeroes all four on every context
                    // switch to prevent leaking kernel selector values.
                    //
                    // For FS: wrfsbase (used by trapframe) sets the base
                    // independently of the selector, so zeroing the selector
                    // first is safe — wrfsbase will restore the user's base.
                    //
                    // For GS: we must save and restore the kernel GS base
                    // because `mov gs, 0` zeroes the current GS base (which
                    // is the kernel's per-CPU pointer). We save it to
                    // MSR_KERNEL_GS_BASE via swapgs, zero the selector,
                    // then swapgs back. The trapframe's run() will do its
                    // own swapgs to enter user mode.
                    core::arch::asm!(
                        // The swapgs dance below momentarily loads the
                        // USER GS base into the current GS while still
                        // in kernel mode. An interrupt in that window is
                        // dispatched by trap.S's `__from_kernel` path,
                        // which does NOT swapgs, so the handler runs
                        // with the user GS base and every per-CPU `gs:`
                        // access (lock-depth slots at gs:0x14, TSS
                        // scratch at gs:4/12) faults with an
                        // unresolvable kernel page fault that
                        // re-faults inside the ktrap dumper (the
                        // gs:0x14 ktrap storm observed under KVM:
                        // interrupts fire at hardware speed there and
                        // hit the 3-instruction window far more often
                        // than under TCG). Bracket the dance with
                        // interrupt-disable, mirroring the cli that
                        // protects the matching swapgs window in
                        // trapframe's `syscall_return`.
                        "pushfq",
                        "cli",
                        "xor eax, eax",
                        "mov ds, ax",
                        "mov es, ax",
                        "mov fs, ax",
                        // Save kernel GS base: swapgs puts it in KERNEL_GS_BASE MSR
                        "swapgs",
                        "mov gs, ax",
                        // Restore: swapgs puts kernel GS base back in GS_BASE
                        "swapgs",
                        "popfq",
                        out("eax") _,
                    );
                }
                // Load user debug registers (DR0-DR3, DR6, DR7) into
                // hardware if any breakpoints are enabled. Matches
                // Fuchsia's x86_debug_context_switch: only load when
                // track_debug_state is set (dr7 has enable bits).
                let debug_active = self.debug_regs.dr7 & 0xFF != 0;
                if debug_active {
                    // SAFETY: loads DR0-DR3/DR6/DR7 from this
                    // context's own debug_regs — register writes only.
                    unsafe {
                        let dr = &self.debug_regs;
                        core::arch::asm!(
                            "mov dr0, {0}",
                            "mov dr1, {1}",
                            "mov dr2, {2}",
                            "mov dr3, {3}",
                            "mov dr6, {4}",
                            "mov dr7, {5}",
                            in(reg) dr.dr[0],
                            in(reg) dr.dr[1],
                            in(reg) dr.dr[2],
                            in(reg) dr.dr[3],
                            in(reg) dr.dr6,
                            in(reg) dr.dr7,
                            options(nostack),
                        );
                    }
                }
                self.inner.run();
                // Save user debug status register (DR6) after returning
                // from user mode. DR6 is updated by the CPU on #DB
                // exceptions to indicate which breakpoint fired.
                // DR0-DR3 and DR7 are not modified by hardware.
                if debug_active {
                    unsafe {
                        let dr6: u64;
                        core::arch::asm!(
                            "mov {0}, dr6",
                            out(reg) dr6,
                            options(nostack),
                        );
                        self.debug_regs.dr6 = dr6;
                        // Disable debug breakpoints to prevent kernel
                        // code from triggering them.
                        core::arch::asm!(
                            "xor {0:e}, {0:e}",
                            "mov dr7, {0}",
                            out(reg) _,
                            options(nostack),
                        );
                    }
                }
                // Save user FPU/SSE state after returning from user
                // mode. With XSAVE available, XSAVE also saves the
                // AVX YMM high halves — FXSAVE loses them (#907).
                unsafe {
                    if XSAVE_SUPPORTED.load(Ordering::Acquire) {
                        core::arch::asm!(
                            "xsave64 [{}]",
                            in(reg) &mut self.vector_regs as *mut VectorRegs,
                            in("eax") XCR0_X87_SSE_AVX,
                            in("edx") 0u32,
                            options(nostack),
                        );
                    } else {
                        core::arch::asm!(
                            "fxsave [{}]",
                            in(reg) &mut self.vector_regs as *mut VectorRegs,
                            options(nostack),
                        );
                    }
                }
            } else {
                self.inner.run()
            }
        }
    }

    /// Returns the `error_code` field of the context.
    #[cfg(any(target_arch = "x86_64", doc))]
    pub fn error_code(&self) -> usize {
        self.inner.error_code
    }

    /// Returns [`TrapReason`] according to the context.
    pub fn trap_reason(&self) -> TrapReason {
        cfg_if! {
            if #[cfg(feature = "libos")] {
                // In libos mode, all traps come from the signal-based
                // trapframe (SIGSYS for syscalls). Hardware registers
                // (CR2, ESR_EL1, scause) are not accessible.
                let _ = self.inner.trap_num;
                TrapReason::Syscall
            } else if #[cfg(target_arch = "x86_64")] {
                crate::imp::arch::trap::trap_reason_from(self.inner.trap_num, self.inner.error_code)
            } else if #[cfg(target_arch = "aarch64")] {
                crate::imp::arch::trap::trap_reason_from(self.inner.trap_num)
            } else if #[cfg(target_arch = "riscv64")] {
                crate::imp::arch::trap::trap_reason_from(riscv::register::scause::read())
            } else {
                unimplemented!()
            }
        }
    }
    /// Returns a `usize` representing the trap reason. (i.e., IDT vector for x86, `scause` for RISC-V)
    pub fn raw_trap_reason(&self) -> usize {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                self.inner.trap_num
            } else if #[cfg(target_arch = "aarch64")] {
                self.inner.trap_num // ESR_EL1 stored by trap handler
            } else if #[cfg(target_arch = "riscv64")] {
                riscv::register::scause::read().bits()
            } else {
                unimplemented!()
            }
        }
    }

    /// Returns the reference of general registers.
    pub fn general(&self) -> &GeneralRegs {
        &self.inner.general
    }

    /// Returns the mutable reference of general registers.
    pub fn general_mut(&mut self) -> &mut GeneralRegs {
        &mut self.inner.general
    }

    fn field_ref(&mut self, which: UserContextField) -> &mut usize {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                match which {
                    UserContextField::InstrPointer => &mut self.inner.general.rip,
                    UserContextField::StackPointer => &mut self.inner.general.rsp,
                    UserContextField::ThreadPointer => &mut self.inner.general.fsbase,
                    UserContextField::ReturnValue => &mut self.inner.general.rax,
                    UserContextField::AbiReg => &mut self.inner.general.r15,
                }
            } else if #[cfg(target_arch = "aarch64")] {
                match which {
                    UserContextField::InstrPointer => &mut self.inner.elr,
                    UserContextField::StackPointer => &mut self.inner.sp,
                    UserContextField::ThreadPointer => &mut self.inner.tpidr,
                    UserContextField::ReturnValue => &mut self.inner.general.x0,
                    UserContextField::AbiReg => &mut self.inner.general.x18,
                }
            } else if #[cfg(target_arch = "riscv64")] {
                match which {
                    UserContextField::InstrPointer => &mut self.inner.sepc,
                    UserContextField::StackPointer => &mut self.inner.general.sp,
                    UserContextField::ThreadPointer => &mut self.inner.general.tp,
                    UserContextField::ReturnValue => &mut self.inner.general.a0,
                    // riscv64 doesn't have an abi_reg equivalent; use s0 as placeholder
                    UserContextField::AbiReg => &mut self.inner.general.s0,
                }
            } else {
                unimplemented!()
            }
        }
    }

    /// Read a field of the context.
    pub fn get_field(&mut self, which: UserContextField) -> usize {
        *self.field_ref(which)
    }

    /// Write a field of the context.
    pub fn set_field(&mut self, which: UserContextField, value: usize) {
        *self.field_ref(which) = value;
    }

    /// aarch64: saved ELR_EL1 (user PC), for the zx_thread_*_state ABI.
    #[cfg(target_arch = "aarch64")]
    pub fn get_pc(&self) -> usize {
        self.inner.elr
    }

    /// aarch64: saved SP_EL0 (user stack pointer), for the state ABI.
    #[cfg(target_arch = "aarch64")]
    pub fn get_sp(&self) -> usize {
        self.inner.sp
    }

    /// aarch64: saved TPIDR_EL0 (user thread pointer), for the state ABI.
    #[cfg(target_arch = "aarch64")]
    pub fn get_tpidr(&self) -> usize {
        self.inner.tpidr
    }

    /// Get the saved program status register (aarch64: SPSR_EL1).
    #[cfg(target_arch = "aarch64")]
    pub fn get_spsr(&self) -> usize {
        self.inner.spsr
    }

    /// Set the saved program status register (aarch64: SPSR_EL1).
    #[cfg(target_arch = "aarch64")]
    pub fn set_spsr(&mut self, val: usize) {
        self.inner.spsr = val;
    }

    /// Advance the instruction pointer in trap handler on some architecture.
    pub fn advance_pc(&mut self, reason: TrapReason) {
        cfg_if! {
            if #[cfg(target_arch = "riscv64")] {
                if let TrapReason::Syscall = reason { self.inner.sepc += 4 }
            } else {
                let _ = reason;
            }
        }
    }
}

impl Default for UserContext {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for UserContext {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.inner.fmt(f)
    }
}

cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        use core::sync::atomic::{AtomicBool, Ordering};

        /// XCR0 feature bits enabled at boot: x87 (bit 0) | SSE
        /// (bit 1) | AVX (bit 2) — the state components the
        /// XSAVE/XRSTOR user-context switch covers (#907).
        pub const XCR0_X87_SSE_AVX: u32 = 0b111;

        /// Whether XSAVE/XRSTOR (with AVX enabled in XCR0) is
        /// available on this CPU. Set once during boot after the
        /// CPUID check; when false, the FXSAVE/FXRSTOR fallback is
        /// used (#907).
        static XSAVE_SUPPORTED: AtomicBool = AtomicBool::new(false);

        /// Arm the user-context switch to use XSAVE/XRSTOR. Called
        /// once from x86_64 boot after OSXSAVE + XCR0 are set.
        pub(crate) fn set_xsave_supported() {
            XSAVE_SUPPORTED.store(true, Ordering::Release);
        }

        /// Whether the BSP armed XSAVE/XRSTOR. APs consult this to
        /// keep their per-CPU CR4/XCR0 decision consistent with the
        /// BSP's (the context-switch flag is global; a heterogeneous
        /// AP must not diverge — CodeRabbit review on #911).
        pub(crate) fn xsave_supported() -> bool {
            XSAVE_SUPPORTED.load(Ordering::Acquire)
        }

        /// X86 vector registers.
        ///
        /// Layout: the FXSAVE legacy region (512 bytes, identical
        /// layout) followed by the XSAVE header (64 bytes) and the
        /// AVX YMM high halves (256 bytes) — the standard XSAVE area
        /// for x87+SSE+AVX, 832 bytes total, 64-byte aligned as
        /// XSAVE requires (#907).
        ///
        /// The first 512 bytes are layout-compatible with FXSAVE, so
        /// the syscall-visible conversions (thread_state.rs) and the
        /// FXSAVE fallback path operate on the legacy region
        /// unchanged.
        #[repr(C, align(64))]
        #[derive(Debug, Copy, Clone, zerocopy::FromBytes, zerocopy::IntoBytes, zerocopy::Immutable)]
        pub struct VectorRegs {
            pub fcw: u16,
            pub fsw: u16,
            pub ftw: u8,
            pub _pad0: u8,
            pub fop: u16,
            pub fip: u32,
            pub fcs: u16,
            pub _pad1: u16,

            pub fdp: u32,
            pub fds: u16,
            pub _pad2: u16,
            pub mxcsr: u32,
            pub mxcsr_mask: u32,

            pub mm: [U128; 8],
            pub xmm: [U128; 16],
            pub reserved: [U128; 3],
            pub available: [U128; 3],

            /// XSAVE header: `xstate_bv` (u64) at offset 512,
            /// `xcomp_bv` (u64) at 520, reserved beyond.
            pub xsave_header: [U128; 4],
            /// AVX YMM high halves (XSAVE state component 2, offset
            /// 576). The low halves are the upper halves of `xmm`.
            pub ymm: [U128; 16],
        }

        // https://xem.github.io/minix86/manual/intel-x86-and-64-manual-vol1/o_7281d5ea06a5b67a-274.html
        impl Default for VectorRegs {
            fn default() -> Self {
                let mut regs: VectorRegs = unsafe { core::mem::zeroed() };
                regs.fcw = 0x37f;
                regs.mxcsr = 0x1f80;
                // XSAVE (#907): claim x87+SSE+AVX in xstate_bv so
                // XRSTOR restores the legacy region (and zeroes YMM)
                // from this struct rather than initializing the
                // components — debugger-written register state must
                // take effect.
                regs.xsave_header[0].0[0] = XCR0_X87_SSE_AVX as u64;
                regs
            }
        }

        // workaround: libcore has bug on Debug print u128 ??
        #[derive(Default, Clone, Copy, zerocopy::FromBytes, zerocopy::IntoBytes, zerocopy::Immutable)]
        #[repr(C, align(16))]
        pub struct U128(pub [u64; 2]);

        impl fmt::Debug for U128 {
            fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "{:#016x}_{:016x}", self.0[1], self.0[0])
            }
        }
    }
}

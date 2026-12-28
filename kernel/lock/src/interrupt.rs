//! Interrupt management for spin locks.
//!
//! Provides `push_off`/`pop_off` to disable/restore interrupts around
//! critical sections. Each `push_off` returns a `bool` indicating whether
//! interrupts were enabled before the call. The corresponding `pop_off`
//! restores that state.
//!
//! **Guards must be dropped in LIFO (stack) order.** Dropping an outer
//! guard before an inner guard would re-enable interrupts while a lock
//! is still held, allowing interrupt handlers to deadlock. This is
//! enforced by a debug assertion in `pop_off`.

/// Global count of live interrupt-disabling guards (IrqLock critical
/// sections) across all CPUs. Only reaches 0 when no CPU holds one.
/// See `push_off` for the rationale.
///
/// On x86_64 bare-metal this is only used before
/// [`set_gs_depth_ready`] is called (BSP early boot, before the
/// per-CPU TSS is installed as the GS base); afterwards the per-CPU
/// depth in `the dedicated depth slot` takes over. Other architectures
/// use it only until the platform CPU-id function is registered, then
/// switch to `percpu_depth` slots (see [`irq_lock_held_on_this_cpu`]).
pub(crate) static IRQ_LOCK_DEPTH: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// Per-CPU IrqLock depth for bare-metal architectures without the
/// x86_64 GS-slot mechanism.
///
/// `irq_lock_held_on_this_cpu` must answer "does *this* CPU hold an
/// interrupt-disabling lock?", because that decides whether a contended
/// [`KernelMutex`](crate::KernelMutex) may yield: yielding is safe (and
/// necessary, to service a TLB-shootdown IPI from the holder) when only
/// another CPU holds an IrqLock, but abandons the critical section when
/// this one does. A single shared counter cannot distinguish the two.
/// On aarch64 SMP it made a page-fault-path `page_table` acquisition
/// spin with interrupts masked until the #862 tripwire fired (and
/// starved the shootdown acknowledgement on the holder's CPU).
#[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
mod percpu_depth {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Upper bound on CPUs; slots are indexed by the platform CPU id.
    pub(super) const MAX_CPUS: usize = 16;

    static DEPTH: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];

    /// Outermost IrqLock acquisition site per CPU (0 = none recorded).
    static PUSH_SITE: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];

    /// Per-CPU: inside the user-execution poll whose only IrqLock is the
    /// thread-future lock, where yielding is how preemption normally works.
    static PREEMPTIBLE_POLL: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

    #[inline]
    pub(super) fn set_preemptible(slot: usize, value: bool) {
        if slot < MAX_CPUS {
            PREEMPTIBLE_POLL[slot].store(value, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn preemptible(slot: usize) -> bool {
        slot < MAX_CPUS && PREEMPTIBLE_POLL[slot].load(Ordering::Relaxed)
    }

    /// This CPU's slot, or `usize::MAX` while the platform CPU-id
    /// function is still unregistered (early boot), where the shared
    /// counter is used instead.
    #[inline]
    pub(super) fn current_slot() -> usize {
        let cpu = crate::mutex::current_cpu();
        if cpu < MAX_CPUS {
            cpu
        } else {
            usize::MAX
        }
    }

    #[inline]
    pub(super) fn add(slot: usize, delta: isize) {
        if delta >= 0 {
            DEPTH[slot].fetch_add(1, Ordering::Relaxed);
        } else {
            DEPTH[slot].fetch_sub(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn held(slot: usize) -> bool {
        DEPTH[slot].load(Ordering::Relaxed) != 0
    }

    /// Remember the call site of the outermost `push_off` on `slot`.
    #[inline]
    pub(super) fn record_site(slot: usize, site: &'static core::panic::Location<'static>) {
        // 0→1 only: the outermost acquisition on this CPU is the one
        // that forbade yielding.
        if DEPTH[slot].load(Ordering::Relaxed) == 0 {
            PUSH_SITE[slot].store(site as *const _ as usize, Ordering::Relaxed);
        }
    }

    /// The current IrqLock depth on `slot`.
    #[inline]
    pub(super) fn depth(slot: usize) -> usize {
        DEPTH[slot].load(Ordering::Relaxed)
    }

    /// The recorded outermost IrqLock site for `slot`, if any.
    #[inline]
    pub(super) fn site(slot: usize) -> Option<&'static core::panic::Location<'static>> {
        let p = PUSH_SITE[slot].load(Ordering::Relaxed);
        if p == 0 {
            None
        } else {
            // SAFETY: only `record_site` writes this slot, with a
            // `&'static Location` obtained from `Location::caller()`.
            Some(unsafe { &*(p as *const core::panic::Location<'static>) })
        }
    }
}

/// The outermost IrqLock acquisition site held on THIS CPU, for the
/// `KernelMutex` tripwire diagnostics. `None` when no IrqLock is held
/// (or the depth is still on the shared early-boot counter).
#[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
pub fn irq_lock_site_on_this_cpu() -> Option<&'static core::panic::Location<'static>> {
    let slot = percpu_depth::current_slot();
    if slot == usize::MAX {
        return None;
    }
    percpu_depth::site(slot)
}

/// This CPU's IrqLock depth, for the `KernelMutex` tripwire
/// diagnostics. `None` means the shared early-boot counter is in use
/// (platform CPU id not available).
#[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
pub fn irq_lock_depth_on_this_cpu() -> Option<usize> {
    let slot = percpu_depth::current_slot();
    if slot == usize::MAX {
        None
    } else {
        Some(percpu_depth::depth(slot))
    }
}

/// Mark this CPU as executing a user poll whose only IrqLock is the
/// per-thread future lock (#523).
///
/// On aarch64/riscv `ThreadSwitchFuture::poll` holds that IrqLock across the
/// whole poll, including user-mode execution. A page fault there must be
/// allowed to yield when a contended `KernelMutex` holder was preempted on
/// this same CPU; otherwise the fault handler spins with interrupts masked
/// waiting for a holder that can never be scheduled.
#[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
pub fn set_preemptible_poll(value: bool) {
    let slot = percpu_depth::current_slot();
    if slot != usize::MAX {
        percpu_depth::set_preemptible(slot, value);
    }
}

#[cfg(not(all(target_os = "none", not(target_arch = "x86_64"))))]
pub fn set_preemptible_poll(_value: bool) {}

/// Whether this CPU is in a preemptible user poll (see
/// [`set_preemptible_poll`]).
#[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
pub fn preemptible_poll() -> bool {
    let slot = percpu_depth::current_slot();
    slot != usize::MAX && percpu_depth::preemptible(slot)
}

#[cfg(not(all(target_os = "none", not(target_arch = "x86_64"))))]
pub fn preemptible_poll() -> bool {
    false
}

/// Whether an IrqLock critical section is held on THIS CPU.
///
/// The `KernelMutex` contended path uses this to decide whether
/// yielding is safe: a critical section held by ANOTHER CPU does not
/// prevent this CPU from yielding (the normal spin-then-yield
/// behavior waits for it), but one held by THIS CPU must never be
/// abandoned mid-guard (#862).
#[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
pub fn irq_lock_held_on_this_cpu() -> bool {
    #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
    {
        let slot = percpu_depth::current_slot();
        if slot != usize::MAX {
            return percpu_depth::held(slot);
        }
    }
    IRQ_LOCK_DEPTH.load(core::sync::atomic::Ordering::Relaxed) != 0
}

#[cfg(all(target_os = "none", target_arch = "x86_64"))]
pub use interrupts::irq_lock_held_on_this_cpu;

#[cfg(all(target_os = "none", target_arch = "x86_64"))]
pub use interrupts::set_gs_depth_ready;

cfg_if::cfg_if! {
    if #[cfg(all(target_os = "none", any(target_arch = "riscv32", target_arch = "riscv64")))] {
        mod interrupts {
            pub(crate) fn intr_on() {
                // SAFETY: writes this CPU's sstatus.SIE bit — the
                // supervisor interrupt enable. No memory effect.
                unsafe { riscv::register::sstatus::set_sie() };
            }
            pub(crate) fn intr_off() {
                // SAFETY: clears this CPU's sstatus.SIE bit. No
                // memory effect.
                unsafe { riscv::register::sstatus::clear_sie() };
            }
            pub(crate) fn intr_get() -> bool {
                riscv::register::sstatus::read().sie()
            }
        }
    } else if #[cfg(all(target_os = "none", any(target_arch = "x86", target_arch = "x86_64")))] {
        mod interrupts {
            use x86_64::instructions::interrupts;

            pub(crate) fn intr_on() {
                interrupts::enable();
            }
            pub(crate) fn intr_off() {
                interrupts::disable();
            }
            pub(crate) fn intr_get() -> bool {
                interrupts::are_enabled()
            }

            // ── Per-CPU IrqLock depth in TSS.rsp2 (#862/#523) ──────
            //
            // Every CPU in this kernel sets its kernel GS base to its
            // own TSS (BSP: trapframe::init / replace_bsp_tss_with_iopb;
            // APs: init_ap_gdt_idt). TSS.rsp2 (gs:0x14) is unused — the
            // hardware only reads it for ring-2 far calls, and trapframe
            // only uses rsp0 (gs:4) and rsp1 (gs:12) — so it is a free
            // per-CPU slot for the IrqLock critical-section depth.
            //
            // #967: this slot is 4 mod 8 — every `lock inc/dec` on it
            // is a misaligned 8-byte RMW, which emulators (QEMU MTTCG)
            // cannot execute as an inline host atomic; each one takes
            // the exclusive-step slow path (a known emulation cost,
            // ~µs per interrupt entry/exit). A move to an aligned slot
            // was attempted and REVERTED: the faster path unmasked a
            // latent PortStress race (the mode-X family — see #967).
            // The misalignment costs emulation speed only, not
            // correctness on real hardware. The (deterministic
            // core-tests full-suite hang at Threads.DebugRegisters-
            // WatchpointSyscallPanicRepro).
            //
            // Per-CPU (rather than a global counter) matters for two
            // reasons:
            //  1. Correctness of the yield decision: only a lock held
            //     by THIS CPU prevents THIS CPU from yielding.
            //  2. Containment: a panicked CPU spins forever in the
            //     panic handler and never releases its guards — a
            //     global counter would stay nonzero forever and turn
            //     every later gate-context contention into a panic
            //     (the observed secondary-panic cascade).
            //
            // Before the GS base is set up (BSP early boot; APs take
            // no locks before init_ap_gdt_idt), a global flag falls
            // back to the shared counter — safe because only the BSP
            // runs then.

            /// Set once every online CPU's GS base points at its TSS.
            static GS_DEPTH_READY: core::sync::atomic::AtomicBool =
                core::sync::atomic::AtomicBool::new(false);

            /// Enable the per-CPU depth slot. Call after installing
            /// this CPU's TSS as the kernel GS base. See
            /// `replace_bsp_tss_with_iopb` / `init_ap_gdt_idt`.
            pub fn set_gs_depth_ready() {
                GS_DEPTH_READY.store(true, core::sync::atomic::Ordering::Release);
            }

            #[inline]
            #[allow(dead_code)] // convenience wrapper; callers use
            // depth_add_to directly to control the shared/percpu
            // target explicitly (#908).
            pub(crate) fn depth_add(delta: i64) {
                depth_add_to(delta, !GS_DEPTH_READY.load(core::sync::atomic::Ordering::Relaxed))
            }

            /// #908: add to an EXPLICIT depth target. `shared = true`
            /// targets the shared counter (pre-flip), `false` the
            /// per-CPU gs slot — a pop_off must decrement exactly the
            /// counter its paired push_off incremented, even if the
            /// gs-readiness flip happened in between.
            #[inline]
            pub(crate) fn depth_add_to(delta: i64, shared: bool) {
                if shared {
                    if delta >= 0 {
                        super::IRQ_LOCK_DEPTH
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    } else {
                        super::IRQ_LOCK_DEPTH
                            .fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
                    }
                } else if delta >= 0 {
                    // SAFETY: atomically increments this CPU's
                    // per-CPU IRQ-lock depth slot at gs:0x14 — set
                    // up by set_gs_depth_ready before the flip.
                    unsafe {
                        core::arch::asm!(
                            "lock inc qword ptr gs:[0x14]",
                            options(nostack)
                        );
                    }
                } else {
                    // SAFETY: atomically decrements this CPU's
                    // per-CPU depth slot at gs:0x14.
                    unsafe {
                        core::arch::asm!(
                            "lock dec qword ptr gs:[0x14]",
                            options(nostack)
                        );
                    }
                }
            }

            /// #908: whether pushes should currently count in the
            /// SHARED counter (true until the gs-readiness flip).
            #[inline]
            pub(crate) fn depth_target_shared() -> bool {
                !GS_DEPTH_READY.load(core::sync::atomic::Ordering::Relaxed)
            }

            /// #523 diagnostics: record the call site of the push that
            /// takes this CPU's depth 0→1, into the separate debug
            /// slot at gs:0x24 (TSS.ist1 — free: no IDT entry uses
            /// IST). Distinct from the DEPTH counter itself, which
            /// lives at gs:0x14 (TSS.rsp2). Read at a stuck-depth
            /// state to find the leaking acquisition.
            #[inline]
            pub(crate) fn depth_debug_record(caller: usize) {
                if GS_DEPTH_READY.load(core::sync::atomic::Ordering::Relaxed) {
                    // SAFETY: reads this CPU's depth slot at gs:0x14
                    // and stack-top marker at gs:0x24 (both
                    // established by set_gs_depth_ready), then writes
                    // the debug slot at gs:0x18 — all per-CPU
                    // diagnostics slots, never cross-CPU memory.
                    unsafe {
                        let d: u64;
                        core::arch::asm!(
                            "mov {d}, qword ptr gs:[0x14]",
                            d = out(reg) d,
                            options(nostack, preserves_flags)
                        );
                        if d == 0 {
                            core::arch::asm!(
                                "mov qword ptr gs:[0x24], {c}",
                                c = in(reg) caller,
                                options(nostack, preserves_flags)
                            );
                        }
                    }
                }
            }

            /// Whether this CPU currently holds an IrqLock critical
            /// section.
            ///
            /// #908: conservative OR across BOTH targets — a guard
            /// created before the gs-readiness flip counts in the
            /// shared counter while this CPU's gs slot reads zero
            /// (and vice versa after the flip for a straddling
            /// guard). Reading only the current target would miss a
            /// held lock during the boot straddle window.
            #[inline]
            pub fn irq_lock_held_on_this_cpu() -> bool {
                let gs_depth = if GS_DEPTH_READY.load(core::sync::atomic::Ordering::Relaxed) {
                    let depth: u64;
                    // SAFETY: reads this CPU's depth slot at gs:0x14
                    // (established by set_gs_depth_ready).
                    unsafe {
                        core::arch::asm!(
                            "mov {depth}, qword ptr gs:[0x14]",
                            depth = out(reg) depth,
                            options(nostack, preserves_flags)
                        );
                    }
                    depth
                } else {
                    0
                };
                gs_depth != 0
                    || super::IRQ_LOCK_DEPTH.load(core::sync::atomic::Ordering::Relaxed) != 0
            }
        }
    } else if #[cfg(all(target_os = "none", target_arch = "aarch64"))] {
        mod interrupts {
            pub(crate) fn intr_on() {
                // SAFETY: clears this CPU's DAIF.I bit (interrupt
                // enable). No memory effect.
                unsafe {
                    core::arch::asm!("msr daifclr, #2");
                }
            }
            pub(crate) fn intr_off() {
                // SAFETY: sets this CPU's DAIF.I bit (interrupt
                // mask). No memory effect.
                unsafe {
                    core::arch::asm!("msr daifset, #2");
                }
            }
            pub(crate) fn intr_get() -> bool {
                use cortex_a::registers::DAIF;
                use tock_registers::interfaces::Readable;
                !DAIF.is_set(DAIF::I)
            }
        }
    } else if #[cfg(not(target_os = "none"))] {
        // Host builds (libos tests, clippy, docs): a host process
        // cannot control its interrupts. Report "already disabled"
        // so push_off/pop_off become inert no-ops that satisfy the
        // LIFO debug assertion (pop_off's assert requires
        // !was_enabled || !intr_get(); with intr_get() == false
        // every guard sees was_enabled == false and pops nothing).
        mod interrupts {
            pub(crate) fn intr_on() {}
            pub(crate) fn intr_off() {}
            pub(crate) fn intr_get() -> bool {
                false
            }
        }
    } else {
        // Unsupported bare-metal architecture — fail at compile
        // time (#538): a runtime unimplemented!() here would only
        // crash on first lock acquisition, after boot.
        compile_error!(
            "unsupported bare-metal target for zCore's lock crate: \
             implement intr_on/intr_off/intr_get (see \
             zCore/lock/src/interrupt.rs) for this architecture"
        );
    }
}

#[allow(unused_imports)]
use interrupts::*;

pub(crate) use interrupts::{intr_get, intr_off, intr_on};

/// Saved interrupt state for a `push_off`/`pop_off` pair.
///
/// Carries the interrupt state AND which depth counter the push
/// incremented. #908: a guard created before the gs-readiness flip
/// counts in the SHARED `IRQ_LOCK_DEPTH`; if its pop ran after the
/// flip it would decrement the per-CPU `gs:[0x14]` slot that the
/// push never incremented — wrapping the slot to `u64::MAX` (every
/// later acquisition on that CPU believes interrupts were already
/// enabled and re-enables them inside critical sections) and leaking
/// +1 into the shared counter forever. Pinning the target in the
/// saved state keeps each guard's accounting symmetric.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IrqState {
    pub(crate) was_enabled: bool,
    /// true = the push incremented the SHARED counter (pre-flip);
    /// false = the per-CPU gs slot.
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    shared: bool,
    /// Non-x86 bare metal: the CPU slot the push incremented
    /// (`usize::MAX` = the shared counter, used before the CPU id is
    /// available).
    #[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
    cpu_slot: usize,
}

impl IrqState {
    /// Host/unsupported-arch state: always the shared counter.
    #[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
    #[allow(dead_code)]
    pub(crate) fn host(was_enabled: bool) -> Self {
        IrqState {
            was_enabled,
            cpu_slot: usize::MAX,
        }
    }
}

/// Disable interrupts and return the saved state for `pop_off`.
///
/// Each lock guard stores this return value and passes it to `pop_off`
/// on drop. Nesting is handled naturally: inner locks see
/// `was_enabled = false` (already off) and their `pop_off` is a no-op.
///
/// Guards must be dropped in LIFO order. Dropping an outer guard first
/// would re-enable interrupts while an inner lock is still held.
#[inline(always)]
#[track_caller]
pub(crate) fn push_off() -> IrqState {
    let was_enabled = intr_get();
    intr_off();
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    let caller = core::panic::Location::caller() as *const _ as usize;
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    {
        crate::interrupt::depth_debug_record(caller);
    }
    #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
    let cpu_slot = percpu_depth::current_slot();
    #[cfg(not(all(target_os = "none", not(target_arch = "x86_64"))))]
    let _cpu_slot = usize::MAX;
    // #523 diagnostics: remember where the outermost IrqLock on this CPU
    // was taken, so the KernelMutex tripwire can name the critical
    // section that forbade yielding.
    #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
    if cpu_slot != usize::MAX {
        percpu_depth::record_site(cpu_slot, core::panic::Location::caller());
    }
    // #862 fix support: count live interrupt-disabling guards. The
    // KernelMutex contended path uses this to distinguish "IF=0
    // because an IrqLock critical section is held" (must not yield —
    // that would abandon the section) from "IF=0 because the hardware
    // interrupt gate cleared it on trap entry" (task code running
    // inside a trap frame — yielding is the standard preemption
    // pattern). The question is per-CPU: a guard held on ANOTHER CPU
    // does not forbid this CPU from yielding (and yielding is required
    // so its IPIs run). x86_64 keeps the depth in its GS slot; other
    // bare-metal arches keep a slot per CPU id and fall back to the
    // shared counter only before the CPU id is registered (see
    // `percpu_depth`).
    //
    // #908: pin the target this push incremented into the saved
    // state — the pop must decrement the SAME counter even if the
    // gs-readiness flip happens in between.
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    {
        let shared = interrupts::depth_target_shared();
        interrupts::depth_add_to(1, shared);
        IrqState {
            was_enabled,
            shared,
        }
    }
    #[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
    {
        if cpu_slot == usize::MAX {
            IRQ_LOCK_DEPTH.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        } else {
            #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
            percpu_depth::add(cpu_slot, 1);
        }
        IrqState {
            was_enabled,
            cpu_slot,
        }
    }
}

/// Restore the interrupt state saved by a previous `push_off`.
///
/// # Safety invariant
///
/// If `was_enabled` is true, interrupts must actually be safe to
/// re-enable (i.e., no other interrupt-disabling lock is held).
/// This is guaranteed when guards are dropped in LIFO order.
#[inline(always)]
pub(crate) fn pop_off(state: IrqState) {
    // If was_enabled is true, we're about to turn interrupts on.
    // At this point interrupts should still be off (we haven't
    // re-enabled yet). If they're already on, a guard was dropped
    // out of order — an inner lock re-enabled interrupts before
    // the outer lock was released.
    debug_assert!(
        !state.was_enabled || !intr_get(),
        "pop_off: interrupts already enabled — guards dropped out of LIFO order"
    );
    // #908: decrement the counter the paired push incremented —
    // NOT whatever the current readiness would pick.
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    interrupts::depth_add_to(-1, state.shared);
    #[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
    {
        if state.cpu_slot == usize::MAX {
            IRQ_LOCK_DEPTH.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        } else {
            #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
            percpu_depth::add(state.cpu_slot, -1);
        }
    }
    if state.was_enabled {
        intr_on();
    }
}

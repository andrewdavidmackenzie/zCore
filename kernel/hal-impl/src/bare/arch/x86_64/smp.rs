//! x86_64 SMP (Symmetric Multi-Processing) boot support.
//!
//! Wakes Application Processors (APs) using the INIT-SIPI-SIPI sequence.
//! Each AP starts in 16-bit real mode at a trampoline page, transitions
//! through protected mode to long mode, then jumps to the kernel's
//! `secondary_main()` function.

use crate::mem::phys_to_virt;
use crate::PhysAddr;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU8, Ordering};

/// Mapping from APIC ID to logical core index (0..N).
/// APIC IDs can be non-contiguous (e.g., 0, 2, 4, 6, 8, 10 with HT).
/// The BSP is always logical core 0. APs get indices 1, 2, ... in boot order.
/// Index 255 means "not mapped" (APIC ID not seen yet).
#[allow(clippy::declare_interior_mutable_const)]
static APIC_TO_LOGICAL: [AtomicU8; 256] = {
    const UNMAPPED: AtomicU8 = AtomicU8::new(255);
    [UNMAPPED; 256]
};
/// Reverse map: logical core index -> APIC ID (0xFFFF = unmapped).
/// Populated alongside APIC_TO_LOGICAL — send_ipi takes APIC IDs
/// while per-CPU bitmasks use logical indices (#967 review).
///
/// The entry is u16 (#971 review): APIC ID 255 is a VALID id on
/// x2APIC systems — a u8 sentinel at 255 would silently drop that
/// CPU from every shootdown's wait set (no IPI, no timeout warning).
#[allow(clippy::declare_interior_mutable_const)]
static LOGICAL_TO_APIC: [AtomicU16; 256] = {
    const UNMAPPED: AtomicU16 = AtomicU16::new(0xFFFF);
    [UNMAPPED; 256]
};
static NEXT_LOGICAL_ID: AtomicU8 = AtomicU8::new(0);

/// The number of started logical CPUs: the BSP (index 0) plus every
/// AP that registered via SIPI. Logical indices are dense in boot
/// order, so `0..started_logical_cpus()` is exactly the started set.
pub fn started_logical_cpus() -> usize {
    NEXT_LOGICAL_ID.load(Ordering::SeqCst) as usize
}

/// The APIC ID for a logical core index, or `None` when that index
/// has not started (never registered). Callers must not send IPIs to
/// un-started CPUs — nobody would ack (#967 review).
pub fn logical_to_apic(logical: usize) -> Option<u8> {
    if logical >= 256 {
        return None;
    }
    let apic = LOGICAL_TO_APIC[logical].load(Ordering::SeqCst);
    if apic == 0xFFFF {
        None
    } else {
        // Valid APIC IDs fit u8 even on x2APIC for systems we boot;
        // truncate is lossless for every mapped entry.
        Some(apic as u8)
    }
}

/// Register the BSP's APIC ID as core index 0.
pub fn register_bsp() {
    let apic_id = raw_cpuid::CpuId::new()
        .get_feature_info()
        .map(|f| f.initial_local_apic_id())
        .unwrap_or(0) as usize;
    APIC_TO_LOGICAL[apic_id].store(0, Ordering::SeqCst);
    LOGICAL_TO_APIC[0].store(apic_id as u16, Ordering::SeqCst);
    NEXT_LOGICAL_ID.store(1, Ordering::SeqCst);
}

/// Map an AP's APIC ID to the next core index.
fn register_ap(apic_id: u32) -> u8 {
    let logical = NEXT_LOGICAL_ID.fetch_add(1, Ordering::SeqCst);
    APIC_TO_LOGICAL[apic_id as usize].store(logical, Ordering::SeqCst);
    LOGICAL_TO_APIC[logical as usize].store(apic_id as u16, Ordering::SeqCst);
    logical
}

/// Initialize executor runtimes for the BSP and all APs.
/// Called after ACPI enumeration, before APs start using the executor.
///
/// NOTE: AP APIC IDs (u32) are truncated to u8 here because the executor
/// runtime map is keyed by u8. This is safe for systems with APIC IDs < 256
/// (our target hardware). For x2APIC systems with IDs >= 256, the executor
/// would need to use u32 keys instead.
pub fn init_executor_runtimes(bsp_id: u8, ap_ids: &[u32]) {
    let mut cpu_ids = alloc::vec![bsp_id];
    for &id in ap_ids {
        cpu_ids.push(id as u8);
    }
    executor::init_runtimes(&cpu_ids);
    // The BSP has completed its bring-up by construction (it is
    // executing this code) and is about to run tasks: mark its runtime
    // eligible for placement immediately, before any spawn can happen
    // (every spawn path requires the runtimes to exist, and this runs
    // in the same init sequence). APs mark themselves online at the
    // end of ap_entry, past every failure path.
    executor::mark_cpu_online(bsp_id);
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
    // KernelMutex holder diagnostics (#862/#523 deadlock hunt): name
    // the CPU that holds a stuck lock.
    lock::set_cpu_id_fn(|| super::cpu::cpu_id() as usize);
    // #967: lock-free error sink for the spinlock re-entry tripwire —
    // the early console (reporting must not take the console lock).
    lock::set_early_error_fn(crate::hal_fn::console::console_write_early);
    // Register cross-CPU wakeup via IPI so that waking a task on a
    // halted CPU immediately breaks it out of HLT instead of waiting
    // for the next timer tick (up to 10ms at 100 Hz).
    executor::set_ipi_wakeup(|target_cpu| {
        let _ = crate::interrupt::send_ipi(target_cpu as usize, 0);
    });
    // #523 pre-hlt hook: EOI an abandoned in-service local APIC
    // interrupt before sleeping (see wait_for_interrupt). The
    // observed QEMU TCG halted-vCPU delivery race left the timer IRQ
    // in-service with no EOI, blocking all pending interrupts
    // (including wake IPIs) behind PPR and sleeping the CPU forever.
    // #967: also restores the one-shot periodic tick, which a lost
    // timer interrupt leaves expired (no handler runs to re-arm it).
    executor::set_pre_hlt_hook(super::recover_lost_interrupt_state);
}

/// Look up the logical core index for the current CPU's APIC ID.
pub fn apic_id_to_logical(apic_id: u8) -> u8 {
    let logical = APIC_TO_LOGICAL[apic_id as usize].load(Ordering::SeqCst);
    if logical == 255 {
        // Fallback: unmapped APIC ID, return 0 (BSP)
        0
    } else {
        logical
    }
}

/// Physical address where the AP trampoline code is copied.
/// Must be page-aligned and below 1MB (SIPI vector = phys_addr >> 12).
const TRAMPOLINE_PHYS: usize = 0x8000;

/// SIPI vector: trampoline physical address >> 12.
const SIPI_VECTOR: u8 = (TRAMPOLINE_PHYS >> 12) as u8;

/// Size of per-AP kernel stack (128 KiB).
const AP_STACK_SIZE: usize = 128 * 1024;

/// Maximum number of APs supported (cores - 1 from target config).
const MAX_APS: usize = crate::config::MAX_CORE_NUM - 1;

/// Shared data between BSP and AP trampoline, placed right after the
/// trampoline code at a known offset. The trampoline assembly reads
/// these fields to set up CR3, stack, and jump target.
///
/// This struct is laid out at `TRAMPOLINE_PHYS + TRAMPOLINE_DATA_OFFSET`.
#[repr(C)]
struct TrampolineData {
    /// CR3 value (physical address of PML4 page table).
    cr3: u64,
    /// Virtual address of the Rust entry point for the AP.
    entry: u64,
    /// Virtual address of the top of the AP's kernel stack.
    stack_top: u64,
    /// GDT pointer (limit + base) for the AP to load.
    gdt_ptr: GdtPtr,
    /// Atomic flag: AP sets this to its APIC ID when it's alive.
    ap_ready: AtomicU32,
}

#[repr(C, packed)]
#[derive(Copy, Clone)]
struct GdtPtr {
    limit: u16,
    base: u64,
}

// Offset of TrampolineData within the trampoline page.
// The trampoline code occupies the first part; data starts here.
const TRAMPOLINE_DATA_OFFSET: usize = 0x100;

/// The AP trampoline code (16-bit real mode -> 64-bit long mode).
///
/// This is position-dependent code that must run at TRAMPOLINE_PHYS.
/// It reads TrampolineData at TRAMPOLINE_PHYS + TRAMPOLINE_DATA_OFFSET
/// for CR3, stack, and entry point.
///
/// Layout:
/// - Starts in 16-bit real mode (CS:IP = 0:TRAMPOLINE_PHYS)
/// - Loads a temporary GDT with 32-bit and 64-bit code segments
/// - Enables protected mode (CR0.PE)
/// - Jumps to 32-bit code
/// - Enables PAE (CR4.PAE)
/// - Loads CR3 from TrampolineData
/// - Enables long mode (EFER.LME)
/// - Enables paging (CR0.PG)
/// - Jumps to 64-bit code
/// - Loads stack and entry point from TrampolineData
/// - Calls the Rust entry point
///
/// Pre-assembled AP trampoline binary (NASM output).
///
/// Assembled with: nasm -f bin trampoline.asm
/// Source is in the doc comment of `boot_application_processors()`.
///
/// This is a flat binary that runs at physical address 0x8000.
/// It transitions from 16-bit real mode through 32-bit protected mode
/// to 64-bit long mode, then jumps to the Rust `ap_entry()` function.
///
/// Hard-coded addresses within the binary (TrampolineData at 0x8100):
/// - LGDT loads from 0x8118 (gdt_ptr at +0x18)
/// - CR3 loaded from 0x8100 (cr3 at +0x00)
/// - Entry point loaded from 0x8108 (entry at +0x08)
/// - Stack loaded from 0x8110 (stack_top at +0x10)
/// - APIC ID written to 0x8124 (ap_ready at +0x24, after 2 bytes padding)
#[rustfmt::skip]
const AP_TRAMPOLINE: [u8; 148] = [
    // 16-bit real mode: cli, cld, xor ax,ax, mov ds,ax, serial 'A'
    0xfa, 0xfc, 0x31, 0xc0, 0x8e, 0xd8, 0xb0, 0x41, 0xba, 0xf8, 0x03, 0xee,
    // lgdt [0x8118], enable PE, ljmp 0x08:0x8022
    0x66, 0x0f, 0x01, 0x16, 0x18, 0x81, 0x0f, 0x20, 0xc0, 0x0c, 0x01, 0x0f,
    0x22, 0xc0, 0x66, 0xea, 0x22, 0x80, 0x00, 0x00, 0x08, 0x00,
    // 32-bit: serial 'B', load segments, PAE, CR3, EFER(LME+NXE), PG
    0xb0, 0x42, 0x66, 0xba, 0xf8, 0x03, 0xee,
    0x66, 0xb8, 0x10, 0x00, 0x8e, 0xd8, 0x8e, 0xc0,
    0x8e, 0xe0, 0x8e, 0xe8, 0x8e, 0xd0,
    0x0f, 0x20, 0xe0, 0x83, 0xc8, 0x20, 0x0f, 0x22, 0xe0,
    0xa1, 0x00, 0x81, 0x00, 0x00, 0x0f, 0x22, 0xd8,
    0xb9, 0x80, 0x00, 0x00, 0xc0, 0x0f, 0x32,
    0x0d, 0x00, 0x09, 0x00, 0x00, 0x0f, 0x30,
    0x0f, 0x20, 0xc0, 0x0d, 0x00, 0x00, 0x00, 0x80, 0x0f, 0x22, 0xc0,
    // ljmp 0x18:0x8068
    0xea, 0x68, 0x80, 0x00, 0x00, 0x18, 0x00,
    // 64-bit: serial 'C', load stack+entry, signal BSP, jmp entry
    0xb0, 0x43, 0x66, 0xba, 0xf8, 0x03, 0xee,
    0x48, 0x8b, 0x24, 0x25, 0x10, 0x81, 0x00, 0x00, // mov rsp,[0x8110]
    0x48, 0x8b, 0x04, 0x25, 0x08, 0x81, 0x00, 0x00, // mov rax,[0x8108]
    0x50,                                             // push rax
    0xb8, 0x01, 0x00, 0x00, 0x00, 0x0f, 0xa2,         // cpuid(1)
    0xc1, 0xeb, 0x18,                                 // shr ebx,24
    0x89, 0x1c, 0x25, 0x24, 0x81, 0x00, 0x00,         // mov [0x8124],ebx (ap_ready @ +36)
    0x58,                                             // pop rax
    0xff, 0xe0,                                       // jmp rax
];

/// Temporary GDT for the AP trampoline (null + code32 + data32 + code64).
static TRAMPOLINE_GDT: [u64; 4] = [
    0x0000_0000_0000_0000, // 0x00: null
    0x00CF_9A00_0000_FFFF, // 0x08: code32 (exec/read, 32-bit, 4G limit)
    0x00CF_9200_0000_FFFF, // 0x10: data32 (read/write, 32-bit, 4G limit)
    0x0020_9800_0000_0000, // 0x18: code64 (exec/read, long mode)
];

/// BSP's GDT descriptor, saved after trapframe::init() so APs can load it.
static mut BSP_GDTR: [u8; 10] = [0; 10]; // GDTR is 2-byte limit + 8-byte base
/// BSP's IDT descriptor, saved after trapframe::init() so APs can load it.
static mut BSP_IDTR: [u8; 10] = [0; 10]; // IDTR is 2-byte limit + 8-byte base
/// BSP's kernel CS selector, saved so APs can reload CS after LGDT.
static mut BSP_CS: u64 = 0x08;

/// BSP's GDT content after trapframe::init(), used as template for APs.
/// Each AP clones this and patches in its own TSS descriptor at the
/// same index, ensuring all CPUs have identically-laid-out GDTs with
/// consistent selectors (USER_SS, USER_CS, STAR MSR).
static BSP_GDT_TEMPLATE: spin::Once<alloc::vec::Vec<u64>> = spin::Once::new();
/// Index of the TSS descriptor in the GDT (occupies 2 u64 slots).
/// Saved from BSP's trapframe::init() so APs know where to patch.
static BSP_TSS_INDEX: spin::Once<u16> = spin::Once::new();
/// BSP's STAR MSR value (syscall/sysret selectors).
static BSP_STAR: spin::Once<u64> = spin::Once::new();

/// Save the BSP's GDTR after trapframe::init(). Called from primary_init().
/// Park any UEFI-started APs by broadcasting an INIT IPI.
///
/// OVMF may leave secondary CPUs running (e.g., in a HLT loop with
/// the UEFI IDT). When a timer interrupt fires, the AP uses the stale
/// UEFI IDT which points to reclaimed memory, causing a triple fault.
/// Sending an INIT IPI puts all APs into the INIT wait state.
pub fn park_aps_init() {
    // The BSP's local APIC must be initialized before we can send IPIs.
    // init_local_apic_bsp() was called in drivers::init() — but we need
    // to park APs BEFORE driver init. Use a direct APIC register write.
    //
    // ICR format for broadcast INIT:
    //   Bits 0-7:   Vector = 0
    //   Bits 8-10:  Delivery mode = 101b (INIT)
    //   Bit 11:     Destination mode = 0 (physical)
    //   Bit 14:     Level = 1 (assert)
    //   Bits 18-19: Destination shorthand = 11b (all excluding self)
    //
    // ICR value: (0b11 << 18) | (1 << 14) | (0b101 << 8) = 0x000C_4500
    const ICR_INIT_ALL_EXCL_SELF: u32 = 0x000C_4500;

    // Write to the xAPIC ICR (MMIO offset 0x300 for low, 0x310 for high).
    // For broadcast with "all excluding self" shorthand, the high dword
    // (destination) is ignored — set it to 0.
    // Read APIC base from MSR and convert to virtual address.
    // SAFETY: MSR read/write — register access, no memory.
    let apic_base = unsafe { x86::msr::rdmsr(0x1B) & 0xFFFF_F000 };
    let apic_virt = phys_to_virt(PhysAddr::new(apic_base as usize));

    // SAFETY: [apic_virt, +4 KiB) is the xAPIC MMIO register page —
    // the 4 KiB-aligned IA32_APIC_BASE value mapped through the
    // direct map (the same region LocalApic::init_bsp validates).
    let apic = unsafe { ::drivers::io::RegBlock::new(apic_virt, 0x1000) };

    // Software-enable the BSP's APIC first (required to send IPIs).
    // Set bit 8 (APIC Software Enable) in the Spurious Interrupt Vector
    // Register (offset 0xF0), preserving the existing spurious vector.
    let svr = apic.read32(0xF0);
    apic.write32(0xF0, svr | (1 << 8));

    // Write ICR high (destination = 0, not used for broadcast)
    apic.write32(0x310, 0);
    // Write ICR low (triggers the IPI)
    apic.write32(0x300, ICR_INIT_ALL_EXCL_SELF);
    // Wait for INIT to take effect.
    spin_delay_ms(10);
}

pub fn save_bsp_gdt() {
    // SAFETY: GDT/IDT manipulation — save_bsp_gdt reads the live
    // GDT via a local descriptor pointer; replace_bsp_tss mutates
    // the live BSP GDT; AP variants install a leaked per-AP GDT.
    unsafe {
        core::arch::asm!("sgdt [{}]", in(reg) &mut BSP_GDTR, options(nostack));
        core::arch::asm!("sidt [{}]", in(reg) &mut BSP_IDTR, options(nostack));
        // Save the BSP's current CS selector for APs to use after LGDT.
        let cs: u64;
        core::arch::asm!("mov {}, cs", out(reg) cs, options(nomem, nostack));
        BSP_CS = cs;
    }
}

/// Rust entry point for APs after the trampoline completes.
/// Loads the BSP's GDT so USER_SS/USER_CS selectors match, then
/// calls secondary_main.
extern "C" fn ap_entry() -> ! {
    // SAFETY: AP bring-up sequence — operates on the
    // trampoline page and boot CPU state established above.
    unsafe {
        // Load the BSP's GDT and reload CS to match.
        //
        // The trampoline enters 64-bit mode with CS=0x18 (trampoline GDT
        // index 3 = code64). After LGDT with the BSP's GDT, index 3 is
        // the TSS descriptor, not a code segment. CS is still cached as
        // 0x18 from the trampoline. When an interrupt fires, IRET restores
        // CS=0x18, loading the TSS descriptor as code — #GP → triple fault.
        //
        // Fix: after LGDT, do a far return to reload CS to the BSP's
        // kernel code segment selector (saved in BSP_CS).
        let bsp_cs = BSP_CS;
        let bsp_ds = bsp_cs + 8; // data segment is next GDT entry
        core::arch::asm!(
            "lgdt [{gdt}]",
            // Reload CS via far return. retfq pops RIP then CS.
            // Stack must be: [RIP, CS] with RIP on top.
            "lea {tmp}, [rip + 2f]",
            "push {cs}",   // CS (pushed second = deeper on stack)
            "push {tmp}",  // RIP (pushed last = top of stack)
            "retfq",       // pops RIP, then CS
            "2:",
            // Also reload data segment registers to match BSP's GDT
            "mov ds, {ds:x}",
            "mov es, {ds:x}",
            "mov ss, {ds:x}",
            gdt = in(reg) &BSP_GDTR,
            cs = in(reg) bsp_cs,
            ds = in(reg) bsp_ds as u16,
            tmp = out(reg) _,
        );

        // Load the BSP's IDT so interrupts/exceptions are handled correctly.
        // Without this, the AP uses a stale IDT (from UEFI/trampoline) and
        // any interrupt causes a #GP or triple fault.
        core::arch::asm!("lidt [{}]", in(reg) &BSP_IDTR, options(nostack));

        // Enable NXE in EFER -- the kernel page table uses NX bits on data
        // pages. Without NXE, bit 63 in PTEs is reserved, causing #PF.
        use x86_64::registers::model_specific::{Efer, EferFlags};
        Efer::update(|f| f.insert(EferFlags::NO_EXECUTE_ENABLE));

        // Enable SSE and FSGSBASE (if CPU supports it) on this AP
        use x86_64::registers::control::{Cr4, Cr4Flags};
        // #907: mirror the BSP's XSAVE/AVX decision — CR4 and XCR0
        // are per-CPU, but the context-switch flag is global. Consult
        // the BSP's *verified* decision (`xsave_supported`) instead of
        // re-deriving from CPUID: the BSP read CR4 back after writing
        // OSXSAVE, because emulators can advertise XSAVE+AVX yet
        // reject the write (QEMU TCG, see the qemu-x86_64 board note).
        // An AP diverging from the BSP would xsetbv without OSXSAVE
        // (fatal #GP) or FXSAVE-switch live AVX state.
        let xsave_active = crate::context::xsave_supported();
        Cr4::update(|f| {
            if crate::trapframe::has_fsgsbase() {
                f.insert(Cr4Flags::FSGSBASE);
            }
            f.insert(Cr4Flags::OSFXSR);
            f.insert(Cr4Flags::OSXMMEXCPT_ENABLE);
            if xsave_active {
                f.insert(Cr4Flags::OSXSAVE);
            }
        });
        if xsave_active {
            // Same verification as the BSP: only execute xsetbv if
            // this CPU actually accepted CR4.OSXSAVE — xsetbv
            // requires it and its #GP is a fatal kernel trap.
            if !Cr4::read().contains(Cr4Flags::OSXSAVE) {
                // Terminal for this AP only. The global context-switch
                // flag (`set_xsave_supported`) is already armed by the
                // BSP and shared by every CPU, so any user thread
                // scheduled here would execute xrstor64 without
                // OSXSAVE (#UD). Parking the AP is the only safe
                // continuation; the global flag stays untouched (the
                // BSP and other APs already switch through XSAVE).
                error!("AP: CR4.OSXSAVE did not stick — parking this CPU");
                // No executor-side action needed before halting:
                // runtimes are INELIGIBLE for task placement until
                // their CPU marks itself online (executor::
                // mark_cpu_online, called at the end of ap_entry —
                // after register_ap and past this failure path). This
                // CPU never marks itself, so its runtime — created by
                // init_executor_runtimes for every ACPI-enumerated AP
                // — can never be selected by spawn_task's
                // least-loaded placement, and being provably empty,
                // cannot strand anything. The eligibility transition
                // is one-directional (offline→online), so an
                // in-flight placement cannot race a CPU going away.
                // Account for this CPU in the gs-readiness protocol
                // BEFORE halting: it never reaches init_ap_gdt_idt, so
                // without this increment GS_READY_CPUS stalls below
                // num_cpus() (which counts ACPI-ENUMERATED CPUs),
                // set_gs_depth_ready() never flips, and every CPU
                // keeps using the shared IrqLock-depth counter —
                // another CPU's held IrqLock then reads as held *here*
                // and the KernelMutex slow path can falsely panic
                // (CodeRabbit review, #942).
                //
                // Counting a CPU whose GS base is not installed is
                // safe here for two reasons: the flip can only ever be
                // triggered by THIS increment (it is the missing one —
                // the error! above therefore ran pre-flip, on the
                // shared counter), and after the flip this CPU
                // executes no lock-crate code at all (it halts with
                // interrupts off below), so its gs slot is never read
                // or written.
                gs_slot_online();
                // Park with interrupts OFF (IF is still clear from the
                // SIPI reset state — nothing in the trampoline or
                // ap_entry enables it before here). Enabling them
                // would be unsafe at this point:
                //  - init_local_apic_ap() has not run: this AP is
                //    still in xAPIC mode while the shared LOCAL_APIC
                //    static may record the BSP's x2APIC mode, so an
                //    interrupt's EOI faults (#GP) and the recovery
                //    path drops the write — the vector stays
                //    in-service and blocks further delivery.
                //  - The local APIC timer still holds firmware state
                //    (the stale-UEFI-timer hazard that
                //    init_local_apic_ap's disable_timer exists for).
                //  - A handler taking an IrqLock would push its depth
                //    through this CPU's not-yet-installed GS base.
                // Nothing legitimate can target this CPU anyway: it
                // never calls register_ap (apic_id_to_logical falls
                // back to the BSP), and its executor runtime is dead
                // either way — a wake IPI could at most run a handler,
                // never a task.
                loop {
                    // Terminal park; with IF=0 hlt never resumes
                    // execution. Covered by the enclosing AP bring-up
                    // unsafe block.
                    core::arch::asm!("hlt");
                }
            }
            // XCR0 = x87 | SSE | AVX (per-CPU; the BSP sets its own).
            const XCR0_X87_SSE_AVX: u64 = 0b111;
            core::arch::asm!(
                "xsetbv",
                in("ecx") 0u32,
                in("eax") XCR0_X87_SSE_AVX as u32,
                in("edx") (XCR0_X87_SSE_AVX >> 32) as u32,
            );
        }
        // Enable SMAP on APs if the BSP detected support.
        crate::user::init_smap();

        // Clear CR0.EM for SSE
        use x86_64::registers::control::{Cr0, Cr0Flags};
        // Normalize CR0 to the BSP's post-firmware state. The AP
        // trampoline only ORs PG into the firmware's SIPI-state CR0,
        // which on OVMF/QEMU is 0x6000_0010: NO write protect, NO
        // numeric-error, caches marked disabled (CD|NW). Two of those
        // are correctness bugs on every AP:
        //
        // - WP=0 lets supervisor-mode writes bypass read-only PTEs —
        //   kernel usercopy permission checks silently pass (the
        //   ChannelTest.*ReadOnly*Disposition failures: write_etc's
        //   result write-back into a read-only mapping succeeded on
        //   APs while passing on the WP-inheriting BSP).
        // - NE=0 routes x87 errors to the legacy IRQ13 path instead
        //   of exception 16.
        // - CD|NW: QEMU ignores the performance effect, but real
        //   hardware would crawl and risk coherency surprises.
        Cr0::update(|f| {
            f.remove(Cr0Flags::EMULATE_COPROCESSOR);
            f.insert(Cr0Flags::WRITE_PROTECT);
            f.insert(Cr0Flags::NUMERIC_ERROR);
            f.remove(Cr0Flags::CACHE_DISABLE);
            f.remove(Cr0Flags::NOT_WRITE_THROUGH);
        });
    }
    // Enable the local APIC on this AP *before* any APIC access.
    //
    // The x2apic crate upgrades the APIC to x2APIC (MSR) mode when
    // CPUID advertises it — under KVM's `-cpu host` the BSP did so,
    // and the shared LOCAL_APIC static records that mode. x2APIC is
    // PER-CPU: this AP still runs in xAPIC (MMIO) mode until it
    // enables x2APIC on itself, and touching x2APIC MSRs (0x800-0x8FF)
    // before that raises #GP on real hardware/KVM. (QEMU's TCG with
    // the qemu64 model never advertises x2APIC, so this only
    // manifests under KVM/pass-through — found via the panic frame:
    // "Unhandled kernel trap" at ap_entry's rdmsr.)
    //
    // try_recover_kernel_gp in trap.rs also covers this class of
    // fault defensively (skip + zero), so a missed ordering cannot
    // take down the CPU.
    ::drivers::irq::x86::Apic::init_local_apic_ap();

    // Disable the APIC timer immediately to prevent stale UEFI
    // timer configs from firing before timer_init() runs. With
    // one-shot timers, a stale timer could fire during AP startup
    // (before the IDT is fully set up), causing a triple fault.
    ::drivers::irq::x86::Apic::with_local_apic(|lapic| lapic.disable_timer());

    // Register this AP's APIC ID → logical core index mapping.
    let apic_id = raw_cpuid::CpuId::new()
        .get_feature_info()
        .map(|f| f.initial_local_apic_id())
        .unwrap_or(0) as u32;
    register_ap(apic_id);

    // This AP has completed bring-up — past every failure path (the
    // OSXSAVE park, APIC init, registration) — and is about to enter
    // its executor loop via AP_FN: mark its runtime eligible for task
    // placement. Until this point the runtime is invisible to
    // spawn_task's least-loaded selection (see ONLINE_CPUS).
    executor::mark_cpu_online(apic_id as u8);

    // Call the kernel's secondary_main (stored in arch-specific static)
    if let Some(f) = *super::config::AP_FN {
        f()
    } else {
        panic!("AP started but no ap_fn configured");
    }
}

/// Boot all Application Processors.
///
/// Called from `primary_init()` after the BSP has finished initialization.
/// Enumerates CPUs via ACPI MADT, allocates per-AP stacks, copies the
/// trampoline to low memory, and sends INIT-SIPI-SIPI to each AP.
pub fn boot_application_processors() {
    let bsp_id = raw_cpuid::CpuId::new()
        .get_feature_info()
        .map(|f| f.initial_local_apic_id())
        .unwrap_or(0);

    let rsdp = crate::KCONFIG.acpi_rsdp;
    if rsdp == 0 {
        warn!("No ACPI RSDP -- cannot enumerate APs, skipping SMP boot");
        super::cpu::set_num_cpus(1);
        init_executor_runtimes(bsp_id, &[]);
        gs_slot_online();
        return;
    }

    // Enumerate APs via ACPI
    let ap_ids = enumerate_aps(rsdp as usize);
    if ap_ids.is_empty() {
        info!("No application processors found");
        super::cpu::set_num_cpus(1);
        init_executor_runtimes(bsp_id, &[]);
        gs_slot_online();
        return;
    }
    // Set the canonical CPU count: BSP + APs.
    super::cpu::set_num_cpus(1 + ap_ids.len());
    info!(
        "Found {} application processor(s): {:?}",
        ap_ids.len(),
        ap_ids
    );

    // Initialize executor runtimes for BSP + all APs before any AP starts.
    init_executor_runtimes(bsp_id, &ap_ids);

    // Copy pre-assembled trampoline binary to low physical memory
    assert!(
        AP_TRAMPOLINE.len() + TRAMPOLINE_DATA_OFFSET <= 0x1000,
        "trampoline too large for one page"
    );

    let trampoline_virt = phys_to_virt(PhysAddr::new(TRAMPOLINE_PHYS));
    info!(
        "Copying {} bytes of trampoline to phys {:#x}",
        AP_TRAMPOLINE.len(),
        TRAMPOLINE_PHYS,
    );
    // SAFETY: AP bring-up sequence — operates on the
    // trampoline page and boot CPU state established above.
    unsafe {
        core::ptr::copy_nonoverlapping(
            AP_TRAMPOLINE.as_ptr(),
            trampoline_virt as *mut u8,
            AP_TRAMPOLINE.len(),
        );
    }

    // Get current CR3 (kernel page table)
    let cr3: u64;
    // SAFETY: register/stack manipulation for the AP
    // bring-up sequence — no arbitrary memory access.
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack));
    }

    // Add a temporary identity mapping for the trampoline page.
    // When the AP enables paging in protected mode, it's still executing
    // at physical address 0x8000. Without an identity mapping, the
    // instruction fetch immediately after CR0.PG=1 will fault.
    add_identity_mapping(cr3 as usize, TRAMPOLINE_PHYS);

    // Boot each AP one at a time
    for &apic_id in &ap_ids {
        // Allocate a stack for this AP
        // SAFETY: firmware-table parse (ACPI RSDP from the
        // firmware-provided address) — runs before trampoline init.
        let stack = unsafe {
            alloc::alloc::alloc(alloc::alloc::Layout::from_size_align(AP_STACK_SIZE, 16).unwrap())
        };
        if stack.is_null() {
            error!("Failed to allocate stack for AP {}", apic_id);
            continue;
        }
        // SysV ABI requires (rsp % 16 == 8) at function entry. Since the
        // trampoline uses `jmp` (not `call`), no return address is pushed,
        // so we pre-align the stack to satisfy this invariant.
        let stack_top = (stack as u64 + AP_STACK_SIZE as u64) - 8;

        // Set up trampoline data
        let data_virt = phys_to_virt(PhysAddr::new(TRAMPOLINE_PHYS + TRAMPOLINE_DATA_OFFSET));
        // SAFETY: firmware-table parse (ACPI RSDP from the
        // firmware-provided address) — runs before trampoline init.
        let data = unsafe { &mut *(data_virt as *mut TrampolineData) };
        data.cr3 = cr3;
        data.entry = ap_entry as *const () as u64;
        data.stack_top = stack_top;
        data.gdt_ptr = GdtPtr {
            limit: (core::mem::size_of_val(&TRAMPOLINE_GDT) - 1) as u16,
            base: TRAMPOLINE_PHYS as u64 + gdt_offset() as u64,
        };
        data.ap_ready.store(0, Ordering::SeqCst);

        // Copy the GDT into the trampoline page (must be accessible in real/protected mode)
        let gdt_dest = phys_to_virt(PhysAddr::new(TRAMPOLINE_PHYS + gdt_offset()));
        // SAFETY: firmware-table parse (ACPI RSDP from the
        // firmware-provided address) — runs before trampoline init.
        unsafe {
            core::ptr::copy_nonoverlapping(
                TRAMPOLINE_GDT.as_ptr() as *const u8,
                gdt_dest as *mut u8,
                core::mem::size_of_val(&TRAMPOLINE_GDT),
            );
        }

        // Send INIT-SIPI-SIPI sequence
        info!("Starting AP {} ...", apic_id);
        // Use broadcast IPIs (all-excluding-self) for simplicity.
        // This works when booting APs one at a time because we only
        // send SIPI after INIT, and only APs in SIPI-wait state respond.

        let dbg_stack = data.stack_top;
        let dbg_entry = data.entry;
        let dbg_cr3 = data.cr3;
        let dbg_gdt = { data.gdt_ptr.base };
        // Verify via identity-mapped read
        // SAFETY: debug probe of the trampoline data page — the same
        // page this function wrote via the BSP's identity/direct map.
        let verify_entry = unsafe {
            core::ptr::read_volatile(
                (phys_to_virt(PhysAddr::new(TRAMPOLINE_PHYS + TRAMPOLINE_DATA_OFFSET + 8)))
                    as *const u64,
            )
        };
        info!(
            "AP {} config: stack_top={:#x}, entry={:#x} (verify={:#x}), cr3={:#x}, gdt_base={:#x}",
            apic_id, dbg_stack, dbg_entry, verify_entry, dbg_cr3, dbg_gdt
        );

        // Send directed INIT-SIPI-SIPI to this specific AP.
        // The x2apic crate places `dest` into ICR bits 32..64.
        // - x2APIC mode: bits 32..63 = full 32-bit APIC ID → pass raw ID
        // - xAPIC mode:  bits 56..63 of 64-bit value = 8-bit APIC ID
        //   (bits 24..31 of the ICR high 32-bit register) → pass ID << 24
        let is_x2apic = raw_cpuid::CpuId::new()
            .get_feature_info()
            .is_some_and(|f| f.has_x2apic());
        let dest = if is_x2apic { apic_id } else { apic_id << 24 };
        // Each IPI re-acquires the APIC lock briefly — the delays
        // between them never hold it (other CPUs' EOIs must not spin
        // behind a sleeping holder).
        ::drivers::irq::x86::Apic::with_local_apic(|lapic| lapic.send_init_ipi(dest));
        spin_delay_ms(10);
        ::drivers::irq::x86::Apic::with_local_apic(|lapic| lapic.send_sipi(SIPI_VECTOR, dest));
        spin_delay_us(200);

        if data.ap_ready.load(Ordering::SeqCst) == 0 {
            ::drivers::irq::x86::Apic::with_local_apic(|lapic| lapic.send_sipi(SIPI_VECTOR, dest));
            spin_delay_us(200);
        }
        let mut waited = 0u32;
        while data.ap_ready.load(Ordering::SeqCst) == 0 && waited < 100_000 {
            spin_delay_us(100);
            waited += 100;
        }

        let ready_val = data.ap_ready.load(Ordering::SeqCst);
        if ready_val != 0 {
            info!("AP {} started (APIC ID {})", apic_id, ready_val);
        } else {
            // Check if the AP wrote anything by reading raw memory
            // SAFETY: debug probe of the trampoline data page (direct
            // map of memory this code owns).
            let raw_ptr = phys_to_virt(PhysAddr::new(TRAMPOLINE_PHYS + TRAMPOLINE_DATA_OFFSET + 36))
                as *const u32;
            let raw_val = unsafe { core::ptr::read_volatile(raw_ptr) };
            warn!(
                "AP {} did not respond (ap_ready={}, raw@0x8124={:#x})",
                apic_id, ready_val, raw_val
            );
        }
    }

    // The BSP's per-CPU IrqLock-depth slot has been valid since
    // replace_bsp_tss_with_iopb; mark it now (not earlier — num_cpus()
    // must be final). If every launched AP has finished
    // init_ap_gdt_idt this call completes the count and enables the
    // gs fast path; otherwise the last AP to finish does.
    gs_slot_online();
}

/// Offset of the GDT within the trampoline page (after TrampolineData).
const fn gdt_offset() -> usize {
    // Place GDT right after TrampolineData
    TRAMPOLINE_DATA_OFFSET + core::mem::size_of::<TrampolineData>()
}

/// ACPI handler that maps physical addresses using the kernel's phys_to_virt.
#[derive(Clone)]
struct SmpAcpiHandler;

impl acpi::AcpiHandler for SmpAcpiHandler {
    unsafe fn map_physical_region<T>(
        &self,
        physical_address: usize,
        size: usize,
    ) -> acpi::PhysicalMapping<Self, T> {
        let page_size = 4096usize;
        let aligned_start = physical_address & !(page_size - 1);
        let aligned_end = (physical_address + size + page_size - 1) & !(page_size - 1);
        acpi::PhysicalMapping::new(
            physical_address,
            core::ptr::NonNull::new_unchecked(
                phys_to_virt(PhysAddr::new(physical_address)) as *mut T
            ),
            size,
            aligned_end - aligned_start,
            self.clone(),
        )
    }
    fn unmap_physical_region<T>(_region: &acpi::PhysicalMapping<Self, T>) {}
}

/// Enumerate AP APIC IDs from ACPI MADT.
fn enumerate_aps(rsdp: usize) -> Vec<u32> {
    use acpi::platform::ProcessorState;

    let handler = SmpAcpiHandler;
    // SAFETY: AP bring-up sequence — operates on the
    // trampoline page and boot CPU state established above.
    let tables = match unsafe { acpi::AcpiTables::from_rsdp(handler, rsdp) } {
        Ok(t) => t,
        Err(e) => {
            warn!("Failed to parse ACPI tables: {:?}", e);
            return Vec::new();
        }
    };

    let platform_info = match tables.platform_info() {
        Ok(info) => info,
        Err(e) => {
            warn!("Failed to get platform info: {:?}", e);
            return Vec::new();
        }
    };

    let proc_info = match &platform_info.processor_info {
        Some(info) => info,
        None => {
            warn!("No processor info in ACPI tables");
            return Vec::new();
        }
    };

    proc_info
        .application_processors
        .iter()
        .filter(|p| p.state == ProcessorState::WaitingForSipi)
        .map(|p| p.local_apic_id)
        .take(MAX_APS)
        .collect()
}

/// Add an identity mapping (virt == phys) for a single 4K page in the
/// page table rooted at `pml4_phys`. Used to identity-map the trampoline
/// page so the AP can enable paging without faulting.
fn add_identity_mapping(pml4_phys: usize, phys_addr: usize) {
    use crate::mem::phys_to_virt;
    use crate::PhysAddr;

    let page = phys_addr & !0xFFF;

    // Walk PML4 -> PDPT -> PD -> PT, creating entries as needed
    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pml4 = unsafe {
        core::slice::from_raw_parts_mut(phys_to_virt(PhysAddr::new(pml4_phys)) as *mut u64, 512)
    };

    let pml4_idx = (page >> 39) & 0x1FF;
    if pml4[pml4_idx] == 0 {
        let frame = alloc_zeroed_page();
        pml4[pml4_idx] = frame as u64 | 0x3; // present + writable
    }
    let pdpt_phys = (pml4[pml4_idx] & PTE_ADDR_MASK) as usize;

    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pdpt = unsafe {
        core::slice::from_raw_parts_mut(phys_to_virt(PhysAddr::new(pdpt_phys)) as *mut u64, 512)
    };
    let pdpt_idx = (page >> 30) & 0x1FF;
    if pdpt[pdpt_idx] == 0 {
        let frame = alloc_zeroed_page();
        pdpt[pdpt_idx] = frame as u64 | 0x3;
    } else if pdpt[pdpt_idx] & 0x80 != 0 {
        // 1GB huge page already covers this address -- already mapped
        info!(
            "Identity map: 1GB huge page at PDPT[{}] already covers {:#x}",
            pdpt_idx, page
        );
        return;
    }
    let pd_phys = (pdpt[pdpt_idx] & PTE_ADDR_MASK) as usize;

    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pd = unsafe {
        core::slice::from_raw_parts_mut(phys_to_virt(PhysAddr::new(pd_phys)) as *mut u64, 512)
    };
    let pd_idx = (page >> 21) & 0x1FF;
    if pd[pd_idx] == 0 {
        let frame = alloc_zeroed_page();
        pd[pd_idx] = frame as u64 | 0x3;
    } else if pd[pd_idx] & 0x80 != 0 {
        // 2MB huge page already covers this address -- already mapped
        info!(
            "Identity map: 2MB huge page at PD[{}] already covers {:#x}",
            pd_idx, page
        );
        return;
    }
    let pt_phys = (pd[pd_idx] & PTE_ADDR_MASK) as usize;

    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pt = unsafe {
        core::slice::from_raw_parts_mut(phys_to_virt(PhysAddr::new(pt_phys)) as *mut u64, 512)
    };
    let pt_idx = (page >> 12) & 0x1FF;
    pt[pt_idx] = page as u64 | 0x3; // present + writable, identity mapped

    info!(
        "Identity mapped phys {:#x} -> virt {:#x} (PML4[{}] PDPT[{}] PD[{}] PT[{}])",
        page, page, pml4_idx, pdpt_idx, pd_idx, pt_idx
    );
}

/// Static pool of zeroed pages for SMP page table entries.
/// We need at most 3 pages (PML4 entry -> PDPT -> PD -> PT) for the
/// identity mapping. These are in BSS, so we need their physical
/// addresses. We find the physical address via the phys_to_virt mapping:
/// the BSS virtual addresses are NOT in the phys_to_virt region, but
/// they ARE backed by physical memory that the bootloader allocated.
/// We can find the physical address by walking the existing page table.
///
/// Simpler approach: allocate pages from the physical memory region
/// that IS identity-mapped via phys_to_virt. We do this by allocating
/// from the physical frame allocator via a callback.
#[repr(align(4096))]
struct AlignedPage([u8; 4096]);
static mut PT_PAGE_POOL: [AlignedPage; 3] = [
    AlignedPage([0u8; 4096]),
    AlignedPage([0u8; 4096]),
    AlignedPage([0u8; 4096]),
];
static mut PT_PAGE_NEXT: usize = 0;

/// Allocate a zeroed page and return its physical address.
/// Uses a static pool and looks up the physical address by walking
/// the BSP's page table.
fn alloc_zeroed_page() -> usize {
    // SAFETY: AP bring-up sequence — operates on the
    // trampoline page and boot CPU state established above.
    let idx = unsafe {
        let i = PT_PAGE_NEXT;
        PT_PAGE_NEXT += 1;
        i
    };
    assert!(idx < 3, "SMP page table pool exhausted");
    // SAFETY: AP bring-up sequence — operates on the
    // trampoline page and boot CPU state established above.
    let virt = unsafe { core::ptr::addr_of_mut!(PT_PAGE_POOL[idx]) as usize };
    assert!(virt & 0xFFF == 0, "PT_PAGE_POOL entry not page-aligned");
    // Look up the physical address by walking the current page table
    let phys = virt_to_phys(virt);
    assert!(phys & 0xFFF == 0, "PT page physical address not aligned");
    phys
}

/// Mask for extracting the physical address from a PTE.
/// Bits 12..51 contain the physical page frame number.
/// Bits 0-11 are flag bits, bits 52-63 are flag bits (including NX at 63).
const PTE_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Translate a virtual address to physical by walking the current page table.
fn virt_to_phys(vaddr: usize) -> usize {
    let cr3: usize;
    // SAFETY: register/stack manipulation for the AP
    // bring-up sequence — no arbitrary memory access.
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack));
    }
    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pml4 = unsafe {
        core::slice::from_raw_parts(
            (phys_to_virt(PhysAddr::new(cr3 & !0xFFF))) as *const u64,
            512,
        )
    };
    let pml4e = pml4[(vaddr >> 39) & 0x1FF];
    assert!(pml4e & 1 != 0, "PML4 entry not present for {:#x}", vaddr);

    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pdpt = unsafe {
        core::slice::from_raw_parts(
            phys_to_virt(PhysAddr::new((pml4e & PTE_ADDR_MASK) as usize)) as *const u64,
            512,
        )
    };
    let pdpte = pdpt[(vaddr >> 30) & 0x1FF];
    assert!(pdpte & 1 != 0, "PDPT entry not present for {:#x}", vaddr);
    // Check for 1GB huge page
    if pdpte & 0x80 != 0 {
        return ((pdpte & PTE_ADDR_MASK) as usize & !0x3FFFFFFF) | (vaddr & 0x3FFFFFFF);
    }

    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pd = unsafe {
        core::slice::from_raw_parts(
            phys_to_virt(PhysAddr::new((pdpte & PTE_ADDR_MASK) as usize)) as *const u64,
            512,
        )
    };
    let pde = pd[(vaddr >> 21) & 0x1FF];
    assert!(pde & 1 != 0, "PD entry not present for {:#x}", vaddr);
    // Check for 2MB huge page
    if pde & 0x80 != 0 {
        return ((pde & PTE_ADDR_MASK) as usize & !0x1FFFFF) | (vaddr & 0x1FFFFF);
    }

    // SAFETY: page-table entry slices (PML4/PDPT/PD/PT) — 512
    // entries per table; addresses from CR3 or parent entries.
    let pt = unsafe {
        core::slice::from_raw_parts(
            phys_to_virt(PhysAddr::new((pde & PTE_ADDR_MASK) as usize)) as *const u64,
            512,
        )
    };
    let pte = pt[(vaddr >> 12) & 0x1FF];
    assert!(pte & 1 != 0, "PT entry not present for {:#x}", vaddr);
    (pte & PTE_ADDR_MASK) as usize | (vaddr & 0xFFF)
}

/// Save the BSP's GDT content after trapframe::init() as a template
/// for APs. Called from primary_init() after trapframe::init().
pub fn save_bsp_gdt_template() {
    // SAFETY: GDT/IDT manipulation — save_bsp_gdt reads the live
    // GDT via a local descriptor pointer; replace_bsp_tss mutates
    // the live BSP GDT; AP variants install a leaked per-AP GDT.
    unsafe {
        // Read the current GDT (set by trapframe::init on BSP)
        let mut gdtp = x86_64::structures::DescriptorTablePointer {
            limit: 0,
            base: x86_64::VirtAddr::zero(),
        };
        core::arch::asm!("sgdt [{}]", in(reg) &mut gdtp);
        let entry_count = (gdtp.limit + 1) as usize / core::mem::size_of::<u64>();
        let gdt_slice = core::slice::from_raw_parts(gdtp.base.as_ptr::<u64>(), entry_count);

        // Save the GDT content
        BSP_GDT_TEMPLATE.call_once(|| alloc::vec::Vec::from(gdt_slice));

        // The TSS index is entry_count_before_trapframe_init (the
        // original bootloader GDT size). trapframe::init() appended
        // 7 entries starting at that index: TSS(2), KCODE, KDATA,
        // UCODE32, UDATA32, UCODE64. So TSS is at entry_count - 7.
        let tss_index = (entry_count - 7) as u16;
        BSP_TSS_INDEX.call_once(|| tss_index);

        // Save the STAR MSR value (IA32_STAR = 0xC0000081)
        let eax: u32;
        let edx: u32;
        core::arch::asm!("rdmsr",
            in("ecx") 0xC000_0081u32,
            out("eax") eax, out("edx") edx);
        let star = ((edx as u64) << 32) | (eax as u64);
        BSP_STAR.call_once(|| star);
    }
}

/// Replace the BSP's TSS with an extended version containing an IOPB.
pub fn replace_bsp_tss_with_iopb() {
    use alloc::boxed::Box;
    use x86_64::instructions::tables::load_tss;
    use x86_64::structures::gdt::Descriptor;
    use x86_64::structures::DescriptorTablePointer;
    use x86_64::{PrivilegeLevel, VirtAddr};

    let tss_index = *BSP_TSS_INDEX.get().expect("BSP TSS index not set");

    // x86_64 interrupt frames require 16-byte aligned stack.
    #[repr(align(16))]
    struct AlignedStack([u8; 0x1000]);
    let trap_stack_top =
        Box::leak(Box::new(AlignedStack([0u8; 0x1000]))).0.as_ptr() as u64 + 0x1000;
    let cpu_id = crate::cpu::cpu_id();
    let ext = super::ioport::create_tss_with_iopb(cpu_id, trap_stack_top);
    let desc = super::ioport::make_tss_descriptor(ext);
    let (desc0, desc1) = match desc {
        Descriptor::SystemSegment(d0, d1) => (d0, d1),
        _ => unreachable!(),
    };

    // SAFETY: GDT/IDT manipulation — save_bsp_gdt reads the live
    // GDT via a local descriptor pointer; replace_bsp_tss mutates
    // the live BSP GDT; AP variants install a leaked per-AP GDT.
    unsafe {
        let mut gdtp = DescriptorTablePointer {
            limit: 0,
            base: VirtAddr::zero(),
        };
        core::arch::asm!("sgdt [{}]", in(reg) &mut gdtp);
        let entry_count = (gdtp.limit + 1) as usize / core::mem::size_of::<u64>();
        let gdt = core::slice::from_raw_parts_mut(gdtp.base.as_mut_ptr::<u64>(), entry_count);

        gdt[tss_index as usize] = desc0;
        gdt[tss_index as usize + 1] = desc1;
        gdt[tss_index as usize] &= !(1u64 << 41);
        load_tss(x86_64::structures::gdt::SegmentSelector::new(
            tss_index,
            PrivilegeLevel::Ring0,
        ));

        // Update GsBase to point to the new TSS. The trapframe
        // assembly uses gs:4 (TSS.sp0) to save/restore the kernel
        // stack pointer during syscall entry/return. Without this,
        // GsBase still points to the old TSS from trapframe::init,
        // causing the software stack save/restore to use a different
        // TSS than the hardware interrupt stack switch → register
        // corruption on the first interrupt after user-mode entry.
        use x86_64::registers::model_specific::GsBase;
        #[allow(const_item_mutation)]
        GsBase::MSR.write(&ext.tss as *const _ as u64);
        // NOTE: do not enable the per-CPU IrqLock-depth slot
        // (lock::set_gs_depth_ready) here — num_cpus() is still 1 at
        // this point and the flag is global. The BSP marks itself via
        // gs_slot_online() at the end of
        // boot_application_processors; see there for the protocol.
    }
}

/// Number of CPUs whose per-CPU IrqLock-depth slot (the dedicated depth slot, set as
/// the kernel GS base) is valid. The LAST CPU to come online enables
/// the lock crate's gs-based fast path globally — a single global flag
/// is safe only when every online CPU's GS base points at its TSS,
/// because push_off/pop_off on any CPU would otherwise write through a
/// garbage GS base (the AP-entry path takes the shared-APIC lock
/// before init_ap_gdt_idt — found the hard way: every AP page-faulted
/// in `lock inc qword ptr gs:[0x14]`).
static GS_READY_CPUS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Mark this CPU's per-CPU IrqLock-depth slot as valid; the CPU that
/// brings the count to num_cpus() enables the global fast path.
fn gs_slot_online() {
    let n = GS_READY_CPUS.fetch_add(1, core::sync::atomic::Ordering::SeqCst) + 1;
    if n >= crate::cpu::num_cpus() {
        lock::set_gs_depth_ready();
    }
}

/// Initialize GDT, IDT, TSS, and MSRs for an AP using the BSP's GDT
/// template. Creates a GDT with the SAME layout and selectors as the
/// BSP's, but with this AP's own TSS patched in.
///
/// This replaces the old approach of calling trapframe::init() on each
/// AP (which cascaded the GDT, creating different-sized GDTs per CPU).
pub fn init_ap_gdt_idt() {
    use alloc::boxed::Box;
    use x86_64::instructions::tables::{lgdt, load_tss};
    use x86_64::registers::control::{Cr4, Cr4Flags};
    use x86_64::registers::model_specific::{Efer, EferFlags, GsBase, LStar, SFMask};
    use x86_64::registers::rflags::RFlags;
    use x86_64::structures::gdt::{Descriptor, SegmentSelector};
    use x86_64::structures::DescriptorTablePointer;
    use x86_64::{PrivilegeLevel, VirtAddr};

    let template = BSP_GDT_TEMPLATE.get().expect("BSP GDT template not saved");
    let tss_index = *BSP_TSS_INDEX.get().expect("BSP TSS index not saved");
    let star_val = *BSP_STAR.get().expect("BSP STAR not saved");

    // Create a new TSS with IOPB for this AP.
    // x86_64 interrupt frames require 16-byte aligned stack.
    #[repr(align(16))]
    struct AlignedStack([u8; 0x1000]);
    let trap_stack_top =
        Box::leak(Box::new(AlignedStack([0u8; 0x1000]))).0.as_ptr() as u64 + 0x1000;
    let cpu_id = crate::cpu::cpu_id();
    let ext = super::ioport::create_tss_with_iopb(cpu_id, trap_stack_top);
    let desc = super::ioport::make_tss_descriptor(ext);
    let (tss0, tss1) = match desc {
        Descriptor::SystemSegment(d0, d1) => (d0, d1),
        _ => unreachable!(),
    };

    // Clone the BSP's GDT and patch in this AP's TSS descriptor.
    let mut gdt = template.clone();
    gdt[tss_index as usize] = tss0;
    gdt[tss_index as usize + 1] = tss1;
    let gdt = alloc::vec::Vec::leak(gdt);

    // SAFETY: GDT/IDT manipulation — save_bsp_gdt reads the live
    // GDT via a local descriptor pointer; replace_bsp_tss mutates
    // the live BSP GDT; AP variants install a leaked per-AP GDT.
    unsafe {
        // Disable interrupts during GDT/IDT/MSR setup.
        x86_64::instructions::interrupts::disable();

        // Load the new GDT (same layout as BSP's).
        lgdt(&DescriptorTablePointer {
            limit: gdt.len() as u16 * 8 - 1,
            base: VirtAddr::new(gdt.as_ptr() as _),
        });

        // Load the TSS (same selector as BSP's).
        load_tss(SegmentSelector::new(tss_index, PrivilegeLevel::Ring0));

        // Load the BSP's IDT (shared — all CPUs use the same one).
        // The IDT was saved in BSP_IDTR during save_bsp_gdt.
        core::arch::asm!("lidt [{}]", in(reg) &BSP_IDTR, options(nostack));

        // Set GS_BASE to this AP's TSS (per-CPU).
        #[allow(const_item_mutation)]
        GsBase::MSR.write(&ext.tss as *const _ as u64);
        // Per-CPU IrqLock-depth slot (the dedicated depth slot, gs:0x14) is valid on
        // this CPU from here on. See gs_slot_online for the protocol.
        gs_slot_online();

        // Write STAR MSR (same selectors as BSP).
        let eax = star_val as u32;
        let edx = (star_val >> 32) as u32;
        core::arch::asm!("wrmsr",
            in("ecx") 0xC000_0081u32,
            in("eax") eax,
            in("edx") edx);

        // Set LSTAR to the syscall entry point (same for all CPUs).
        // "sysv64" to match the declaration in the trapframe module —
        // both blocks refer to the same asm symbol, so the ABI tags
        // must agree now that they share a crate (#1112).
        extern "sysv64" {
            fn syscall_entry();
        }
        LStar::write(VirtAddr::new(syscall_entry as *const () as u64));

        // Set SFMASK (same for all CPUs).
        // TF|DF|IF|IOPL|AC|NT = 0x47700
        SFMask::write(RFlags::from_bits(0x47700).unwrap());

        // Enable syscall/sysret.
        Efer::update(|efer| efer.insert(EferFlags::SYSTEM_CALL_EXTENSIONS));

        // Enable FSGSBASE if CPU supports it.
        if crate::trapframe::has_fsgsbase() {
            Cr4::update(|cr4| cr4.insert(Cr4Flags::FSGSBASE));
        }
    }
}

/// Spin-wait delay in milliseconds (approximate, uses TSC).
fn spin_delay_ms(ms: u32) {
    spin_delay_us(ms * 1000);
}

/// Spin-wait delay in microseconds (approximate, uses TSC).
fn spin_delay_us(us: u32) {
    let freq_mhz = super::cpu::cpu_frequency() as u64;
    let cycles = freq_mhz * us as u64;
    // SAFETY: AP bring-up sequence — operates on the
    // trampoline page and boot CPU state established above.
    let start = unsafe { core::arch::x86_64::_rdtsc() };
    // SAFETY: AP bring-up sequence — operates on the
    // trampoline page and boot CPU state established above.
    while unsafe { core::arch::x86_64::_rdtsc() } - start < cycles {
        core::hint::spin_loop();
    }
}

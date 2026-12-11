mod drivers;
#[cfg(feature = "fb-console")]
pub(crate) mod fb_console;
pub(crate) mod smp;
pub(crate) mod trap;

pub mod config;
pub mod cpu;
pub mod interrupt;
pub mod mem;
pub mod timer;
pub mod vm;

pub mod ioport;
pub mod special;

hal_fn_impl! {
    impl mod crate::hal_fn::console {
        fn console_write_early(s: &str) {
            // COM1 serial output (only when uart-16550 driver is enabled).
            #[cfg(feature = "uart-16550")]
            for b in s.bytes() {
                unsafe {
                    // Wait for THR empty (LSR bit 5)
                    while x86::io::inb(0x3FD) & 0x20 == 0 {}
                    x86::io::outb(0x3F8, b);
                }
            }
            // Framebuffer console output. Best-effort: this is the
            // panic/early-console path, and blocking on FB_CONSOLE
            // would defeat its purpose.
            #[cfg(feature = "fb-console")]
            fb_console::write_str_best_effort(s);
        }
    }
}

use crate::KCONFIG;
use x86_64::registers::control::{Cr4, Cr4Flags};

pub const fn timer_interrupt_vector() -> usize {
    trap::X86_INT_APIC_TIMER
}

/// #523/#967: recover state abandoned by the QEMU TCG halted-vCPU
/// interrupt-delivery race, and make sure preemption survives it.
///
/// The race can leave a local-APIC vector in-service with no handler
/// ever entering (so its EOI is never sent and its PPR class blocks
/// delivery of same-or-lower-priority interrupts), and — because the
/// APIC timer is one-shot — it can also leave the periodic tick
/// expired with no handler to re-arm it. The first half is the
/// original #523 self-heal; the second half is what #967 found behind
/// `ProcessTest.SuspendTwice`: the cleared timer meant the CPU ran a
/// user thread with no preemption forever.
///
/// Safe to call in task context around `hlt`: every handler EOIs
/// before `iretq`, so any in-service bit observed here is abandoned.
pub(crate) fn recover_lost_interrupt_state() {
    let mut stuck = 0u32;
    ::drivers::irq::x86::Apic::with_local_apic(|lapic| {
        for reg in 0..8 {
            stuck |= lapic.isr_word(reg);
        }
        if stuck != 0 {
            lapic.eoi();
        }
    });
    // Log after the guard drops — the console logger polls the UART
    // without a bound, and other CPUs needing EOI/timer/IPI must not
    // spin behind it.
    if stuck != 0 {
        error!(
            "[isr-stuck] CPU{}: in-service {:#x} without a handler at hlt — EOIed",
            cpu::cpu_id(),
            stuck
        );
    }
    // A lost timer interrupt has no handler to re-arm the one-shot
    // tick; restore it before this CPU runs task code again.
    timer::ensure_periodic_timer_armed();
}

pub fn cmdline() -> alloc::string::String {
    KCONFIG.cmdline.into()
}

pub fn init_ram_disk() -> Option<&'static mut [u8]> {
    if KCONFIG.initrd_start == 0 || KCONFIG.initrd_size == 0 {
        return None;
    }
    // The bootloader crate maps the ramdisk into the kernel's virtual address
    // space and provides the virtual address in BootInfo.ramdisk_addr.
    // Do NOT apply phys_to_virt -- the address is already virtual.
    let start = KCONFIG.initrd_start as usize;
    Some(unsafe { core::slice::from_raw_parts_mut(start as *mut u8, KCONFIG.initrd_size as usize) })
}

pub fn primary_init_early() {
    // Register BSP's APIC ID as logical core 0 (must be first).
    smp::register_bsp();

    // Park any UEFI-started APs immediately. OVMF leaves secondary
    // CPUs running with the UEFI IDT. After ExitBootServices, the
    // UEFI IDT points to reclaimed memory. Any interrupt on an AP
    // causes a triple fault. We send an INIT IPI broadcast to put
    // all APs into the INIT wait state. This uses raw xAPIC MMIO
    // (the LAPIC driver isn't initialized yet, but phys_to_virt
    // works because KCONFIG was already set by the caller).
    smp::park_aps_init();
    // init serial output first
    drivers::init_early().unwrap();
    // init framebuffer console (if available)
    #[cfg(feature = "fb-console")]
    fb_console::init();
    // Log key boot values for diagnostics
    info!(
        "phys_to_virt_offset = {:#x}",
        crate::KCONFIG.phys_to_virt_offset
    );
    if let Some(ref fb) = *config::FRAMEBUFFER {
        info!(
            "framebuffer: {}x{}, bpp inferred, phys={:#x}",
            fb.width, fb.height, fb.addr
        );
    }
}

pub fn primary_init() {
    // Save the BSP's GDT descriptor so APs can load the same GDT.
    // This must happen after trapframe::init() (called in boot.rs)
    // which sets up the GDT with user-mode segments.
    smp::save_bsp_gdt();

    drivers::init().unwrap();

    // Enable SSE support for user-space programs.
    // User-space code (e.g. busybox compiled with SSE2) will #UD on any
    // SSE instruction without these flags.
    unsafe {
        // Clear CR0.EM (x87 emulation) -- must be clear for SSE to work.
        use x86_64::registers::control::{Cr0, Cr0Flags};
        Cr0::update(|f| f.remove(Cr0Flags::EMULATE_COPROCESSOR));

        // #907: when the CPU supports XSAVE and AVX, enable OSXSAVE
        // and XCR0 so the user-context switch (enter_uspace) can
        // preserve the YMM upper halves via XSAVE/XRSTOR. FXSAVE
        // loses them: two AVX-using threads on one CPU corrupt each
        // other's state, and residual YMM contents leak across
        // address spaces.
        let feature_info = raw_cpuid::CpuId::new().get_feature_info();
        let xsave_with_avx = feature_info.is_some_and(|fi| fi.has_xsave() && fi.has_avx());

        Cr4::update(|f| {
            f.insert(Cr4Flags::PAGE_GLOBAL);
            f.insert(Cr4Flags::OSFXSR); // enable FXSAVE/FXRSTOR
            f.insert(Cr4Flags::OSXMMEXCPT_ENABLE); // enable SSE exceptions
            if xsave_with_avx {
                f.insert(Cr4Flags::OSXSAVE); // enable XSAVE/XRSTOR + XCR0
            }
        });

        // Verify the OSXSAVE write actually took effect. Some
        // emulators advertise XSAVE+AVX in CPUID but reject or mask
        // the CR4.OSXSAVE write (QEMU TCG treats the bit as reserved
        // unless the CPU model also has CPUID.0D.1.EAX bits — see the
        // qemu-x86_64 board's CPU-model note). xsetbv requires
        // OSXSAVE and would #GP without it (a fatal, non-skippable
        // kernel trap), so fall back to the FXSAVE context switch
        // instead. APs follow this verified decision via
        // [`crate::context::xsave_supported`] rather than CPUID.
        let xsave_active = xsave_with_avx && {
            let stuck = Cr4::read().contains(Cr4Flags::OSXSAVE);
            if !stuck {
                warn!(
                    "CPUID advertised XSAVE+AVX but CR4.OSXSAVE did not stick \
                     — using FXSAVE context switch"
                );
            }
            stuck
        };

        if xsave_active {
            // XCR0 = x87 (bit 0) | SSE (bit 1) | AVX (bit 2). xsetbv
            // requires OSXSAVE (set and verified above) and runs at
            // IPL0 only.
            const XCR0_X87_SSE_AVX: u64 = 0b111;
            core::arch::asm!(
                "xsetbv",
                in("ecx") 0u32,
                in("eax") XCR0_X87_SSE_AVX as u32,
                in("edx") (XCR0_X87_SSE_AVX >> 32) as u32,
            );
            crate::context::set_xsave_supported();
        }

        // Detect SMAP support and enable it if available.
        // copy_from_user/copy_to_user APIs bracket user memory access
        // with stac/clac when SMAP is active.
        crate::user::init_smap();
    }
    // FPU/SSE state is saved/restored via XSAVE/XRSTOR (or the
    // FXSAVE/FXRSTOR fallback on CPUs without AVX) in
    // UserContext::enter_uspace() (hal-impl/src/common/context.rs).

    // Boot application processors (SMP)
    // Note: SMP boot hangs on ThinkPad P1 Gen 3 real hardware (#295),
    // but works on QEMU.
    smp::boot_application_processors();
}

pub fn timer_init() {
    timer::init();
}

pub fn secondary_init() {
    ::drivers::irq::x86::Apic::init_local_apic_ap();
    // Configure the per-CPU APIC timer so this AP gets timer
    // interrupts for preemption and nanosleep wakeups.
    timer::init();
}
pub mod platform;

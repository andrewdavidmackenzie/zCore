// Timer re-arming is handled by timer_tick() in the trap handler,
// not by the GIC IRQ handler. The GIC handler is a no-op.
#[cfg(not(feature = "board-jollac2"))]
use crate::hal_fn::mem::phys_to_virt;
use crate::PhysAddr;
#[cfg(all(not(feature = "board-jollac2"), feature = "gic-400"))]
use ::drivers::irq::gic_400;
#[cfg(feature = "gic-400")]
use ::drivers::scheme::IrqScheme;
#[cfg(not(feature = "board-jollac2"))]
use ::drivers::scheme::{EventScheme, UartScheme};
#[cfg(not(feature = "board-jollac2"))]
use ::drivers::uart::Pl011Uart;
#[cfg(not(feature = "board-jollac2"))]
use ::drivers::Device;
#[cfg(not(feature = "board-jollac2"))]
use alloc::boxed::Box;
#[cfg(not(feature = "board-jollac2"))]
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

/// GIC register offsets from gic_base.
///
/// QEMU virt:  GICD at base+0x0,     GICC at base+0x10000
/// RPi 400:    GICD at base+0x1000,  GICC at base+0x2000
/// Jolla C2:   GICv3 — distributor at base+0x0, redistributor at base+0x40000.
///             No GICC (GICv3 uses system registers). Provide dummy GICC offset
///             so that trap.rs/vm.rs compile — the values are not used at runtime
///             because the GIC-400 driver is not included.
#[cfg(all(not(feature = "board-raspi400"), not(feature = "board-jollac2")))]
pub const GIC_GICC_OFFSET: usize = 0x1_0000;
#[cfg(all(not(feature = "board-raspi400"), not(feature = "board-jollac2")))]
pub const GIC_GICD_OFFSET: usize = 0x0;

#[cfg(feature = "board-raspi400")]
pub const GIC_GICC_OFFSET: usize = 0x2000;
#[cfg(feature = "board-raspi400")]
pub const GIC_GICD_OFFSET: usize = 0x1000;

#[cfg(feature = "board-jollac2")]
pub const GIC_GICC_OFFSET: usize = 0x4_0000; // redistributor (stub — not used)
#[cfg(feature = "board-jollac2")]
pub const GIC_GICD_OFFSET: usize = 0x0; // distributor

/// GICv3 (system-register CPU interface) selected at runtime for this boot.
/// When the build compiles only GICv3, it is the default controller.
/// A GICv3-only build (HVF board) defaults to GICv3 even though the raw
/// boot path provides no DTB to detect it from.
static GIC_IS_V3: AtomicBool =
    AtomicBool::new(cfg!(feature = "gic-v3") && !cfg!(feature = "gic-400"));

pub fn set_gic_v3(value: bool) {
    GIC_IS_V3.store(value, Ordering::Relaxed);
}

pub fn is_gic_v3() -> bool {
    GIC_IS_V3.load(Ordering::Relaxed)
}

/// QEMU virt: redistributors start 0xA0000 after the distributor.
pub const GICR_QEMU_OFFSET: usize = 0x000A_0000;

/// Read the pending IRQ from whichever GIC this boot uses.
pub fn get_irq_num() -> usize {
    #[cfg(feature = "gic-v3")]
    if is_gic_v3() {
        return ::drivers::irq::gic_v3::get_irq_num(0, 0);
    }
    #[cfg(feature = "gic-400")]
    {
        let gic_base = super::gic_base();
        let gicc = phys_to_virt(PhysAddr::new(gic_base + GIC_GICC_OFFSET));
        let gicd = phys_to_virt(PhysAddr::new(gic_base + GIC_GICD_OFFSET));
        ::drivers::irq::gic_400::get_irq_num(gicc, gicd)
    }
    #[cfg(not(feature = "gic-400"))]
    {
        usize::MAX
    }
}

/// UART IRQ number.
#[cfg(all(not(feature = "board-raspi400"), not(feature = "board-jollac2")))]
const UART_IRQ: u32 = 33;
#[cfg(feature = "board-raspi400")]
const UART_IRQ: u32 = 153;

/// Timer IRQ number.
#[cfg(all(not(feature = "board-raspi400"), not(feature = "board-jollac2")))]
const TIMER_IRQ: u32 = 30;
#[cfg(feature = "board-raspi400")]
const TIMER_IRQ: u32 = 27;

#[cfg(feature = "board-jollac2")]
pub fn init_early() {
    use crate::device_registry;
    use crate::mem::phys_to_virt;
    use ::drivers::scheme::IrqScheme;
    use alloc::boxed::Box;
    use alloc::sync::Arc;

    // Initialize framebuffer console first — it's our only output device.
    super::fb_console::init();

    log::info!("Jolla C2: init_early, GICv3 + fb-console");

    let gic_base = super::gic_base();
    let gicd_vaddr = phys_to_virt(PhysAddr::new(gic_base));
    let gicr_vaddr = phys_to_virt(PhysAddr::new(gic_base + 0x4_0000));

    // SAFETY: vm.rs maps the GICD/GICR regions ([base, +GICD_SIZE)
    // / [base, +GICR_SIZE)) as device memory before board init runs.
    let gic = unsafe { drivers::irq::gic_v3::init(gicd_vaddr, gicr_vaddr) };

    const TIMER_IRQ_NUM: u32 = 27;
    gic.irq_enable(TIMER_IRQ_NUM);

    // Timer re-arming is handled by timer_tick() in the trap handler.
    gic.register_handler(TIMER_IRQ_NUM as usize, Box::new(|| {}))
        .ok();

    // gic_v3::init returns Box<IntController> (deferred-init
    // compatibility); unwrap it for the Arc.
    device_registry::add_device(::drivers::Device::Irq(Arc::new(*gic)));
    super::fb_console::write_str("init_early: done\n");
}

#[cfg(not(feature = "board-jollac2"))]
pub fn init_early() {
    let uart_base = super::uart_base();
    let gic_base = super::gic_base();
    log::info!("Drivers: UART={:#x}, GIC={:#x}", uart_base, gic_base);

    // Use firmware-configured UART (no baud rate change needed).
    // init_with_baud() disables the UART to reconfigure, which can
    // hang if the PL011 BUSY flag stays set after disable (ARM TRM:
    // BUSY reflects transmitter state, undefined after CR disable).
    #[cfg(feature = "board-raspi400")]
    // SAFETY: vm.rs maps [uart_vaddr, +UART_SIZE) as the UART's MMIO
    // region before board init runs.
    let uart = Arc::new(unsafe { Pl011Uart::new_crlf(phys_to_virt(PhysAddr::new(uart_base))) });
    #[cfg(not(feature = "board-raspi400"))]
    // SAFETY: same UART region contract as above.
    let uart = Arc::new(unsafe { Pl011Uart::new(phys_to_virt(PhysAddr::new(uart_base))) });

    log::info!("PL011 UART initialized");

    #[cfg(feature = "gic-v3")]
    if is_gic_v3() {
        // GICv3 MMIO must not be touched before vm::init() installs the
        // device mappings (init_early runs first). Defer to init().
        log::info!("gicv3: deferred to drivers::init");
        return;
    }
    #[cfg(not(feature = "gic-400"))]
    let _ = uart;

    #[cfg(feature = "gic-400")]
    {
        // Pi 400: use non-secure Group 1 config (firmware leaves IRQs in Group 0)
        // SAFETY: vm.rs maps the GICC/GICD regions ([base, +GICC_SIZE)
        // / [base, +GICD_SIZE)) as device memory before board init runs.
        #[cfg(feature = "board-raspi400")]
        let gic = unsafe {
            gic_400::init_nonsecure(
                phys_to_virt(PhysAddr::new(gic_base + GIC_GICC_OFFSET)),
                phys_to_virt(PhysAddr::new(gic_base + GIC_GICD_OFFSET)),
            )
        };
        // SAFETY: same GICC/GICD region contract as above.
        #[cfg(not(feature = "board-raspi400"))]
        let gic = unsafe {
            gic_400::init(
                phys_to_virt(PhysAddr::new(gic_base + GIC_GICC_OFFSET)),
                phys_to_virt(PhysAddr::new(gic_base + GIC_GICD_OFFSET)),
            )
        };
        log::info!("GIC-400 initialized");
        // Wire UART received bytes to the shared console input buffer.
        let u = uart.clone();
        uart.subscribe(
            Box::new(move |_| {
                while let Some(c) = u.try_recv().unwrap_or(None) {
                    let c = if c == b'\r' { b'\n' } else { c };
                    crate::common::console::console_input_push(c);
                }
            }),
            false,
        );
        // Register devices BEFORE enabling their IRQs / registering their
        // handlers (#538): handle_uart_irq looks the UART up in the
        // registry from interrupt context, so the device must be present
        // by the time the handler can fire — an invariant held locally
        // here, not by CPU-level DAIF masking elsewhere in the boot path.
        crate::device_registry::add_device(Device::Uart(uart));
        gic.irq_enable(TIMER_IRQ);
        gic.irq_enable(UART_IRQ);
        gic.register_handler(UART_IRQ as usize, Box::new(handle_uart_irq))
            .ok();
        // Timer re-arming is handled by timer_tick() in the trap handler.
        gic.register_handler(TIMER_IRQ as usize, Box::new(|| {}))
            .ok();
        crate::device_registry::add_device(Device::Irq(Arc::new(gic)));
    }
}

/// GICv3 early init for QEMU/HVF: distributor + redistributor + ICC sysregs.
/// Runs from drivers::init (AFTER vm::init installed the device mappings);
/// the CPU interface is activated only after the handlers are registered.
#[cfg(all(not(feature = "board-jollac2"), feature = "gic-v3"))]
fn init_gicv3_early(uart: Arc<Pl011Uart>) {
    use ::drivers::scheme::IrqScheme;
    let u = uart.clone();
    uart.subscribe(
        Box::new(move |_| {
            while let Some(c) = u.try_recv().unwrap_or(None) {
                let c = if c == b'\r' { b'\n' } else { c };
                crate::common::console::console_input_push(c);
            }
        }),
        false,
    );
    crate::device_registry::add_device(Device::Uart(uart));
    let gic_base = super::gic_base();
    let gicd = phys_to_virt(PhysAddr::new(gic_base));
    let gicr = phys_to_virt(PhysAddr::new(gic_base + GICR_QEMU_OFFSET));
    log::info!("gicv3: init start gicd={:#x} gicr={:#x}", gicd, gicr);
    // SAFETY: vm.rs maps the distributor and redistributor regions as
    // device memory before board init runs.
    let gic = unsafe { ::drivers::irq::gic_v3::init_deferred(gicd, gicr) };
    log::info!("gicv3: init done");
    // PPI 27 is the virtual timer under timer=virtual (30 physical).
    gic.irq_enable(27);
    gic.irq_enable(UART_IRQ);
    gic.register_handler(UART_IRQ as usize, Box::new(handle_uart_irq))
        .ok();
    gic.register_handler(27, Box::new(|| {})).ok();
    gic.activate();
    log::info!("gicv3: cpu interface active");
    crate::device_registry::add_device(Device::Irq(Arc::new(*gic)));
}

#[cfg(feature = "board-jollac2")]
pub fn init() {
    log::info!("Jolla C2: no block devices to init");
}

#[cfg(not(feature = "board-jollac2"))]
pub fn init() {
    #[cfg(feature = "board-raspi400")]
    {
        log::info!("RPi 400: no VirtIO, skipping block device init");
        return;
    }

    #[cfg(all(not(feature = "board-jollac2"), feature = "gic-v3"))]
    if is_gic_v3() {
        // SAFETY: vm.rs maps the UART region before board init runs.
        let uart = Arc::new(unsafe {
            Pl011Uart::new_crlf(phys_to_virt(PhysAddr::new(super::uart_base())))
        });
        init_gicv3_early(uart);
    }

    #[cfg(all(feature = "virtio", not(feature = "board-raspi400")))]
    {
        use crate::imp::config::VIRTIO_BASE;
        use ::drivers::virtio::{MmioTransport, VirtIOHeader, VirtIoBlk};
        use core::ptr::NonNull;

        let header = NonNull::new(phys_to_virt(VIRTIO_BASE) as *mut VirtIOHeader)
            .expect("VIRTIO_BASE mapped to null");
        match unsafe { MmioTransport::new(header) } {
            Ok(transport) => match VirtIoBlk::new(transport) {
                Ok(blk) => {
                    crate::device_registry::add_device(Device::Block(Arc::new(blk)));
                }
                Err(e) => {
                    log::warn!(
                        "VirtIO block device init failed: {:?} (no block device?)",
                        e
                    );
                }
            },
            Err(e) => {
                log::warn!(
                    "VirtIO MMIO transport init failed: {:?} (no VirtIO device attached?)",
                    e
                );
            }
        }
    }
}

#[cfg(not(feature = "board-jollac2"))]
fn handle_uart_irq() {
    crate::device_registry::all_uart()
        .first_unwrap()
        .handle_irq(0);
}

/// Initialize the per-core GIC CPU interface for secondary cores.
///
/// The GIC Distributor (GICD) is global and already initialized by
/// the primary core. Each secondary core only needs to enable its
/// own banked CPU Interface (GICC_CTLR, GICC_PMR).
#[cfg(feature = "board-jollac2")]
pub fn init_secondary_gic() {
    // No GIC driver yet — stub
    log::info!("Jolla C2: secondary GIC init stub");
}

#[cfg(not(feature = "board-jollac2"))]
pub fn init_secondary_gic() {
    let gic_base = super::gic_base();
    let timer_irq = super::timer_interrupt_vector() as u32;

    // #1108: the GICv3 path. GICv3 has no memory-mapped GICC — the
    // CPU interface is per-CPU system registers, and the
    // redistributor is per-CPU and strided (QEMU virt: RD_base at
    // GICR + cpu_index * GICR_SIZE). The old GICv2-offset writes
    // below targeted a GICv2 GICC that does not exist on this
    // machine: they hit an unassigned region (silently ignored),
    // leaving secondaries with a sleeping redistributor, no timer
    // PPI in their bank, and no activated CPU interface — the #1095
    // never-receive-a-timer-tick family's gicv3 variant. The board
    // selects the GIC driver at BUILD time (its drivers list carries
    // gic-v3 or gic-400), and the runtime DTB/cmdline detection
    // (`gic=v3`) matches the feature-gated build.
    #[cfg(feature = "gic-v3")]
    if is_gic_v3() {
        let cpu_index = crate::cpu::cpu_index();
        let gicr_base = phys_to_virt(PhysAddr::new(
            gic_base + GICR_QEMU_OFFSET + cpu_index * ::drivers::irq::gic_v3::GICR_SIZE,
        ));
        // SAFETY: gicr_base is this core's strided redistributor —
        // the same 128 KiB region vm.rs maps for the GICR, at this
        // core's offset. QEMU orders redistributors by guest CPU
        // index, matching cpu_index (MPIDR Aff0).
        unsafe { ::drivers::irq::gic_v3::init_secondary(gicr_base, timer_irq) };
        return;
    }

    let gicc_base = phys_to_virt(PhysAddr::new(gic_base + GIC_GICC_OFFSET));
    // SAFETY: [gicc_base, +4 KiB) is this core's GIC CPU-interface
    // register page — the same region vm.rs maps (GICC_SIZE) and the
    // gic_400 driver owns; CTLR (0x00) and PMR (0x04) are within it.
    let gicc = unsafe { ::drivers::io::RegBlock::new(gicc_base, 0x1000) };
    // Enable Group 1 interrupts
    gicc.write32(0x00, 0x1);
    // Set priority mask to accept all priorities
    gicc.write32(0x04, 0xff);
    // #1095: enable the timer PPI in THIS core's distributor bank.
    // GICv2 banks GICD_ISENABLER (INTID < 32) per CPU, so the
    // init-time `gic.irq_enable(TIMER_IRQ)` on cpu0 only set cpu0's
    // bank — the secondaries' timer PPIs were never deliverable, the
    // cores never received a single timer tick after their init
    // backstop, and the whole system ran on cpu0's timer alone (the
    // aarch64 core-tests freeze family: the suite limped on one
    // timer, and any cpu0 tick loss parked every CPU in wfi forever
    // with pending-but-disabled PPIs on the rest).
    // ISENABLER is write-1-to-set: writing just this PPI's bit sets
    // it in this core's bank and leaves SGIs/other PPIs untouched.
    let gicd_base = phys_to_virt(PhysAddr::new(gic_base + GIC_GICD_OFFSET));
    let isenabler_off = 0x100 + 4 * (timer_irq as usize / 32);
    let isenabler_val = 1u32 << (timer_irq % 32);
    unsafe {
        core::ptr::write_volatile((gicd_base + isenabler_off) as *mut u32, isenabler_val);
    }
    log::info!("secondary GIC CPU interface initialized");
}

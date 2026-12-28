//! ARM GICv3 (Generic Interrupt Controller v3) driver.
//!
//! GICv3 uses system registers (ICC_*_EL1) for the CPU interface instead
//! of MMIO (GICC). The distributor (GICD) and redistributor (GICR) are
//! still MMIO.
//!
//! MMIO goes through [`RegBlock`] (#926): the register regions are
//! validated once at construction (see [`init`]); every access below
//! is safe and bounds-checked. The remaining `unsafe` blocks are
//! irreducible system-register/`asm!` leaves.
//!
//! Reference: ARM GICv3 Architecture Specification (IHI0069)

use crate::io::RegBlock;
use crate::prelude::{IrqHandler, IrqPolarity, IrqTriggerMode};
use crate::scheme::{IrqScheme, Scheme};
use crate::utils::IrqManager;
use crate::DeviceError;
use crate::DeviceResult;
use lock::IrqLock;

// GICD register offsets (same as GICv2 for most)
const GICD_CTLR: usize = 0x000;
const GICD_TYPER: usize = 0x004;
const GICD_IGROUPR: usize = 0x080;
const GICD_ISENABLER: usize = 0x100;
const GICD_ICENABLER: usize = 0x180;
const GICD_IPRIORITYR: usize = 0x400;
const GICD_ICFGR: usize = 0xC00;
const GICD_IROUTER: usize = 0x6000; // GICD_IROUTER<n> at 0x6000 + 8*n (n = INTID)

// GICD_CTLR bits (affinity routing enabled)
const GICD_CTLR_ARE_NS: u32 = 1 << 4;
const GICD_CTLR_ENABLE_G1A: u32 = 1 << 1;
const GICD_CTLR_ENABLE_G1NS: u32 = 1 << 0;

// GICR register offsets (per-CPU redistributor)
const GICR_WAKER: usize = 0x014;
const GICR_IGROUPR0: usize = 0x10080; // SGI_base + 0x80
const GICR_ISENABLER0: usize = 0x10100; // SGI_base + 0x100
const GICR_ICENABLER0: usize = 0x10180; // SGI_base + 0x180
const GICR_IPRIORITYR0: usize = 0x10400; // SGI_base + 0x400

// GICR_WAKER bits
const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;

/// GICD MMIO region size (distributor).
pub static GICD_SIZE: usize = 0x1_0000; // 64 KiB

/// GICR MMIO region size (redistributor: RD_base + SGI_base = 128 KiB).
pub static GICR_SIZE: usize = 0x2_0000; // 128 KiB

pub struct IntController {
    gicd: RegBlock,
    gicr: RegBlock,
    nirqs: u32,
    manager: IrqLock<IrqManager<1024>>,
    /// Serializes ICFGR read-modify-write cycles: two SPIs sharing a
    /// config word must not interleave (#949 review).
    cfg_lock: IrqLock<()>,
}

impl IntController {
    pub fn new(gicd: RegBlock, gicr: RegBlock) -> Self {
        Self {
            gicd,
            gicr,
            nirqs: 0,
            manager: IrqLock::new(IrqManager::new(0..1024)),
            cfg_lock: IrqLock::new(()),
        }
    }

    /// Return the number of supported IRQ lines.
    pub fn nirqs(&self) -> u32 {
        self.nirqs
    }

    /// Phase 1: Enable system register interface at EL1.
    pub fn init_sre(&self) {
        let sre = Self::read_icc_sre_el1();
        Self::write_icc_sre_el1(sre | 0x1);
        unsafe {
            core::arch::asm!("isb", options(nostack, preserves_flags));
        }
    }

    /// Phase 2: Initialize the distributor (GICD).
    pub fn init_gicd(&mut self) {
        // Disable distributor
        self.gicd.write32(GICD_CTLR, 0);
        lock::early_error("\n[gicv3] gicd: disabled\n");

        // Read number of interrupt lines
        let typer = self.gicd.read32(GICD_TYPER);
        self.nirqs = ((typer & 0x1f) + 1) * 32;
        lock::early_error_fmt(format_args!(
            "\n[gicv3] gicd: typer={:#x} nirqs={}\n",
            typer, self.nirqs
        ));

        lock::early_error("\n[gicv3] gicd: configuring lines\n");
        // Set all SPIs to Group 1 (non-secure)
        for irq in (32..self.nirqs as usize).step_by(32) {
            self.gicd
                .write32(GICD_IGROUPR + (irq / 32) * 4, 0xFFFF_FFFF);
        }

        // Set all SPIs to level-triggered
        for irq in (32..self.nirqs as usize).step_by(16) {
            self.gicd.write32(GICD_ICFGR + (irq / 16) * 4, 0);
        }

        // Disable all SPIs
        for irq in (32..self.nirqs as usize).step_by(32) {
            self.gicd
                .write32(GICD_ICENABLER + (irq / 32) * 4, 0xFFFF_FFFF);
        }

        // Set all SPI priorities to default (0xA0)
        for irq in (32..self.nirqs as usize).step_by(4) {
            self.gicd.write32(GICD_IPRIORITYR + irq, 0xA0A0_A0A0);
        }

        // Route all SPIs to this CPU (affinity from MPIDR)
        let mpidr: u64;
        unsafe {
            core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nostack));
        }
        let affinity = (mpidr & 0xFF)
            | ((mpidr >> 8) & 0xFF) << 8
            | ((mpidr >> 16) & 0xFF) << 16
            | ((mpidr >> 32) & 0xFF) << 32;
        for irq in 32..self.nirqs as usize {
            self.gicd.write64(GICD_IROUTER + irq * 8, affinity);
        }

        lock::early_error("\n[gicv3] gicd: enabling\n");
        // Enable distributor with ARE, Group 1A, Group 1NS
        self.gicd.write32(
            GICD_CTLR,
            GICD_CTLR_ARE_NS | GICD_CTLR_ENABLE_G1A | GICD_CTLR_ENABLE_G1NS,
        );
    }

    /// Phase 3: Initialize the redistributor (GICR).
    pub fn init_gicr(&self) {
        // Wake up the redistributor
        let waker = self.gicr.read32(GICR_WAKER);
        self.gicr
            .write32(GICR_WAKER, waker & !GICR_WAKER_PROCESSOR_SLEEP);
        // Wait for ChildrenAsleep to clear
        for _ in 0..1_000_000 {
            if self.gicr.read32(GICR_WAKER) & GICR_WAKER_CHILDREN_ASLEEP == 0 {
                break;
            }
        }

        // Disable every SGI/PPI first: reset/previous state must not
        // deliver an interrupt before the caller has installed handlers
        // and the CPU interface is activated.
        self.gicr.write32(GICR_ICENABLER0, 0xFFFF_FFFF);
        // Set SGIs/PPIs (0-31) to Group 1
        self.gicr.write32(GICR_IGROUPR0, 0xFFFF_FFFF);

        // Set SGI/PPI priorities to default
        for i in (0..32).step_by(4) {
            self.gicr.write32(GICR_IPRIORITYR0 + i, 0xA0A0_A0A0);
        }
    }

    /// Phase 4: Initialize the CPU interface (system registers).
    pub fn init_cpu_interface(&self) {
        Self::write_icc_pmr_el1(0xFF);
        Self::write_icc_igrpen1_el1(1);
        Self::write_icc_bpr1_el1(0);
        unsafe {
            core::arch::asm!("isb", options(nostack, preserves_flags));
        }
    }

    /// Enable the CPU interface (PMR + Group 1). Separate from `init` so
    /// callers can register IRQ handlers before any interrupt can fire.
    pub fn activate(&self) {
        self.init_cpu_interface();
    }

    /// Initialize all phases in sequence.
    fn init(&mut self) {
        log::error!("gicv3: sre");
        self.init_sre();
        log::error!("gicv3: gicd");
        self.init_gicd();
        log::error!("gicv3: gicr");
        self.init_gicr();
        log::error!("gicv3: cpuif");
        self.init_cpu_interface();
        log::error!("gicv3: phases done");
    }

    pub fn irq_enable(&self, irq: u32) {
        if irq < 32 {
            // SGI/PPI: use redistributor
            self.gicr.write32(GICR_ISENABLER0, 1 << irq);
        } else {
            // SPI: use distributor
            let offset = GICD_ISENABLER + (irq as usize / 32) * 4;
            self.gicd.write32(offset, 1 << (irq % 32));
        }
    }

    pub fn irq_disable(&self, irq: u32) {
        if irq < 32 {
            self.gicr.write32(GICR_ICENABLER0, 1 << irq);
        } else {
            let offset = GICD_ICENABLER + (irq as usize / 32) * 4;
            self.gicd.write32(offset, 1 << (irq % 32));
        }
    }

    /// Acknowledge interrupt (read IAR).
    pub fn pending_irq(&self) -> usize {
        let iar = Self::read_icc_iar1_el1();
        if iar >= 1020 {
            usize::MAX // spurious
        } else {
            iar as usize
        }
    }

    /// End of interrupt (write EOIR).
    pub fn irq_eoi(&self, irq: u32) {
        Self::write_icc_eoir1_el1(irq);
        unsafe {
            core::arch::asm!("isb", options(nostack, preserves_flags));
        }
    }

    // --- ICC system register accessors ---
    #[cfg(target_arch = "aarch64")]
    fn read_icc_sre_el1() -> u64 {
        let val: u64;
        unsafe {
            core::arch::asm!("mrs {}, icc_sre_el1", out(reg) val, options(nostack));
        }
        val
    }

    #[cfg(target_arch = "aarch64")]
    fn write_icc_sre_el1(val: u64) {
        unsafe {
            core::arch::asm!("msr icc_sre_el1, {}", in(reg) val, options(nostack));
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn read_icc_iar1_el1() -> u32 {
        let val: u64;
        unsafe {
            core::arch::asm!("mrs {}, icc_iar1_el1", out(reg) val, options(nostack));
        }
        val as u32
    }

    #[cfg(target_arch = "aarch64")]
    fn write_icc_eoir1_el1(val: u32) {
        unsafe {
            core::arch::asm!("msr icc_eoir1_el1, {}", in(reg) val as u64, options(nostack));
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn write_icc_pmr_el1(val: u32) {
        unsafe {
            core::arch::asm!("msr icc_pmr_el1, {}", in(reg) val as u64, options(nostack));
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn write_icc_igrpen1_el1(val: u32) {
        unsafe {
            core::arch::asm!("msr icc_igrpen1_el1, {}", in(reg) val as u64, options(nostack));
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn write_icc_bpr1_el1(val: u32) {
        unsafe {
            core::arch::asm!("msr icc_bpr1_el1, {}", in(reg) val as u64, options(nostack));
        }
    }

    // Stubs for non-aarch64 (driver won't be used, but allows compilation)
    #[cfg(not(target_arch = "aarch64"))]
    fn read_icc_sre_el1() -> u64 {
        0
    }
    #[cfg(not(target_arch = "aarch64"))]
    fn write_icc_sre_el1(_val: u64) {}
    #[cfg(not(target_arch = "aarch64"))]
    fn read_icc_iar1_el1() -> u32 {
        1023
    }
    #[cfg(not(target_arch = "aarch64"))]
    fn write_icc_eoir1_el1(_val: u32) {}
    #[cfg(not(target_arch = "aarch64"))]
    fn write_icc_pmr_el1(_val: u32) {}
    #[cfg(not(target_arch = "aarch64"))]
    fn write_icc_igrpen1_el1(_val: u32) {}
    #[cfg(not(target_arch = "aarch64"))]
    fn write_icc_bpr1_el1(_val: u32) {}
}

impl Scheme for IntController {
    fn name(&self) -> &str {
        "ARM GICv3 Interrupt Controller"
    }

    fn handle_irq(&self, irq_num: usize) {
        // #943/#C5: snapshot the handler out and call it unlocked —
        // see gic_400's handle_irq. (#954 review) The lookup is a
        // separate statement: an `if let` temporary keeps the guard
        // alive through the block in Rust 2021.
        if irq_num != usize::MAX {
            let handler = self.manager.lock().get_handler(irq_num);
            if let Some(handler) = handler {
                handler();
            }
        }
        self.irq_eoi(irq_num as u32);
    }
}

impl IrqScheme for IntController {
    fn is_valid_irq(&self, irq_num: usize) -> bool {
        irq_num != usize::MAX
    }

    fn mask(&self, irq_num: usize) -> DeviceResult {
        self.irq_disable(irq_num as u32);
        Ok(())
    }

    fn unmask(&self, irq_num: usize) -> DeviceResult {
        self.irq_enable(irq_num as u32);
        Ok(())
    }

    fn register_handler(&self, irq_num: usize, handler: IrqHandler) -> DeviceResult {
        // Propagate the manager's result (#949 review): see the
        // gic_400 comment — a swallowed duplicate registration let
        // the caller's failure unwind disable an existing handler.
        // #943/#C5: convert to Arc BEFORE locking (see gic_400).
        let handler = alloc::sync::Arc::from(handler);
        self.manager
            .lock()
            .register_handler(irq_num, handler)
            .map(|_| ())
    }

    fn unregister(&self, irq_num: usize) -> DeviceResult {
        self.irq_disable(irq_num as u32);
        self.manager.lock().unregister_handler(irq_num)
    }

    /// Configure the trigger mode of an SPI — see the gic_400
    /// implementation for the GIC ICFGR/polarity semantics (#949
    /// review). GICv3 uses the same GICD_ICFGR encoding for SPIs.
    fn configure(&self, irq_num: usize, tm: IrqTriggerMode, pol: IrqPolarity) -> DeviceResult {
        if matches!(pol, IrqPolarity::ActiveLow) {
            return Err(DeviceError::NotSupported);
        }
        if irq_num < 32 {
            // SGIs/PPIs: GICv3 PPI config bits are readable but
            // wired per-platform; the firmware configuration stands.
            // Reject an explicit edge request we cannot program
            // rather than silently succeeding with the wrong mode
            // (#949 review).
            if matches!(tm, IrqTriggerMode::Edge) && irq_num >= 16 {
                return Err(DeviceError::NotSupported);
            }
            return Ok(());
        }
        let reg = GICD_ICFGR + (irq_num / 16) * 4;
        let shift = (irq_num % 16) * 2 + 1;
        // Serialize the read-modify-write (#949 review).
        let _guard = self.cfg_lock.lock();
        let mut val = self.gicd.read32(reg);
        val &= !(1 << shift);
        if matches!(tm, IrqTriggerMode::Edge) {
            val |= 1 << shift;
        }
        self.gicd.write32(reg, val);
        Ok(())
    }
}

/// Initialize GICv3 and return the controller.
///
/// # Safety
///
/// The caller must have mapped `[gicd_base, gicd_base + GICD_SIZE)`
/// and `[gicr_base, gicr_base + GICR_SIZE)` as device memory — the
/// board's `vm.rs` does this with these exact size constants before
/// driver init runs.
pub unsafe fn init(gicd_base: usize, gicr_base: usize) -> alloc::boxed::Box<IntController> {
    let gicd = RegBlock::new(gicd_base, GICD_SIZE);
    let gicr = RegBlock::new(gicr_base, GICR_SIZE);
    let mut controller = IntController::new(gicd, gicr);
    controller.init();
    alloc::boxed::Box::new(controller)
}

/// Initialize the distributor/redistributor but leave the CPU interface
/// masked (Group 1 disabled). Call `activate()` after handlers are set up.
pub unsafe fn init_deferred(
    gicd_base: usize,
    gicr_base: usize,
) -> alloc::boxed::Box<IntController> {
    let gicd = RegBlock::new(gicd_base, GICD_SIZE);
    let gicr = RegBlock::new(gicr_base, GICR_SIZE);
    lock::early_error("\n[gicv3] before new\n");
    let mut controller = IntController::new(gicd, gicr);
    lock::early_error("\n[gicv3] after new\n");
    lock::early_error("\n[gicv3] before sre\n");
    controller.init_sre();
    lock::early_error("\n[gicv3] after sre\n");
    log::error!("gicv3: deferred gicd");
    controller.init_gicd();
    log::error!("gicv3: deferred gicr");
    controller.init_gicr();
    log::error!("gicv3: deferred done");
    alloc::boxed::Box::new(controller)
}

/// #1108: per-CPU secondary-core GICv3 initialization.
///
/// GICv3 redistributors are PER-CPU and strided (QEMU virt: RD_base at
/// `gicr_base + cpu_index * GICR_SIZE`), and the CPU interface lives in
/// per-CPU system registers (ICC_PMR_EL1, ICC_IGRPEN1_EL1). The
/// boot-time `init_deferred` only touches the PRIMARY's redistributor —
/// without this, a secondary core never wakes its redistributor, never
/// gets the timer PPI enabled in ITS bank, and never activates its CPU
/// interface: it receives no timer ticks at all (the #1095 family's
/// gicv3 variant — the whole system limps on the primary's timer).
///
/// Called from hal-impl's `init_secondary_gic` on each secondary, with
/// that core's strided redistributor base and the board's timer PPI
/// (27 for timer=virtual, 30 for the physical timer).
///
/// # Safety
///
/// `gicr_base` must be this core's redistributor: the region vm.rs maps
/// (GICR_SIZE), at the CPU-strided offset. QEMU orders redistributors
/// by guest CPU index.
pub unsafe fn init_secondary(gicr_base: usize, timer_ppi: u32) {
    let gicr = RegBlock::new(gicr_base, GICR_SIZE);

    // Phase 3 (this core): wake the redistributor.
    let waker = gicr.read32(GICR_WAKER);
    gicr.write32(GICR_WAKER, waker & !GICR_WAKER_PROCESSOR_SLEEP);
    for _ in 0..1_000_000 {
        if gicr.read32(GICR_WAKER) & GICR_WAKER_CHILDREN_ASLEEP == 0 {
            break;
        }
    }
    // SGIs/PPIs to Group 1 + default priorities, matching the primary.
    gicr.write32(GICR_IGROUPR0, 0xFFFF_FFFF);
    for i in (0..32).step_by(4) {
        gicr.write32(GICR_IPRIORITYR0 + i, 0xA0A0_A0A0);
    }
    // #1095/#1108: the timer PPI in THIS core's bank — write-1-to-set,
    // leaves SGIs/other PPIs untouched.
    gicr.write32(GICR_ISENABLER0, 1 << (timer_ppi % 32));

    // Phase 4 (this core): activate the CPU interface system registers.
    IntController::write_icc_pmr_el1(0xFF);
    IntController::write_icc_igrpen1_el1(1);
    IntController::write_icc_bpr1_el1(0);
    unsafe {
        core::arch::asm!("isb", options(nostack, preserves_flags));
    }
}

/// Read the pending IRQ number from ICC_IAR1_EL1.
///
/// This is called from the IRQ trap handler on every interrupt.
/// It reads the system register directly without allocating — no
/// IntController needed since IAR is a CPU-local system register.
pub fn get_irq_num(_gicd_base: usize, _gicr_base: usize) -> usize {
    let iar = IntController::read_icc_iar1_el1();
    if iar >= 1020 {
        usize::MAX // spurious
    } else {
        iar as usize
    }
}

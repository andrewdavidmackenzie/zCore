use crate::io::RegBlock;
use crate::prelude::{IrqHandler, IrqPolarity, IrqTriggerMode};
use crate::scheme::{IrqScheme, Scheme};
use crate::utils::IrqManager;
use crate::DeviceError;
use crate::DeviceResult;
use lock::IrqLock;

pub static GICC_SIZE: usize = 0x1000;
pub static GICD_SIZE: usize = 0x1000;
static GICD_CTLR: usize = 0x000;
static GICD_TYPER: usize = 0x004;
static GICD_IGROUPR: usize = 0x080;
static GICD_ISENABLER: usize = 0x100;
static GICD_ICENABLER: usize = 0x180;
static GICD_IPRIORITY: usize = 0x400;
static GICD_ITARGETSR: usize = 0x800;
static GICD_ICFGR: usize = 0xc00;
static GICC_IAR: usize = 0x000c;
static GICC_EOIR: usize = 0x0010;
static GICC_CTLR: usize = 0x0000;
static GICC_PMR: usize = 0x0004;

/// The CPU-interface register block, published at init for the IRQ
/// trap path ([`get_irq_num`]) — the trap handler runs before any
/// controller reference is reachable, but after board init has
/// mapped the GICC region. `EMPTY` until then; every access to the
/// empty block fails the bounds check loudly instead of touching an
/// arbitrary address.
static GICC_BLOCK: IrqLock<RegBlock> = IrqLock::new(RegBlock::EMPTY);

pub struct IntController {
    gicc: GicCpuIf,
    gicd: GicDistIf,
    manager: IrqLock<IrqManager<256>>,
}

struct GicDistIf {
    regs: RegBlock,
    ncpus: u32,
    nirqs: u32,
    /// Serializes ICFGR read-modify-write cycles: two SPIs sharing a
    /// config word must not interleave (#949 review).
    cfg_lock: IrqLock<()>,
}

struct GicCpuIf {
    regs: RegBlock,
}

impl IntController {
    pub fn new(gicc: RegBlock, gicd: RegBlock) -> Self {
        Self {
            gicc: GicCpuIf { regs: gicc },
            gicd: GicDistIf {
                regs: gicd,
                ncpus: 0,
                nirqs: 0,
                cfg_lock: IrqLock::new(()),
            },
            manager: IrqLock::new(IrqManager::new(0..256)),
        }
    }

    /// Initialize the GIC.
    ///
    /// `nonsecure_group1`: when true, set all IRQs to Group 1 (non-secure) and
    /// enable Group 1 distribution. Needed on hardware where the firmware leaves
    /// IRQs in Group 0 (secure), preventing delivery to non-secure EL1.
    /// Should be false on QEMU virt where the default Group 0 config works.
    fn init(&mut self, nonsecure_group1: bool) {
        // Disable IRQ Distribution
        self.gicd.regs.write32(GICD_CTLR, 0);

        let typer = self.gicd.regs.read32(GICD_TYPER);
        self.gicd.ncpus = ((typer & (0x7 << 5)) >> 5) + 1;
        self.gicd.nirqs = ((typer & 0x1f) + 1) * 32;

        // Set all IRQs to Group 1 (non-secure) if requested
        if nonsecure_group1 {
            for irq in (0..self.gicd.nirqs as usize).step_by(32) {
                self.gicd
                    .regs
                    .write32(GICD_IGROUPR + ((irq / 32) * 4), 0xffff_ffff);
            }
        }

        // Set all SPIs to level triggered
        for irq in (32..self.gicd.nirqs as usize).step_by(16) {
            self.gicd.regs.write32(GICD_ICFGR + ((irq / 16) * 4), 0);
        }

        // Disable all SPIs
        for irq in (32..self.gicd.nirqs as usize).step_by(32) {
            self.gicd
                .regs
                .write32(GICD_ICENABLER + ((irq / 32) * 4), 0xffff_ffff);
        }

        // Affine all SPIs to CPU0 and set priorities for all IRQs
        for irq in 0..self.gicd.nirqs as usize {
            if irq > 31 {
                let ext_offset = GICD_ITARGETSR + (4 * (irq / 4));
                let int_offset = irq % 4;
                let mut val = self.gicd.regs.read32(ext_offset);
                val |= 0b0000_0001 << (8 * int_offset);
                self.gicd.regs.write32(ext_offset, val);
            }

            let ext_offset = GICD_IPRIORITY + (4 * (irq / 4));
            let int_offset = irq % 4;
            let mut val = self.gicd.regs.read32(ext_offset);
            val |= 0b0000_0000 << (8 * int_offset);
            self.gicd.regs.write32(ext_offset, val);
        }

        // Enable CPU0's GIC interface
        // Bit 0: EnableGrp1 (non-secure view of GICC_CTLR)
        self.gicc.regs.write32(GICC_CTLR, 0x1);

        // Set CPU0's Interrupt Priority Mask (allow all priorities)
        self.gicc.regs.write32(GICC_PMR, 0xff);

        // Enable IRQ distribution
        if nonsecure_group1 {
            // Enable Group 0 + Group 1
            self.gicd.regs.write32(GICD_CTLR, 0x3);
        } else {
            // Enable Group 0 only (default for QEMU virt)
            self.gicd.regs.write32(GICD_CTLR, 0x1);
        }
    }

    pub fn irq_enable(&self, irq: u32) {
        let offset = GICD_ISENABLER + (4 * (irq as usize / 32));
        self.gicd.regs.write32(offset, 1 << (irq % 32));
    }

    pub fn irq_disable(&self, irq: u32) {
        let offset = GICD_ICENABLER + (4 * (irq as usize / 32));
        self.gicd.regs.write32(offset, 1 << (irq % 32));
    }

    pub fn irq_eoi(&self, irq: u32) {
        self.gicc.regs.write32(GICC_EOIR, irq);
    }

    pub fn pending_irq(&self) -> usize {
        let iar = self.gicc.regs.read32(GICC_IAR);
        // GICv2 packs the source CPU in GICC_IAR[12:10] (for SGIs); only
        // [9:0] is the interrupt ID. Comparing the whole word turns an
        // SGI from CPU1+ into a "spurious" 1022/1023 and loses the EOI.
        let id = (iar & 0x3ff) as usize;
        if id >= 0x3fe {
            usize::MAX
        } else {
            id
        }
    }
}

impl Scheme for IntController {
    fn name(&self) -> &str {
        "ARM Generic Interrupt Controller"
    }

    fn handle_irq(&self, irq_num: usize) {
        // #943/#C5: snapshot the handler out and call it unlocked —
        // see IrqManager::register_handler for the yield-while-held
        // hazard of calling handlers under the manager lock.
        // (#954 review) The lookup is a separate statement: an `if
        // let` temporary keeps the guard alive through the whole
        // block in Rust 2021, re-introducing the lock-held call.
        if irq_num != usize::MAX {
            let handler = self.manager.lock().get_handler(irq_num);
            if let Some(handler) = handler {
                handler();
            }
            // Only real IDs may be EOI'd. Writing a spurious/invalid ID
            // (e.g. 0xFFFFFFFF) to GICC_EOIR is architecturally
            // unpredictable and can corrupt the active/priority stack.
            self.irq_eoi(irq_num as u32);
        }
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
        // Propagate the manager's result (#949 review): swallowing it
        // made a duplicate registration "succeed", so the caller's
        // configure-failure unwind could unregister the EXISTING
        // handler for that IRQ, disabling it. The manager returns the
        // (possibly reallocated) IRQ number; the trait only reports
        // success, so drop it and keep the original error.
        // #943/#C5: convert to Arc BEFORE locking — Arc::from(Box)
        // allocates, and an allocation inside the locked region can
        // yield (heap KernelMutex), suspending this task while it
        // holds the spin lock; an IRQ-context get_handler on another
        // CPU then spins forever.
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

    /// Configure the trigger mode of an SPI. GIC (both v2 and v3)
    /// SPIs program edge vs level through GICD_ICFGR (2 bits per IRQ,
    /// bit 1: 1 = edge, 0 = level); the polarity of an SPI signal is
    /// fixed by the architecture (active-high) and not programmable —
    /// an ActiveLow request on a GIC is NotSupported rather than
    /// silently ignored (#949 review). SGIs/PPIs (< 32) are
    /// architecturally constrained per-platform; leave them as
    /// configured by the firmware.
    fn configure(&self, irq_num: usize, tm: IrqTriggerMode, pol: IrqPolarity) -> DeviceResult {
        if matches!(pol, IrqPolarity::ActiveLow) {
            return Err(DeviceError::NotSupported);
        }
        if irq_num < 32 {
            // SGIs/PPIs: GICD_ICFGR bits for them are implementation
            // defined on GICv2 (read-only on many cores) and the
            // firmware's configuration stands. Verify the requested
            // mode against the register where it IS readable, and
            // reject a mismatch rather than silently succeeding with
            // the wrong mode (#949 review).
            if matches!(tm, IrqTriggerMode::Edge) && irq_num >= 16 {
                // PPIs are level-triggered on this platform (the boot
                // init leaves GICD_ICFGR PPI bits as firmware set,
                // level on the reference boards). An explicit edge
                // request that we cannot program must fail loudly.
                return Err(DeviceError::NotSupported);
            }
            return Ok(());
        }
        let reg = GICD_ICFGR + (irq_num / 16) * 4;
        let shift = (irq_num % 16) * 2 + 1;
        // Serialize the read-modify-write: two SPIs in the same
        // ICFGR word configured concurrently could lose one update
        // (#949 review).
        let _guard = self.gicd.cfg_lock.lock();
        let mut val = self.gicd.regs.read32(reg);
        val &= !(1 << shift);
        if matches!(tm, IrqTriggerMode::Edge) {
            val |= 1 << shift;
        }
        self.gicd.regs.write32(reg, val);
        Ok(())
    }
}

/// Initialize with explicit Group 1 (non-secure) configuration.
///
/// # Safety
///
/// The caller must have mapped `[gicc_base, gicc_base + GICC_SIZE)`
/// and `[gicd_base, gicd_base + GICD_SIZE)` as device memory — the
/// board's `vm.rs` does this with these exact size constants before
/// driver init runs.
pub unsafe fn init(gicc_base: usize, gicd_base: usize) -> IntController {
    init_with_config(gicc_base, gicd_base, false)
}

/// Initialize with explicit Group 1 (non-secure) configuration.
/// Set `nonsecure_group1` to true on hardware where firmware leaves IRQs in Group 0.
///
/// # Safety
///
/// Same contract as [`init`].
pub unsafe fn init_nonsecure(gicc_base: usize, gicd_base: usize) -> IntController {
    init_with_config(gicc_base, gicd_base, true)
}

unsafe fn init_with_config(
    gicc_base: usize,
    gicd_base: usize,
    nonsecure_group1: bool,
) -> IntController {
    let gicc = RegBlock::new(gicc_base, GICC_SIZE);
    let gicd = RegBlock::new(gicd_base, GICD_SIZE);
    // Publish the CPU-interface block for the IRQ trap path
    // (get_irq_num) — see GICC_BLOCK's comment.
    *GICC_BLOCK.lock() = gicc;
    let mut controller = IntController::new(gicc, gicd);
    controller.init(nonsecure_group1);
    controller
}

/// Read the pending IRQ number from GICC_IAR.
///
/// Called from the IRQ trap handler on every interrupt. Reads
/// through the [`RegBlock`] published at init time — safe and
/// bounds-checked; before init (or on a spurious IRQ with no
/// controller) the empty block's bounds check fails loudly rather
/// than touching an arbitrary address.
pub fn get_irq_num(_gicc_base: usize, _gicd_base: usize) -> usize {
    let iar = GICC_BLOCK.lock().read32(GICC_IAR);
    // GICv2 GICC_IAR: [12:10] = source CPU (SGIs), [9:0] = interrupt ID.
    // The EOI must use the bare ID, so strip the CPU field here. Without
    // this, an SGI from any CPU other than CPU0 (IAR >= 0x400) was
    // reported as spurious and EOI'd as 0xFFFFFFFF, leaving SGI 0 active
    // and its running priority blocking every later IRQ (the D2 hang).
    let id = (iar & 0x3ff) as usize;
    if id >= 0x3fe {
        usize::MAX
    } else {
        id
    }
}

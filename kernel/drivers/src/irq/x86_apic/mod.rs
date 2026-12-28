mod consts;
mod ioapic;
mod lapic;

use self::consts::{X86_INT_BASE, X86_INT_LOCAL_APIC_BASE};
use self::ioapic::{IoApic, IoApicList};
use self::lapic::LocalApic;
use crate::prelude::{IrqHandler, IrqPolarity, IrqTriggerMode};
use crate::scheme::{IrqScheme, Scheme};
use crate::{utils::IrqManager, DeviceError, DeviceResult, PhysAddr, VirtAddr};
use core::ops::Range;
use lock::IrqLock;

const IOAPIC_IRQ_RANGE: Range<usize> = X86_INT_BASE..X86_INT_LOCAL_APIC_BASE;
const LAPIC_IRQ_RANGE: Range<usize> = 0..16;

type Phys2VirtFn = fn(paddr: PhysAddr) -> VirtAddr;

/// Advanced Programmable Interrupt Controller
pub struct Apic {
    ioapic_list: IoApicList,
    manager_ioapic: IrqLock<IrqManager<256>>,
    manager_lapic: IrqLock<IrqManager<16>>,
}

impl Apic {
    /// Construct a new `Apic`.
    pub fn new(acpi_rsdp: usize, phys_to_virt: Phys2VirtFn) -> Self {
        Self {
            ioapic_list: IoApicList::new(acpi_rsdp, phys_to_virt),
            manager_ioapic: IrqLock::new(IrqManager::new(IOAPIC_IRQ_RANGE)),
            manager_lapic: IrqLock::new(IrqManager::new(LAPIC_IRQ_RANGE)),
        }
    }

    fn with_ioapic<F>(&self, gsi: u32, op: F) -> DeviceResult
    where
        F: FnOnce(&IoApic) -> DeviceResult,
    {
        if let Some(apic) = self.ioapic_list.find(gsi) {
            op(apic)
        } else {
            error!(
                "cannot find IOAPIC for global system interrupt number {}",
                gsi
            );
            Err(DeviceError::InvalidParam)
        }
    }

    pub fn init_local_apic_bsp(phys_to_virt: Phys2VirtFn) {
        LocalApic::init_bsp(phys_to_virt)
    }

    pub fn init_local_apic_ap() {
        LocalApic::init_ap()
    }

    /// Run `f` with the exclusive local-APIC reference (cross-CPU
    /// exclusive, interrupts masked on this CPU). See
    /// [`LocalApic::with`] for the short-critical-section contract.
    pub fn with_local_apic<R>(f: impl FnOnce(&mut LocalApic) -> R) -> R {
        LocalApic::with(f)
    }

    pub fn register_local_apic_handler(&self, vector: usize, handler: IrqHandler) -> DeviceResult {
        if vector >= X86_INT_LOCAL_APIC_BASE {
            // #943/#C5: convert to Arc before locking — see
            // register_handler for the yield-while-held hazard.
            let handler = alloc::sync::Arc::from(handler);
            self.manager_lapic
                .lock()
                .register_handler(vector - X86_INT_LOCAL_APIC_BASE, handler)?;
            Ok(())
        } else {
            error!("invalid local APIC interrupt vector {}", vector);
            Err(DeviceError::InvalidParam)
        }
    }

    /// Register a handler for a fixed IDT vector in the dispatch range
    /// (`X86_INT_BASE..X86_INT_LOCAL_APIC_BASE`) that is not backed by
    /// an IOAPIC GSI — e.g. the executor's cross-CPU wake IPI.
    ///
    /// Registering through the IRQ manager reserves the vector in its
    /// allocator, so dynamically allocated device and MSI vectors can
    /// never collide with it. Dispatch in [`Scheme::handle_irq`] routes
    /// vectors below `X86_INT_LOCAL_APIC_BASE` to the same table.
    pub fn register_fixed_vector_handler(
        &self,
        vector: usize,
        handler: IrqHandler,
    ) -> DeviceResult {
        if IOAPIC_IRQ_RANGE.contains(&vector) {
            // #943/#C5: convert to Arc before locking — see
            // register_handler for the yield-while-held hazard.
            let handler = alloc::sync::Arc::from(handler);
            self.manager_ioapic
                .lock()
                .register_handler(vector, handler)?;
            Ok(())
        } else {
            error!("invalid fixed interrupt vector {}", vector);
            Err(DeviceError::InvalidParam)
        }
    }

    /// Enable the local APIC timer.
    ///
    /// This is x86-specific and not part of the generic [`IrqScheme`] trait.
    pub fn apic_timer_enable(&self) {
        Apic::with_local_apic(|lapic| lapic.enable_timer());
    }
}

impl Scheme for Apic {
    fn name(&self) -> &str {
        "x86-apic"
    }

    fn handle_irq(&self, vector: usize) {
        Apic::with_local_apic(|lapic| lapic.eoi());
        // #943/#C5: do NOT call handlers while holding the manager
        // lock. Handlers can take the IOAPIC IrqLock (e.g.
        // EventInterrupt's mask/unmask), while task-context interrupt
        // creation takes that IrqLock and then the manager — a
        // lock cycle that wedged 4 dispatch CPUs + the creator at
        // once, with interrupts disabled on the IrqLock side (the
        // unified [frozen]-executor + dead-keyboard mechanism:
        // IRR piling up with the timer, wake IPI, and keyboard
        // vectors all undeliverable). Snapshot the handler out and
        // call it unlocked.
        let handler = if vector >= X86_INT_LOCAL_APIC_BASE {
            let manager = self.manager_lapic.lock();
            manager.get_handler(vector - X86_INT_LOCAL_APIC_BASE)
        } else {
            let manager = self.manager_ioapic.lock();
            manager.get_handler(vector)
        };
        let res = match handler {
            Some(f) => {
                f();
                Ok(())
            }
            None => Err(DeviceError::InvalidParam),
        };
        if res.is_err() {
            warn!("no registered handler for interrupt vector {}!", vector);
        }
    }
}

impl IrqScheme for Apic {
    fn is_valid_irq(&self, gsi: usize) -> bool {
        self.ioapic_list.find(gsi as _).is_some()
    }

    fn mask(&self, gsi: usize) -> DeviceResult {
        self.with_ioapic(gsi as _, |apic| {
            apic.toggle(gsi as _, false);
            Ok(())
        })
    }

    fn unmask(&self, gsi: usize) -> DeviceResult {
        self.with_ioapic(gsi as _, |apic| {
            apic.toggle(gsi as _, true);
            Ok(())
        })
    }

    fn configure(&self, gsi: usize, tm: IrqTriggerMode, pol: IrqPolarity) -> DeviceResult {
        let gsi = gsi as u32;
        self.with_ioapic(gsi, |apic| {
            // Preserve the vector the registration path mapped (an
            // explicit configure must not zero it — zx_interrupt_create
            // configures AFTER registering its handler). Vector 0 only
            // for a GSI with no mapped handler yet.
            let vector = apic.get_vector(gsi);
            apic.configure(gsi, tm, pol, LocalApic::bsp_id(), vector);
            Ok(())
        })
    }

    fn register_handler(&self, gsi: usize, handler: IrqHandler) -> DeviceResult {
        let gsi = gsi as u32;
        self.with_ioapic(gsi, |apic| {
            let vector = apic.get_vector(gsi) as _; // if not mapped, allocate an available vector by `register_handler()`.
                                                    // #943/#C5: convert to Arc BEFORE taking the manager
                                                    // lock — Arc::from(Box) allocates, and an allocation
                                                    // inside the locked region can yield (heap KernelMutex),
                                                    // suspending this task while it holds the spin lock; an
                                                    // IRQ-context get_handler on another CPU then spins
                                                    // forever (IRQ context cannot yield).
            let handler = alloc::sync::Arc::from(handler);
            let vector = self
                .manager_ioapic
                .lock()
                .register_handler(vector, handler)? as u8;
            apic.map_vector(gsi, vector);
            Ok(())
        })
    }

    fn unregister(&self, gsi: usize) -> DeviceResult {
        let gsi = gsi as u32;
        self.with_ioapic(gsi, |apic| {
            let vector = apic.get_vector(gsi) as _;
            self.manager_ioapic.lock().unregister_handler(vector)?;
            apic.map_vector(gsi, 0);
            Ok(())
        })
    }

    fn msi_alloc_block(&self, requested_irqs: usize) -> DeviceResult<Range<usize>> {
        let alloc_size = requested_irqs.next_power_of_two();
        let start = self.manager_ioapic.lock().alloc_block(alloc_size)?;
        Ok(start..start + alloc_size)
    }

    fn msi_free_block(&self, block: Range<usize>) -> DeviceResult {
        self.manager_lapic
            .lock()
            .free_block(block.start, block.len())
    }

    fn msi_register_handler(
        &self,
        block: Range<usize>,
        msi_id: usize,
        handler: IrqHandler,
    ) -> DeviceResult {
        if msi_id < block.len() {
            // #943/#C5: convert to Arc before locking — see
            // register_handler for the yield-while-held hazard.
            let handler = alloc::sync::Arc::from(handler);
            self.manager_ioapic
                .lock()
                .overwrite_handler(block.start + msi_id, handler)
        } else {
            Err(DeviceError::InvalidParam)
        }
    }
}

use hal_impl::interrupt;
use {super::*, lock::IrqLock};

/// A Message Signaled Interrupt backed by a vector block allocated
/// from the platform MSI allocator (`zx_msi_allocate` →
/// `IrqScheme::msi_alloc_block`).
///
/// Unlike an `EventInterrupt` (keyed by an IOAPIC GSI, delivered via
/// the redirection table), an MSI arrives directly at a CPU's Local
/// APIC as the vector encoded in the device's MSI/MSI-X table entry.
/// The block's vectors are owned by the allocation until
/// `msi_free_block`; handler slots are overwritten in place
/// (`IrqManager::overwrite_handler`), never freed individually.
pub struct MsiInterrupt {
    /// The allocated vector block (`base..base+count`).
    block: core::ops::Range<usize>,
    /// This interrupt's vector index within the block.
    msi_id: usize,
    inner: IrqLock<bool>,
}

impl MsiInterrupt {
    pub fn new(block: core::ops::Range<usize>, msi_id: usize) -> Box<Self> {
        Box::new(MsiInterrupt {
            block,
            msi_id,
            inner: IrqLock::new(false),
        })
    }
}

impl InterruptTrait for MsiInterrupt {
    fn mask(&self) -> ZxResult {
        // MSI masking is done through the MSI-X table entry's mask bit
        // (the configuration VMO the caller supplied to
        // zx_msi_create), not through the interrupt controller — the
        // entry bookkeeping lives in sys_msi_create's on-close path.
        Ok(())
    }

    fn unmask(&self) -> ZxResult {
        Ok(())
    }

    fn register_handler(&self, handle: Box<dyn Fn() + Send + Sync>) -> ZxResult {
        let mut inner = self.inner.lock();
        if *inner {
            return Err(ZxError::ALREADY_BOUND);
        }
        match interrupt::msi_register_handler(self.block.clone(), self.msi_id, handle) {
            Ok(()) => {
                *inner = true;
                Ok(())
            }
            Err(_) => Err(ZxError::INVALID_ARGS),
        }
    }

    fn unregister_handler(&self) -> ZxResult {
        let mut inner = self.inner.lock();
        if !*inner {
            return Ok(());
        }
        // Overwrite the vector's handler with a no-op rather than
        // freeing the slot: the vector belongs to the MSI block until
        // the whole block is freed (msi_free_block) — individual
        // unregister must not return it to the allocator.
        match interrupt::msi_register_handler(self.block.clone(), self.msi_id, Box::new(|| {})) {
            Ok(()) => {
                *inner = false;
                Ok(())
            }
            Err(_) => Err(ZxError::NOT_FOUND),
        }
    }
}

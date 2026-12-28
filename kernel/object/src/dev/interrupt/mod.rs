use {
    self::event_interrupt::*,
    self::msi_interrupt::*,
    self::virtual_interrupt::*,
    crate::kobject::*,
    crate::signal::*,
    alloc::{boxed::Box, sync::Arc, sync::Weak, vec::Vec},
    bitflags::bitflags,
    core::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicBool, AtomicU64, Ordering},
        task::{Context, Poll},
    },
    lock::IrqLock,
};

/// Global registry of wake sources (interrupt objects with WAKE_VECTOR).
static WAKE_SOURCES: IrqLock<Vec<WakeSourceEntry>> = IrqLock::new(Vec::new());

/// Pending deadline timer wake entry from a previous non-REPORT_ONLY suspend.
static DEADLINE_PENDING: IrqLock<Option<WakeReportEntry>> = IrqLock::new(None);

/// A registered wake source entry.
pub struct WakeSourceEntry {
    /// KoID of the interrupt object.
    pub koid: KoID,
    /// Name of the interrupt object (for debugging, "VirtIRQ <koid>").
    pub name: [u8; 32],
    /// Boot time of the first trigger (0 if never triggered).
    pub initial_signal_time: AtomicU64,
    /// Boot time of the most recent trigger.
    pub last_signal_time: AtomicU64,
    /// Boot time of the most recent ack (i64::MAX as u64 if never acked).
    pub last_ack_time: AtomicU64,
    /// Number of times triggered.
    pub signal_count: AtomicU64,
    /// Whether the source is currently signaled (not yet acked).
    pub signaled: core::sync::atomic::AtomicBool,
    /// Whether this source has been reported in a previous suspend report.
    pub reported: core::sync::atomic::AtomicBool,
}

impl WakeSourceEntry {
    fn new(koid: KoID) -> Self {
        let mut name = [0u8; 32];
        let s = alloc::format!("VirtIRQ {koid}");
        let len = s.len().min(31);
        name[..len].copy_from_slice(&s.as_bytes()[..len]);
        WakeSourceEntry {
            koid,
            name,
            initial_signal_time: AtomicU64::new(0),
            last_signal_time: AtomicU64::new(0),
            last_ack_time: AtomicU64::new(i64::MAX as u64), // ZX_TIME_INFINITE
            signal_count: AtomicU64::new(0),
            signaled: core::sync::atomic::AtomicBool::new(false),
            reported: core::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// Register an interrupt as a wake source.
pub fn register_wake_source(koid: KoID) {
    let mut sources = WAKE_SOURCES.lock();
    if !sources.iter().any(|s| s.koid == koid) {
        sources.push(WakeSourceEntry::new(koid));
    }
}

/// Unregister a wake source.
pub fn unregister_wake_source(koid: KoID) {
    let mut sources = WAKE_SOURCES.lock();
    sources.retain(|s| s.koid != koid);
}

/// Record a trigger event on a wake source.
pub fn wake_source_triggered(koid: KoID, time: u64) {
    let sources = WAKE_SOURCES.lock();
    if let Some(entry) = sources.iter().find(|s| s.koid == koid) {
        entry
            .initial_signal_time
            .compare_exchange(0, time, Ordering::Relaxed, Ordering::Relaxed)
            .ok();
        entry.last_signal_time.store(time, Ordering::Relaxed);
        entry.signal_count.fetch_add(1, Ordering::Relaxed);
        entry.signaled.store(true, Ordering::Relaxed);
    }
}

/// Record an ack event on a wake source, clearing its signaled state.
///
/// Use this when the interrupt has no pending re-trigger (transitions to Idle).
/// When a re-trigger is pending, use `wake_source_ack_remain_signaled` instead.
pub fn wake_source_acked(koid: KoID, time: u64) {
    let sources = WAKE_SOURCES.lock();
    if let Some(entry) = sources.iter().find(|s| s.koid == koid) {
        entry.last_ack_time.store(time, Ordering::Relaxed);
        entry.signaled.store(false, Ordering::Relaxed);
        // If already reported, clear the entry so it doesn't appear
        // again in subsequent collect calls. This matches Fuchsia's
        // behavior where acked+reported entries are consumed.
        if entry.reported.load(Ordering::Relaxed) {
            entry.initial_signal_time.store(0, Ordering::Relaxed);
            entry.last_signal_time.store(0, Ordering::Relaxed);
            entry
                .last_ack_time
                .store(i64::MAX as u64, Ordering::Relaxed);
            entry.signal_count.store(0, Ordering::Relaxed);
            entry.reported.store(false, Ordering::Relaxed);
        }
    }
}

/// Record an ack event but keep the wake source signaled (pending re-trigger).
///
/// Called when an interrupt is acked but has a pending coalesced trigger
/// that immediately re-enters NeedAck state. The wake event remains in the
/// signaled state and its `reported` flag is cleared so it will appear
/// in the next report. Matches Fuchsia's `AckBehavior::RemainSignaled`.
pub fn wake_source_ack_remain_signaled(koid: KoID, time: u64) {
    let sources = WAKE_SOURCES.lock();
    if let Some(entry) = sources.iter().find(|s| s.koid == koid) {
        entry.last_ack_time.store(time, Ordering::Relaxed);
        // Keep signaled = true (pending re-trigger).
        // Clear reported so this event appears in the next report.
        entry.reported.store(false, Ordering::Relaxed);
    }
}

/// Get the number of active (registered) wake sources.
pub fn wake_source_count() -> u32 {
    WAKE_SOURCES.lock().len() as u32
}

/// Wake report entry: (koid, name, initial_signal_time, last_signal_time, last_ack_time, signal_count, flags).
pub type WakeReportEntry = (KoID, [u8; 32], u64, u64, u64, u32, u32);

/// Collect wake source entries for the suspend report.
///
/// Returns entries that have been triggered. Does NOT modify state —
/// entries persist until explicitly consumed via `consume_wake_entries`
/// or cleared via `discard_wake_entries`.
pub fn collect_wake_entries() -> Vec<WakeReportEntry> {
    let sources = WAKE_SOURCES.lock();
    let mut result = Vec::new();
    for s in sources.iter() {
        let count = s.signal_count.load(Ordering::Relaxed);
        if count == 0 {
            continue;
        }
        let still_signaled = s.signaled.load(Ordering::Relaxed);
        let previously_reported = s.reported.load(Ordering::Relaxed);
        let mut flags = 0u32;
        if still_signaled {
            flags |= 1; // ZX_SYSTEM_WAKE_REPORT_ENTRY_FLAG_SIGNALED
        }
        if previously_reported {
            flags |= 2; // ZX_SYSTEM_WAKE_REPORT_ENTRY_FLAG_PREVIOUSLY_REPORTED
        }
        result.push((
            s.koid,
            s.name,
            s.initial_signal_time.load(Ordering::Relaxed),
            s.last_signal_time.load(Ordering::Relaxed),
            s.last_ack_time.load(Ordering::Relaxed),
            count as u32,
            flags,
        ));
    }
    result
}

/// Consume (mark as reported) the given entries by koid.
///
/// Acked entries that have been reported are cleared so they don't
/// appear again. Still-signaled entries are marked as "previously
/// reported" but remain for the next report.
pub fn consume_wake_entries(koids: &[KoID]) {
    let sources = WAKE_SOURCES.lock();
    for s in sources.iter() {
        if !koids.contains(&s.koid) {
            continue;
        }
        s.reported.store(true, Ordering::Relaxed);
        if !s.signaled.load(Ordering::Relaxed) {
            // Acked — clear for next report.
            s.initial_signal_time.store(0, Ordering::Relaxed);
            s.last_signal_time.store(0, Ordering::Relaxed);
            s.last_ack_time.store(i64::MAX as u64, Ordering::Relaxed);
            s.signal_count.store(0, Ordering::Relaxed);
            s.reported.store(false, Ordering::Relaxed);
        }
    }
}

/// Set a pending deadline timer wake entry.
pub fn set_deadline_pending(entry: WakeReportEntry) {
    *DEADLINE_PENDING.lock() = Some(entry);
}

/// Take (consume) the pending deadline timer wake entry.
pub fn take_deadline_pending() -> Option<WakeReportEntry> {
    DEADLINE_PENDING.lock().take()
}

/// Peek at the pending deadline timer wake entry.
pub fn peek_deadline_pending() -> Option<WakeReportEntry> {
    *DEADLINE_PENDING.lock()
}

/// Clear all wake source signal/ack state (for DISCARD option).
pub fn discard_wake_entries() {
    let sources = WAKE_SOURCES.lock();
    for s in sources.iter() {
        s.initial_signal_time.store(0, Ordering::Relaxed);
        s.last_signal_time.store(0, Ordering::Relaxed);
        s.last_ack_time.store(i64::MAX as u64, Ordering::Relaxed);
        s.signal_count.store(0, Ordering::Relaxed);
        s.signaled.store(false, Ordering::Relaxed);
        s.reported.store(false, Ordering::Relaxed);
    }
    *DEADLINE_PENDING.lock() = None;
}

/// A future that waits for `SIGNALED` on a `KObjectBase`.
///
/// Used internally by `Interrupt::wait()` to block on the internal
/// `wait_event` without using `dyn KernelObject::wait_signal`.
///
/// The observer is registered with `try_add_signal_callback` (so a refused
/// registration is reported, not silently left unregistered) and removed on
/// drop: a cancelled wait must not leave a stale callback counting against
/// `MAX_SIGNAL_CALLBACKS`, which would eventually starve live waiters.
struct WaitEventFuture<'a> {
    event: &'a KObjectBase,
    /// `Some(id)` while our oneshot observer is registered.
    callback_id: Option<u64>,
}

impl<'a> WaitEventFuture<'a> {
    fn new(event: &'a KObjectBase) -> Self {
        Self {
            event,
            callback_id: None,
        }
    }
}

impl Future for WaitEventFuture<'_> {
    type Output = ZxResult<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let current = self.event.signal();
        if current.contains(Signal::SIGNALED) {
            return Poll::Ready(Ok(()));
        }
        if self.callback_id.is_none() {
            let waker = cx.waker().clone();
            let handler = SignalHandler::oneshot(
                move |s: Signal| {
                    if s.contains(Signal::SIGNALED) {
                        Observe::Yes
                    } else {
                        Observe::No
                    }
                },
                move |_| {
                    crate::wake_diag::log_wake_fire();
                    waker.wake_by_ref()
                },
            );
            let id = handler.id();
            if let Err(e) = self.event.try_add_signal_callback(handler) {
                // Do not record a refused registration as registered: the
                // waiter would never be woken.
                return Poll::Ready(Err(e));
            }
            self.callback_id = Some(id);
        }
        Poll::Pending
    }
}

impl Drop for WaitEventFuture<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.callback_id.take() {
            self.event.remove_signal_callback(id);
        }
    }
}

mod event_interrupt;
mod msi_interrupt;
mod virtual_interrupt;

trait InterruptTrait: Sync + Send {
    /// Mask the interrupt. Errors propagate to the syscall boundary
    /// (#538 (b)): a hardware mask failure is a kernel-internal error,
    /// not a reason to panic.
    fn mask(&self) -> ZxResult;
    /// Unmask the interrupt. Same error contract as [`mask`].
    fn unmask(&self) -> ZxResult;
    /// Register the interrupt to the given handler.
    fn register_handler(&self, handler: Box<dyn Fn() + Send + Sync>) -> ZxResult;
    /// Unregister the interrupt to the given handler.
    fn unregister_handler(&self) -> ZxResult;
    /// Configure the trigger mode and polarity of the underlying line
    /// after registration. Physical interrupts program the controller
    /// (IOAPIC redirection entry / GIC config); virtual ones no-op.
    /// Called between `register_handler` and `unmask` so the line is
    /// never unmasked in the wrong mode.
    fn configure(
        &self,
        _tm: hal::scheme::irq::IrqTriggerMode,
        _pol: hal::scheme::irq::IrqPolarity,
    ) -> ZxResult {
        Ok(())
    }
}

impl_kobject!(Interrupt
    fn on_zero_handles(&self) {
        // When the last handle is closed, destroy the interrupt.
        // This cancels any pending zx_interrupt_wait on a worker thread,
        // matching Fuchsia's InterruptDispatcher::on_zero_handles().
        let _ = self.destroy();
        // Invoke the on-close callback (e.g., release MSI vector).
        if let Some(cb) = self.on_close.lock().take() {
            cb();
        }
    }
);

/// Interrupts - Usermode I/O interrupt delivery.
///
/// ## SYNOPSIS
///
/// Interrupt objects allow userspace to create, signal, and wait on hardware interrupts.
pub struct Interrupt {
    base: KObjectBase,
    has_vcpu: bool,
    flags: InterruptFlags,
    inner: IrqLock<InterruptInner>,
    trait_: Box<dyn InterruptTrait>,
    /// Internal event used to wake `wait()` without affecting observable
    /// signal state. Uses `SIGNALED` (bit 3) as the wakeup signal.
    wait_event: KObjectBase,
    /// Optional callback invoked when the last handle is closed.
    /// Used by MSI interrupts to release the vector in the MsiAllocation.
    on_close: IrqLock<Option<Box<dyn FnOnce() + Send + Sync>>>,
    /// #523/#943/#C5: weak self-reference for the deferred delivery
    /// drain — the IRQ-context handler defers port pushes and signal
    /// wakes to task context; the drain re-acquires the interrupt via
    /// this weak ref (dropping the packet if destroyed meanwhile).
    /// IrqLock for interior mutability: the weak ref is set right
    /// after construction (Arc::get_mut is unavailable once a Weak
    /// exists — the weak count blocks it).
    weak_self: IrqLock<Weak<Interrupt>>,
    /// #967: true only after the constructor completed registration
    /// AND configuration/unmask. `destroy()` tears down the
    /// controller registration only when this is set: a constructor
    /// that fails partway (e.g. the GIC vector-0 allocate form then
    /// rejecting ActiveLow) must not run the Drop teardown against
    /// its stale/requested vector — that could unregister another
    /// dispatcher's slot (the #949 pattern). Previously a strong
    /// handler capture accidentally suppressed the teardown by
    /// leaking the object; the weak capture (the reentrant-lock fix)
    /// makes the teardown run, so the guard is explicit now.
    registered: AtomicBool,
}

#[derive(Default)]
struct InterruptInner {
    state: InterruptState,
    port: Option<Arc<Port>>,
    key: u64,
    /// Pending timestamp for re-trigger coalescing. When a second trigger
    /// arrives while in NeedAck state, this records the timestamp to be
    /// delivered on the next ack().
    timestamp: i64,
    defer_unmask: bool,
    packet_id: u64,
    /// The original trigger timestamp, preserved across unbind/rebind so
    /// it can be re-queued to a new port.
    trigger_timestamp: i64,
    /// Ownership token for `InterruptState::Waiting`: the wait that most
    /// recently parked. A `ResetWaitingOnDrop` guard resets the state only
    /// if this still matches its own token, so a stale guard cannot clear a
    /// later wait's state.
    wait_token: u64,
    /// #1052: the timestamp of the most recently DELIVERED trigger (pushed
    /// to the port, or consumed by ack()'s re-trigger). A deferred record
    /// carries the shared coalesced timestamp captured at IRQ time; when
    /// the drain reaches it in NeedAck state, the record is a duplicate if
    /// its timestamp equals this value (the generation was already
    /// delivered), and a genuinely pending trigger otherwise. The latter
    /// must be restored for ack()'s re-trigger path — dropping it
    /// evaporates a hardware completion and leaves the line masked
    /// (the pre-#1050 lost-wake stall).
    last_delivered_ts: i64,
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        // Unregister from the global wake source registry.
        unregister_wake_source(self.base.id);
        // Ignore errors during cleanup — the interrupt may already
        // be destroyed or in an inconsistent state.
        let _ = self.destroy();
    }
}

/// Restores `Idle` if a `wait()` future is dropped while it still holds the
/// `Waiting` state.
///
/// A blocking `zx_interrupt_wait` can be aborted before it consumes a
/// trigger — thread kill (`blocking_run_uninterruptible`'s killer channel),
/// or a suspension-induced `INTERNAL_INTR_RETRY` that retries the syscall.
/// The future is then dropped without the state transition that the normal
/// exit paths perform, leaving the interrupt permanently `Waiting`; every
/// later wait sees `Waiting` and returns `BAD_STATE`. Observed with the AHCI
/// driver's IRQ loop on zCore (#523 D2).
/// Monotonic token source for `InterruptState::Waiting` ownership. Each park
/// claims a fresh token; a stale guard (from a superseded wait) must not
/// clear a later wait's `Waiting` state.
static NEXT_WAIT_TOKEN: AtomicU64 = AtomicU64::new(1);

struct ResetWaitingOnDrop(Arc<Interrupt>, u64);

impl Drop for ResetWaitingOnDrop {
    fn drop(&mut self) {
        let mut inner = self.0.inner.lock();
        // Only reset if WE are still the parked wait (same token). If a
        // later wait has since parked (new token), leave its state alone.
        if inner.state == InterruptState::Waiting && inner.wait_token == self.1 {
            inner.state = InterruptState::Idle;
        }
    }
}

impl Interrupt {
    /// Create a new virtual interrupt.
    ///
    /// Virtual interrupts start in the UNTRIGGERED state with
    /// `INTERRUPT_SIGNAL` asserted (= `ZX_VIRTUAL_INTERRUPT_UNTRIGGERED`).
    pub fn new_virtual() -> Arc<Self> {
        Self::new_virtual_inner(false)
    }

    /// Create a new virtual interrupt that is also a wake vector.
    pub fn new_virtual_wake() -> Arc<Self> {
        Self::new_virtual_inner(true)
    }

    /// Set a callback invoked when the last handle is closed.
    /// Used by MSI interrupts to release the vector in the MsiAllocation.
    pub fn set_on_close(&self, cb: impl FnOnce() + Send + Sync + 'static) {
        *self.on_close.lock() = Some(Box::new(cb));
    }

    fn new_virtual_inner(is_wake: bool) -> Arc<Self> {
        let base = KObjectBase::new();
        // Assert UNTRIGGERED signal immediately after creation.
        base.signal_set(Signal::INTERRUPT_SIGNAL);
        let mut flags = InterruptFlags::VIRTUAL;
        if is_wake {
            flags |= InterruptFlags::WAKE_VECTOR;
        }
        let interrupt = Arc::new(Interrupt {
            base,
            has_vcpu: false,
            flags,
            inner: Default::default(),
            trait_: VirtualInterrupt::new(),
            wait_event: KObjectBase::new(),
            on_close: IrqLock::new(None),
            registered: AtomicBool::new(false),
            weak_self: IrqLock::new(Weak::new()),
        });
        // Set the weak self-ref now that the Arc exists (interior
        // mutability — Arc::get_mut is blocked by the weak count).
        *interrupt.weak_self.lock() = Arc::downgrade(&interrupt);
        // Virtual interrupts have no controller registration; mark
        // complete so destroy() behaves as before.
        interrupt.registered.store(true, Ordering::Release);
        interrupt
    }

    /// Create a new MSI interrupt backed by a vector from an
    /// allocated MSI block (`zx_msi_allocate` → `zx_msi_create`).
    ///
    /// The device delivers MSIs straight to a Local APIC vector, so
    /// the handler is registered at the block's vector
    /// (`block.start + msi_id`) rather than through an IOAPIC GSI.
    /// Delivery runs through `handle_interrupt` — the deferred-drain
    /// path — so both port-bound and `zx_interrupt_wait` consumers
    /// work, exactly like physical line interrupts.
    pub fn new_msi(block: core::ops::Range<usize>, msi_id: usize) -> ZxResult<Arc<Self>> {
        let interrupt = Arc::new(Interrupt {
            base: KObjectBase::new(),
            has_vcpu: false,
            flags: InterruptFlags::empty(),
            inner: Default::default(),
            trait_: MsiInterrupt::new(block, msi_id),
            wait_event: KObjectBase::new(),
            on_close: IrqLock::new(None),
            registered: AtomicBool::new(false),
            weak_self: IrqLock::new(Weak::new()),
        });
        *interrupt.weak_self.lock() = Arc::downgrade(&interrupt);
        // Register FIRST (an unregistered vector would silently drop
        // every MSI the device sends). The closure runs in IRQ
        // context — handle_interrupt defers the port push / wake to
        // task context (#523/#943/#C5).
        //
        // #967: the closure holds a WEAK reference, never a strong
        // Arc. A strong self-reference keeps the dispatcher alive
        // past its last handle, and — worse — when the IRQ manager
        // clears/replaces its table entry (destroy/unregister) the
        // strong Arc drop runs Interrupt::drop -> destroy ->
        // unregister_irq_handler -> Apic::unregister ->
        // manager_ioapic.lock() while that same manager lock is
        // already held by this CPU: the [spin-reenter] livelock
        // behind Resource.PcInterruptVectorPoolLeak (every other
        // CPU then piles up behind the wedged one).
        let interrupt_weak = interrupt.weak_self.lock().clone();
        interrupt.trait_.register_handler(Box::new(move || {
            if let Some(interrupt) = interrupt_weak.upgrade() {
                interrupt.handle_interrupt();
            }
        }))?;
        interrupt.registered.store(true, Ordering::Release);
        Ok(interrupt)
    }

    /// Create a new physical interrupt.
    pub fn new_physical(vector: usize, options: InterruptOptions) -> ZxResult<Arc<Self>> {
        let mode = options.to_mode();
        // ZX_INTERRUPT_MODE_EDGE_BOTH is GPIO-only (Zircon rejects it
        // here too); the other four hardware modes are supported and
        // programmed into the controller below. MODE_DEFAULT keeps
        // the line's boot/firmware configuration (no configure call).
        if mode == InterruptOptions::MODE_EDGE_BOTH {
            return Err(ZxError::NOT_SUPPORTED);
        }
        if options.contains(InterruptOptions::REMAP_IRQ) {
            warn!("Skip Interrupt.Remap");
        }
        // The (trigger, polarity) pair the controller gets programmed
        // with; DEFAULT defers to the existing configuration.
        let hw_mode = match mode {
            InterruptOptions::MODE_DEFAULT => None,
            InterruptOptions::MODE_EDGE_LOW => Some((
                hal::scheme::irq::IrqTriggerMode::Edge,
                hal::scheme::irq::IrqPolarity::ActiveLow,
            )),
            InterruptOptions::MODE_EDGE_HIGH => Some((
                hal::scheme::irq::IrqTriggerMode::Edge,
                hal::scheme::irq::IrqPolarity::ActiveHigh,
            )),
            InterruptOptions::MODE_LEVEL_LOW => Some((
                hal::scheme::irq::IrqTriggerMode::Level,
                hal::scheme::irq::IrqPolarity::ActiveLow,
            )),
            InterruptOptions::MODE_LEVEL_HIGH => Some((
                hal::scheme::irq::IrqTriggerMode::Level,
                hal::scheme::irq::IrqPolarity::ActiveHigh,
            )),
            _ => return Err(ZxError::NOT_SUPPORTED),
        };
        // Zircon's InterruptEventDispatcher forces auto-unmask-pre-wait
        // and mask-post-wait for level-triggered lines
        // (interrupt_event_dispatcher.cc: if tm == LEVEL ->
        // INTERRUPT_UNMASK_PREWAIT | INTERRUPT_MASK_POSTWAIT).
        // Without this a level-sensitive line (PCI INTx, etc.) is never
        // masked in IRQ context: the GIC re-delivers it immediately and
        // the deferred-delivery queue grows until the kernel OOMs
        // (#523 aarch64 D2: virtio-block legacy INTx on IRQ 36).
        let mut flags = InterruptFlags::empty();
        if matches!(
            mode,
            InterruptOptions::MODE_LEVEL_LOW | InterruptOptions::MODE_LEVEL_HIGH
        ) {
            flags |= InterruptFlags::MASK_POSTWAIT | InterruptFlags::UNMASK_PREWAIT;
        }
        let interrupt = Arc::new(Interrupt {
            base: KObjectBase::new(),
            has_vcpu: false,
            flags,
            inner: Default::default(),
            trait_: EventInterrupt::new(vector),
            wait_event: KObjectBase::new(),
            on_close: IrqLock::new(None),
            registered: AtomicBool::new(false),
            weak_self: IrqLock::new(Weak::new()),
        });
        // Weak self-ref for the deferred delivery drain (interior
        // mutability — Arc::get_mut is blocked by the weak count).
        *interrupt.weak_self.lock() = Arc::downgrade(&interrupt);
        // Register FIRST, configure AFTER (#943/#C5): a registration
        // on a line already owned by a kernel device (the boot UART
        // on IRQ4, the APIC timer vector, …) fails here with ZERO
        // side effects on the interrupt controller. The previous
        // order configured the line BEFORE discovering the
        // registration would fail — leaving a kernel-owned line
        // reprogrammed to the REQUESTER's trigger mode. Concretely:
        // the userspace uart16550 driver's failed
        // zx_interrupt_create(COM1, EDGE_LOW) reprogrammed the
        // kernel's edge-HIGH UART line to edge-low, after which the
        // UART's interrupts never fired again — the kernel console's
        // RX (console.cm's serial console stdin) died silently.
        // Real Zircon rejects the create without touching the line.
        // #967: WEAK reference, never a strong Arc — see new_msi.
        let interrupt_weak = interrupt.weak_self.lock().clone();
        interrupt.trait_.register_handler(Box::new(move || {
            if let Some(interrupt) = interrupt_weak.upgrade() {
                interrupt.handle_interrupt();
            }
        }))?;
        // The line is ours now. Quiesce it before reprogramming the
        // mode so it cannot fire between configure and unmask with
        // the old mode's semantics (#949: a level-low PCI GSI
        // briefly treated as edge-high can latch the IOAPIC input).
        if let Err(e) = interrupt.trait_.mask() {
            // Mask failed (kernel-internal per #538(b)) — unwind the
            // registration this call just made before returning.
            // (Vector-0 allocate caveat below also applies.)
            if vector != 0 {
                interrupt.trait_.unregister_handler()?;
            }
            return Err(e);
        }
        if let Some((tm, pol)) = hw_mode {
            if let Err(e) = interrupt.trait_.configure(tm, pol) {
                // Configure failed: unwind OUR registration. For an
                // explicitly-requested vector the slot is provably
                // ours. For the vector-0 "allocate" form, the
                // allocated number is not written back to the
                // interrupt's vector field — unregistering by the
                // stale 0 could hit an unrelated handler (#949
                // pattern) — so leak the slot instead (a rare error
                // path; a leaked slot is recoverable, corruption is
                // not).
                if vector != 0 {
                    interrupt.trait_.unregister_handler()?;
                }
                return Err(e);
            }
        }
        interrupt.trait_.unmask()?;
        interrupt.registered.store(true, Ordering::Release);
        Ok(interrupt)
    }

    /// #1032 test API: simulate the hardware IRQ-context handler
    /// firing this interrupt — what the registered closure does from
    /// IRQ context. Userspace `trigger()` pushes the port packet
    /// SYNCHRONOUSLY; the hardware path DEFERS the push to
    /// `drain_deferred_interrupts` (IRQ context cannot take the port
    /// lock). This exercises that deferred delivery path from task
    /// context.
    pub fn simulate_hardware_interrupt(&self) {
        self.handle_interrupt();
    }

    /// Bind the interrupt object to a port.
    pub fn bind(&self, port: &Arc<Port>, key: u64) -> ZxResult {
        let mut inner = self.inner.lock();
        match inner.state {
            InterruptState::Destroy => return Err(ZxError::CANCELED),
            InterruptState::Waiting => return Err(ZxError::BAD_STATE),
            _ => (),
        }
        if inner.port.is_some() || self.has_vcpu {
            return Err(ZxError::ALREADY_BOUND);
        }
        if self
            .flags
            .contains(InterruptFlags::UNMASK_PREWAIT_UNLOCKED | InterruptFlags::MASK_POSTWAIT)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        inner.port = Some(port.clone());
        inner.key = key;
        if inner.state == InterruptState::Triggered {
            // Use trigger_timestamp which survives unbind (inner.timestamp
            // may have been cleared when the original packet was sent).
            let ts = if inner.trigger_timestamp != 0 {
                inner.trigger_timestamp
            } else {
                inner.timestamp
            };
            inner.packet_id = port.as_ref().push_interrupt(ts, inner.key);
            inner.last_delivered_ts = ts;
            inner.timestamp = 0;
            inner.state = InterruptState::NeedAck;
            // Clear UNTRIGGERED signal.
            if self.flags.contains(InterruptFlags::VIRTUAL) {
                self.base.signal_clear(Signal::INTERRUPT_SIGNAL);
            }
        }
        Ok(())
    }

    /// Unbind the interrupt object from a port.
    ///
    /// Unbinding the port removes previously queued packets to the port.
    /// The triggered/NeedAck state is preserved so that a subsequent rebind
    /// will re-queue the packet to the new port.
    pub fn unbind(&self, port: &Arc<Port>) -> ZxResult {
        let mut inner = self.inner.lock();
        if inner.port.is_none() || inner.port.as_ref().unwrap().id() != port.id() {
            return Err(ZxError::NOT_FOUND);
        }
        if inner.state == InterruptState::Destroy {
            return Err(ZxError::CANCELED);
        }
        let was_queued = port.remove_interrupt(inner.packet_id);
        inner.port = None;
        inner.key = 0;
        // If the packet was still in the queue (not yet consumed by the user),
        // map NeedAck → Triggered so bind() will re-queue it to the new port.
        // If the packet was already consumed, keep NeedAck — the user still
        // needs to ack() before the interrupt can re-trigger.
        if inner.state == InterruptState::NeedAck && was_queued {
            inner.state = InterruptState::Triggered;
        }
        Ok(())
    }

    /// Triggers a virtual interrupt object.
    ///
    /// If the interrupt is already in NeedAck state with a port bound, the
    /// timestamp is recorded as pending but no second packet is queued.
    /// The pending timestamp will be delivered when `ack()` is called.
    pub fn trigger(&self, timestamp: i64) -> ZxResult {
        if !self.flags.contains(InterruptFlags::VIRTUAL) {
            return Err(ZxError::BAD_STATE);
        }
        let mut inner = self.inner.lock();
        if inner.state == InterruptState::Destroy {
            return Err(ZxError::CANCELED);
        }
        // Only record the timestamp if this is the first signal since we
        // started waiting (matches Fuchsia: `if (!timestamp_) timestamp_ = ts`)
        if inner.timestamp == 0 {
            inner.timestamp = timestamp;
        }
        if inner.state == InterruptState::NeedAck && inner.port.is_some() {
            // Coalesce: the pending timestamp is already recorded above.
            // No second packet is queued; it will be sent on ack().
            // Clear UNTRIGGERED since we are (still) triggered.
            if self.flags.contains(InterruptFlags::VIRTUAL) {
                self.base.signal_clear(Signal::INTERRUPT_SIGNAL);
            }
            return Ok(());
        }
        // Save the trigger timestamp for rebind scenarios.
        inner.trigger_timestamp = timestamp;
        if let Some(port) = &inner.port {
            inner.packet_id = port.push_interrupt(timestamp, inner.key);
            inner.last_delivered_ts = timestamp;
            if self.flags.contains(InterruptFlags::MASK_POSTWAIT) {
                self.trait_.mask()?;
            }
            inner.timestamp = 0;
            inner.state = InterruptState::NeedAck;
        } else {
            // No port: wake the wait() via the internal event.
            if inner.state != InterruptState::NeedAck {
                inner.state = InterruptState::Triggered;
            }
            self.wait_event.signal_set(Signal::SIGNALED);
        }
        // For virtual interrupts, clear UNTRIGGERED — we are now triggered.
        if self.flags.contains(InterruptFlags::VIRTUAL) {
            self.base.signal_clear(Signal::INTERRUPT_SIGNAL);
        }
        Ok(())
    }

    /// Acknowledge the interrupt and re-arm it.
    ///
    /// Returns `BAD_STATE` if no port is bound, or if the interrupt packet
    /// has not yet been consumed from the port.
    /// Acknowledge a port-bound interrupt.
    ///
    /// Returns `Ok(true)` if a pending re-trigger was consumed (the interrupt
    /// immediately re-enters NeedAck state and a new port packet is queued).
    /// Returns `Ok(false)` when the interrupt transitions to Idle.
    pub fn ack(&self) -> ZxResult<bool> {
        let mut inner = self.inner.lock();
        if inner.port.is_none() {
            return Err(ZxError::BAD_STATE);
        }
        if inner.state == InterruptState::Destroy {
            return Err(ZxError::CANCELED);
        }
        let mut re_triggered = false;
        if inner.state == InterruptState::NeedAck {
            // Check packet consumption before any side effects.
            // Fuchsia's SendPacketLocked returns false (→ BAD_STATE) when
            // the packet is still in the port queue (InContainer).
            if inner
                .port
                .as_ref()
                .unwrap()
                .is_interrupt_packet_queued(inner.packet_id)
            {
                return Err(ZxError::BAD_STATE);
            }

            // Packet was consumed — safe to proceed with side effects.
            if self.flags.contains(InterruptFlags::UNMASK_PREWAIT) {
                self.trait_.unmask()?;
            } else if self.flags.contains(InterruptFlags::UNMASK_PREWAIT_UNLOCKED) {
                inner.defer_unmask = true;
            }
            if inner.timestamp > 0 {
                // Queue the pending re-trigger packet.
                inner.packet_id = inner
                    .port
                    .as_ref()
                    .unwrap()
                    .push_interrupt(inner.timestamp, inner.key);
                inner.last_delivered_ts = inner.timestamp;
                if self.flags.contains(InterruptFlags::MASK_POSTWAIT) {
                    self.trait_.mask()?;
                }
                inner.timestamp = 0;
                // Assert UNTRIGGERED then immediately clear it (strobe).
                // This satisfies any async waiters watching for UNTRIGGERED.
                if self.flags.contains(InterruptFlags::VIRTUAL) {
                    self.base.signal_set(Signal::INTERRUPT_SIGNAL);
                    self.base.signal_clear(Signal::INTERRUPT_SIGNAL);
                }
                // State stays NeedAck (re-triggered).
                re_triggered = true;
            } else {
                inner.state = InterruptState::Idle;
                // Assert UNTRIGGERED signal — interrupt is now idle.
                if self.flags.contains(InterruptFlags::VIRTUAL) {
                    self.base.signal_set(Signal::INTERRUPT_SIGNAL);
                }
            }
        }
        if inner.defer_unmask {
            self.trait_.unmask()?;
        }
        Ok(re_triggered)
    }

    /// Destroy the interrupt.
    ///
    /// Asserts UNTRIGGERED signal for virtual interrupts so that waiters
    /// are not stuck waiting on a destroyed interrupt.
    pub fn destroy(&self) -> ZxResult {
        // #967: tear down the controller registration only for a
        // COMPLETED construction. A constructor that fails partway
        // (mask/configure rejected) returns Err with the object
        // unregistered-but-tracked; running the Drop teardown against
        // its requested (possibly stale, e.g. vector-0 allocate)
        // vector could unregister another dispatcher's slot.
        if self.registered.load(Ordering::Acquire) {
            self.trait_.mask()?;
            self.trait_.unregister_handler()?;
        }
        let mut inner = self.inner.lock();
        let result = if let Some(port) = &inner.port {
            let in_queue = port.remove_interrupt(inner.packet_id);
            match inner.state {
                InterruptState::NeedAck => {
                    inner.state = InterruptState::Destroy;
                    if !in_queue {
                        Err(ZxError::NOT_FOUND)
                    } else {
                        Ok(())
                    }
                }
                InterruptState::Idle | InterruptState::Triggered => {
                    // Triggered with a bound port means a delivery is
                    // deferred (not yet in the port). Destroy must stop it
                    // from being delivered later.
                    inner.state = InterruptState::Destroy;
                    Ok(())
                }
                _ => Ok(()),
            }
        } else {
            inner.state = InterruptState::Destroy;
            // Wake any thread blocked in wait() via the internal event.
            self.wait_event.signal_set(Signal::SIGNALED);
            Ok(())
        };
        // For virtual interrupts, assert UNTRIGGERED (= INTERRUPT_SIGNAL).
        if self.flags.contains(InterruptFlags::VIRTUAL) {
            self.base.signal_set(Signal::INTERRUPT_SIGNAL);
        }
        result
    }

    /// Wait until the interrupt is triggered.
    ///
    /// Uses an internal `wait_event` object for blocking, separate from the
    /// observable `base` signals. This prevents the internal wake mechanism
    /// from interfering with `INTERRUPT_SIGNAL` (bit 4) which carries the
    /// UNTRIGGERED semantic for virtual interrupts.
    pub async fn wait(self: &Arc<Self>) -> ZxResult<i64> {
        let mut defer_unmask = false;
        let is_wake = self.flags.contains(InterruptFlags::WAKE_VECTOR);
        // Use the wait_event for blocking, NOT the base object.

        loop {
            let wait_token;
            {
                let mut inner = self.inner.lock();
                if inner.port.is_some() || self.has_vcpu {
                    return Err(ZxError::BAD_STATE);
                }
                match inner.state {
                    InterruptState::Destroy => return Err(ZxError::CANCELED),
                    InterruptState::Triggered => {
                        inner.state = InterruptState::NeedAck;
                        // Use trigger_timestamp if timestamp was cleared
                        // (e.g., after trigger-with-port then unbind).
                        let timestamp = if inner.timestamp != 0 {
                            inner.timestamp
                        } else {
                            inner.trigger_timestamp
                        };
                        inner.timestamp = 0;
                        inner.last_delivered_ts = timestamp;
                        self.wait_event.signal_clear(Signal::SIGNALED);
                        return Ok(timestamp);
                    }
                    InterruptState::NeedAck => {
                        // If there's a pending re-trigger (timestamp > 0),
                        // consume it immediately without blocking (matches
                        // Fuchsia BeginWaitForInterrupt lines 79-89).
                        // Wake vector: ack with RemainSignaled.
                        if inner.timestamp > 0 {
                            if is_wake {
                                let now = hal_impl::timer::timer_now().as_nanos() as u64;
                                wake_source_ack_remain_signaled(self.id(), now);
                            }
                            let timestamp = inner.timestamp;
                            inner.timestamp = 0;
                            inner.last_delivered_ts = timestamp;
                            self.wait_event.signal_clear(Signal::SIGNALED);
                            return Ok(timestamp);
                        }
                        // No pending re-trigger: ack with ClearSignaled.
                        if is_wake {
                            let now = hal_impl::timer::timer_now().as_nanos() as u64;
                            wake_source_acked(self.id(), now);
                        }
                        if self.flags.contains(InterruptFlags::UNMASK_PREWAIT) {
                            self.trait_.unmask()?;
                        } else if self.flags.contains(InterruptFlags::UNMASK_PREWAIT_UNLOCKED) {
                            defer_unmask = true;
                        }
                    }
                    InterruptState::Idle => (),
                    _ => return Err(ZxError::BAD_STATE),
                }
                inner.state = InterruptState::Waiting;
                // Claim ownership of the Waiting state with a unique token.
                inner.wait_token = NEXT_WAIT_TOKEN.fetch_add(1, Ordering::Relaxed);
                wait_token = inner.wait_token;
                // For virtual interrupts, assert UNTRIGGERED when entering wait
                // (matches Fuchsia: UpdateStateLocked(0, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED))
                if self.flags.contains(InterruptFlags::VIRTUAL) {
                    self.base.signal_set(Signal::INTERRUPT_SIGNAL);
                }
                // Clear the internal wakeup signal before blocking.
                self.wait_event.signal_clear(Signal::SIGNALED);
            }
            // If this future is dropped mid-wait (canceled syscall / retry),
            // restore Idle instead of leaving the interrupt stuck Waiting.
            // The token scopes the reset to OUR park.
            let _reset_on_drop = ResetWaitingOnDrop(self.clone(), wait_token);
            if defer_unmask {
                self.trait_.unmask()?;
            }
            // Block on the internal wait_event, not the base signals.
            WaitEventFuture::new(&self.wait_event).await?;
        }
    }

    fn handle_interrupt(&self) {
        // #523/#943/#C5: this runs in IRQ context (the hardware IRQ
        // dispatch chain). The port push + signal_set + wake chain
        // below walks SIX locks with heap allocations (Port IrqLock →
        // KObjectBase IrqLock → callbacks → WakerTarget spin::Mutex →
        // IPI → LOCAL_APIC) — the audit's "chain A". Two hazards:
        // (a) any same-CPU contention on the non-IRQ-disabling
        // spin::Mutex wedges this CPU forever; (b) the wake chain
        // (signal → waker → IPI) is exactly the path #523 found
        // unreliable from IRQ context for the timer — packets queue
        // but the parked waiter's wake never lands (the observed
        // dead-keyboard signature: the EventInterrupt closure fires
        // 1:1 with scancodes, port packets are queued, and the
        // driver's PORT_WAIT never returns).
        //
        // Deferral (the #523 timer pattern, generalized): IRQ context
        // only masks the line and records the timestamp; the port
        // push + signal run from the executor loop's deferred drain
        // in TASK context, where the wake chain works. Latency: the
        // drain runs every executor iteration or within one timer
        // tick (10ms) on an idle CPU.
        let mut inner = self.inner.lock();
        if self.flags.contains(InterruptFlags::MASK_POSTWAIT) {
            // #538: IRQ-context callback — no syscall boundary to
            // return an error to; log and continue.
            if let Err(e) = self.trait_.mask() {
                error!("[interrupt] mask failed in IRQ context: {:?}", e);
            }
        }
        if inner.timestamp == 0 {
            inner.timestamp = hal_impl::timer::timer_now().as_nanos() as i64;
        }
        inner.trigger_timestamp = inner.timestamp;
        match &inner.port {
            Some(_) => {
                if inner.state != InterruptState::NeedAck {
                    // Defer the port push + state transition to task
                    // context. Only the timestamp is captured; the drain
                    // re-reads the currently bound port and key so a
                    // rebind between deferral and drain delivers to the
                    // right port (and a destroy drops the delivery).
                    defer_interrupt_delivery(self.weak_self.lock().clone(), inner.timestamp);
                }
            }
            None => {
                // Wake wait() via the internal event — also deferred
                // (the signal chain is the same IRQ-context hazard).
                defer_interrupt_signal(self.weak_self.lock().clone());
                inner.state = InterruptState::Triggered;
            }
        }
    }
}

// ── Deferred interrupt delivery (#523/#943/#C5) ────────────────────

/// A deferred port delivery: the packet push + state transition that
/// must run in task context (see handle_interrupt).
struct DeferredDelivery {
    interrupt: Weak<Interrupt>,
    timestamp: i64,
}

/// A deferred internal-event signal (the wait() wake path).
struct DeferredSignal {
    interrupt: Weak<Interrupt>,
}

static DEFERRED_DELIVERIES: IrqLock<Vec<DeferredDelivery>> = IrqLock::new(Vec::new());
static DEFERRED_SIGNALS: IrqLock<Vec<DeferredSignal>> = IrqLock::new(Vec::new());

fn defer_interrupt_delivery(interrupt: Weak<Interrupt>, timestamp: i64) {
    let mut queue = DEFERRED_DELIVERIES.lock();
    // Coalesce: multiple triggers that arrive before the drain share one
    // `inner.timestamp`, so at most one delivery per (interrupt, timestamp)
    // is needed. Without this, a contended retry for one copy could replay
    // the packet after another copy was delivered and acked (returning the
    // interrupt to Idle).
    if queue
        .iter()
        .any(|d| d.timestamp == timestamp && Weak::ptr_eq(&d.interrupt, &interrupt))
    {
        return;
    }
    queue.push(DeferredDelivery {
        interrupt,
        timestamp,
    });
}

fn defer_interrupt_signal(interrupt: Weak<Interrupt>) {
    DEFERRED_SIGNALS.lock().push(DeferredSignal { interrupt });
}

/// Apply one deferred delivery to `interrupt`.
///
/// Delivers to the port *currently* bound (a rebind between deferral and
/// drain must route the pending trigger to the new port), or, if unbound,
/// records the trigger as `Triggered` so a later `bind()` queues it.
/// Returns `false` when `push` reports contention so the caller can retry;
/// returns `true` when the delivery was consumed (including when it was
/// dropped because the interrupt was destroyed or already `NeedAck`).
/// Callback used by [`apply_deferred_delivery`]: pushes an interrupt packet
/// for `(timestamp, key)` and returns its id, or `None` on lock contention.
type PushInterruptFn<'a> = dyn FnMut(&Arc<Port>, i64, u64) -> Option<u64> + 'a;

fn apply_deferred_delivery(
    interrupt: &Arc<Interrupt>,
    timestamp: i64,
    push: &mut PushInterruptFn<'_>,
) -> bool {
    let mut inner = interrupt.inner.lock();
    if matches!(inner.state, InterruptState::Destroy) {
        return true;
    }
    if matches!(inner.state, InterruptState::NeedAck) {
        // #1050/#1052 (per the #1050 review): a packet is already queued,
        // so this record is superseded IF its generation was already
        // delivered — by a prior record's apply, ack()'s re-trigger, or a
        // wait() consumption — all of which stamp `last_delivered_ts`.
        // Timestamps are monotonic, so "older or equal" means delivered or
        // superseded; restoring one would double-deliver via ack()'s
        // re-trigger. But a record with a STRICTLY NEWER generation was
        // never delivered (two IRQs coalesced the shared `inner.timestamp`;
        // the later trigger never made it into a packet) and MUST be
        // restored — dropping it evaporates the completion and the masked
        // line never re-arms (the stall a hardcoded drop produces).
        if timestamp > inner.last_delivered_ts {
            if inner.timestamp == 0 {
                inner.timestamp = timestamp;
            }
            inner.trigger_timestamp = timestamp;
        }
        return true;
    }
    let Some(port) = inner.port.clone() else {
        // No port bound right now (unbound after the trigger, before the
        // drain). Preserve the pending trigger as Triggered so a later
        // bind() queues it; unbind leaves an Idle interrupt Idle.
        if inner.timestamp == 0 {
            inner.timestamp = timestamp;
        }
        inner.trigger_timestamp = timestamp;
        inner.state = InterruptState::Triggered;
        // A waiter may have parked after unbind(); wake it so it observes
        // the preserved trigger (destroy() does the same under this lock).
        interrupt.wait_event.signal_set(Signal::SIGNALED);
        return true;
    };
    let key = inner.key;
    let Some(pid) = push(&port, timestamp, key) else {
        return false; // contended — retry next pass
    };
    inner.packet_id = pid;
    inner.last_delivered_ts = timestamp;
    // The level line is already masked in IRQ context by handle_interrupt
    // (MASK_POSTWAIT). Masking again here would need a second unmask that
    // never happens: ack() unmasks once. (#523 aarch64 D2.)
    inner.timestamp = 0;
    inner.state = InterruptState::NeedAck;
    true
}

/// Drain the deferred interrupt deliveries. Runs in task context
/// (the executor loop's deferred-drain hook — see the kernel's
/// `set_deferred_drain_fn`). Applies the port push + state
/// transition + signal that IRQ context deferred.
pub fn drain_deferred_interrupts() {
    let deliveries: Vec<_> = core::mem::take(&mut *DEFERRED_DELIVERIES.lock());
    let signals: Vec<_> = core::mem::take(&mut *DEFERRED_SIGNALS.lock());
    for d in deliveries {
        let Some(interrupt) = d.interrupt.upgrade() else {
            continue; // the interrupt was destroyed — drop the packet
        };
        let mut push =
            |port: &Arc<Port>, timestamp: i64, key: u64| port.try_push_interrupt(timestamp, key);
        if !apply_deferred_delivery(&interrupt, d.timestamp, &mut push) {
            // Port lock contended (the executor-loop drain must not spin).
            // Keep the timestamp-only delivery for the next pass.
            DEFERRED_DELIVERIES.lock().push(d);
        }
    }
    for s in signals {
        let Some(interrupt) = s.interrupt.upgrade() else {
            continue;
        };
        interrupt.wait_event.signal_set(Signal::SIGNALED);
    }
}

#[derive(PartialEq, Debug, Default)]
enum InterruptState {
    Waiting = 0,
    Destroy = 1,
    Triggered = 2,
    NeedAck = 3,
    #[default]
    Idle = 4,
}

bitflags! {
    /// Bits for Interrupt.flags.
    pub struct InterruptFlags: u32 {
        #[allow(clippy::identity_op)]
        /// The interrupt is virtual.
        const VIRTUAL                  = 1 << 0;
        /// The interrupt should be unmasked before waiting on the event.
        const UNMASK_PREWAIT           = 1 << 1;
        /// The same as **INTERRUPT_UNMASK_PREWAIT** except release the dispatcher
        /// spinlock before waiting.
        const UNMASK_PREWAIT_UNLOCKED  = 1 << 2;
        /// The interrupt should be masked following waiting.
        const MASK_POSTWAIT            = 1 << 4;
        /// The interrupt is a wake vector (wake source for suspend).
        const WAKE_VECTOR              = 1 << 5;
    }
}

bitflags! {
    /// Interrupt bind flags.
    pub struct InterruptOptions: u32 {
        #[allow(clippy::identity_op)]
        /// Remap interrupt request(IRQ).
        const REMAP_IRQ = 0x1;
        /// Default mode.
        const MODE_DEFAULT = 0 << 1;
        /// Falling edge triggered.
        const MODE_EDGE_LOW = 1 << 1;
        /// Rising edge triggered.
        const MODE_EDGE_HIGH = 2 << 1;
        /// Low level triggered.
        const MODE_LEVEL_LOW = 3 << 1;
        /// High level triggered.
        const MODE_LEVEL_HIGH = 4 << 1;
        /// Falling/rising edge triggered.
        const MODE_EDGE_BOTH = 5 << 1;
        /// Virtual interrupt.
        const VIRTUAL = 0x10;
        /// Wake vector — interrupt can wake from suspend.
        const WAKE_VECTOR = 0x20;
    }
}

impl InterruptOptions {
    /// Extract the mode bits.
    pub fn to_mode(self) -> Self {
        InterruptOptions::from_bits_truncate(0xe) & self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_without_port_returns_bad_state() {
        // Ack without a port bound should return BAD_STATE
        let interrupt = Interrupt::new_virtual();
        assert_eq!(interrupt.ack().unwrap_err(), ZxError::BAD_STATE);
    }

    #[test]
    fn ack_after_destroy_returns_canceled() {
        let interrupt = Interrupt::new_virtual();
        let port = Port::new(1).unwrap();
        interrupt.bind(&port, 1).unwrap();
        interrupt.trigger(100).unwrap();
        interrupt.destroy().unwrap();

        assert_eq!(interrupt.ack().unwrap_err(), ZxError::CANCELED);
    }

    #[test]
    fn dropped_wait_leaves_interrupt_reusable() {
        // #523 D2: an aborted zx_interrupt_wait (canceled / retried syscall)
        // used to leave the interrupt in `Waiting`, so the next wait returned
        // BAD_STATE. Dropping the wait future must restore Idle.
        let interrupt = Interrupt::new_virtual();
        let waker = core::task::Waker::noop();
        let mut cx = core::task::Context::from_waker(waker);

        // Park a wait (enters `Waiting`), then drop it like an aborted syscall.
        {
            let mut fut = core::pin::pin!(interrupt.wait());
            assert!(matches!(
                fut.as_mut().poll(&mut cx),
                core::task::Poll::Pending
            ));
        }

        // The next wait — before any trigger, as the AHCI IRQ loop does —
        // must park again, not return BAD_STATE for a stale `Waiting`.
        let mut fut = core::pin::pin!(interrupt.wait());
        assert!(
            matches!(fut.as_mut().poll(&mut cx), core::task::Poll::Pending),
            "wait after a dropped wait must park, not fail with BAD_STATE"
        );

        // And it must still receive the trigger.
        interrupt.trigger(123).unwrap();
        match fut.as_mut().poll(&mut cx) {
            core::task::Poll::Ready(Ok(ts)) => assert_eq!(ts, 123),
            other => panic!("wait after a dropped wait failed: {:?}", other),
        }
    }

    #[test]
    fn stale_guard_does_not_clear_another_waits_waiting() {
        // #973 review: wait A parks; a trigger lets B consume it and park
        // again; dropping A (stale guard) must NOT clear B's `Waiting`.
        let interrupt = Interrupt::new_virtual();
        let waker = core::task::Waker::noop();
        let mut cx = core::task::Context::from_waker(waker);

        // A parks.
        let mut a = alloc::boxed::Box::pin(interrupt.wait());
        assert!(matches!(
            a.as_mut().poll(&mut cx),
            core::task::Poll::Pending
        ));

        // A trigger lets B consume it — that wait completes.
        interrupt.trigger(1).unwrap();
        {
            let mut b1 = alloc::boxed::Box::pin(interrupt.wait());
            match b1.as_mut().poll(&mut cx) {
                core::task::Poll::Ready(Ok(ts)) => assert_eq!(ts, 1),
                other => panic!("B did not consume the trigger: {:?}", other),
            }
        } // b1 is complete; a new wait is a new call.

        // B parks again in a NEW wait (new token).
        let mut b = alloc::boxed::Box::pin(interrupt.wait());
        assert!(matches!(
            b.as_mut().poll(&mut cx),
            core::task::Poll::Pending
        ));

        // Dropping A must leave B's `Waiting` intact.
        drop(a);

        // A third wait therefore sees B's `Waiting` and returns BAD_STATE.
        let mut c = alloc::boxed::Box::pin(interrupt.wait());
        match c.as_mut().poll(&mut cx) {
            core::task::Poll::Ready(Err(e)) => assert_eq!(e, ZxError::BAD_STATE),
            other => panic!("third wait should see BAD_STATE, got {:?}", other),
        }

        // B still receives its own trigger.
        interrupt.trigger(2).unwrap();
        match b.as_mut().poll(&mut cx) {
            core::task::Poll::Ready(Ok(ts)) => assert_eq!(ts, 2),
            other => panic!("B did not receive its trigger: {:?}", other),
        }
    }

    #[test]
    fn dropped_wait_removes_its_signal_callback() {
        // #973 review: a cancelled wait must withdraw its oneshot observer,
        // or repeated cancellations leak callbacks up to
        // MAX_SIGNAL_CALLBACKS (after which live waits silently never
        // register/wake).
        let interrupt = Interrupt::new_virtual();
        let waker = core::task::Waker::noop();
        let mut cx = core::task::Context::from_waker(waker);
        assert_eq!(interrupt.wait_event.signal_callback_count(), 0);
        for _ in 0..10 {
            {
                let mut fut = alloc::boxed::Box::pin(interrupt.wait());
                assert!(matches!(
                    fut.as_mut().poll(&mut cx),
                    core::task::Poll::Pending
                ));
            }
            assert_eq!(
                interrupt.wait_event.signal_callback_count(),
                0,
                "a dropped wait must not leave a signal callback behind"
            );
        }
    }

    #[test]
    fn deferred_delivery_survives_unbind_and_retries_on_contention() {
        // #523 aarch64 D2: a deferred delivery must go to the port bound
        // at drain time; if the port was unbound first, the pending trigger
        // must be preserved for a later bind(); a contended push must retry.
        let interrupt = Interrupt::new_virtual();
        let a = Port::new(1).unwrap();
        interrupt.bind(&a, 7).unwrap();

        // First attempt hits port-lock contention: no packet, retry needed.
        let mut contended = |_p: &Arc<Port>, _ts: i64, _k: u64| None;
        assert!(!apply_deferred_delivery(&interrupt, 1234, &mut contended));

        // Unbind before the retry: the pending trigger must not be lost.
        interrupt.unbind(&a).unwrap();

        // Retry with no port bound preserves it as Triggered + timestamp.
        let mut real = |p: &Arc<Port>, ts: i64, k: u64| p.try_push_interrupt(ts, k);
        assert!(apply_deferred_delivery(&interrupt, 1234, &mut real));

        // A later bind() re-queues the preserved trigger to the new port.
        let b = Port::new(1).unwrap();
        interrupt.bind(&b, 99).unwrap();

        let (need_ack, pid) = {
            let inner = interrupt.inner.lock();
            (
                matches!(inner.state, InterruptState::NeedAck),
                inner.packet_id,
            )
        };
        assert!(need_ack);
        assert!(b.is_interrupt_packet_queued(pid));
    }

    #[test]
    fn deferred_delivery_wakes_waiter_after_unbind() {
        // IRQ defers -> unbind() -> wait() parks -> drain: the waiter must
        // be woken with the preserved trigger, not left pending.
        let interrupt = Interrupt::new_virtual();
        let a = Port::new(1).unwrap();
        interrupt.bind(&a, 7).unwrap();
        interrupt.unbind(&a).unwrap();

        let waker = core::task::Waker::noop();
        let mut cx = core::task::Context::from_waker(waker);
        let mut fut = core::pin::pin!(interrupt.wait());
        assert!(matches!(
            fut.as_mut().poll(&mut cx),
            core::task::Poll::Pending
        ));

        let mut real = |p: &Arc<Port>, ts: i64, k: u64| p.try_push_interrupt(ts, k);
        assert!(apply_deferred_delivery(&interrupt, 1234, &mut real));
        match fut.as_mut().poll(&mut cx) {
            core::task::Poll::Ready(Ok(ts)) => assert_eq!(ts, 1234),
            other => panic!("waiter not woken with preserved trigger: {:?}", other),
        }
    }

    #[test]
    fn deferred_delivery_coalesces_duplicate_triggers() {
        // Multiple triggers before the drain share one timestamp; without
        // coalescing, a contended retry could replay a delivered packet.
        DEFERRED_DELIVERIES.lock().clear();
        let interrupt = Interrupt::new_virtual();
        let weak = Arc::downgrade(&interrupt);
        defer_interrupt_delivery(weak.clone(), 42);
        defer_interrupt_delivery(weak.clone(), 42); // same trigger
        assert_eq!(DEFERRED_DELIVERIES.lock().len(), 1);
        defer_interrupt_delivery(weak, 43); // different trigger
        assert_eq!(DEFERRED_DELIVERIES.lock().len(), 2);
        DEFERRED_DELIVERIES.lock().clear();
    }
}

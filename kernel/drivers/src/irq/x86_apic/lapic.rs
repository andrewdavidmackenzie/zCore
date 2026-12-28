use x2apic::lapic::{
    xapic_base, LocalApic as LocalApicInner, LocalApicBuilder, TimerDivide, TimerMode,
};

use super::{consts, Phys2VirtFn};
use crate::io::RegBlock;
use core::sync::atomic::{AtomicU8, Ordering};
use hal::PhysAddr;
use lock::IrqLock;

/// Size of the xAPIC MMIO register block (one page — the base in
/// IA32_APIC_BASE is 4 KiB-aligned per the xAPIC spec).
const XAPIC_MMIO_SIZE: usize = 4096;

/// The BSP-initialized local APIC.
///
/// Guarded by an [`IrqLock`]: every access is cross-CPU exclusive
/// with interrupts masked on the acquiring CPU. The old `static mut`
/// plus `unsafe fn get() -> &'a mut` handed every caller an
/// unbounded alias — but EOI runs on every interrupt on every CPU
/// and per-CPU timer setup runs concurrently, so those aliases could
/// overlap (#926). The hardware itself is CPU-local (the xAPIC MMIO
/// base and x2APIC MSRs both address the executing CPU's APIC); the
/// lock protects the Rust object, and critical sections are
/// single-register accesses. Callers that must sequence accesses
/// across delays (INIT-SIPI-SIPI) re-acquire per access instead of
/// holding the guard.
static LOCAL_APIC: IrqLock<Option<LocalApic>> = IrqLock::new(None);

/// APIC ID of the bootstrap processor, published once by
/// [`LocalApic::init_bsp`]. `u8::MAX` means "not initialized yet".
static BSP_ID: AtomicU8 = AtomicU8::new(u8::MAX);

pub struct LocalApic {
    inner: LocalApicInner,
    /// The xAPIC MMIO register block, for [`isr_word`](Self::isr_word)
    /// in xAPIC mode. Unused while x2APIC mode is active (all
    /// registers are MSRs then); the mode is re-read from
    /// IA32_APIC_BASE on each access.
    xapic: RegBlock,
}

// SAFETY: the wrapped x2apic state is plain register data (no
// pointers, no thread-locals); every access targets the EXECUTING
// CPU's APIC (xAPIC MMIO at the shared physical base, or x2APIC
// MSRs), so moving this value between threads can never alias
// another CPU's hardware. Cross-thread access is serialized by the
// IrqLock in `LOCAL_APIC`.
unsafe impl Send for LocalApic {}

impl LocalApic {
    /// Run `f` with the exclusive local-APIC reference.
    ///
    /// Panics before [`init_bsp`](Self::init_bsp) has run (there is
    /// no APIC object to talk to). Keep `f` short — the guard masks
    /// interrupts on this CPU and makes other CPUs' APIC accesses
    /// spin; never sleep or long-poll while holding it.
    pub fn with<R>(f: impl FnOnce(&mut LocalApic) -> R) -> R {
        let mut guard = LOCAL_APIC.lock();
        f(guard
            .as_mut()
            .expect("Local APIC is not initialized by BSP"))
    }

    /// Initialize the bootstrap processor's local APIC and publish it.
    ///
    /// Safe since #926: the object lives behind an [`IrqLock`], so
    /// publishing it cannot create aliases.
    pub fn init_bsp(phys_to_virt: Phys2VirtFn) {
        // SAFETY: reads the CPU-local IA32_APIC_BASE MSR.
        let apic_base_paddr = unsafe { xapic_base() } as usize;
        let base_vaddr = phys_to_virt(PhysAddr::new(apic_base_paddr));
        // SAFETY: [base_vaddr, +4 KiB) is the xAPIC MMIO register
        // block — the IA32_APIC_BASE value is 4 KiB-aligned and mapped
        // through the board's phys_to_virt direct map (the same
        // mapping the previous raw volatile accesses used).
        let xapic = unsafe { RegBlock::new(base_vaddr, XAPIC_MMIO_SIZE) };
        let inner = LocalApicBuilder::new()
            .timer_vector(consts::X86_INT_APIC_TIMER)
            .error_vector(consts::X86_INT_APIC_ERROR)
            .spurious_vector(consts::X86_INT_APIC_SPURIOUS)
            .set_xapic_base(base_vaddr as u64)
            .build();
        let mut inner = match inner {
            Ok(apic) => apic,
            // #538: a failed local-APIC build logs and returns — the
            // system runs without this CPU's APIC (degraded, alive)
            // rather than crashing mid-boot.
            Err(err) => {
                error!("local APIC build failed: {} — skipping enable", err);
                return;
            }
        };
        // SAFETY: register accesses on a CPU-local APIC through an
        // exclusively-owned (not yet published) object.
        unsafe {
            inner.enable();
            assert!(inner.is_bsp());
            let bsp_id = (inner.id() >> 24) as u8;
            // Publish the BSP ID before the APIC object: IOAPIC
            // configuration reads it as soon as the controller is up.
            BSP_ID.store(bsp_id, Ordering::Release);
            *LOCAL_APIC.lock() = Some(LocalApic { inner, xapic });
        }
    }

    /// Enable the local APIC on this application processor.
    pub fn init_ap() {
        // SAFETY: exclusive access through the lock; `enable` writes
        // this CPU's CPU-local APIC registers.
        Self::with(|lapic| unsafe { lapic.inner.enable() });
    }

    /// The bootstrap processor's APIC ID.
    pub fn bsp_id() -> u8 {
        let id = BSP_ID.load(Ordering::Acquire);
        assert!(id != u8::MAX, "Local APIC is not initialized by BSP");
        id
    }

    /// Read one of this CPU's local APIC In-Service Register words.
    /// `reg` is `0..=7`; word `i` covers vectors `32*i..32*(i+1)`.
    ///
    /// Used by the timer handler's wedge self-heal (#523/#862): a
    /// wake IPI that was accepted but never EOI'd leaves its ISR bit
    /// set, which blocks delivery of every same-or-lower-priority
    /// interrupt on this CPU. Reading the APIC's own ISR is always
    /// local — xAPIC MMIO and x2APIC MSRs both address the APIC of
    /// the executing CPU.
    pub fn isr_word(&mut self, reg: usize) -> u32 {
        const IA32_APIC_BASE: u32 = 0x1B;
        // x2APIC MSR map: MSR = 0x800 + (xAPIC MMIO offset >> 4), so
        // the In-Service Registers (xAPIC 0x100..0x170) are MSRs
        // 0x810..=0x817. The 0x809..0x80F range below ISR0 holds the
        // priority registers (APR 0x809, PPR 0x80A, EOI 0x80B, RRD
        // 0x80C, LDR 0x80D), DFR (0x80E — removed in x2APIC, reads
        // #GP) and SVR (0x80F); reading those here misread SVR/PPR
        // contents as ISR bits (phantom "in-service" wedges) and
        // #GP'd on DFR/RRD under QEMU's x2APIC (found with
        // `-cpu Skylake-Client,-check` TCG, #523 C5).
        const X2APIC_ISR_BASE: u32 = 0x810; // ISR0..ISR7
        let apic_base =
            unsafe { x86_64::registers::model_specific::Msr::new(IA32_APIC_BASE).read() };
        if apic_base & (1 << 10) != 0 {
            // x2APIC mode: ISR0-7 are MSRs 0x810..=0x817.
            // SAFETY: read of this CPU's CPU-local APIC MSR.
            unsafe {
                x86_64::registers::model_specific::Msr::new(X2APIC_ISR_BASE + reg as u32).read()
                    as u32
            }
        } else {
            // xAPIC mode: memory-mapped at base + 0x100 + 0x10*reg,
            // bounds- and alignment-checked through the RegBlock.
            self.xapic.read32(0x100 + 0x10 * reg)
        }
    }

    pub fn id(&mut self) -> u8 {
        // SAFETY: read of this CPU's CPU-local APIC ID through an
        // exclusively-held object.
        unsafe { (self.inner.id() >> 24) as u8 }
    }

    pub fn eoi(&mut self) {
        // SAFETY: writes this CPU's CPU-local EOI register — always
        // valid, never affects another CPU.
        unsafe { self.inner.end_of_interrupt() }
    }

    pub fn disable_timer(&mut self) {
        // SAFETY: writes this CPU's CPU-local timer registers.
        unsafe { self.inner.disable_timer() }
    }

    pub fn enable_timer(&mut self) {
        // SAFETY: writes this CPU's CPU-local timer registers.
        unsafe { self.inner.enable_timer() }
    }

    pub fn set_timer_mode(&mut self, mode: TimerMode) {
        // SAFETY: writes this CPU's CPU-local timer registers.
        unsafe { self.inner.set_timer_mode(mode) }
    }

    pub fn set_timer_divide(&mut self, divide: TimerDivide) {
        // SAFETY: writes this CPU's CPU-local timer registers.
        unsafe { self.inner.set_timer_divide(divide) }
    }

    /// Current value of the initial-count timer (one-shot mode). Zero
    /// means the programmed tick has expired (or the timer is idle).
    pub fn timer_current(&mut self) -> u32 {
        // SAFETY: reads this CPU's local APIC timer count through an
        // exclusively-held object.
        unsafe { self.inner.timer_current() }
    }

    pub fn set_timer_initial(&mut self, initial: u32) {
        // SAFETY: writes this CPU's CPU-local timer registers.
        unsafe { self.inner.set_timer_initial(initial) }
    }

    /// Send an INIT IPI to the specified APIC ID.
    pub fn send_init_ipi(&mut self, apic_id: u32) {
        // SAFETY: writes this CPU's CPU-local ICR to send the IPI.
        // (The ICR-must-be-idle caveat is the caller's contract —
        // see [`ipi_delivery_status`](Self::ipi_delivery_status).)
        unsafe { self.inner.send_init_ipi(apic_id) }
    }

    /// Send an INIT IPI to all other processors.
    pub fn send_init_ipi_all(&mut self) {
        // SAFETY: writes this CPU's CPU-local ICR to send the IPI.
        unsafe { self.inner.send_init_ipi_all() }
    }

    /// Send a Startup IPI (SIPI) to the specified APIC ID.
    /// `vector` is the page number of the trampoline code (physical address >> 12).
    pub fn send_sipi(&mut self, vector: u8, apic_id: u32) {
        // SAFETY: writes this CPU's CPU-local ICR to send the IPI.
        unsafe { self.inner.send_sipi(vector, apic_id) }
    }

    /// Send a Startup IPI to all other processors.
    pub fn send_sipi_all(&mut self, vector: u8) {
        // SAFETY: writes this CPU's CPU-local ICR to send the IPI.
        unsafe { self.inner.send_sipi_all(vector) }
    }

    /// Send a fixed IPI with the given vector to the specified APIC ID.
    pub fn send_ipi(&mut self, vector: u8, apic_id: u32) {
        // SAFETY: writes this CPU's CPU-local ICR to send the IPI.
        // The ICR-must-be-idle caveat is the caller's contract in
        // xAPIC mode — see [`ipi_delivery_status`](Self::ipi_delivery_status).
        unsafe { self.inner.send_ipi(vector, apic_id) }
    }

    /// #862: whether the previous IPI is still in flight (xAPIC
    /// Delivery Status = Send Pending). Writing the ICR while this is
    /// true silently drops the new IPI.
    pub fn ipi_delivery_status(&mut self) -> bool {
        // SAFETY: read of this CPU's CPU-local ICR delivery status.
        unsafe { self.inner.get_ipi_delivery_status() }
    }
}

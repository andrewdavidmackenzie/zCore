//! Virtual memory type re-exports and SMP page table tracking.

pub use hal::vm::*;

use crate::config::MAX_CORE_NUM;
use crate::PhysAddr;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Per-CPU tracking of the currently-active page table physical address.
///
/// When a CPU switches to a user process's page table (via
/// `activate_paging`), it stores that address here. Before a page
/// table is freed, the drop handler checks all CPUs and IPIs any
/// that still have the dying page table loaded, forcing them to
/// switch to the kernel page table. This matches Fuchsia's
/// `active_cpus_` tracking in `X86ArchVmAspace`.
static ACTIVE_PAGE_TABLE: [AtomicUsize; MAX_CORE_NUM] = {
    // Use a block expression to initialise the array without a named
    // `const` item (clippy::declare_interior_mutable_const).
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicUsize = AtomicUsize::new(0);
    [ZERO; MAX_CORE_NUM]
};

/// Record that this CPU is now using the given page table.
/// Called from `activate_paging` BEFORE writing CR3/TTBR/SATP.
pub fn set_active_page_table(table_phys: PhysAddr) {
    let cpu = crate::cpu::cpu_index();
    ACTIVE_PAGE_TABLE[cpu].store(table_phys.0, Ordering::Release);
}

/// Record that this CPU is no longer using any user page table
/// (switched to kernel page table). Called when switching away
/// from a user address space.
pub fn clear_active_page_table() {
    let cpu = crate::cpu::cpu_index();
    ACTIVE_PAGE_TABLE[cpu].store(0, Ordering::Release);
}

/// Check if ANY CPU has the given page table loaded.
/// Returns a bitmask of CPUs that have it active.
pub fn active_cpus_for_table(table_phys: PhysAddr) -> u64 {
    let mut mask = 0u64;
    // #967 review: the mask is a u64 — only the first 64 logical
    // indices fit. MAX_CORE_NUM defaults to 256 when a target config
    // omits `cores`; shifting by >= 64 would overflow.
    for (i, entry) in ACTIVE_PAGE_TABLE
        .iter()
        .enumerate()
        .take(MAX_CORE_NUM.min(SHOOTDOWN_BITMAP_CPUS))
    {
        if entry.load(Ordering::Acquire) == table_phys.0 {
            mask |= 1 << i;
        }
    }
    mask
}

/// A page table whose frames could not be freed at drop time because
/// a CPU still had it loaded in CR3 (#1103, hunt-75): the frames are
/// held here until [`release_quarantined_page_tables`] observes no
/// active users. NEVER freed under a live CR3 — a freed root frame is
/// recycled zero-filled by the frame allocator, and the straggler
/// CPU's kernel-half walks then fault on every access: the hunt-75
/// specimen (kernel `.bss` "unmapped" mid-teardown, `rip=0x0`
/// instruction-fetch faults, `Heap::dealloc` faulting on its own
/// free-list metadata).
struct QuarantinedPageTable {
    table_phys: PhysAddr,
    /// The root frame followed by the intermediate tables.
    frames: alloc::vec::Vec<crate::mem::PhysFrame>,
    /// When the last "still held" line was logged for this table —
    /// the release hook runs on every executor pass, so the reminder
    /// is throttled.
    last_logged: core::time::Duration,
}

/// Page tables quarantined at drop time because a CPU still had them
/// loaded. Guarded by a spin lock; only touched from task context
/// (page-table Drop and the executor drain hook). `Vec::new` is const,
/// so the static needs no init.
static QUARANTINED_PAGE_TABLES: spin::Mutex<alloc::vec::Vec<QuarantinedPageTable>> =
    spin::Mutex::new(alloc::vec::Vec::new());

/// Number of quarantined tables — lets the executor drain hook skip
/// the lock entirely in the (overwhelmingly common) empty case.
static QUARANTINE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// How long a page-table Drop actively waits for straggler CPUs
/// before quarantining the frames (#1103). IPI re-pokes run at
/// [`QUARANTINE_POKE_MS`] cadence inside the window. Generous vs. the
/// scheduler's needs (a preemption cycle is ~10ms); short enough that
/// teardown is not stalled by it in the pathological case — the
/// quarantine keeps the memory valid, so releasing late is free.
const QUARANTINE_WAIT_MS: u64 = 2_000;
const QUARANTINE_POKE_MS: u64 = 100;

/// Release a page table's frames (root + intermediate tables) —
/// called from `PageTableImpl::Drop`, which transfers ownership here
/// because the frames must never be freed while a CPU still has the
/// table loaded in CR3.
///
/// In a correct kernel the fast path is the ONLY path: a mid-poll
/// task holds a strong process reference, so its address space cannot
/// reach Drop while any CPU runs it — `ThreadSwitchFuture::poll`
/// switches CR3 back to the kernel table and clears tracking before
/// its process reference goes away. A non-empty mask at Drop time is
/// therefore already a kernel bug: the old code's give-up after 1000
/// spin iterations silently freed the frames anyway, converting that
/// bug into unattributable memory corruption (hunt-75).
///
/// The slow path makes the anomaly loud and harmless: it waits under
/// a wall-clock deadline with IPI re-pokes (matching the
/// `tlb_shootdown` protocol — a spin count varies with emulation
/// speed, and under KVM 1000 spins complete in microseconds while the
/// IPI'd target needs a full preemption cycle), logs attribution, and
/// on timeout QUARANTINES the frames for deferred release instead of
/// freeing them under a live CR3.
#[cfg(not(feature = "libos"))]
pub fn release_page_table(
    table_phys: PhysAddr,
    root: crate::mem::PhysFrame,
    intrm_tables: alloc::vec::Vec<crate::mem::PhysFrame>,
) {
    // Switch THIS CPU away first if it has the table loaded.
    let my_cpu = crate::cpu::cpu_index();
    if ACTIVE_PAGE_TABLE[my_cpu].load(Ordering::Acquire) == table_phys.0 {
        // #1091: restore the CR3 switch (reverted in ec492685). The
        // switch is the correct end-state — the CPU must not keep
        // translating through a table whose frames are being freed —
        // but it exposes the teardown-order bug: a kill path can
        // retire a VMAR while its thread is mid-syscall on the
        // table, leaving the syscall running on the kernel table
        // (guarded copy_to_user fault-loops). This branch reproduces
        // and instruments that freeze to fix the ordering (#1091).
        switch_to_kernel_page_table();
    }

    let mut frames = intrm_tables;
    frames.insert(0, root);

    if active_cpus_for_table(table_phys) == 0 {
        drop(frames);
        return;
    }

    // Slow path — a CPU still has the table loaded. Log entry: this
    // is a diagnostic event, not expected behavior.
    let entry_mask = active_cpus_for_table(table_phys);
    crate::hal_fn::console::console_write_fmt_early(format_args!(
        "[pt-release] cpu{}: table @ phys {:#x} still active on mask {:#x} at drop — waiting\n",
        my_cpu, table_phys.0, entry_mask
    ));
    let now = crate::timer::timer_now();
    let deadline = now + core::time::Duration::from_millis(QUARANTINE_WAIT_MS);
    let mut last_poke = now;
    loop {
        let mask = active_cpus_for_table(table_phys);
        if mask == 0 {
            drop(frames);
            return;
        }
        let now = crate::timer::timer_now();
        if now >= deadline {
            // Quarantine: hold the frames until the straggler leaves.
            // Lock-free write: this Drop context may hold page-table
            // or VMO locks, and a blocking logger could wedge on a
            // console lock held by the (already anomalous) straggler.
            crate::hal_fn::console::console_write_fmt_early(format_args!(
                "[pt-release] cpu{}: QUARANTINING table @ phys {:#x} — \
                 cpus {:#x} still hold it in CR3; frames held until released\n",
                my_cpu, table_phys.0, mask
            ));
            QUARANTINED_PAGE_TABLES.lock().push(QuarantinedPageTable {
                table_phys,
                frames,
                last_logged: now,
            });
            QUARANTINE_COUNT.fetch_add(1, Ordering::Release);
            return;
        }
        if now >= last_poke + core::time::Duration::from_millis(QUARANTINE_POKE_MS) {
            last_poke = now;
            // Send IPI to each CPU that still has this table.
            // The IPI breaks the CPU out of HLT, causing it to re-enter
            // the executor which will pick a new task and switch CR3.
            for cpu in 0..MAX_CORE_NUM {
                if mask & (1 << cpu) != 0 && cpu != crate::cpu::cpu_index() {
                    let _ = crate::interrupt::send_ipi(cpu, 0);
                }
            }
        }
        core::hint::spin_loop();
    }
}

/// Release quarantined page tables once their straggler CPUs have
/// switched away. Called from the executor drain hook (task context,
/// no VM locks held) on every CPU: the frame allocator lock is all
/// the release path takes.
#[cfg(not(feature = "libos"))]
pub fn release_quarantined_page_tables() {
    if QUARANTINE_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut q = QUARANTINED_PAGE_TABLES.lock();
    let mut i = 0;
    while i < q.len() {
        let mask = active_cpus_for_table(q[i].table_phys);
        if mask == 0 {
            let entry = q.swap_remove(i);
            drop(entry.frames);
            QUARANTINE_COUNT.fetch_sub(1, Ordering::Release);
            crate::hal_fn::console::console_write_fmt_early(format_args!(
                "[pt-release] released quarantined table @ phys {:#x}\n",
                entry.table_phys.0
            ));
        } else {
            // Still held: throttled reminder so a permanently wedged
            // holder is attributed, not silent. A table that never
            // releases leaks its frames — the intended trade: a leak
            // is diagnosable, a premature free is corruption.
            let now = crate::timer::timer_now();
            if now >= q[i].last_logged + core::time::Duration::from_secs(5) {
                q[i].last_logged = now;
                crate::hal_fn::console::console_write_fmt_early(format_args!(
                    "[pt-release] quarantined table @ phys {:#x} still held by cpus {:#x}\n",
                    q[i].table_phys.0, mask
                ));
            }
            i += 1;
        }
    }
}

#[cfg(feature = "libos")]
pub fn release_page_table(
    _table_phys: PhysAddr,
    root: crate::mem::PhysFrame,
    intrm_tables: alloc::vec::Vec<crate::mem::PhysFrame>,
) {
    // No real page tables in libos mode — free the handles normally.
    drop(root);
    drop(intrm_tables);
}

#[cfg(feature = "libos")]
pub fn release_quarantined_page_tables() {}

/// #967: cross-CPU TLB shootdown for live address-space PTE changes.
///
/// `flush_tlb` (invlpg / flush_all) invalidates only the LOCAL CPU's
/// translations. For a live address space shared by threads on
/// multiple CPUs, a PTE edit (unmap, protection change) left remote
/// CPUs with stale translations to pages whose frames were then freed
/// and reused — the reads-as-zeros corruption family observed in
/// component_manager (~12% of boots: `Arguments::serve` reading a
/// null+8 pointer; `sandbox_construction.rs:892` seeing a duplicated
/// `use` entry). The active-page-table tracking above was only used
/// at page-table FREE time; live edits never reached the other CPUs.
///
/// `tlb_shootdown` IPIs every CPU that currently has `table_phys`
/// loaded (kernel-half edits: every CPU) to flush and waits for their
/// acks before returning — the caller may then release the frames.
///
/// Protocol: one shootdown in flight at a time (`SHOOTDOWN_LOCK`
/// serializes senders; each is microseconds) with a single
/// `PENDING_ACK` bitmask the targets clear from their IPI handlers.
/// The handler side is strictly lock-free (queue drain is lock-free,
/// invlpg, one atomic RMW) — a sender may hold VMO/page-table locks
/// while waiting, since the targets need none of them to ack.
use core::sync::atomic::AtomicU64;

/// Sentinel `vpn` in a [`crate::common::ipi::IpiReason::TlbShutdown`]
/// meaning "flush everything" (range shoots too large to enumerate).
pub const TLB_FLUSH_ALL: usize = usize::MAX;

/// The base of the kernel half — edits at or above this address are
/// visible in every address space (the upper-half page-table levels
/// are shared), so their shootdowns broadcast to all CPUs.
const KERNEL_HALF_BASE: usize = 0xFFFF_8000_0000_0000;

static SHOOTDOWN_LOCK: spin::Mutex<()> = spin::Mutex::new(());
static PENDING_ACK: AtomicU64 = AtomicU64::new(0);

/// Whether cross-CPU shootdowns can complete on this machine: set
/// once, by the arch driver init that wires the IPI handler
/// (`handle_tlb_ipi`). On arches without the wiring (aarch64/riscv64
/// today — they also do not record tables in ACTIVE_PAGE_TABLE), the
/// shootdown is a no-op: sending IPIs nobody acks would stall every
/// caller for the full ack timeout (observed as a deterministic
/// aarch64 petal freeze — each >16-page unmap_cont broadcast burned
/// the timeout). The latent stale-remote-TLB window remains on those
/// arches, documented here, until their table tracking lands.
static TLB_SHOOTDOWN_SUPPORTED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// The PENDING_ACK bitmap is a single u64: at most 64 logical CPUs
/// can be shootdown targets. MAX_CORE_NUM may exceed this (the
/// build default is 256); every mask built or iterated here is
/// clamped to this width (#967 review).
const SHOOTDOWN_BITMAP_CPUS: usize = 64;

/// The started-CPU mask (logical indices are dense in boot order, so
/// bits 0..started). Broadcasts target ONLY started CPUs — a bit for
/// an absent CPU could never be acked, and the sender would stall the
/// full deadline per broadcast (#967 review).
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
fn started_logical_mask() -> u64 {
    let n = crate::imp::arch::smp::started_logical_cpus().min(SHOOTDOWN_BITMAP_CPUS);
    if n >= SHOOTDOWN_BITMAP_CPUS {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

/// Non-x86_64 / libos: shootdowns are gated off (no IPI handler
/// wiring; libos has no `imp::arch`); this only keeps the common code
/// compiling.
#[cfg(any(not(target_arch = "x86_64"), feature = "libos"))]
fn started_logical_mask() -> u64 {
    let n = crate::config::MAX_CORE_NUM.min(SHOOTDOWN_BITMAP_CPUS);
    if n >= SHOOTDOWN_BITMAP_CPUS {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

/// The APIC ID `send_ipi` expects for a logical index, or None when
/// that CPU has not started (#967 review: x86_64 send_ipi takes APIC
/// IDs, which can differ from logical indices on sparse topologies).
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
fn logical_to_apic_id(logical: usize) -> Option<u8> {
    crate::imp::arch::smp::logical_to_apic(logical)
}

#[cfg(any(not(target_arch = "x86_64"), feature = "libos"))]
fn logical_to_apic_id(_logical: usize) -> Option<u8> {
    None
}

/// Enable cross-CPU TLB shootdowns (arch driver init, after the IPI
/// handler is wired). Call once during boot.
pub fn enable_tlb_shootdown() {
    TLB_SHOOTDOWN_SUPPORTED.store(true, core::sync::atomic::Ordering::Release);
}

/// The ack-wait budget, in wall time (#967 review: a spin-count
/// budget varies with emulation speed; a guest-clock deadline holds
/// the frames a bounded, meaningful time regardless). Generous:
/// targets ack from their IPI handlers within microseconds unless
/// wedged; a merely slow one acks on a re-send.
const SHOOTDOWN_DEADLINE_SECS: u64 = 10;
/// Re-poke interval for un-acked targets while inside the deadline.
const SHOOTDOWN_RESEND_MS: u64 = 500;

#[cfg(not(feature = "libos"))]
pub fn tlb_shootdown(table_phys: PhysAddr, vaddr: Option<usize>) {
    let broadcast = match vaddr {
        None => true,
        Some(v) => v >= KERNEL_HALF_BASE,
    };
    let mask = if broadcast {
        // Broadcasts go ONLY to started CPUs (#967 review): a bit for
        // an absent CPU could never be acked.
        started_logical_mask()
    } else {
        active_cpus_for_table(table_phys)
    };
    shootdown(mask, vaddr.unwrap_or(TLB_FLUSH_ALL));
}

/// Flush every CPU that currently has `table_phys` active — the
/// batched-range equivalent of a full flush, WITHOUT broadcasting to
/// CPUs that never had this table. A user address space is only
/// active on the CPUs running its threads (usually one or two), while
/// a broadcast wakes every CPU on the machine and waits for all of
/// their acks — including CPUs inside long interrupt-disabled
/// sections, which is where a batched unmap's seconds can go.
#[cfg(not(feature = "libos"))]
pub fn tlb_shootdown_table(table_phys: PhysAddr) {
    shootdown(active_cpus_for_table(table_phys), TLB_FLUSH_ALL);
}

#[cfg(feature = "libos")]
pub fn tlb_shootdown_table(_table_phys: PhysAddr) {}

/// Send the shootdown IPIs and wait for every target's ack.
fn shootdown(mask: u64, vpn: usize) {
    use core::sync::atomic::Ordering;
    if !TLB_SHOOTDOWN_SUPPORTED.load(Ordering::Acquire) {
        return;
    }
    let my_cpu = crate::cpu::cpu_index();
    // Bitmap-width clamp for the self-exclusion shift.
    let mut mask = mask;
    mask &= !(1u64 << my_cpu.min(63));
    // Resolve every target to its sendable APIC ID BEFORE touching
    // PENDING_ACK — un-started bits are dropped here, so the mask is
    // FINAL when stored.
    //
    // #971 review follow-up: the first cut stored the mask, sent the
    // IPIs, and then RE-stored a refined wait mask — erasing acks
    // that landed in between and re-arming their bits. Every
    // shootdown then burned the full deadline (the boot livelocked
    // at one unmap per deadline). The protocol invariant restored
    // here: within one shootdown, PENDING_ACK transitions only
    // mask → (mask & !acked) → 0. A straggler ack arriving after
    // the next shootdown's store is still correct: the handler's
    // flush is a FULL flush, which services any shootdown.
    let mut final_mask = 0u64;
    for cpu in 0..SHOOTDOWN_BITMAP_CPUS {
        if mask & (1u64 << cpu) != 0 && logical_to_apic_id(cpu).is_some() {
            final_mask |= 1u64 << cpu;
        }
    }
    if final_mask == 0 {
        return;
    }
    // Serialize concurrent shooters so PENDING_ACK has exactly one
    // owner. Held across the wait — safe: targets ack without any
    // lock, and a would-be shooter parked here is not waiting on
    // anything the current shooter needs.
    let _serial = SHOOTDOWN_LOCK.lock();
    PENDING_ACK.store(final_mask, Ordering::SeqCst);
    // The flag must be visible before the IPI can be observed: on
    // weakly-ordered arches a Normal-memory store can otherwise be
    // reordered after the device-memory IPI write, and a target could
    // take the interrupt, read PENDING_ACK == 0, and skip the flush.
    core::sync::atomic::fence(Ordering::SeqCst);
    // The reason entry is diagnostic only — the handler keys off
    // PENDING_ACK, not the queue.
    let reason = crate::common::ipi::IpiReason::TlbShutdown { vpn };
    for cpu in 0..SHOOTDOWN_BITMAP_CPUS {
        if final_mask & (1u64 << cpu) != 0 {
            // unwrap-safe: final_mask only contains translated bits.
            let apic = logical_to_apic_id(cpu).unwrap();
            let _ = crate::interrupt::send_ipi(apic as usize, reason.into());
        }
    }
    // Deadline-based wait (#967 review): hold this caller — and
    // thereby the frames it is about to release — for up to the full
    // deadline, re-poking un-acked targets periodically. A merely
    // slow target (long interrupt-disabled section, heavy emulation
    // backlog) acks on a re-send; only a permanently wedged CPU
    // exhausts the budget, and stalling the whole machine forever on
    // one wedged CPU is the worse failure. The timeout warning names
    // the un-acked CPUs so the (rare, already-pathological) residual
    // window is attributed, not silent.
    let now = crate::timer::timer_now();
    let deadline = now + core::time::Duration::from_secs(SHOOTDOWN_DEADLINE_SECS);
    let mut last_resent = now;
    loop {
        let pending = PENDING_ACK.load(Ordering::SeqCst);
        if pending == 0 {
            break;
        }
        let now = crate::timer::timer_now();
        if now >= deadline {
            // Lock-free write: this path holds SHOOTDOWN_LOCK and,
            // in the fault path, the page-table lock. A blocking
            // logger here can wedge on CONSOLE_WRITER (held by a CPU
            // that is itself wedged) and then never reach the
            // `break`, keeping the page-table lock forever. Observed
            // live: `Bti.NoDelayedUnpin` hung with the shooter in
            // this loop and no timeout line ever printed.
            crate::hal_fn::console::console_write_fmt_early(format_args!(
                "[tlb-shootdown] cpu{} timed out; unacked mask {:#x} — \
                 a stale translation may persist\n",
                my_cpu, pending
            ));
            break;
        }
        if now >= last_resent + core::time::Duration::from_millis(SHOOTDOWN_RESEND_MS) {
            last_resent = now;
            for cpu in 0..SHOOTDOWN_BITMAP_CPUS {
                if pending & (1u64 << cpu) != 0 {
                    if let Some(apic) = logical_to_apic_id(cpu) {
                        let _ = crate::interrupt::send_ipi(apic as usize, reason.into());
                    }
                }
            }
        }
        core::hint::spin_loop();
    }
    PENDING_ACK.store(0, Ordering::SeqCst);
}

#[cfg(feature = "libos")]
pub fn tlb_shootdown(_table_phys: PhysAddr, _vaddr: Option<usize>) {}

/// Batched variant for range unmaps: precise per-page invalidations
/// for small ranges, one full flush for large ones (the IPI reason
/// queue is bounded; enumerating thousands of pages would overflow
/// it and a dropped reason is a lost shootdown).
#[cfg(not(feature = "libos"))]
pub fn tlb_shootdown_range(table_phys: PhysAddr, start_vaddr: usize, size: usize) {
    const MAX_PRECISE_PAGES: usize = 16;
    // 4 KiB granularity: the smallest page size on every supported
    // arch; larger mappings simply cover more of them.
    const GRANULE: usize = 4096;
    if size / GRANULE <= MAX_PRECISE_PAGES {
        // Precise: shoot each page (each call sends its own IPI round;
        // small ranges are the common case).
        let mut vaddr = start_vaddr;
        while vaddr < start_vaddr + size {
            tlb_shootdown(table_phys, Some(vaddr));
            vaddr += GRANULE;
        }
    } else if start_vaddr >= KERNEL_HALF_BASE {
        // Kernel-half mappings live in the upper levels shared by
        // every address space, and the per-CPU active-table record
        // tracks USER tables — a table-scoped flush could miss a CPU.
        // Keep the broadcast.
        tlb_shootdown(table_phys, None);
    } else {
        // One full flush, but only on the CPUs that have this table
        // active (see tlb_shootdown_table).
        tlb_shootdown_table(table_phys);
    }
}

#[cfg(feature = "libos")]
pub fn tlb_shootdown_range(_table_phys: PhysAddr, _start_vaddr: usize, _size: usize) {}

/// The IPI-received side: flush and ack. Called from the arch IPI
/// handler with interrupts disabled.
///
/// Must NOT consume the IPI reason queue: the mock block device (a
/// rootfs backend on some configurations) delivers its completions as
/// IpiReason::MockBlock queue entries consumed from TASK context —
/// draining the queue in IRQ context races that consumer and loses
/// completions. The PENDING_ACK flag itself is the signal: non-zero
/// means a shootdown is in flight and this CPU must flush — a full
/// flush, always sufficient (per-page precision is traded away to
/// avoid touching shared queues in IRQ context). Plain wake IPIs
/// (PENDING_ACK == 0, the overwhelmingly common case) do nothing.
///
/// Strictly lock-free: one atomic load, the arch TLB flush, one
/// atomic RMW — senders may hold VMO/page-table locks while waiting
/// on the ack.
pub fn handle_tlb_ipi() {
    use core::sync::atomic::Ordering;
    if PENDING_ACK.load(Ordering::SeqCst) != 0 {
        crate::vm::flush_tlb(None);
        let my_cpu = crate::cpu::cpu_index();
        // Bitmap-width guard (#967 review): a CPU with logical index
        // >= 64 can never be a target, and its ack bit would overflow.
        if my_cpu < SHOOTDOWN_BITMAP_CPUS {
            PENDING_ACK.fetch_and(!(1u64 << my_cpu), Ordering::SeqCst);
        }
    }
}

/// Switch this CPU to the kernel page table and clear active tracking.
/// Called from ThreadSwitchFuture::poll after the inner future returns,
/// ensuring the user page table can be safely freed by another CPU.
#[cfg(all(not(feature = "libos"), target_arch = "x86_64"))]
pub fn switch_to_kernel_page_table() {
    crate::imp::arch::vm::switch_to_kernel_page_table();
}

#[cfg(all(not(feature = "libos"), target_arch = "aarch64"))]
pub fn switch_to_kernel_page_table() {
    // TODO: implement for aarch64 — switch TTBR0 to kernel table
    clear_active_page_table();
}

#[cfg(all(not(feature = "libos"), target_arch = "riscv64"))]
pub fn switch_to_kernel_page_table() {
    // TODO: implement for riscv64 — switch SATP to kernel table
    clear_active_page_table();
}

#[cfg(feature = "libos")]
pub fn switch_to_kernel_page_table() {
    // No-op in libos mode.
}

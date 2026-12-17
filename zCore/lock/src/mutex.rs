//! Kernel mutex: adaptive spin-then-yield mutex.
//!
//! This is the standard mutex for kernel object state that is only
//! accessed from task context. It matches Fuchsia's `Mutex` /
//! `CriticalMutex` semantics:
//!
//! 1. **Fast path**: Uncontended CAS acquire (single atomic).
//! 2. **Spin phase**: Spin for ~150µs with `hint::spin_loop()`.
//! 3. **Yield phase**: Call the registered yield function to let the
//!    lock holder run, then retry.
//!
//! Unlike [`InterruptSpinLock`](crate::Mutex), this mutex does NOT
//! disable interrupts — the holder may be preempted mid-critical-
//! section (the executor resumes it via the weak-executor mechanism)
//! and waiters yield instead of burning CPU. Interrupt handlers must
//! NOT acquire a `KernelMutex` (see the lock-ordering work in #829).
//!
//! # Yield function
//!
//! Call [`set_yield_fn`] during kernel init to register the platform's
//! yield/context-switch function. Without it, the mutex degrades to a
//! pure spinlock (no yielding).

use core::cell::UnsafeCell;
use core::fmt;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

// ── Yield function registration ─────────────────────────────────────

/// Stored yield function pointer. 0 = not set (pure spin).
static YIELD_FN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Stored CPU-id function for KernelMutex holder diagnostics.
/// 0 = not set (holder CPU reports as usize::MAX).
static CPU_ID_FN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register the platform's CPU-id function (used by KernelMutex
/// holder diagnostics). Call once during kernel init, after the
/// per-CPU id is readable.
pub fn set_cpu_id_fn(f: fn() -> usize) {
    CPU_ID_FN.store(f as usize, Ordering::Release);
}

/// The current CPU id, or `usize::MAX` when not registered.
/// Public for callers that diagnose re-entrant acquisitions (e.g.
/// the VMO reparent tripwire, #967).
#[inline]
pub fn current_cpu() -> usize {
    let ptr = CPU_ID_FN.load(Ordering::Acquire);
    if ptr != 0 {
        // SAFETY: the pointer was stored by the HAL from a valid
        // `fn() -> usize` that lives for the kernel's lifetime
        // (registered once at boot).
        let f: fn() -> usize = unsafe { core::mem::transmute(ptr) };
        f()
    } else {
        usize::MAX
    }
}

/// Register the platform's yield function.
///
/// This should be called once during kernel initialization, before
/// any `KernelMutex` contention can occur. The function should
/// perform an executor-level context switch (e.g., `sched_yield()`).
///
/// # Safety
///
/// `f` must be a valid function pointer that remains valid for the
/// lifetime of the kernel.
pub fn set_yield_fn(f: fn()) {
    YIELD_FN.store(f as usize, Ordering::Release);
}

/// Call the registered yield function, or spin_loop if none registered.
#[inline]
fn do_yield() {
    // #862: never yield while an interrupt-disabling critical section
    // is active on this CPU (i.e., an `InterruptSpinLock` — including
    // the kernel heap lock — is held). The registered yield function
    // switches executor tasks; doing that here abandons the current
    // task mid-critical-section with the lock guard live in its
    // future, permanently leaking the lock. Every later acquisition
    // on any CPU then spins forever — the kernel-heap deadlock behind
    // the intermittent core-tests hangs (six CPUs spinning on the heap
    // lock held by a parked task, caught via gdb).
    #[cfg(target_os = "none")]
    {
        if !crate::interrupt::intr_get() {
            // In a critical section: spinning is safe (the holder is
            // either on another CPU or will be scheduled once this
            // task releases the spinlock it holds).
            core::hint::spin_loop();
            return;
        }
    }
    let ptr = YIELD_FN.load(Ordering::Acquire);
    if ptr != 0 {
        // SAFETY: the pointer was stored by the HAL from a valid
        // `fn()` (the executor's yield) that lives for the kernel's
        // lifetime.
        let f: fn() = unsafe { core::mem::transmute(ptr) };
        f();
    } else {
        // No yield function registered — just hint the CPU.
        core::hint::spin_loop();
    }
}

// ── KernelMutex ─────────────────────────────────────────────────────

/// Maximum spin iterations before yielding.
/// At ~1ns per iteration on a multi-GHz CPU, this is ~150µs — matching
/// Fuchsia's `SPIN_MAX_DURATION = ZX_USEC(150)`.
const SPIN_MAX_ITERS: u32 = 150_000;

/// Adaptive kernel mutex: CAS → spin → yield.
///
/// Does NOT disable interrupts. For interrupt-safe locks, use
/// [`InterruptSpinLock`](crate::Mutex).
pub struct KernelMutex<T: ?Sized> {
    locked: AtomicBool,
    /// #862/#523 deadlock diagnostics: the holder's CPU and the
    /// acquisition site (a `core::panic::Location` pointer, written
    /// under `#[track_caller]`). Written on acquire, cleared on
    /// release; read by spinners that have contended far too long
    /// (see `lock`) to name the holder in the serial log.
    holder_cpu: core::sync::atomic::AtomicUsize,
    holder_loc: core::sync::atomic::AtomicUsize,
    /// #943: acquisition generation. The release path clears the
    /// holder fields only when the generation still matches its own
    /// acquisition — a new holder that acquired in between keeps its
    /// attribution (see `Drop for KernelMutexGuard`).
    holder_gen: core::sync::atomic::AtomicUsize,
    /// #862/#523 diagnostics: total do_yield() calls from contended
    /// acquisitions on this mutex (drives the stuck-holder report).
    stuck_yields: core::sync::atomic::AtomicUsize,
    data: UnsafeCell<T>,
}

unsafe impl<T: ?Sized + Send> Send for KernelMutex<T> {}
unsafe impl<T: ?Sized + Send> Sync for KernelMutex<T> {}

impl<T> KernelMutex<T> {
    /// Create a new unlocked mutex.
    pub const fn new(val: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            holder_cpu: core::sync::atomic::AtomicUsize::new(0),
            holder_loc: core::sync::atomic::AtomicUsize::new(0),
            holder_gen: core::sync::atomic::AtomicUsize::new(0),
            stuck_yields: core::sync::atomic::AtomicUsize::new(0),
            data: UnsafeCell::new(val),
        }
    }

    /// Consume the mutex and return the inner value.
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T: ?Sized> KernelMutex<T> {
    /// Record the holder for deadlock diagnostics (see field docs).
    /// `loc` is the caller's `Location::caller()` captured under
    /// `#[track_caller]` at the acquisition site.
    #[inline]
    fn record_holder(&self, loc: &'static core::panic::Location<'static>) -> usize {
        let gen = self.holder_gen.fetch_add(1, Ordering::Relaxed) + 1;
        self.holder_cpu.store(current_cpu(), Ordering::Relaxed);
        self.holder_loc
            .store(loc as *const _ as usize, Ordering::Relaxed);
        gen
    }

    /// Format the holder's acquisition site for the stuck-lock report.
    fn holder_site(&self) -> (&'static str, u32, u32) {
        let ptr = self.holder_loc.load(Ordering::Relaxed) as *const core::panic::Location;
        if ptr.is_null() {
            return ("<unknown>", 0, 0);
        }
        // SAFETY: the pointer was stored from a `Location::caller()`
        // whose static lives for the program duration.
        let loc = unsafe { &*ptr };
        (loc.file(), loc.line(), loc.column())
    }

    /// Acquire the mutex, blocking if necessary.
    ///
    /// 1. Fast CAS attempt for uncontended case.
    /// 2. Bounded spin (~150µs) with `hint::spin_loop()`.
    /// 3. Yield to let the lock holder run, then retry.
    ///
    /// Does NOT disable interrupts.
    #[cfg_attr(target_os = "none", track_caller)]
    pub fn lock(&self) -> KernelMutexGuard<'_, T> {
        // #862/#829: acquiring a KernelMutex while holding an
        // interrupt-disabling spinlock is a lock-ordering violation.
        // The uncontended fast path below is benign (a single CAS, no
        // yield), and such nesting exists in common kernel paths — but
        // once CONTENDED with interrupts disabled we cannot yield
        // (that would abandon the critical section we hold) and cannot
        // spin forever if the holder is parked on this CPU. Spin a
        // bounded time (the holder may be on another CPU and release),
        // then fail loudly instead of deadlocking silently.
        #[cfg(target_os = "none")]
        const NESTED_SPIN_MAX_ITERS: u32 = 1_500_000;

        // #943: cumulative spin accounting across the whole
        // acquisition. The counter used to reset on every CAS retry:
        // a contender that kept seeing the lock free and then losing
        // the CAS to another CPU — brief cross-CPU contention, e.g.
        // every driver-host spawn touching the shared bootfs blob's
        // clone-tree lock — never accumulated SPIN_MAX_ITERS, never
        // yielded, never logged, and its executor froze mid-poll
        // with zero diagnostics while the system stayed otherwise
        // alive (the silent post-#950/#952 wedge, named by the
        // timer-path watchdog as `[frozen] cpu=N
        // last_polled_task=M weak=0` with `found` still racing).
        // Count spin iterations and CAS retries together; yield once
        // per full window.
        let mut spins: u32 = 0;
        loop {
            // Fast path: try to acquire immediately.
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                let gen = self.record_holder(core::panic::Location::caller());
                return KernelMutexGuard { mutex: self, gen };
            }

            #[cfg(target_os = "none")]
            {
                // Contended with interrupts disabled. Two very
                // different situations share this state (#862/#523):
                //
                // 1. Task-context kernel code running inside a trap
                //    frame: the hardware interrupt gate cleared IF on
                //    trap entry (every IDT entry is an interrupt
                //    gate) and nothing re-enables it until the iretq.
                //    No IrqLock is held — enabling interrupts and
                //    yielding is safe: the coroutine switch suspends
                //    the whole trap frame and resumes it later
                //    (exactly like timer preemption), and the final
                //    iretq restores the interrupted rflags. Before
                //    this case was handled, every contended
                //    KernelMutex in it panicked — the multi-CPU panic
                //    cascade during process-crash teardown.
                //
                //    Distinguished by the per-CPU IrqLock depth
                //    (TSS.rsp2): zero here means no critical section
                //    is held on this CPU.
                //
                // 2. An IrqLock critical section is held by THIS
                //    call chain (spinlock → KernelMutex nesting).
                //    Yielding would abandon the critical section, so
                //    retry the acquisition in a bounded spin — the
                //    KernelMutex holder is typically on ANOTHER CPU
                //    and releases within microseconds (this nesting
                //    is legitimate and common: e.g. the futex
                //    priority-inheritance path holds the FutexInner
                //    IrqLock across boost_priority's ThreadInner
                //    KernelMutex). Only if the lock cannot be
                //    acquired at all — a holder parked on THIS CPU,
                //    which can never be scheduled while we spin —
                //    fail loudly.
                //
                //    NOTE: do NOT wait for the depth to clear here —
                //    the IrqLock holder is the current call chain
                //    itself; the depth can never reach zero while we
                //    spin, and waiting on it turns every legitimate
                //    cross-CPU contention into a guaranteed panic
                //    (the core-tests C11MutexTest hang: futex_wait's
                //    PI boost under FutexInner, #523).
                if !crate::interrupt::intr_get() && !crate::interrupt::irq_lock_held_on_this_cpu() {
                    // Gate context (case 1): take the normal
                    // spin/yield path below with interrupts
                    // re-enabled.
                    crate::interrupt::intr_on();
                } else if !crate::interrupt::intr_get() {
                    // Case 2: bounded retry of the acquisition.
                    let mut nested_spins = 0u32;
                    #[cfg_attr(target_arch = "x86_64", allow(unused_mut, unused_variables))]
                    let mut nested_yields = 0u32;
                    loop {
                        if self
                            .locked
                            .compare_exchange_weak(
                                false,
                                true,
                                Ordering::Acquire,
                                Ordering::Relaxed,
                            )
                            .is_ok()
                        {
                            let gen = self.record_holder(core::panic::Location::caller());
                            return KernelMutexGuard { mutex: self, gen };
                        }
                        // #523: if the ONLY IrqLock on this CPU is the
                        // preemptible user-poll scope (the thread-future
                        // lock held across `poll`), the holder may have
                        // been preempted on this very CPU. Spinning with
                        // interrupts masked can never make progress, so
                        // yield exactly like normal preemption would.
                        #[cfg(not(target_arch = "x86_64"))]
                        if nested_yields < 10_000
                            && crate::preemptible_poll()
                            && crate::interrupt::irq_lock_depth_on_this_cpu() == Some(1)
                        {
                            nested_yields += 1;
                            crate::interrupt::intr_on();
                            do_yield();
                            crate::interrupt::intr_off();
                            continue;
                        }
                        nested_spins += 1;
                        if nested_spins >= NESTED_SPIN_MAX_ITERS {
                            // #523 diagnostics: report WHERE the contended
                            // acquisition comes from. The mutex address and
                            // the caller identify which lock; the raw stack
                            // words above rsp are mostly return addresses
                            // for offline symbolization against the kernel
                            // ELF (x86_64 — reading sp is arch-specific).
                            let mutex_addr = core::ptr::addr_of!(self.locked) as usize;
                            let caller = core::panic::Location::caller();
                            #[cfg(target_arch = "x86_64")]
                            let stack = {
                                let rsp: usize;
                                // SAFETY: reads this CPU's rsp into a
                                // register — no memory effect.
                                unsafe {
                                    core::arch::asm!(
                                        "mov {}, rsp",
                                        out(reg) rsp,
                                        options(nomem, nostack, preserves_flags)
                                    )
                                };
                                // SAFETY: diagnostic stack snippet for
                                // offline symbolization — 40 words above
                                // rsp on this CPU's kernel stack, which
                                // is at least 40 words deep whenever
                                // Rust code runs.
                                unsafe { core::slice::from_raw_parts(rsp as *const usize, 40) }
                            };
                            #[cfg(target_arch = "aarch64")]
                            let stack = {
                                let sp: usize;
                                // SAFETY: as above, for the aarch64 sp.
                                unsafe {
                                    core::arch::asm!(
                                        "mov {}, sp",
                                        out(reg) sp,
                                        options(nomem, nostack, preserves_flags)
                                    )
                                };
                                // SAFETY: as above.
                                unsafe { core::slice::from_raw_parts(sp as *const usize, 40) }
                            };
                            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
                            let stack: &[usize] = &[];
                            // #523: name the IrqLock critical section that
                            // forbids yielding here (non-x86 arches keep the
                            // acquisition site per CPU). `irq_depth < 0`
                            // means the shared early-boot counter is in use.
                            #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
                            let (irq_file, irq_line, irq_depth) =
                                match crate::interrupt::irq_lock_site_on_this_cpu() {
                                    Some(site) => (
                                        site.file(),
                                        site.line(),
                                        crate::interrupt::irq_lock_depth_on_this_cpu()
                                            .map_or(-1, |d| d as i64),
                                    ),
                                    None => ("<unrecorded>", 0, -1),
                                };
                            #[cfg(not(all(target_os = "none", not(target_arch = "x86_64"))))]
                            let (irq_file, irq_line, irq_depth) = ("<gs slot>", 0u32, 0i64);
                            let (holder_file, holder_line, holder_col) = self.holder_site();
                            let holder_cpu = self.holder_cpu.load(Ordering::Relaxed);
                            panic!(
                                "KernelMutex @{:#x} contended while interrupts disabled \
                                 and IrqLock(s) held — spinlock→KernelMutex nesting with \
                                 a non-releasing holder (#829/#862) \
                                 [caller {}:{}:{}] [irq_lock {}:{} depth={}] \
                                 [holder cpu={} at {}:{}:{}] stack={:#x?}",
                                mutex_addr,
                                caller.file(),
                                caller.line(),
                                caller.column(),
                                irq_file,
                                irq_line,
                                irq_depth,
                                if holder_cpu == usize::MAX {
                                    -1i64
                                } else {
                                    holder_cpu as i64
                                },
                                holder_file,
                                holder_line,
                                holder_col,
                                stack,
                            );
                        }
                        core::hint::spin_loop();
                    }
                }
            }

            // Each failed CAS attempt counts toward the window: a
            // lock that flickers free (each inner check breaks
            // immediately) but is re-acquired by another CPU before
            // our CAS lands would otherwise never accumulate spins.
            spins = spins.saturating_add(1);

            // Spin phase. The count is cumulative across CAS retries
            // (declared above the loop): a free-sighting breaks to
            // retry the CAS without resetting it, so a contender that
            // keeps losing the race still reaches the yield threshold.
            loop {
                if !self.locked.load(Ordering::Relaxed) {
                    break; // Lock appears free — retry CAS.
                }
                core::hint::spin_loop();
                spins = spins.saturating_add(1);
                if spins >= SPIN_MAX_ITERS {
                    break; // Window expired — yield below, then retry.
                }
            }
            // #943 review: the window check runs on EVERY path out of
            // the spin loop — including the immediate free-sighting
            // break, where a flickering lock (held during our CAS,
            // released before our load) would otherwise saturate
            // `spins` without ever reaching a yield: the repeated-CAS-
            // loss stall this whole change exists to fix.
            if spins >= SPIN_MAX_ITERS {
                do_yield();
                // #862/#523 deadlock diagnostics: contended far too
                // long (each yield follows ~150µs of spinning).
                // Name the holder so the wedge is attributable from
                // the serial log alone. A healthy cross-CPU
                // contention resolves in µs–ms; ~750ms of yielding
                // means the holder is parked or deadlocked.
                let yields = self.stuck_yields.fetch_add(1, Ordering::Relaxed) + 1;
                if yields.is_multiple_of(5_000) && self.locked.load(Ordering::Relaxed) {
                    let (file, line, col) = self.holder_site();
                    log::error!(
                        "[mutex-stuck] @{:#x} held by cpu={} acquired at {}:{}:{}; \
                         contender at {}:{}:{} (yield #{})",
                        core::ptr::addr_of!(self.locked) as usize,
                        self.holder_cpu.load(Ordering::Relaxed),
                        file,
                        line,
                        col,
                        core::panic::Location::caller().file(),
                        core::panic::Location::caller().line(),
                        core::panic::Location::caller().column(),
                        yields,
                    );
                }
                // A fresh spin window per yield cycle.
                spins = 0;
            }
        }
    }

    /// Try to acquire the mutex without blocking.
    pub fn try_lock(&self) -> Option<KernelMutexGuard<'_, T>> {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            let gen = self.record_holder(core::panic::Location::caller());
            Some(KernelMutexGuard { mutex: self, gen })
        } else {
            None
        }
    }

    /// Returns a mutable reference to the underlying data.
    pub fn get_mut(&mut self) -> &mut T {
        // SAFETY: `&mut self` proves no guards exist.
        unsafe { &mut *self.data.get() }
    }

    /// Returns whether the mutex is currently locked.
    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }

    /// #967: whether THIS CPU is the recorded holder. Callers about
    /// to acquire a lock re-entrantly-unsafe structure (e.g. the VMO
    /// reparent taking `parent.inner`) use this as a tripwire: a
    /// positive means some path dropped an object under this lock and
    /// its drop glue is re-entering — the self-deadlock family where
    /// a mutex's recorded holder is also its contender.
    ///
    /// Returns `false` when the CPU-id hook is not registered
    /// (`current_cpu()` == `usize::MAX` — libos/unit-test builds): an
    /// unknown CPU can never be the holder.
    pub fn held_by_current_cpu(&self) -> bool {
        let cpu = current_cpu();
        cpu != usize::MAX
            && self.locked.load(Ordering::Relaxed)
            && self.holder_cpu.load(Ordering::Relaxed) == cpu
    }
}

// ── Guard ───────────────────────────────────────────────────────────

/// RAII guard that releases the mutex on drop.
pub struct KernelMutexGuard<'a, T: ?Sized> {
    mutex: &'a KernelMutex<T>,
    /// #943: the acquisition generation this guard's release must
    /// match to clear the holder attribution.
    gen: usize,
}

impl<T: ?Sized> Deref for KernelMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard exists only while its mutex acquisition
        // succeeded — exclusive access, and Deref shares it within
        // the guard's lifetime.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T: ?Sized> DerefMut for KernelMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: &mut self — the guard's exclusivity carries.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T: ?Sized> Drop for KernelMutexGuard<'_, T> {
    fn drop(&mut self) {
        // #943: release the lock FIRST. The old order (clear the
        // holder attribution, then unlock) left a window where a
        // spinner's stuck-report saw a LOCKED mutex with cleared
        // holder fields — misattributing a half-released lock as
        // "held by cpu=0 at <unknown>" (observed live: a holder
        // suspended between the two stores during the #943 wedge
        // forensics). Releasing first closes that window; a stuck
        // report can now only fire on a genuinely held lock.
        self.mutex.locked.store(false, Ordering::Release);
        // Clear the attribution only if no new holder acquired in the
        // meantime — otherwise we would clobber ITS record.
        if self.mutex.holder_gen.load(Ordering::Relaxed) == self.gen {
            self.mutex.holder_cpu.store(0, Ordering::Relaxed);
            self.mutex.holder_loc.store(0, Ordering::Relaxed);
        }
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for KernelMutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.try_lock() {
            Some(guard) => write!(f, "KernelMutex {{ data: {:?} }}", &*guard),
            None => write!(f, "KernelMutex {{ <locked> }}"),
        }
    }
}

impl<T: Default> Default for KernelMutex<T> {
    fn default() -> Self {
        KernelMutex::new(T::default())
    }
}

impl<T> From<T> for KernelMutex<T> {
    fn from(data: T) -> Self {
        Self::new(data)
    }
}

/// #523 RCA breakpoint target: called when a KernelMutex is contended
/// while this CPU holds an IrqLock — the genuine #829 anomaly. A gdb
/// breakpoint at its entry stops the system with the live call
/// hierarchy intact. Arguments (SysV ABI): rdi = mutex address,
/// rsi = `core::panic::Location` of the acquiring caller. The volatile
/// reads keep LTO from eliminating the (otherwise empty) body.
#[cfg(target_os = "none")]
#[no_mangle]
#[inline(never)]
pub extern "C" fn lock_anomaly_detected(mutex: *const (), caller: *const ()) {
    // SAFETY: volatile re-reads of the anomaly-report arguments so
    // the optimizer cannot collapse repeated reports — the values
    // are opaque diagnostics pointers, never dereferenced.
    unsafe {
        core::ptr::read_volatile(&mutex);
        core::ptr::read_volatile(&caller);
    }
}

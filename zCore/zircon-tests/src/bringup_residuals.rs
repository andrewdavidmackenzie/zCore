//! Regression tests for the residual #523 bringup classes (#1032).
//!
//! The #976 audit classified the bringup-path bug families that the
//! Rust suite missed. The minimum regression set landed (#1025,
//! #1029, #1031); this module covers the remaining classes:
//!
//! 1. **Executor liveness / scheduler desync** (#950, #952, #962) —
//!    SMP park/wake stress with thread churn. A lost park/wake
//!    manifests as a hang (the `[frozen]`/`[stuck]` families); the
//!    test asserts round-trip progress instead.
//! 2. **IRQ flood / deferred drain** (#954) — virtual interrupts
//!    bound to a port, trigger/ack flood. Exercises the
//!    `push_interrupt` queue, the ack state machine (including the
//!    NeedAck coalescing), and the deferred-interrupt drain path.
//! 3. **Register-before-configure** (#958) — a `new_physical` create
//!    on a kernel-owned line must fail cleanly at registration,
//!    BEFORE the controller's trigger mode is touched.
//! 4. **Kernel page fault → trap-fatal, not panic** (#965) — a
//!    kernel-mode fault in a running thread must stage that thread's
//!    death (trap-fatal path: `queue_reap` → reaper kills the thread
//!    and exits its process with TASK_RETCODE_EXCEPTION_KILL), not
//!    panic the kernel.
//!
//! Items 1–2 are kernel-object-level (no MMU/IRQ controller needed)
//! and run through the kernel test runner on bare-metal QEMU on both
//! arches. They are NOT registered with the host `cargo test` harness:
//! the suite's host path has no async runner (the same is true of
//! every async module in this crate — see futex_extra); host
//! registration would need a block_on harness (tracked in #1032).
//! Items 3–4 are bare-metal only: the physical-IRQ scheme and the
//! kernel-trap reaper exist only in the booted kernel (libos has no
//! IRQ controller, and `spawn_reaper` runs at kernel boot, not in
//! the host test harness).

use crate::helpers::{self, TestContext};
use zircon_object::dev::Interrupt;
use zircon_object::object::{KernelObject, Signal};
use zircon_object::signal::{Port, PortPacketRepr};
use zircon_object::task::{CurrentThread, Job, Process, Task, Thread, ThreadState};
use zircon_object::ZxError;

extern crate alloc;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};

use helpers::{SyncCompletion, SYNC_SIGNALED, SYNC_UNSIGNALED, SYNC_UNSIGNALED_WITH_WAITERS};

// ── 1. Executor liveness: park/wake stress ──────────────────────────

const STRESS_WORKERS: usize = 6;
const STRESS_ROUNDS: usize = 200;

/// Per-worker handshake state: each round the driver signals `go`,
/// the worker wakes (parks on `go`'s futex in between), resets it,
/// and signals `ack`.
struct ParkWakeWorker {
    go: Arc<SyncCompletion>,
    ack: Arc<SyncCompletion>,
    rounds_done: AtomicUsize,
}

/// Helper: wait for a SyncCompletion to be signaled from inside a
/// thread, using the libsync protocol (CAS → futex_wait with the
/// thread as owner so Thread::kill can interrupt the park). This is
/// a REAL park: the executor parks the task and the wake must find
/// it — the machinery the #950/#952/#962 families broke.
async fn completion_wait(thread: &CurrentThread, completion: &SyncCompletion) {
    let inner_thread = thread.inner();
    // C: atomic_compare_exchange_strong(futex, &prev, WITH_WAITERS)
    let _ = completion.value.compare_exchange(
        SYNC_UNSIGNALED,
        SYNC_UNSIGNALED_WITH_WAITERS,
        Ordering::SeqCst,
        Ordering::Acquire,
    );
    let prev = completion.value.load(Ordering::Acquire);
    if prev == SYNC_SIGNALED {
        return; // already signaled
    }
    loop {
        let wait_future = core::pin::pin!(completion.futex.wait_with_owner(
            SYNC_UNSIGNALED_WITH_WAITERS,
            Some(inner_thread.clone()),
            None,
        ));
        // Cancellable wait: Thread::kill interrupts blocking_run.
        let result = thread
            .blocking_run(
                wait_future,
                ThreadState::BlockedFutex,
                core::time::Duration::from_secs(3600),
                None,
            )
            .await;
        match result {
            Ok(()) => return,
            Err(ZxError::TIMED_OUT) => continue, // spurious — re-check
            Err(_) => return,                    // killed/cancelled
        }
    }
}

fn park_wake_worker_fn(
    thread: CurrentThread,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        let inner = thread.inner();
        let worker = inner
            .ext()
            .downcast_ref::<Arc<ParkWakeWorker>>()
            .expect("ParkWakeWorker ext missing")
            .clone();
        for _ in 0..STRESS_ROUNDS {
            // Park until the driver signals this round.
            completion_wait(&thread, &worker.go).await;
            worker.go.reset();
            worker.rounds_done.fetch_add(1, Ordering::Release);
            // Ack the round so the driver observes progress.
            worker.ack.signal();
        }
        // CurrentThread drop calls terminate() → TERMINATED.
    })
}

/// Round-trip park/wake stress: N workers × R rounds, each round
/// parks every worker on its own completion and wakes it, with
/// short-lived thread churn interleaved. Regression for the
/// frozen-executor families (#950/#952/#962): a lost wake hangs a
/// round forever; a demoted executor that never resumes its parked
/// tasks hangs the same way. The test completing within the round
/// budget IS the assertion.
async fn executor_liveness_park_wake_stress() {
    let _ctx = TestContext::new();
    let job = Job::new_parentless_job();
    let proc = Process::create(&job, "stress-proc").unwrap();

    let workers: Vec<Arc<ParkWakeWorker>> = (0..STRESS_WORKERS)
        .map(|_| {
            Arc::new(ParkWakeWorker {
                go: Arc::new(SyncCompletion::new()),
                ack: Arc::new(SyncCompletion::new()),
                rounds_done: AtomicUsize::new(0),
            })
        })
        .collect();

    let threads: Vec<Arc<Thread>> = workers
        .iter()
        .map(|w| {
            let thread = Thread::create_with_ext(&proc, "park-wake-worker", w.clone()).unwrap();
            thread.start(park_wake_worker_fn).unwrap();
            thread
        })
        .collect();

    for round in 0..STRESS_ROUNDS {
        // Wake every worker for this round.
        for w in &workers {
            w.go.signal();
        }
        // Interleave churn: spawn and kill a short-lived thread every
        // 20 rounds — executor spawn/despawn and thread teardown
        // interleaved with the park/wake machinery.
        if round % 20 == 0 {
            let churn = Thread::create_with_ext(&proc, "churn", ()).unwrap();
            churn.start(helpers::test_loop_thread_fn).unwrap();
            churn.kill();
            let ko: Arc<dyn KernelObject> = churn.clone();
            ko.wait_signal(Signal::THREAD_TERMINATED).await;
        }
        // Observe every worker's ack before starting the next round.
        for w in &workers {
            while !w.ack.signaled() {
                // Yield while polling: on SMP the ack arrives from a
                // woken worker on another CPU; on libos single-CPU the
                // yield lets the worker run. A lost wake hangs here and
                // CI flags the suite hang (progress is the assertion).
                hal_impl::thread::yield_now().await;
            }
            w.ack.reset();
        }
    }

    // All workers must have completed every round.
    for w in &workers {
        assert_eq!(w.rounds_done.load(Ordering::Acquire), STRESS_ROUNDS);
    }

    // Clean up: kill the workers (parked waiting for a round that
    // never comes — the cancellable wait lets kill interrupt them).
    for t in &threads {
        t.kill();
    }
    for t in &threads {
        let ko: Arc<dyn KernelObject> = t.clone();
        ko.wait_signal(Signal::THREAD_TERMINATED).await;
    }
}

// ── 2. IRQ flood: deferred drain + ack state machine ────────────────

const FLOOD_INTERRUPTS: usize = 8;
const FLOOD_ROUNDS: usize = 50;

/// Trigger/ack flood: M port-bound virtual interrupts × R rounds
/// exercising the full delivery state machine:
/// - the DEFERRED hardware path (#954): `simulate_hardware_interrupt`
///   enqueues the delivery (IRQ-context semantics — the port push is
///   deferred); `drain_deferred_interrupts` applies it. Userspace
///   `trigger()` pushes synchronously, so the drain only becomes
///   load-bearing through this path (CodeRabbit #1117).
/// - NeedAck coalescing: a synchronous trigger while NeedAck records
///   a pending timestamp and queues NO second packet.
/// - the ack re-trigger path: ack with a pending timestamp queues a
///   new packet and stays NeedAck.
/// - the ack-to-Idle transition: ack with no pending.
///
/// The port is FIFO per push order, so key arrivals are deterministic.
async fn irq_flood_deferred_drain_stress() {
    let _ctx = TestContext::new();
    // The port MUST have BIND_TO_INTERRUPT: Fuchsia's
    // PortDispatcher::Wait only services the interrupt-packet queue
    // when the port was created with the option (interrupt packets
    // bound to a plain port are silently stranded — matched exactly
    // by zCore's Port::wait gating on can_bind_to_interrupt).
    let port = Port::new(zircon_object::signal::PortOptions::BIND_TO_INTERUPT.bits()).unwrap();
    let interrupts: Vec<Arc<Interrupt>> = (0..FLOOD_INTERRUPTS)
        .map(|i| {
            let irq = Interrupt::new_virtual();
            irq.bind(&port, i as u64).unwrap();
            irq
        })
        .collect();

    for _round in 0..FLOOD_ROUNDS {
        // Fire every interrupt the way the hardware handler does:
        // deferred delivery, then apply the drain so the packets land.
        for irq in interrupts.iter() {
            irq.simulate_hardware_interrupt();
        }
        zircon_object::dev::drain_deferred_interrupts();

        // Phase 1: exactly one packet per interrupt from the deferred
        // deliveries. ORDER IS NOT ASSERTED here: the deferred queue
        // is drained by every CPU's executor loop (run_deferred_drain
        // runs on each pass) and a port-lock contention re-queues a
        // delivery at the BACK (try_push_interrupt's contract) — so
        // multi-CPU runs interleave push order nondeterministically.
        // Coverage is the invariant: all M keys, each exactly once.
        let mut delivered = 0u64;
        for _ in 0..FLOOD_INTERRUPTS {
            let packet = port.wait().await;
            let repr = PortPacketRepr::from(&packet);
            let bit = 1u64 << repr.key;
            assert_eq!(
                delivered & bit,
                0,
                "interrupt {} delivered twice in one round",
                repr.key
            );
            delivered |= bit;
        }
        assert_eq!(
            delivered,
            (1u64 << FLOOD_INTERRUPTS) - 1,
            "every interrupt must deliver exactly one deferred packet"
        );
        // A synchronous trigger while NeedAck must COALESCE: pending
        // timestamp only, no second packet. (Timestamp must be
        // NONZERO — 0 is the state machine's "no pending" sentinel.)
        for irq in interrupts.iter() {
            irq.trigger(1 + _round as i64).unwrap();
        }
        // Ack #1: each interrupt has a pending re-trigger (the second
        // trigger's timestamp) — ack consumes it, queues a NEW packet
        // (still NeedAck), and reports true.
        for irq in &interrupts {
            let consumed = irq.ack().unwrap();
            assert!(consumed, "pending re-trigger must be consumed by ack");
        }
        // Phase 2: the re-trigger packets, in ack order.
        for i in 0..FLOOD_INTERRUPTS {
            let packet = port.wait().await;
            let repr = PortPacketRepr::from(&packet);
            assert_eq!(repr.key, i as u64, "re-trigger packet order");
        }
        // Ack #2: no pending timestamp now — the interrupt transitions
        // back to Idle so the next round starts fresh.
        for irq in &interrupts {
            let consumed = irq.ack().unwrap();
            assert!(!consumed, "second ack must return to Idle");
        }
    }
}

// ── 3. Register-before-configure (#958) — bare-metal only ───────────

/// A `new_physical` create on a line already owned by the kernel must
/// fail at REGISTRATION with INVALID_ARGS, before the controller's
/// trigger mode is touched. Regression for #958: the previous order
/// (configure-then-register) reprogrammed the kernel-owned line to
/// the requester's mode — the userspace uart16550 driver's failed
/// `zx_interrupt_create(COM1, EDGE_LOW)` silently reprogrammed the
/// kernel's edge-HIGH UART line to edge-low and the console died.
///
/// The kernel takes ownership of a free SPI via the hal IRQ scheme,
/// then the create attempt must fail cleanly.
///
/// TODO(test): the full invariant also asserts the line's trigger
/// mode is UNCHANGED after the failed create; there is no mode-probe
/// API, so that half needs a QEMU-level check (read GICD_ICFGR
/// around the create). Tracked by #1032.
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
fn interrupt_create_kernel_owned_line_rejected() {
    use zircon_object::dev::InterruptOptions;
    let _ctx = TestContext::new();
    // A free SPI on QEMU virt's GICv2: above the virtio/PPI range,
    // below nirqs (288); MSI allocation does not exist on aarch64
    // (msi_alloc_block returns NOT_SUPPORTED), so nothing claims it.
    const FREE_SPI: usize = 200;

    // Kernel takes ownership of the line (empty handler).
    hal_impl::interrupt::register_irq_handler(FREE_SPI, Box::new(|| {}))
        .expect("taking ownership of a free SPI");

    // The create attempt on the kernel-owned line must fail.
    let err = Interrupt::new_physical(FREE_SPI, InterruptOptions::MODE_EDGE_LOW)
        .expect_err("create on kernel-owned line must fail");
    assert_eq!(err, ZxError::INVALID_ARGS);

    // Release the line so nothing after the test is affected.
    hal_impl::interrupt::unregister_irq_handler(FREE_SPI).expect("releasing the free SPI");
}

// ── 4. Kernel page fault → trap-fatal (#965) — bare-metal only ──────

/// A kernel-mode fault inside a running thread must take the
/// trap-fatal path: the thread is staged for death
/// (`handle_kernel_trap_fatal` → `queue_reap`), the reaper completes
/// it in task context (thread killed, process exited with
/// TASK_RETCODE_EXCEPTION_KILL), and the KERNEL KEEPS RUNNING — the
/// test harness itself surviving past the fault is the assertion
/// that this was not a panic (#965's original failure mode).
///
/// The zircon-tests thread is a kernel coroutine, so any fault it
/// makes is a kernel-mode fault — the exact #965 path.
#[cfg(target_os = "none")]
async fn kernel_fault_routes_to_trap_fatal() {
    use zircon_object::task::TASK_RETCODE_EXCEPTION_KILL;
    let _ctx = TestContext::new();
    let job = Job::new_parentless_job();
    let proc = Process::create(&job, "trap-fatal-proc").unwrap();
    let thread = Thread::create_with_ext(&proc, "faulting-thread", ()).unwrap();
    thread.start(kernel_fault_thread_fn).unwrap();

    // The reaper polls every 50ms; wait for the staged death to
    // complete. Poll with yields rather than a parked wait_signal:
    // the wake from the reaper's CPU is a cross-CPU IPI, exactly the
    // path the #523/#1095 wake-loss families make flaky under TCG —
    // a yield-poll keeps this CPU running so the signal is observed
    // directly, and the bound turns a reaper regression into a test
    // FAILURE instead of a suite hang. A regression to the panic path
    // kills the kernel and the whole suite dies here — visible in CI.
    let mut terminated = false;
    for _ in 0..100_000 {
        if thread.signal().contains(Signal::THREAD_TERMINATED) {
            terminated = true;
            break;
        }
        hal_impl::thread::yield_now().await;
    }
    assert!(
        terminated,
        "THREAD_TERMINATED never fired — reaper did not complete the staged death"
    );
    log::warn!(
        "[br] trap-fatal: TERMINATED observed, state={:?}",
        thread.state()
    );
    assert_eq!(thread.state(), ThreadState::Dead);

    // The process must have been exited by the reaper with the
    // exception-kill retcode (the same observable a userspace crash
    // produces — component_manager sees this).
    let info = proc.get_info();
    log::warn!("[br] trap-fatal: retcode={}", info.return_code);
    assert_eq!(
        info.return_code, TASK_RETCODE_EXCEPTION_KILL,
        "process retcode must be the exception-kill code, got {}",
        info.return_code
    );
}

/// The faulting thread's future: dereferences an unmapped address in
/// kernel mode. The address must be genuinely unmapped in the CURRENT
/// page tables — pitfalls measured on aarch64: user-range addresses
/// under the kernel's coarse MMIO block mappings (e.g. 0xdead0000 in
/// QEMU's PCI hole) read as zeros without faulting, and anything in
/// the kernel direct map (phys + 0xffff000000000000) is likewise
/// mapped. 0x2000_0000 is user range with no device under it (the
/// virt MMIO devices sit at 0x08000000-0x0a000000) and the kernel-test
/// process maps no user memory — the read faults with a kernel ELR
/// (current-EL exception), which the trap handler must route to
/// trap-fatal.
fn kernel_fault_thread_fn(
    thread: CurrentThread,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        // Keep the CurrentThread alive for the coroutine's lifetime:
        // it is dropped (→ terminate()) when the future completes —
        // the whole "thread body" contract. An underscore-named
        // unused parameter would drop EARLY (at the fn's return, in
        // the spawner's context), killing the thread before its
        // first poll.
        let _current = thread;
        // SAFETY: deliberately faults — this is the point of the test.
        // 0x0800_0000 is the GIC distributor's physical window: mapped
        // as a device page with access-flag faults on access (proven
        // by the #1095 hunt's kfault captures), and — critically — NOT
        // in QEMU's zero-returning PCI hole (0xdead0000-class addresses
        // read as zeros without faulting) and NOT under the kernel
        // direct map (phys + 0xffff000000000000, always mapped).
        let v = unsafe { core::ptr::read_volatile(0x0800_0000usize as *const u64) };
        core::hint::black_box(v);
        panic!("FAULT DID NOT FIRE — read_volatile of unmapped memory returned");
    })
}

// ── Module runner ───────────────────────────────────────────────────

/// Cross-mode tests (libos host + bare-metal).
pub async fn run_all() {
    log::warn!("[br] park_wake start");
    executor_liveness_park_wake_stress().await;
    log::warn!("[br] park_wake done");
    irq_flood_deferred_drain_stress().await;
    log::warn!("[br] irq_flood done");
}

/// Bare-metal-only tests (physical IRQ scheme + trap-fatal reaper).
#[cfg(target_os = "none")]
pub async fn run_baremetal() {
    #[cfg(target_arch = "aarch64")]
    interrupt_create_kernel_owned_line_rejected();
    // #965's trap-fatal test — ACTIVE since the post-abandon liveness
    // fixes: (1) the reaper (spawned in the baremetal-test boot),
    // (2) exit-before-kill retcode ordering,
    // (3) Thread::complete_staged_death for abandoned threads,
    // (4) abandon_current_poll's mirror-based mid-poll fallback (a
    // build-layout-sensitive window can read a stale task_id == 0 at
    // a mid-poll fault; the per-CPU last_polled_task mirror is
    // same-CPU coherent for synchronous faults), and (5) the
    // unconditional abandoned-retire at the run_until_idle landing.
    const RUN_TRAP_FATAL_TEST: bool = true;
    #[allow(unused_variables)]
    if RUN_TRAP_FATAL_TEST {
        kernel_fault_routes_to_trap_fatal().await;
    }
}

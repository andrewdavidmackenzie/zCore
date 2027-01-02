#![cfg_attr(not(feature = "libos"), no_std)]
#![cfg_attr(not(feature = "libos"), no_main)]
#![allow(static_mut_refs)]

#[cfg(test)]
#[macro_use]
extern crate std;

// Zircon is always the base flavour. Linux is additive.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use object::{kobject::KernelObject, task::Process};

extern crate alloc;
#[macro_use]
extern crate log;

mod logging;

#[cfg(not(feature = "baremetal-test"))]
mod fs;
mod handler;
#[cfg(all(feature = "libos", feature = "linux"))]
mod hostfs;

/// LibOS entry point.
#[cfg(feature = "libos")]
fn main() {
    primary_core_init(hal_impl::KernelConfig {
        cmdline: option_env!("ZCORE_CMDLINE").unwrap_or("LOG=warn"),
        ..Default::default()
    });
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// Primary boot entry point, called by platform-specific entry code in hal-impl.
#[no_mangle]
pub extern "Rust" fn primary_core_init(config: hal_impl::KernelConfig) -> ! {
    logging::init(logging::parse_log_level(config.cmdline));
    // #1107 (CodeRabbit): settle the aarch64 timer/GIC counter mode
    // from the compile-time cmdline BEFORE the first timestamped log
    // line — memory::init() logs immediately after this, and a later
    // mode flip (DTB parse) would put early and late timestamps in
    // different clock-domain counters under HVF.
    hal_impl::early_cmdline_init(config.cmdline);
    hal_impl::memory::init();
    hal_impl::primary_init_early(config, &handler::ZcoreKernelHandler);

    hal_impl::memory::insert_regions(&hal_impl::mem::free_pmem_regions());
    hal_impl::primary_init();

    // Deferred-timer wake drain (#523/#829): timer callbacks may only
    // do lock-free work (they run under the NAIVE_TIMER spinlock with
    // interrupts disabled); the heavy part — signal delivery, waiter
    // wakeups — is deferred and drained in task context where locks
    // can be taken and yields are safe. The drain runs once per
    // executor-loop iteration on every CPU (registered with the
    // executor here): hot while tasks run, at timer-tick rate (~100Hz)
    // while parked in WFI. This replaces the old dedicated yield-poll
    // drain task, whose 190k wakes/sec storm exposed latent lost-wake
    // races (ChannelTest.CallPending* hangs) and hung shutdown by
    // keeping task_num > 0 forever.
    executor::set_deferred_drain_fn(|| {
        // Deferred level-interrupt port deliveries (#523 aarch64 D2).
        // The dedicated drain task can park on a lost timer wake, so also
        // apply deliveries on every executor pass. The drain is
        // non-blocking (try-lock) and re-queues on contention, so the
        // executor never spins on the port lock (#943/#C5).
        object::dev::drain_deferred_interrupts();
        hal_impl::timer::drain_deferred_timer_callbacks();
        // Debuglog readers wait on ZX_LOG_READABLE; writers only set a
        // flag (the waker chain is not IRQ-safe), so signal from here.
        object::debuglog::drain_readable();
        // Deferred VMR invalidations (contended range_change): drain
        // before task dispatch so userspace never observes stale
        // mappings after a truncate/resize.
        object::vm::drain_deferred_range_changes();
        // Release the applied entries' parked mapping references
        // (#947): their final Drop takes the mapping's VMO lock, which
        // is free here (task context, before any task dispatch) — the
        // drain itself may run under a caller's VMO lock and must not
        // drop them inline.
        object::vm::release_orphaned_mappings();
        // Release quarantined page tables (#1103): frames held back at
        // drop time because a CPU still had the dying table loaded in
        // CR3. Releasing here keeps the straggler CPU safe (its table
        // stays valid until it switches away) while bounding the
        // frame hold. Empty in normal operation (an atomic count
        // check), so the per-pass cost is one load.
        hal_impl::release_quarantined_page_tables();
        // NOTE: deferred interrupt deliveries (#943/#C5) are NOT
        // drained here — the port push can contend the port IrqLock
        // with a task parked inside the port's signal callbacks
        // (audit #13), and blocking the executor loop on it froze
        // the scheduler (the PortStressTest regression). They drain
        // from a dedicated kernel task that can park safely — see
        // spawn_interrupt_drain below.
    });

    #[cfg(feature = "baremetal-test")]
    {
        // #1032/#965: spawn the kernel-trap reaper, matching the real
        // boot — the trap-fatal staging path (handle_kernel_trap_fatal
        // → queue_reap) needs a task-context completion half, and the
        // baremetal-test boot previously ran without one: any test
        // faulting mid-poll stranded a staged death forever.
        // The deferred-interrupt drain task is deliberately NOT
        // spawned here: nothing in the test kernel produces deferred
        // deliveries (the virtual-interrupt tests drive
        // drain_deferred_interrupts directly for determinism), and a
        // concurrent drain task would race the direct drain —
        // reordering port packets nondeterministically (observed on
        // x86_64's 8 CPUs: the global DEFERRED_DELIVERIES queue is
        // drained wholesale, so a task draining between the test's
        // simulate and drain calls splits the batch).
        handler::spawn_reaper();
        STARTED.store(true, Ordering::SeqCst);
        run_builtin_tests()
    }

    #[cfg(not(feature = "baremetal-test"))]
    {
        // Kernel-trap reaper (#523): completes staged thread deaths in
        // task context after executor::abandon_current_poll redirected
        // a faulted CPU. Must be spawned after the executor runtimes
        // exist (primary_init → smp::boot_application_processors).
        handler::spawn_reaper();
        // Deferred-interrupt drain task (#943/#C5): applies the port
        // pushes + signal wakes that IRQ context deferred. A dedicated
        // task, NOT the executor-loop drain: the port push can contend
        // the port IrqLock with a task parked inside the port's signal
        // callbacks (audit #13) — blocking the executor loop on it
        // froze the scheduler (the PortStressTest regression); a task
        // just parks and resumes.
        handler::spawn_interrupt_drain();
        object::signal::port::spawn_port_diag_task();
        // #1103/#1146: wire the object-layer wake-loss probe into the
        // executor's lost-wake responder (evidence: a port or channel
        // READABLE with work queued while its waiter sleeps).
        executor::task_collection::set_wake_loss_probe(object::probe_lost_wake);
        let options = boot_options();
        info!("Boot options: {:#?}", options);
        apply_channel_cmdline(&options.cmdline);
        let (proc, fuchsia_userboot) = boot_init(options);
        STARTED.store(true, Ordering::SeqCst);
        wait_for_exit(Some(proc), fuchsia_userboot)
    }
}

/// Start the init process specified by ROOTPROC.
///
/// Auto-detects the binary flavour from the ELF header:
/// - ELFOSABI_ZIRCON (0xFC) → Zircon process (petal)
/// - Anything else → Linux process (if `linux` feature compiled in)
/// - Falls back to Zircon userboot if no rootfs is available
#[cfg(not(feature = "baremetal-test"))]
fn boot_init(options: BootOptions) -> (alloc::sync::Arc<object::task::Process>, bool) {
    // Register the Zircon spawn config globally so cross-flavour
    // exec can spawn Zircon processes from Linux context.
    object::task::spawn::set_spawn_config(loader::zircon::zircon_spawn_config());

    // Register VMAR permission checker for libos user copies.
    // In libos mode, copy_to_user/copy_from_user call this checker
    // to verify user addresses are in writable/readable VMAR mappings.
    #[cfg(feature = "libos")]
    loader::zircon::register_user_access_checker();

    // Register rootfs reader so zircon-syscall can read files for exec.
    object::task::spawn::set_rootfs_reader(fs::read_rootfs_file);

    // Register Linux spawn function so Zircon processes can cross-spawn
    // Linux binaries (e.g. petal shell running /bin/linux-hello).
    #[cfg(feature = "linux")]
    if let Some(rootfs) = fs::try_rootfs() {
        linux_loader::linux::init_spawn(rootfs);
    }

    let init_path = options.root_proc.split('?').next().unwrap_or("/bin/hello");
    info!("Init process: {}", options.root_proc);

    // Try to read the init binary from rootfs to detect its flavour.
    if let Some(rootfs) = fs::try_rootfs() {
        // ONE metadata decision for both the warning and the boot
        // path: a second is_ok() call would be a TOCTOU window
        // (LibOS can remove the file between the checks) that skips
        // the rootfs boot silently while suppressing the fallback
        // message (#1119 review).
        match rootfs.root_inode().lookup(init_path) {
            Ok(inode) if inode.metadata().is_ok() => {
                let mut header = [0u8; 8];
                let n = inode.read_at(0, &mut header).unwrap_or(0);
                if n < 8 {
                    // #538: degrade to the embedded-ZBI fallback
                    // instead of freezing the machine at boot.
                    error!(
                        "Init binary '{}' too small ({} bytes) — not a valid ELF, falling back to embedded ZBI",
                        init_path, n
                    );
                    return (
                        loader::zircon::run_userboot(load_zbi(), &options.cmdline),
                        false,
                    );
                }
                let flavour = object::task::Flavour::from_elf(&header);
                info!("Detected init flavour: {:?}", flavour);

                match flavour {
                    object::task::Flavour::Zircon => {
                        let mut extra_args: alloc::vec::Vec<alloc::string::String> = options
                            .root_proc
                            .split('?')
                            .skip(1)
                            .map(Into::into)
                            .collect();
                        // Read additional args from /etc/extra-args in rootfs.
                        // Each non-empty line becomes an extra argument.
                        // This allows passing gtest filters at rootfs build
                        // time instead of baking them into ZCORE_CMDLINE,
                        // avoiding kernel rebuilds when only the filter changes.
                        if let Ok(inode) = rootfs.root_inode().lookup("etc/extra-args") {
                            if let Ok(meta) = inode.metadata() {
                                let mut buf = alloc::vec![0u8; meta.size];
                                let n = inode.read_at(0, &mut buf).unwrap_or(0);
                                let content = core::str::from_utf8(&buf[..n]).unwrap_or("");
                                for line in content.lines() {
                                    let line = line.trim();
                                    if !line.is_empty() && !line.starts_with('#') {
                                        extra_args.push(line.into());
                                    }
                                }
                            }
                        }
                        // Rootfs-launched init: wait for the process
                        // itself, NOT the root job — the flag may be
                        // set for the Fuchsia image while this path
                        // runs a plain Zircon init from rootfs, and
                        // an init that exits leaving children (the
                        // core-tests runner) must still reset the
                        // kernel (#523 review).
                        // #538: on a rootfs failure (missing/unreadable
                        // init), fall back to the embedded ZBI rather
                        // than panicking at boot.
                        return match loader::zircon::run_from_rootfs(rootfs, init_path, extra_args)
                        {
                            Ok(proc) => (proc, false),
                            Err(e) => {
                                error!(
                                    "rootfs boot failed ({:?}), falling back to embedded ZBI",
                                    e
                                );
                                (
                                    loader::zircon::run_userboot(load_zbi(), &options.cmdline),
                                    false,
                                )
                            }
                        };
                    }
                    #[cfg(feature = "linux")]
                    object::task::Flavour::Linux => {
                        let args = options.root_proc.split('?').map(Into::into).collect();
                        let envs = alloc::vec!["PATH=/usr/sbin:/usr/bin:/sbin:/bin".into()];
                        return (linux_loader::linux::run(args, envs, rootfs), false);
                    }
                    #[cfg(not(feature = "linux"))]
                    object::task::Flavour::Linux => {
                        // #538: a deployment mismatch should not
                        // freeze the machine — log and fall back.
                        error!(
                            "Init binary '{}' is a Linux ELF but the linux feature is not compiled in — falling back to embedded ZBI",
                            init_path
                        );
                        return (
                            loader::zircon::run_userboot(load_zbi(), &options.cmdline),
                            false,
                        );
                    }
                    object::task::Flavour::Wasi => {
                        // #538: same — degrade to the fallback.
                        error!(
                            "Init binary '{}' is a WASM file — cannot use as init process, falling back to embedded ZBI",
                            init_path
                        );
                        return (
                            loader::zircon::run_userboot(load_zbi(), &options.cmdline),
                            false,
                        );
                    }
                }
            }
            _ => {
                // A present rootfs without a readable init is a
                // deployment error (wrong image, or a ROOTPROC typo
                // in the harness invocation). The embedded-ZBI
                // fallback below is still correct — the machine must
                // not freeze (#538) — but this case used to fall
                // through with only an info! line, invisible under
                // the test lanes' LOG=warn, silently booting the
                // default program instead of the requested one
                // (found while validating the #1108 lanes: a wrong
                // -initrd made 'hello' "pass" an exception-test run).
                warn!(
                    "Init binary '{}' not found in rootfs — falling back to embedded ZBI",
                    init_path
                );
            }
        }
    }

    // Fall back to the embedded ZBI. The rootfs-present-but-binary-
    // -missing case already warned above; this message covers only a
    // genuinely absent rootfs, so it must not claim one is missing
    // when it exists (#1119 review).
    if fs::try_rootfs().is_none() {
        info!("No rootfs, using embedded ZBI");
    }
    let zbi = load_zbi();
    let proc =
        loader::zircon::run_userboot_or_fuchsia(zbi, &options.cmdline, options.fuchsia_userboot);
    (proc, options.fuchsia_userboot)
}

/// Load the petal ZBI (Zircon Boot Image) for userboot fallback.
///
/// In libOS mode, reads the ZBI file path from the first command-line argument.
/// On bare-metal, returns the ZBI embedded at compile time by `zircon-loader`.
#[cfg(not(feature = "baremetal-test"))]
fn load_zbi() -> impl AsRef<[u8]> {
    #[cfg(feature = "libos")]
    {
        let path = std::env::args().nth(1).expect(
            "Usage: zcore-libos <ZBI_FILE>\n\
             Build a petal ZBI with: cargo petal-zbi --arch aarch64",
        );
        std::fs::read(path).expect("failed to read ZBI file")
    }

    #[cfg(not(feature = "libos"))]
    {
        loader::zircon::embedded_zbi()
    }
}

/// Secondary core/hart initialization (SMP).
///
/// Called by platform-specific entry code in hal-impl when a secondary
/// CPU core starts.
#[no_mangle]
pub extern "Rust" fn secondary_core_init() -> ! {
    while !STARTED.load(Ordering::SeqCst) {
        core::hint::spin_loop();
    }
    hal_impl::secondary_init();
    info!("secondary core {} initialized", hal_impl::cpu::cpu_id());
    wait_for_exit(None, false)
}

/// Wait for the init process to exit, then reset the system.
///
/// On the primary core, waits for the init process to signal termination
/// (either `PROCESS_TERMINATED` or `USER_SIGNAL_0`), logs the exit code,
/// and resets. On secondary cores, enters the executor idle loop to
/// service tasks spawned by the primary core (the future never completes).
fn wait_for_exit(proc: Option<Arc<Process>>, fuchsia_userboot: bool) -> ! {
    let exit_code = if let Some(proc) = proc {
        let future = async move {
            use object::kobject::Signal;
            if fuchsia_userboot {
                // Fuchsia semantics: userboot exiting after handing off
                // to the next program is normal — the system lives as
                // long as the root job has children. Wait for the root
                // job to become empty (JOB_NO_CHILDREN) instead of for
                // the first process to exit.
                let job: Arc<dyn KernelObject> = object::task::Job::root();
                job.wait_signal(Signal::JOB_NO_CHILDREN).await;
                // Report userboot's own exit status: after a normal
                // handoff it exited 0 long ago; a nonzero code means
                // it died before starting a successor (review: the
                // old code reported 0 unconditionally).
                proc.exit_code().unwrap_or(0) as i32
            } else {
                let object: Arc<dyn KernelObject> = proc.clone();
                // Wait for either termination signal — Linux processes use
                // PROCESS_TERMINATED, Zircon processes use USER_SIGNAL_0.
                // In dual-flavour mode, wait for either.
                let signal = Signal::PROCESS_TERMINATED | Signal::USER_SIGNAL_0;
                object.wait_signal(signal).await;
                check_exit_code(proc)
            }
        };
        hal_impl::run_executor(future)
    } else {
        // Secondary core: enter the executor idle loop to service
        // tasks spawned by the primary core. The future never
        // completes — secondary cores run until the system shuts down.
        let future = core::future::pending::<i32>();
        hal_impl::run_executor(future)
    };
    info!("exiting with code {}", exit_code);
    hal_impl::cpu::reset()
}

fn check_exit_code(proc: Arc<Process>) -> i32 {
    let code = proc.exit_code().unwrap_or(-1);
    if code != 0 {
        error!(
            "process {:?}({}) exited with code {:?}",
            proc.name(),
            proc.id(),
            code
        );
    } else {
        info!(
            "process {:?}({}) exited with code 0",
            proc.name(),
            proc.id()
        )
    }
    code as i32
}

// ── Built-in test runner ─────────────────────────────────────────────

#[cfg(feature = "baremetal-test")]
fn run_builtin_tests() -> ! {
    // Use console_write_fmt for markers that must survive LTO.
    // warn!/info! macros get stripped by LTO in release builds.
    hal_impl::console::console_write_fmt(format_args!(
        "=== Running built-in Rust zircon-tests ===\n"
    ));
    // The deferred-interrupt drain task (#943/#C5): interrupt tests
    // exercise EventInterrupt port delivery, which the IRQ-context
    // handler defers — without the drain task the packets never land.
    handler::spawn_interrupt_drain();
    let future = async {
        tests::run_all().await;
        0i32
    };
    let exit_code = hal_impl::run_executor(future);
    if exit_code == 0 {
        hal_impl::console::console_write_fmt(format_args!("=== All tests passed ===\n"));
    }
    hal_impl::console::console_write_fmt(format_args!(
        "test runner exiting with code {}\n",
        exit_code
    ));
    hal_impl::cpu::reset()
}

// ── Boot options ─────────────────────────────────────────────────────

#[derive(Debug)]
#[cfg(not(feature = "baremetal-test"))]
struct BootOptions {
    cmdline: alloc::string::String,
    /// Root process path (e.g. "/bin/busybox?sh" or "/bin/hello").
    root_proc: alloc::string::String,
    /// Boot Fuchsia's real userboot as the first process via the
    /// handles-only two-message protocol (issue #523 Phase C).
    /// Set by `kernel.fuchsia-userboot=true` on the cmdline.
    fuchsia_userboot: bool,
}

/// Parse boot options from the kernel command line.
///
/// Extracts `ROOTPROC=<path>` from the cmdline provided by hal-impl.
/// Defaults to `/bin/busybox?sh` in Linux mode or `/bin/hello` otherwise.
#[cfg(not(feature = "baremetal-test"))]
fn boot_options() -> BootOptions {
    use alloc::string::ToString;
    let cmdline = hal_impl::boot::cmdline();
    let root_proc = parse_cmdline_value(&cmdline, "ROOTPROC")
        .unwrap_or(if cfg!(feature = "linux") {
            "/bin/busybox?sh"
        } else {
            "/bin/hello"
        })
        .to_string();
    let fuchsia_userboot =
        parse_cmdline_value(&cmdline, "kernel.fuchsia-userboot").is_some_and(|v| v == "true");
    BootOptions {
        cmdline,
        root_proc,
        fuchsia_userboot,
    }
}

/// Extract a value from a "KEY=VALUE KEY2=VALUE2" cmdline string.
#[cfg(not(feature = "baremetal-test"))]
fn parse_cmdline_value<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    for token in cmdline.split_whitespace() {
        let mut iter = token.splitn(2, '=');
        if let (Some(k), Some(v)) = (iter.next(), iter.next()) {
            if k.trim() == key {
                return Some(v.trim());
            }
        }
    }
    None
}

/// #1096: apply the `channel.max_pending_msgs=N` kernel cmdline key.
/// Slow-emulation test lanes (QEMU TCG) lower the per-endpoint
/// pending-message budget to bound the ChannelFullException fill
/// cost; production boots keep Fuchsia's 63,488 default so userspace
/// bursts that Fuchsia queues never hit our policy-exception kill
/// path.
#[cfg(not(feature = "baremetal-test"))]
fn apply_channel_cmdline(cmdline: &str) {
    if let Some(v) = parse_cmdline_value(cmdline, "channel.max_pending_msgs") {
        match v.parse::<usize>() {
            Ok(n) => match object::ipc::set_max_pending_msgs(n) {
                // warn (not info): test lanes run LOG=warn, and this
                // override's presence/absence must be visible in the
                // boot log to verify the knob took effect.
                Ok(()) => warn!("channel.max_pending_msgs={n}"),
                Err(e) => warn!("channel.max_pending_msgs: {e} (ignoring)"),
            },
            Err(_) => warn!("channel.max_pending_msgs: invalid value {v:?} (ignoring)"),
        }
    }
}

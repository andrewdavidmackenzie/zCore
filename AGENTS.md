# zCore Updated

## Lock ordering and the type-level lockgraph (#829)

**The kernel enforces lock ordering at compile time.** Multi-lock
paths acquire through `lock::lockgraph` contexts (`Locked::new(..)`
→ `lock_and::<Level>()`); reverse-order acquisitions are compile
errors. The lock fields are `pub(super)` — raw `.lock()` from
outside the defining module's subtree is also a compile error.

### Lock primitives

| Primitive | Use | Never use for |
|---|---|---|
| `lock::IrqLock` | Interrupt-context access (timer IRQ, console, allocator, drivers, UART) | Kernel object state |
| `lock::KernelMutex` | Task-context kernel object state (spin ~150µs then yield; preemptible while held) | Interrupt context |
| `lock::RwLock` | Read-heavy interrupt-safe access | — |

### The graph (declared in each family's `lock_order.rs`)

```text
Task family (task/lock_order.rs):
  Unlocked → JobInnerLock → ProcessInnerLock → ThreadInnerLock

VM family (vm/lock_order.rs):
  Unlocked → VmarInnerLock  ──→ VmMappingInnerLock ──→ PageTableLock
  Unlocked → StreamInnerLock ↘   ↗
  Unlocked → VmObjectInnerLock ──┘ (→ PageTableLock)

Futex family (signal/lock_order.rs):
  Unlocked → FutexInnerLock → WaiterInnerLock

Executor (executor/lock_order.rs):
  Unlocked → SchedStateLock → FutureCollectionLock
```

Each edge cites the blocking acquisition site that requires it.
Each family has compile-fail acceptance tests reproducing the
historical deadlock patterns (now compile errors).

### Rules for new code

1. **Acquire through contexts**: `Locked::new(&obj).lock_and::<Level>()`
2. **Never hold a guard across a cross-lock call** unless the graph
   declares that edge (collect-then-act is the default pattern)
3. **Same-type disciplines** (documented, not graph-expressible):
   - COW tree: never hold one VMO's lock across another VMO's lock
   - VMAR tree: parent before child
   - Socket endpoint pairs / futex requeue: sorted-by-address
   - Executor cross-CPU steal: destination via try_lock only
4. **New lock levels**: declare in the family's `lock_order.rs` with
   a cited blocking site; add a compile-fail test for the reverse

### Historical deadlocks (all now compile errors)

| Deadlock | Fixed in |
|---|---|
| Job↔Process (get_all_threads vs remove_thread) | #837 |
| Thread↔Process (terminate vs exit/suspend) | #838/#837 |
| Socket endpoint A↔B | #840 |
| Exit sweep: process lock across task_sched() | #835/#838 |
| KObjectBase↔Port | #844 |
| remove_thread P→J via is_killed | #849 |
| Job::terminate child-lock-across-parent | #849 |
| Handle drops under P → Job::drop → J | #849 |
| Futex WaiterInner→FutexInner (#102 ABBA) | #865/#868 |

## Scheduler architecture

**zCore has preemptive scheduling.** Do NOT describe it as
"cooperative." The APIC timer fires every ~10ms, the timer
interrupt handler calls `handle_timeout()` → `sched_yield()`
which context-switches to a different task. User-mode code is
preempted by hardware interrupts. Multiple threads make real
concurrent progress across multiple CPUs.

Each Zircon thread is a Rust Future polled by a per-CPU executor.
There are 8 CPUs (on x86_64 QEMU), each with its own executor
loop and task collection. Tasks are distributed across CPUs via
`spawn_with_priority()`.

**How preemption works:**
- The APIC timer fires every ~10ms on every CPU.
- The timer handler calls `set_preempt_pending()` and
  `handle_timeout()` → `sched_yield()`, which does a coroutine
  context switch from the current executor to the runtime idle
  loop. The runtime picks a new executor which calls `take_task()`
  → `scan_notifications()` → `pick_next()` and runs a different
  task.
- At the syscall return path, `take_preempt_pending()` and
  `quantum_exhausted()` are checked. If either is true, the
  thread yields via `preempt_yield()`.
- Each thread has a time quantum (10ms default, weight-based per
  priority).
- User-mode code is preempted at every kernel entry point
  (syscall, page fault, interrupt).

**What works today:**
- Preemptive scheduling via APIC timer on all CPUs
- Per-thread time quantum checked at syscall return
- Priority scheduler (32 levels, strict FIFO round-robin)
- Weight-based time slices via priority-to-weight conversion
- Cross-CPU IPI wakeup (port signal → waker → IPI → executor)
- Multi-CPU task distribution on x86_64
- Deadline parameter storage (maps to priority 31)

**What is NOT implemented (see issue #783):**
- Fair scheduler (CFS/WFQ) with virtual timeline (Phase 3)
- Deadline scheduler (EDF) with earliest-deadline-first (Phase 4)
- Priority inheritance (Phase 5)
- SMP work stealing re-enablement (Phase 6, blocked on #680)

**What is NOT implemented (see issue #799):**
- Libos-mode preemptive executor (real coroutine context switch)
- Hardware exception delivery (breakpoints, #GP, #DB)
- These block 7 Threads tests and 2 Property tests

## Build configuration: products and boards
Builds are configured as `<product>.<board>` pairs (like Fuchsia's
`fx set PRODUCT.BOARD`):

- **Boards** (`configs/boards/*.toml`): hardware — arch, cores, drivers,
  linker script, QEMU config, boot/flash method.
- **Products** (`configs/products/*.toml`): software — flavour (Zircon
  only vs Zircon+Linux), init program (root-proc), rootfs contents,
  log level, extra cmdline. Products may `extends` another product.

Products: `busybox` (Zircon+Linux, busybox shell), `petal` (Zircon only,
petal shell), `petal-linux`, `zircon-hello` (bringup), `core-tests`
(x86_64 QEMU only), `rust-tests` (in-kernel test runner).
Boards: `qemu-aarch64`, `qemu-x86_64`, `qemu-riscv64`, `raspi400`,
`x86-laptop`, `jolla-c2`, `libos`, plus RISC-V boards.

List them: `make list-products` / `make list-boards`.
Persist a default: `cargo zcore set petal.qemu-aarch64` (then plain
`cargo qemu` uses it). Output artifacts are keyed by the full selection:
`target/<product>.<board>/release/kernel`.

## Default build command
To build and run zCore the default command to use is:

```bash
cargo qemu -m busybox.qemu-aarch64
```

(equivalently `make run`; boots QEMU aarch64 with the busybox shell).

## Pre-push checks
**Always run `make pre-push` before pushing commits.** This runs the same
checks as CI (clippy, fmt, builds, boot tests, libc tests, feature
combinations) and catches failures locally before they show up in CI.

```bash
make pre-push
```

If `make pre-push` fails, fix the issue before pushing. Do not push
code that fails pre-push checks.

For faster iteration, use `make pre-push-quick` which runs clippy,
fmt, unit tests, and builds (~3 min) but skips QEMU boot tests.
Run the full `make pre-push` before the final push.

### Never use ad-hoc checks instead of the Makefile targets

Do NOT substitute `cargo check -p <crate>`, `cargo clippy -p <crate>`,
`cargo test -p <crate>`, or any other single-crate/single-feature
invocation for the Makefile targets. Ad-hoc checks miss:

- **Feature combinations**: `cargo all-features check` exercises
  every feature-flag permutation; `cargo check -p` only the default.
  The `Check feature combinations` CI lane builds configs you never
  tested locally, and a failure there wastes a full CI cycle.
- **All-target clippy**: the CI clippy lane runs `--all-targets`
  (includes tests, benches, examples); `cargo clippy -p` may pass
  while a test target fails a lint.
- **Bare-metal build configs**: the xtask builds with custom target
  specs and feature sets that plain `cargo check` never exercises.
- **Cross-crate consistency**: workspace-level lint policy
  (`warnings = "deny"`) applies to every crate, not just the one
  you're editing.

If `make pre-push-quick` passes locally, CI will pass the same
non-QEMU lanes. If it fails, fix the failure — never push to "see
if CI catches it."

## Continuous work mode
When working on issue #21 (or any batch-fix task):
- **Never stop to wait for CI or the user.** Keep producing stacked
  PRs with fixes. Push each PR and immediately start the next batch.
- **Check for code review comments on ALL open PRs** before each new
  commit. Fix review comments as part of the current batch, not as
  a separate step. Use `gh api repos/andrewdavidmackenzie/zCore/pulls/<PR>/comments`
  to check.
- **Run full test suite only at the end of a batch**, not after each
  individual fix. Use `say` to notify when results are ready.
- **Merge PRs when green** without waiting for user approval (unless
  the user has said otherwise). Use `gh pr merge <N> --squash --delete-branch`.
- **After merging**, rebase dependent branches, push, and continue.
- **Never force-push.** Always create new commits to fix issues.
  Force-pushing rewrites history and disrupts CI and reviewers.
- **Never ask "should I continue?"** — always continue unless the user
  explicitly says to stop.

## Merging PRs
- **NEVER merge a PR until ALL CI checks have completed and passed.**
  No exceptions. Do not merge with checks still "in progress" or
  "queued", even if key checks have passed. Wait for every single
  check to show green.
- **NEVER merge a PR with unaddressed code review comments.** Check
  for comments from CodeRabbit and human reviewers before merging.
  All actionable comments must be resolved.
- When you have multiple PRs pending in CI, be careful that the merge
  of an earlier PR may close the branch a later PR is based on,
  causing closure of the PR and loss of work. Check that dependent
  PRs are still open after merging, and reopen/recreate them if needed.
- **NEVER force-push to fix rebases.** Instead, merge master into the
  branch with a merge commit. Force-pushing rewrites history,
  re-triggers all CI from scratch, and can cause dependent PRs to
  show conflicts or close.

## Rust Zircon test suite (zircon-tests)

The Rust test suite in `zCore/zircon-tests/` is a **faithful 1:1 port** of the
Fuchsia C++ `core-tests-standalone` binary. Every Rust test must exercise
the **exact same Zircon kernel code paths** as the corresponding C++ test.

### Rules for writing tests

1. **Use Zircon kernel APIs only.** Tests create `Thread`, `Process`,
   `Futex`, `Channel`, etc. via the kernel object APIs in
   `zircon-object`. Never bypass the kernel with host-specific APIs
   like `async_std::task::spawn` or `std::thread::spawn`.

2. **Create Zircon threads for concurrency.** When the C++ test creates
   threads via `thrd_create`/`zx_thread_create` + `zx_thread_start`,
   the Rust equivalent must use `Thread::create()` + `Thread::start()`.
   This exercises `ThreadSwitchFuture`, `spawn_with_priority()`, and
   the kernel scheduler — the same code path as bare-metal execution.

3. **Target-independent.** Tests must compile and run on all targets:
   - libos mode (`cargo test`)
   - QEMU x86_64
   - QEMU aarch64
   Do not use `std`, `async_std`, or any host-only facility in test
   logic. The test crate is `no_std` compatible for bare-metal.

4. **Same assertions.** The Rust test must make the same assertions as
   the C++ test. Map `ASSERT_OK` → `assert!(result.is_ok())`,
   `ASSERT_EQ(a, b)` → `assert_eq!(a, b)`, etc.

5. **Reference the C++ source.** Every test function should have a doc
   comment citing the C++ test: `/// C++: TEST(SuiteName, TestName)`.

### Where the C++ source lives

The Fuchsia C++ core-tests source is at:
- Public: `https://fuchsia.googlesource.com/fuchsia/+/refs/heads/main/zircon/system/utest/core/`
- Local (ThinkPad): `/home/amackenz/RustroverProjects/fuchsia/zircon/system/utest/core/`

Fetch individual files with `?format=TEXT` (base64) from googlesource.

## Problem-solving principles
- **Never silence errors or warnings without understanding the root cause.**
  Downgrading a log level or suppressing output is not a fix. Investigate
  why the error occurs and fix the underlying problem.
- **Never assume something is "pre-existing" without verifying.** Check
  whether the issue exists on master before dismissing it.
- **Never choose the simplest option.** Choose the most correct option
  regardless of effort. Simple hacks create technical debt.
- **Drive to understand root causes.** Ask "why does this happen?" not
  "how do I hide this?" Trace the code path, understand the failure
  mode, then fix it properly.
- **Never skip a valid test.** A failing or hanging test is a bug to fix,
  or an environment problem to characterise and work around at the cause
  — never a test to exclude. This is absolute: see "Test integrity" below.

## Test integrity: never skip a valid test

**We never deliberately skip a valid test, in any form.** No exceptions.

Forbidden:

- **Skip lists** of any kind (e.g. a `CORE_TESTS_SKIP` variable, a skip
  file, a suite-level exclusion list).
- **`#[ignore]`** on a Rust test, or `DISABLED_` on a gtest.
- **Negative gtest filters** used to keep a test out of CI
  (`--gtest_filter=-Suite.Test`), or dropping tests from a manifest.
- **Commenting out** test code, deleting a test, or weakening its
  assertions so it passes.
- **Shortening a stress test's workload** only to get it under a CI
  timeout. (Reducing an arbitrary iteration count *is* legitimate when
  the property under test does not depend on the count — e.g. 1.7 M
  context switches to 170 k when 1.7 M made the suite exceed its budget
  — but say so explicitly and keep enough coverage to detect the bug.)

When a test fails or hangs, the options are:

1. **Fix the root cause** in the kernel/userspace code.
2. If the failure is in the **environment** (e.g. a QEMU TCG bug), prove
   that with evidence (host-side sampler, minimal reproducer) and then
   remove the *trigger* in our code — for example, never run kernel code
   with user watchpoints armed, rather than excluding the watchpoint
   test.
3. If neither is possible yet, **leave the test failing and track it**
   in an issue with the evidence. A red test is information; a skipped
   test is lost information.

Platform guards that the test author built in (`cfg(target_arch)`,
`#ifdef`, backend-specific tests) are fine — they express where a test is
meaningful. They are not a licence to hide a failure on a supported
target.

**Partial local runs are fine; persistent exclusion is not.** Selecting a
subset of tests to iterate on is normal development: `cargo test <name>`,
`CORE_TESTS_FILTER='PortTest.*'`, and `make pre-push-quick` (a documented
fast subset: clippy, build, host tests, bare-metal builds, no QEMU) are all
allowed. What is forbidden is turning a *full* run into a passing one by
leaving a test out — a committed skip list, a negative filter applied to
the complete suite/CI, `#[ignore]`, or a workflow that no longer runs the
test at all. The full `make pre-push` and CI must still run every test.

### CI must not soft-fail tests

**`continue-on-error` is prohibited in `.github/workflows/`.** So is any
equivalent soft-fail construct around a test step: `|| true` on the test
command, `if: always()` used to mask a failure (artifact upload on
`always()` is fine — it does not change the job result), or a job that
reports success while its test command failed.

A soft-failed lane is a skipped test wearing a green check. It has
already hidden a real failure: the aarch64 `Zircon Core Tests` lane was
`continue-on-error`, so CI stayed green while the suite died at test 5
(`ZxAssertCppTest.ZxAssertInvalidPredicateFails`, 4 passed, partial run)
on every master run.

Rules:

1. A test lane in CI is a **real gate**. If it is not ready to gate, do
   not add the lane; fix the failures and then add it.
2. Do not add `continue-on-error` to unblock a merge. A red test is
   information; a green lie is worse than a red build.
3. `tools/scripts/check-ci-softfail.sh` enforces this. It runs in
   `make check-style` (and therefore pre-push) and in the CI Clippy job;
   it fails if any `continue-on-error` key appears in a workflow.
4. Job status must come from the test result. Keep the failure log
   upload (`if: always()`) so the evidence survives, but never let it
   affect the conclusion.

## Building and importing Fuchsia userspace artifacts

`../fuchsia` is the Fuchsia checkout we build in (a bare git clone on the
fork's `apple-t8122` branch, made buildable by its bootstrap script). The
old external `fuchsia-legacy` tree has been deleted; nothing may reference
it.

One-time bootstrap (downloads several GB of prebuilts + submodules):

```bash
make fuchsia-bootstrap        # cd ../fuchsia && scripts/bootstrap.sh
```

Build the products we import from. Give each product its own build
directory so they coexist (plain `fx set` reuses `out/default` and
would invalidate the other build):

```bash
(
  cd ../fuchsia
  export PATH="$PWD/scripts:$PATH"        # `fx` is scripts/fx
  USE_BAZEL_VERSION=8.5.1 fx --dir out/bringup.x64-release set bringup.x64 --release
  USE_BAZEL_VERSION=8.5.1 fx --dir out/bringup.x64-release build
  USE_BAZEL_VERSION=8.5.1 fx --dir out/core.x64-release set core.x64 --release
  USE_BAZEL_VERSION=8.5.1 fx --dir out/core.x64-release build
)
```

The first full build takes hours under TCG-less host compilation; later
incremental builds are minutes. `fuchsia-env.sh` discovers `-release`,
`-balanced`, or plain output directories, so CI-style names keep working.

Then snapshot the artifacts into the repo (do not reference the live
build from zCore):

```bash
make fuchsia-import        # prebuilt/fuchsia/<arch>/{fuchsia.zbi,userboot.elf,vdso.elf}
make fuchsia-import-core   # prebuilt/fuchsia/<arch>/core/{fuchsia.zbi,fxfs.sparse.blk}
```

Both scripts write a `PROVENANCE.md` (source revision + sha256) next to
the binaries. `FUCHSIA_ROOT` / `FUCHSIA_CORE_OUT` override the defaults.

### Running the D2 boot on zCore (core product)

The D2 boot needs the **core** ZBI embedded in the kernel, not the
default bringup ZBI. Set it explicitly (a plain `cargo xtask bin` embeds
`prebuilt/fuchsia/x86_64/fuchsia.zbi` and silently boots the bringup
userspace instead):

```bash
USERSPACE_ZBI=$PWD/prebuilt/fuchsia/x86_64/core/fuchsia.zbi \
  cargo xtask bin -m fuchsia-bringup.qemu-x86_64
tools/x86-bootimage/target/release/x86-bootimage \
  target/fuchsia-bringup.qemu-x86_64/release/kernel \
  target/fuchsia-bringup.qemu-x86_64/release/boot.img
# QEMU wants a raw disk; the product bundle ships an Android sparse image.
python3 tools/scripts/sparse-to-raw.py \
  prebuilt/fuchsia/x86_64/core/fxfs.sparse.blk /tmp/core-fxfs.img
```

Attach the raw image as a virtio-blk drive (as `DISK=` in
`/tmp` harnesses do) and look for, in order:

1. `[fxfs] INFO: Mounted device_size=`
2. `[pkg-cache] INFO: system_image package:`
3. `[driver_manager.cm] INFO: Bootup completed.`

Failures to reject: `Journal replay failed`, `FILESYSTEM CORRUPTION`,
and `Error loading shared library ... ZX_ERR_NOT_SUPPORTED` (the latter
is `zx_vmo_create_child` on the loader's pager-backed library VMO).

The 135 MB `core/fxfs.sparse.blk` exceeds GitHub's 100 MB per-file
limit, so it is imported locally (`make fuchsia-import-core`) and not
committed; the bringup prebuilts are committed.

#### aarch64 variant

Same `fuchsia-bringup.qemu-aarch64` product config, with the aarch64
core ZBI:

```bash
USERSPACE_ZBI=$PWD/prebuilt/fuchsia/aarch64/core/fuchsia.zbi \
  cargo xtask bin -m fuchsia-bringup.qemu-aarch64
python3 tools/scripts/sparse-to-raw.py \
  prebuilt/fuchsia/aarch64/core/fxfs.sparse.blk /tmp/core-fxfs.img
```

Boot `target/fuchsia-bringup.qemu-aarch64/release/kernel.bin` on
`-machine virt,highmem-ecam=off` (already the board default) with the
raw image attached as a PCI virtio device:

```bash
-drive if=none,id=hd0,file=/tmp/core-fxfs.img,format=raw \
-device virtio-blk-pci,drive=hd0 \
-netdev user,id=net0 -device virtio-net-pci,netdev=net0
```

`highmem-ecam=off` is required: QEMU ≥9 otherwise puts PCIe ECAM at
`0x40_10000000`, while the `qemu-arm64` board driver hardcodes
`0x3f000000`. Without it `bus-pci` enumerates no devices and the
composite-node/virtio path never runs. aarch64 has no MSI controller
(GICv2, no ITS), so `zx_msi_allocate` returns `NOT_SUPPORTED` and
virtio falls back to legacy INTx.

`core.qemu-arm64` also pulls `//src/chromium:web_engine`, which has no
arm64 prebuilts in this checkout. For local artifact builds only, drop
it from `products/core/BUILD.bazel` (`CACHE_PACKAGES`) and
`products/core/core_bazel_inputs.gni`.

#### D2 system-image products (`core`, `terminal`)

`core` and `terminal` boot from a ZBI plus an **fxfs system image** that
fshost mounts and pkg-cache reads. Import both, then boot either:

```bash
make fuchsia-import-core        # prebuilt/fuchsia/x86_64/core/
make fuchsia-import-terminal    # prebuilt/fuchsia/x86_64/terminal/
make fuchsia-d2-boot PRODUCT=terminal SECONDS=300
#  or: tools/scripts/fuchsia-d2-boot.sh terminal 300
# aarch64 (import the aarch64 product first):
D2_ARCH=aarch64 tools/scripts/fuchsia-d2-boot.sh core 600
```

`fuchsia-d2-boot` builds the kernel with that product's ZBI, converts
the sparse fxfs image, attaches it as a virtio-blk disk (plus a
virtio-net NIC unless `D2_NET=0`), boots headlessly, and prints the D2
markers (`Mounted device_size`, `Bootup completed`, `loaded base
drivers`, `found new network device`, `interface … online`, `DHCPv4`).
The serial log is `target/fuchsia-d2/<product>-<arch>.log`.

On aarch64, netcfg's device discovery is slow under TCG: the first
`found new network device` arrives ~380 s into the boot (the DFv1
compat driver host takes minutes to load), so give the aarch64 D2 boots
a budget of at least 500 s when checking the networking markers.

The two products' ZBIs and system images come from the same Fuchsia
revision; `prebuilt/fuchsia/<arch>/<product>/PROVENANCE.md` records it.
The `*sparse.blk` images exceed GitHub's per-file limit, so they are
imported locally and not committed (same rule as `core`).

Status (Dec 2026): both boot to `Bootup completed` and mount their
fxfs. The terminal product's networking is up end-to-end on zCore:
`virtio_netdevice` binds, `network-device` creates `ethp0003`, netcfg
gets a DHCPv4 lease (`10.0.2.15/24`) and installs a default route via
`10.0.2.2`. The terminal UI still needs the D3 graphics stack (Scenic +
a display driver). Host→guest SSH is not possible from this checkout
(there is no `sshd` component in the tree).

The aarch64 `core` boot reaches the same endpoint: `network-device`
binds, netcfg discovers the interface and gets a DHCPv4 lease
(`10.0.2.15/24`) with a default route. Under TCG this lands ~380 s
into the boot because the DFv1 compat driver host loads slowly, so use
a >= 500 s budget (see the aarch64 invocation above). Long aarch64
boots still show two intermittent faults under investigation: an early
stall during fshost/pkg-cache/driver bring-up, and a rare late panic
after `timekeeper.cm` crashes with PC 0 and component teardown churns
VM mappings.

The `core` prebuilt still has the old driver-index config (see the
patch below); rebuild and re-import it to get the same networking fix.
The patch is platform-level, so one rebuild fixes both products.

The `terminal` artifact was built with two local patches in the Fuchsia
tree:

- `src/ui/bin/terminal/src/ui/terminal_scene.rs` — three redundant-clone
  clippy errors under `-D warnings`; lint only, no semantic change.
- `src/lib/assembly/platform_configuration/src/subsystems/driver_framework.rs`
  — `fuchsia.driver.index.StopOnIdleTimeoutMillis` `10000` → `-1` (no
  idle stop). zCore's cold base-driver list resolution takes ~11 s and
  raced the hardcoded 10 s stop, so `network-device` was never indexed
  and netstack only had loopback. A negative value keeps the index alive
  for hotplug (~5 MB). Rebuild with `fx build`, then
  `make fuchsia-import-terminal`.

Note on the fork's bootstrap: a public checkout cannot fetch
`fuchsia_internal/*` packages (auth-only driver firmware/test data), and
CIPD package names use `<os>-<arch>` (`linux-amd64`, `mac-amd64`) while
the tree's install paths use `linux-x64` / `mac-x64` — the generator must
map between the two.

## Running Fuchsia core-tests

The `core-tests-standalone` binary (1776 tests, 110 suites) validates
Zircon syscall compatibility. Always use the Makefile target which
handles the full build chain with correct flags.

**Important:** The kernel must be built WITHOUT the `linux` feature
(`--flavour ""`) to avoid interference between the Linux init_spawn
and the Zircon rootfs boot path.

### Build and run
```bash
# Full run (15 min timeout, results in /tmp/qemu-core-tests.log)
make core-tests

# Run a specific test suite
make core-tests CORE_TESTS_FILTER='PortTest.*'

# Custom timeout (seconds)
make core-tests CORE_TESTS_TIMEOUT=300
```

The `make core-tests` target performs all steps:
1. Builds userstart (static PIE)
2. Builds petal shell ZBI (kernel fallback)
3. Builds kernel with `--flavour ""` (Zircon-only, no linux feature)
4. Builds Zircon rootfs containing core-tests-standalone
5. Creates UEFI boot image with rootfs ramdisk
6. Runs QEMU with 1 CPU and the specified timeout

Use `make core-tests-build` to prepare everything without running
QEMU. Then use `make core-tests` to run, or run a filtered subset:
```bash
make core-tests-build
make core-tests CORE_TESTS_FILTER='ChannelTest.*'
```

### Check results
```bash
# Summary
P=$(grep -c '\[       OK \]' /tmp/qemu-core-tests.log)
F=$(grep -c '\[  FAILED  \]' /tmp/qemu-core-tests.log)
echo "Passed: $P  Failed: $F  Not reached: $((1776 - P - F))"

# Passing tests
grep '\[       OK \]' /tmp/qemu-core-tests.log | sed 's/\x1b\[[0-9;]*m//g'

# Where it stopped
tail -5 /tmp/qemu-core-tests.log | sed 's/\x1b\[[0-9;]*m//g'
```

### Current status (phase 20)
- Full sequential run: the number of passing tests is the live
  signal — no skips, no exclusions
- Phase 20: x86_64 Zircon boot fixed (#509), Resource downcast
  LTO fix (#510), pager infrastructure (#515/#516), 8 test fixes
  (#512/#513)
- Mini-process infrastructure working — child processes can now be
  spawned via start_mini_process_etc (vDSO EXECUTE rights fix)
- Demand-paging in guarded kernel copies — copy_from_user/copy_to_user
  now demand-page user data instead of failing on unmapped pages
- VmoInfo struct expanded to 168 bytes matching Fuchsia's zx_info_vmo_t
  (was 104 bytes, causing garbage reads and infinite polling hangs)
- Per-port packet limit corrected to 4096 (was 2048)
- New suites reached: VmoCloneTestCase (9/9 pass),
  VmoCloneDisjointClonesTests (2/2), VmoSignalTestCase (3/3),
  VmoSliceTestCase (14/19), VmoReference (4/17),
  ProgressiveCloneDiscardTests, VmoTransferDataTestCase
- ProcessTest (12/30 pass), DefaultExceptionHandlerTest (1/2 pass),
  JobGetInfoTest (39/39+1 BUFFER_TOO_SMALL), VmarGetInfoTest (18/21),
  JobTest (26/29)
- ProcessInfo ABI fixed: 24-byte V1 layout with flags bitfield and
  start_time (was 16-byte with booleans at wrong offsets)
- VMO committed_pages_in_range: clamp to bounds instead of panicking
  on zero-size VMO (was kernel crash)
- V2 policy: ZX_POL_OVERRIDE_DENY/ALLOW, atomic batch application,
  raw ABI validation of condition/action discriminants
- ZX_INFO_TASK_RUNTIME (topic 30): version-aware V1 (16B) / V2 (32B)
- ZX_INFO_THREAD_STATS (topic 15): new handler with ZX_INFO_INVALID_CPU
- ZX_INFO_HANDLE_TABLE (topic 27): enumerate process handles
- ZX_PROP_JOB_KILL_ON_OOM (property 15): get/set with value validation
- Job max height (32), return code tracking, TASK_RETCODE fix (-1024)
- process_start: reject kernel-space entry/stack addresses
- BUFFER_TOO_SMALL: write actual=0, avail=1 for all info topics
- All single-record info topics write actual=1, avail=1 on success
- gtest_filter working: use `?--gtest_filter=-Suite.*:Test.Name` in
  ROOTPROC to skip tests. Both argv and ZBI CMDLINE delivery work.
- All 1776 tests have been extracted to /tmp/all_tests.txt via
  `--gtest_list_tests`. Individual suites can be tested with
  `--gtest_filter=SuiteName.*` for fast iteration.
- VMO ambient exec: zx_vmo_create grants EXECUTE right when job
  policy allows AMBIENT_MARK_VMO_EXEC (required by prebuilt libc)
- Port cancel now drains queued packets and checks source WAIT rights
- Signal callbacks fire in LIFO order (matching Fuchsia kernel)
- wait_async supports TIMESTAMP/BOOT_TIMESTAMP options
- Socket disposition write-disable signal model implemented
- Stream content_size zeroing, write error handling (FILE_BIG/OUT_OF_RANGE)
- VMO content_size set on create and updated on resize
- Datagram socket all-or-nothing write semantics
- VMO immutable flag for SNAPSHOT + NO_WRITE children
- Job signals: JOB_NO_JOBS, JOB_NO_PROCESSES, JOB_NO_CHILDREN managed
  on child/process add/remove
- VMO REFERENCE child type (ZX_VMO_CHILD_REFERENCE) via full-VMO slice
- Pager query_dirty_ranges and query_vmo_stats stubs implemented

### Key notes
- **Always use `make core-tests`** — never run the build steps manually.
  The Makefile target ensures correct flags (`--flavour ""`, rootfs
  with core-tests-standalone, boot image with ramdisk).
- `LOG=warn` required — `LOG=info` messages get stripped by LTO in
  release builds. Use `hal_impl::console::console_write_fmt` for
  diagnostics that must survive LTO.
- GTest filter: pass `--gtest_filter=Pattern*` via `?` separator in
  ROOTPROC cmdline (e.g., `ROOTPROC=/bin/core-tests-standalone?--gtest_filter=PortTest.*`).
  Delivered via both argv and ZBI CMDLINE items.
- Test binary: `prebuilt/zircon-test/x86_64/core-tests-standalone`
- Issue #21 tracks overall progress, issue #468 tracks missing syscalls.
- Issue #471 tracks the user-buffer copy architecture gap.
- Issue #21 has a master list of all 1776 tests with pass/fail/hang
  status and a categorized root cause analysis of all failures.
- All 1776 tests have been extracted to /tmp/all_tests.txt via
  `--gtest_list_tests`. Individual suites can be tested with
  `--gtest_filter=SuiteName.*` for fast iteration.

## PR workflow
After pushing commits to a PR:
1. Wait for CI checks to complete
2. **Always check for code review comments** (CodeRabbit and human reviewers) using `gh api repos/andrewdavidmackenzie/zCore/pulls/<PR>/comments` and `gh pr view <PR> --json reviews`
   (replace `<PR>` with the actual pull request number before running)
3. Address all actionable review comments before moving on to new work
4. Push fixes as new commits, then re-check for new comments

This applies after every push, not just the final one. Do not wait for the user to ask -- proactively check and fix review comments.

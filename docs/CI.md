# CI Setup

This document describes the complete CI configuration: the workflows,
the runner pools, the placement rules that decide which machine runs
which job, and the lint policy. It is the reference for *why* each
lane exists and where it runs.

## Workflows

| Workflow | File | Purpose |
|---|---|---|
| Build CI | `.github/workflows/build.yml` | Build gates (bare-metal kernels, libos, hardware targets) + clippy + docs |
| Test CI | `.github/workflows/test.yml` | All host and QEMU-booted test suites |
| Feature Combinations CI | `.github/workflows/check-features.yml` | `cargo all-features check` on both host arches |
| Docs | `.github/workflows/docs.yml` | rustdoc build + GitHub Pages deploy |
| Retry evicted jobs | `.github/workflows/retry-evicted-jobs.yml` | Auto-reruns lanes cancelled by runner evictions (once per run, pure-eviction only) |

All workflows use `concurrency: cancel-in-progress` keyed on the ref,
so a new push supersedes the previous run's checks.

## Runner pools

Two hosted pools and two self-hosted runners serve CI:

| Pool / runner | Labels | Role |
|---|---|---|
| Hosted `ubuntu-latest` | `ubuntu-latest`, `linux`, `x64` (GitHub-managed) | Default pool for x86_64-targeted and host-targeted lanes |
| Hosted `ubuntu-24.04-arm` | `ubuntu-24.04-arm`, `linux`, `arm64` (GitHub-managed) | Native ARM64 pool for aarch64-targeted lanes |
| Hosted `macos-latest` | `macos-latest`, `macOS`, `arm64` (GitHub-managed) | macOS validation (cross-build toolchain, host-mode tests, QEMU-on-macOS) |
| `amackenz-desktop` (self-hosted) | `self-hosted, Linux, X64, zCore, ubuntu-latest` | **Competes** for every `ubuntu-latest` job — CI never depends on it; the hosted pool always backs it up |
| `andrew-mini-zcore` (self-hosted) | `self-hosted, macOS, ARM64, zCore, macos-latest` | Joins the `arm64` pool (see below). Will run aarch64 QEMU under **HVF** once #1094 lands; until then it is TCG, same as hosted |

### Placement rules

1. **Host arch matches target arch wherever possible.** x86_64 guests
   run on x86_64 hosts (`ubuntu-latest`), aarch64 guests run on ARM64
   hosts, so QEMU runs same-arch (fastest TCG) or hardware-accelerated.
   The only exception is riscv64: no riscv hardware exists, so those
   lanes run on `ubuntu-latest` (the most available runner) under TCG.
2. **aarch64 QEMU lanes run on `ubuntu-24.04-arm`** (hosted-only,
   native-arch TCG). The `arm64` label pool (hosted ubuntu-arm +
   hosted macOS + the Mini) was tried and hosted runners did not
   reliably claim `arm64`-labelled jobs — the queue stalled for an
   hour with available runners. When the Mini + HVF (#1094) is
   ready, it rejoins via a dedicated lane or by carrying the
   `ubuntu-24.04-arm` label.
3. **The desktop competes, never gates.** Self-hosted runners carrying
   `ubuntu-latest` join that job pool, but every `ubuntu-latest` lane
   is always backed by GitHub's hosted pool.
4. **Fork PRs never touch self-hosted runners.** Every `runs-on`
   expression maps to a hosted-only label
   (`ubuntu-24.04` / `ubuntu-24.04-arm` / `macos-26`) when the PR
   comes from a fork, so untrusted code only ever executes on
   GitHub-managed machines.
5. **macOS lanes exist only where macOS is the variable being
   validated**: the Homebrew/musl-cross cross-build of aarch64
   (Apple Silicon runs aarch64 natively), host-mode unit tests on
   macOS, and QEMU-on-macOS variance via the `arm64` pool. There are
   **no x86_64-targeted macOS lanes** — no Intel Macs exist, so such
   builds could never be executed; x86_64 is built natively on
   ubuntu instead.
6. **QEMU boot lanes must run same-ISA — enforced.** An x86_64 guest
   on an ARM64 host (or aarch64 guest on x86_64 hosted runners) is
   cross-ISA TCG: roughly an order of magnitude slower than
   same-ISA. Rule 1 says this "wherever possible";
   `tools/scripts/check-runner-arch.py` (wired into `make
   style-checks` and therefore pre-push + CI) makes it a hard gate —
   it scans every job and matrix `include:` entry that runs a
   `qemu-system-<arch>` binary and fails the build on a cross-ISA
   `runs-on`. riscv64 is exempt (no riscv64 runners exist; any host
   is equally emulated). Corollary: compile-only lanes
   (bare-metal builds, clippy, unit tests) are host-arch-agnostic
   and never checked — the Mini is fine for those regardless of the
   target arch. Deliberate exceptions must carry an inline
   `# runner-arch: exception <reason>` marker on the offending
   `runs-on`/include line (#1115).

## Job inventory

Same-repo PRs (fork PRs map every lane to hosted-only labels):

| Job | Target | runs-on | Machines GH can pick | host=target |
|---|---|---|---|---|
| Unit Test (linux x64) | host | `ubuntu-latest` | hosted + desktop | ✅ |
| Unit Test (linux arm64) | host | `ubuntu-24.04-arm` | hosted ARM64 | ✅ |
| Unit Test (macos) | host | `macos-latest` | hosted mac + Mini | ✅ |
| LibOS build (x64) | host | `ubuntu-latest` | hosted + desktop | ✅ |
| LibOS build (arm64) | host | `ubuntu-24.04-arm` | hosted ARM64 | ✅ |
| Clippy (x64) | host | `ubuntu-latest` | hosted + desktop | ✅ |
| Clippy (arm64) | host | `ubuntu-24.04-arm` | hosted ARM64 | ✅ |
| Feature combinations (x64 / arm64) | host | `ubuntu-latest` / `ubuntu-24.04-arm` | hosted + desktop / hosted ARM64 | ✅ |
| Documentation build | host | `ubuntu-latest` | hosted + desktop | ✅ |
| Bare-metal x86_64 (linux) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Bare-metal aarch64 (macOS) | aarch64 | `macos-latest` | hosted mac + Mini | ✅ |
| Bare-metal riscv64 (linux) | riscv64 | `ubuntu-latest` | hosted + desktop | ❌ build-only, no riscv hosts exist |
| Hardware targets (aarch64 boards) | aarch64 | `ubuntu-24.04-arm` | hosted ARM64 | ✅ |
| Boot Smoke (aarch64) | aarch64 | `ubuntu-latest` + `macos-latest` twins | hosted + desktop / hosted mac + Mini | ✅ |
| Boot Smoke (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Boot Smoke (riscv64) | riscv64 | `ubuntu-latest` | hosted + desktop | ❌ TCG everywhere |
| Zircon Boot (aarch64) | aarch64 | `arm64` | pool | ✅ |
| Zircon Boot (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Rust Zircon Tests (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Rust Zircon Tests (aarch64) | aarch64 | `arm64` | pool | ✅ |
| Petal Tests (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Petal Tests (aarch64) | aarch64 | `arm64` | pool | ✅ |
| Zircon Core Tests (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Zircon Core Tests (aarch64) | aarch64 | `arm64` | pool | ✅ |
| Fuchsia Test (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Fuchsia Test (aarch64) | aarch64 | `arm64` | pool | ✅ |
| Fuchsia Shell Matrix (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |
| Fuchsia Shell Matrix (aarch64) | aarch64 | `arm64` | pool | ✅ |
| Libc Test (aarch64) | aarch64 | `ubuntu-latest` + `macos-latest` twins | hosted + desktop / hosted mac + Mini | ✅ |
| Libc Test (x86_64) | x86_64 | `ubuntu-latest` | hosted + desktop | ✅ |

Notes:

- **Host-arch matrices**: jobs that target the host arch (unit tests,
  libos builds, clippy, feature combinations) run as a matrix over
  `{x86_64, arm64}` Linux hosts (plus macOS for unit tests), because
  arch-dependent code paths (`cfg(target_arch)`) only compile and
  execute on a matching host. Cross-compiled kernel code is linted
  per-target on any host via `cargo clippy --target`.
- **Merged twins**: aarch64 QEMU lanes are single `arm64`-pool lanes.
  A lane may therefore run Linux QEMU one run and macOS QEMU the
  next — availability is deliberately preferred over per-run OS
  determinism.
- **musl-cross constraint SOLVED (#1093)**: busybox-rooted products
  need a musl cross-toolchain that EXECUTES on the build host. On
  x86_64 hosts the xtask downloads the musl-cache GitHub-release
  archives (i386-hosted binaries); on **aarch64 Linux hosts** it
  fetches musl.cc's **aarch64-hosted NATIVE toolchain**
  (`aarch64-linux-musl-native.tgz` — same prefixed binary names,
  aarch64 ELF) and renames the extracted `*-native/` directory to
  the `*-cross/` layout the Makefile's PATH entry expects. Boot-smoke
  and libc-test aarch64 therefore run as single `ubuntu-24.04-arm`
  lanes — no x86_64-host cross-arch TCG, no Homebrew musl-cross
  source builds. macOS is out of the loop for these products.
- **Bare-metal (macOS)** builds the busybox product for aarch64 with
  the Homebrew/musl-cross toolchain. riscv64 builds on ubuntu (same
  toolchain family as its test lanes); x86_64 builds natively on
  ubuntu because no Mac can execute x86_64.

## Lint policy (single source of truth: Cargo.toml)

The workspace enforces lint levels in `Cargo.toml` so that *every*
cargo invocation — local or CI, `build`, `test`, or `clippy` — fails
on warnings:

```toml
[workspace.lints.rust]
warnings = "deny"        # equivalent of -D warnings

[workspace.lints.clippy]
all = "warn"             # clippy::all lints → warnings → denied above
```

Every member crate opts in via:

```toml
[lints]
workspace = true
```

Crate-level `#![deny(...)]` inner attributes are removed in favour of
the workspace table (one place to configure). `missing_docs` is NOT
workspace-wide (most crates never documented); the three crates that
enforced it before (`linux-loader`, `linux-syscall`, `zircon-loader`)
keep a local `[lints]` table with `missing_docs = "deny"`. The CI `Clippy` job
runs `cargo check-style` (fmt + clippy over every product/arch
selection); with the workspace policy in place it cannot pass with
warnings regardless of command-line flags.

## Budgets and known slow lanes

- **Zircon Core Tests (aarch64)**: TCG is ~85x slower than guest
  time. The suite needs ~11500s of wall time on the slow end of
  hosted ARM runner variance, so `CORE_TESTS_TIMEOUT=12600` and the
  job timeout is 240 minutes. The durable fix is HVF (#1094),
  which cuts the lane to ~20 minutes.
- **Zircon Core Tests (x86_64)**: `CORE_TESTS_TIMEOUT=6600` under
  hosted x86_64 TCG (no KVM on GitHub runners).
- Job-level `timeout-minutes` backstops every lane so a wedged QEMU
  or build cannot hold a runner indefinitely.

## Evictions and retries

GitHub sometimes cancels macOS jobs mid-run (runner reclamation) or
de-queues them (host flakiness). The *Retry evicted jobs* workflow
automatically reruns the failed set **only** when every non-success
job in the run is `cancelled` (pure eviction) and only on the first
attempt. Real test failures are never auto-retried — they stay
visible. Cancelled jobs with zero recorded steps and an empty
`runner_name` are the eviction signature.

## Soft-fail prohibition

No test lane may use `continue-on-error`, `|| true`, or equivalent
constructs — a green check must mean the tests ran and passed.
`tools/scripts/check-ci-softfail.sh` runs in the Clippy job and in
`make check-style` to enforce this mechanically (see AGENTS.md,
"CI must not soft-fail tests").

## Future work

- **#1094**: HVF acceleration for aarch64 QEMU on the Mini — gicv3
  board for the test products, `-accel hvf` wiring in the QEMU
  invocations. Makes the Mini the fastest member of the `arm64`
  pool by 10-30x.
- **KVM on amackenz-desktop**: if the desktop exposes `/dev/kvm`,
  x86_64 QEMU lanes could add a self-hosted KVM variant (near-native
  speed for the 1778-test x86_64 core suite). Requires a dedicated
  lane (label-pinned) so CI does not depend on the desktop.

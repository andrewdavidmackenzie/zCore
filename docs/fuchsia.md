# Fuchsia Baseline (Issue #523 Phase A)

Before attempting to boot Fuchsia userspace on zCore, we run and verify the
**real** Fuchsia kernel + userspace in QEMU from a local Fuchsia checkout.
This validates the boot recipe, gives us a reference serial log, and defines
the success markers that the zCore port will later be measured against.

## Quick start

```bash
make fuchsia-check   # doctor: verify tree/build, print artifact inventory
make fuchsia-run     # interactive: serial console on stdio (Ctrl-A x quits)
make fuchsia-test    # automated: headless boot + userspace marker checks
```

`make fuchsia-test` boots the bringup image and passes when these markers
appear **in order** in the serial log (saved to `target/fuchsia/serial.log`):

| # | Marker | Meaning |
|---|--------|---------|
| 1 | `welcome to Zircon` | Fuchsia kernel booted |
| 2 | `console: starting up` | component_manager started the console |
| 3 | `launching /boot/bin/sh` | serial shell (real userspace!) |
| 4 | `Bootup completed` | driver_manager finished binding drivers |

With KVM this takes ~8 seconds.

## The Fuchsia checkout

The scripts expect a jiri-managed Fuchsia checkout with a built product:

- `FUCHSIA_ROOT` — the jiri root (default `../fuchsia/fuchsia/fuchsia`,
  matching the layout created by `make build-fuchsia`).
- `FUCHSIA_OUT` — the build directory (default
  `$FUCHSIA_ROOT/out/bringup.x64-balanced`).

The bringup product is the right baseline: headless, boots entirely from
bootfs (no FVM/blobfs/package resolver), serial console shell enabled
(`console.shell=true`). To (re)build it:

```bash
cd $FUCHSIA_ROOT
fx set bringup.x64
fx build
```

The checkout should stay **pinned** — record the revision in any change that
updates artifacts (see `PROVENANCE.md` for the zCore-side import, Phase B).
Verify the current pin with `make fuchsia-check`.

## Boot recipe

The QEMU invocation mirrors Fuchsia's own `zircon/scripts/run-zircon` x64
defaults (see that script for the authoritative flags):

- `-machine q35,smbios-entry-point-type=32` — q35 with 32-bit SMBIOS entry
- `-fw_cfg name=etc/sercon-port,string=0` — silence SeaBIOS's terminal reset
- `-device isa-debug-exit,iobase=0xf4,iosize=0x04` — guest-requested exit
- KVM: `-enable-kvm -cpu host,migratable=no,+invtsc`, else
  `-cpu Skylake-Client,-check` (TCG, ~8x slower; the test timeout scales)
- `-kernel kernel.phys32/linux-x86-boot-shim.bin` — boot shim implementing
  the Linux boot protocol (from the build's `images.json` `qemu-kernel` entry)
- `-initrd fuchsia.zbi` — the complete boot image: kernel + zstd-compressed
  bootfs with `bin/component_manager`, `bin/sh`, drivers, `lib/ld.so.1`, …
- `-append "kernel.serial=legacy kernel.entropy-mixin=<random> kernel.halt-on-panic=true"`

Artifact paths (ZBI, boot shim) are resolved from `$FUCHSIA_OUT/images.json`
so they survive product/board output-layout changes.

## What is being verified

The bringup boot chain on real Fuchsia:

```
boot shim → physboot → Zircon kernel → userboot → component_manager
          → driver_manager/drivers (e1000, ahci, i8042, sysmem) → netsvc
          → console-launcher → /boot/bin/sh on serial
```

Reaching marker 4 proves the entire userspace stack works: the vDSO,
dynamic linking (`ld.so.1` + loader service), component_manager's async
runtime, FIDL channels between bootstrap components, and driver binding.

## Environment variables

| Variable | Default | Purpose |
|----------|---------|---------|
| `FUCHSIA_ROOT` | `../fuchsia/fuchsia/fuchsia` | jiri checkout root |
| `FUCHSIA_OUT` | `$FUCHSIA_ROOT/out/bringup.x64-balanced` | build output dir |
| `FUCHSIA_QEMU_BIN` | `qemu-system-x86_64` from PATH | QEMU binary |
| `FUCHSIA_MEMORY` | `8192` | guest memory (MB) |
| `FUCHSIA_SMP` | `4` | guest CPUs |

## Relationship to the zCore plan

This is [Phase A of issue #523](https://github.com/andrewdavidmackenzie/zCore/issues/523):
establish the baseline and verification methodology on real Fuchsia.
Phase B imports the same artifacts (`userboot.elf`, `vdso.elf`,
`fuchsia.zbi`) into `prebuilt/fuchsia/x86_64/`; Phase C boots Fuchsia's
real userboot on zCore with the same marker-based verification.

## Phase B — importing Fuchsia userspace into zCore

```bash
make fuchsia-import    # snapshot artifacts into prebuilt/fuchsia/x86_64/
```

Imports from the Fuchsia build (paths via `fuchsia-env.sh` / `images.json`):

| Artifact | Source | Purpose |
|----------|--------|---------|
| `userboot.elf` | kernel package bootfs `zircon/userboot` (ZBI `KSTR` item → zstd → bootfs) | Fuchsia's real first process (static PIE, `NEEDED libzircon.so`) |
| `userboot-test-rust.elf` | `zircon/userboot-test-rust` | minimal test userboot for validating the bootstrap protocol |
| `vdso.elf` | `zircon/vdso` | the vDSO matched to that userboot |
| `fuchsia.zbi` | `images.json` zircon-a | full boot image (kernel item unused; userboot unpacks the bootfs) |
| `PROVENANCE.md` | — | source revision, sizes, sha256s |

The extractor parses the ZBI and bootfs formats directly (stable ABIs),
so it works from any Fuchsia build output — including a downloaded
product bundle without sources. Decompression uses the Python ≥ 3.14
stdlib `compression.zstd`, falling back to the `zstd(1)` CLI.

The **`fuchsia-bringup` product** (`configs/products/fuchsia-bringup.toml`)
builds a Zircon-only kernel that embeds these artifacts at build time
(`USERSTART_ELF` → userboot, `USERSPACE_ZBI` → fuchsia.zbi, `VDSO_BIN` →
vdso — the same prebuilt-binary pattern as `core-tests`):

```bash
cargo xtask qemu -m fuchsia-bringup.qemu-x86_64
```

**State at the end of Phase B (historical — superseded by Phase C):** the
kernel boots, loads Fuchsia's userboot as the first process, maps the vDSO
and ZBI VMO, and starts the thread. At that point userboot faulted (`#UD`)
because the kernel did not yet apply its `REL`/`RELR` relocations or resolve
its `libzircon.so` references (RODSO-style loading), and still sent the old
processargs bootstrap instead of the handles-only two-message protocol. That
was the Phase C (`run_userboot()` launcher) work, now complete.

## Phase C / C5 — the virtual text terminal on zCore

Phase C boots the bringup userspace on zCore (real userboot →
component_manager → bootstrap components). C1–C4 landed in #919 (+ the
#924 boot-reliability fix); **C5 — the virtual text terminal in the QEMU
display window — is verified working** (rendering + keyboard), not the
GUI stack (no scenic/flutter/vulkan).

### Seeing it interactively

```bash
cargo xtask qemu -m fuchsia-bringup.qemu-x86_64 --display gtk   # or sdl
```

Once `driver_manager` prints `Bootup completed`, the display window shows
virtcon's tab strip and the Fuchsia logo. Alt+F<n> switches terminals
(the index is the tab number):

| Keys | Terminal |
|------|----------|
| Alt+F1 | `<0>` debuglog |
| Alt+F2 | `<1>` logo |
| Alt+F3 | `<2>` shell (a real `sh` session) |
| Alt+Tab / Alt+Shift+Tab | next / previous terminal |

Alt+F3 gives an interactive shell: typing goes PS/2 → i8042 → input
driver → virtcon pty → `sh`, and the output is rendered back into the
framebuffer. Note that with `--display` xtask redirects the serial port to
the output-only log `qemu-serial.log` (`tools/xtask/src/build.rs`), so
serial input is not available on that invocation; for an interactive
serial console instead, run without `--display` (headless, serial on
stdio).

### Automated verification

```bash
make fuchsia-display-test
```

This boots `fuchsia-bringup` headlessly with a QEMU monitor socket,
waits for `Bootup completed`, then asserts against `screendump` frames
(saved as PPM in `target/fuchsia/display/`):

1. the framebuffer is non-black — virtcon rendered the logo tab;
2. an injected `Alt+F3` switches to the shell tab (logo content gone,
   prompt drawn) — the PS/2 keyboard path works;
3. typed keys echo into the terminal, and after Enter the output row is
   **content-checked**: the rendered glyph cells must be bit-identical to
   the same `c5-ok` glyphs echoed on the command row (an error line or a
   dropped keystroke fails the check — pixel counts alone would not).

The test also reports the known `#943` `[frozen]` boot freeze explicitly
instead of masking it.

The rendering is 1:1 with the real-Fuchsia baseline: booting the
byte-identical bringup ZBI on the real Zircon kernel and on zCore, the
`<1> logo` frame differs only in the `<0> debuglog` tab's "has new
output" highlight (a timing-dependent indicator), pixel-identical
otherwise.

### The /boot/bin shell-tool matrix (#1142)

```bash
tools/scripts/fuchsia-shell-matrix.sh                       # host arch
ZCORE_FUCHSIA_ARCH=aarch64 tools/scripts/fuchsia-shell-matrix.sh
```

Boots `fuchsia-bringup` headlessly (x86_64 and aarch64; the arch
follows the host so CI runs same-arch TCG) and drives the boot-realm
console shell (`sh:console`) over the QEMU **serial** socket — the
same input/output path the D1 lanes prove on both arches — then types
every `/boot/bin` tool (`tools/scripts/shell-matrix.txt`, the
extracted bootfs minus `sh` itself; `ufsutil` is skipped on aarch64,
where the bootfs lacks it) and captures each tool's output between
`echo` delimiters on the serial stream.

Every tool is classified against
`tools/scripts/shell-matrix-expectations.txt`: a global list of
kernel-error markers (`ZX_ERR_PEER_CLOSED` and friends) fails a tool,
and each tool's own expected pattern (its normal output, or its
expected "no such device" / usage error) must match. Exit 0 = all
tools meet expectations; a regression in any tool fails the run.
Evidence (serial log, per-tool output, verdict table) lands in
`target/fuchsia-shell-matrix-<arch>/`.

**CI status**: the matrix lanes are NOT in `test.yml` yet. The
harness is complete (cross-boot survey resume, per-tool retries,
settle gate, expectations for every tool), but the survey is gated
by the #1103 wake-loss family on both ends: QEMU's MTTCG kick
plumbing stalls a majority of boots under CI load (GDB-verified:
vCPU threads parked while flagged running, or the guest halted in
OVMF never receiving its timer kick — neither stop/cont nor a
gdbstub interrupt/detach recovers), and the kernel executor's
frozen-serve-path wedge caps a healthy boot at a handful of tools
before their console pty serve tasks strand. A lane that cannot
pass honestly must not gate CI (AGENTS.md: "do not add the lane;
fix the failures and then add the lane"). Enablement — and the
kernel fix that unblocks it — is tracked on #1142/#1103; run the
survey locally with
`tools/scripts/fuchsia-shell-matrix.sh 1200`.

Why bringup and not the terminal product: the tools are *console*
tools. In the terminal product the typed shell is the session-realm
terminal app, whose component does not `use`
`fuchsia.kernel.RootJob` / `fuchsia.boot.ReadOnlyLog` — the
`PEER_CLOSED` failures observed there are stock-Fuchsia product
routing, fixed product-side by capability-routing patches in the
Fuchsia tree (#1142; see the RCA notes). The bringup boot-realm
console shell — the supported environment for these tools — is
what the harness surveys. The D3 script
(`tools/scripts/fuchsia-d3-test-x86_64.sh`) checks only that the
terminal UI renders and that typed input changes the frame and
reaches the `ptysvc` relay; it does not verify the terminal
product's capability routes.

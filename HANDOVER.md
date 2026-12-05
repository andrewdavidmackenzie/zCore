# Handover: #523 Phase D — PCI drivers up (e1000/ahci), Bootup completed; next: boot flake, perf, display

Pick up from here. Everything you need is in this doc. Issue: https://github.com/andrewdavidmackenzie/zCore/issues/523

## What just landed (this session, branch `523-phase-d-pci`)

The 21-vs-22 process gap is closed: **e1000.cm and ahci.cm fully start, and
`driver_manager` reports `Bootup completed` on zCore for the first time**
(ahci identifies `QEMU HARDDISK`, console-launcher mounts `/block`, network-device
stacks on e1000). Three fixes, one per layer of the root cause:

1. **Ranged-root bootstrap resources** — zCore minted the userboot io_port
   resource bounded (0, 0x10000) instead of as a ranged root (0, 0). Real
   Zircon mints every kind resource via `create_ranged_root`. The bounded
   form is not a ranged root, and `sys_resource_create` only allows
   EXCLUSIVE children of ranged roots — the PCI bus driver mints exactly
   such exclusive I/O-BAR resources ("PCI Io"), so every PCI I/O BAR
   allocation failed INVALID_ARGS → `AllocateBars` failed → `Device::Disable`
   → ahci `GetBar` NOT_FOUND, e1000 `SetBusMastering` BAD_STATE.
2. **In-transit handle counts on channel MOVE** — `zx_channel_write_etc` /
   `call_etc` disposition loops used the close-path `remove_handle`
   (decrement + fire `on_zero_handles` at zero). During a MOVE the count
   transiently hit zero mid-transfer, destroying every Interrupt carried in
   a FIDL reply: bus-pci's MapInterrupt MSI interrupt died before delivery →
   `INTERRUPT_BIND`/`INTERRUPT_WAIT` CANCELED → e1000 aborted (ud2), ahci
   hung. Now uses `remove_handle_for_transfer` (+ DUP credits,
   `add_handle_for_transfer` on call replies, closes on every discard path,
   all outside channel locks).
3. **MSI wired to APIC vectors** — `zx_msi_create` built pure virtual
   interrupts; nothing registered a handler at the vector the MSI-X entry
   targets, so device MSIs were dropped. New `MsiInterrupt` registers the
   deferred-delivery handler at `block.start + msi_id` (the platform side —
   `msi_alloc_block`/`msi_register_handler` — already existed, unused).

## Verification status

- fuchsia-bringup (LOG=warn): `Bootup completed` ~55-70s, serial receipt
  (`echo` round-trip + `$` prompt) PASS, `info pci` shows all BARs allocated
  (e1000 BAR0-3, AHCI BAR4/5, SMBus BAR4).
- rust-tests x86_64: PASS.
- core-tests: run on the final kernel before the PR (the channel fixes are
  core-path changes — this gate is mandatory).
- Boot flake: the residual #943 freeze (~2/5 boots, `[frozen] cpu=N weak=0`,
  early boot around driver-index, far from the PCI paths) is unchanged and
  is the TOP next priority.

## The 1:1 baseline methodology (use this for everything)

Boot the **real Fuchsia kernel** with the byte-identical image zCore uses:
- Image: `prebuilt/fuchsia/x86_64/fuchsia.zbi` (sha `1ca2fcee…`)
- Boot shim: `kernel.phys32/linux-x86-boot-shim.bin` from the
  fuchsia-legacy build tree (`../fuchsia-legacy/.../out/bringup.x64-balanced`)
- QEMU: `-kernel <shim> -initrd <zbi>` + the same machine flags zCore uses
- Script: `tools/scripts/fuchsia-pci-baseline.sh` (same boot + `info pci` dump,
  with the full QEMU command line; needs `../fuchsia-legacy` or FUCHSIA_LEGACY)

Then diff behavior: `ps` over both serial consoles, `info pci` via QEMU
monitor (`/tmp/opencode/pci-boot.sh`), FIDL decodes. This methodology cracked
all three layers above.

## Instrumentation tools (recreate as needed — uncommitted scratch pattern)

The **channel-write peek**: log the first 32 bytes of every channel message
in the four write paths of `zircon-syscall/src/channel.rs`. FIDL wire format:
txid u32 | flags u24 | magic u8 | ordinal u64 (bytes 8..16), payload at 16+,
result-union error status at offset 24+. Server replies are channel writes
too, so both directions are visible. Decode ordinals with
`/tmp/opencode/fidl-ordinals.py table <fuchsia-root> <table.json>` (scan
`.fidl` files; note `strict/flexible` method modifiers!) +
`decode <table.json> <log>`. The local table:
`/tmp/opencode/fidl-table.json` (5938 ordinals from the e1af0ce0 tree).

The process-name trick: kernel syscall logs carry `pid:tid`; userspace
debuglog lines carry zero-padded `0pid:0tid` — grep both forms.

## What's next (in priority order)

### 1. The residual boot freeze (#943 audit chains remain)
~2/5 boots wedge early (`[frozen] cpu=N weak=0`, around driver-index /
early driver startup; a `VMAR_DESTROY BAD_STATE` on a dying thread appears
just before). The handover-documented remaining chains: console-input chain,
VMO reparent path (vmo/mod.rs:2953), WakerTarget minimal critical section.
Now the TOP blocker — with Bootup completed working, this is what stands
between "boots sometimes" and "boots always".

### 2. Boot performance (#956)
Re-measure post-#959 with the PCI chain landing: zCore was 2.5-10x slower
to Bootup completed. Now measurable at LOG=warn (~55-70s vs real Fuchsia
~14-16s under TCG).

### 3. C5 remainder: the display
virtcon still doesn't render — virtio-gpu/bochs framebuffer + PS/2 input
wiring. The bochs-display driver binds (framebuffer-bochs-display.cm) and
display-coordinator stacks on it; the gap is virtcon's rendering chain.

### 4. ahci block stack depth
`/block` is mounted; the next layer is fshost/blobfs using the AHCI block
device (D2) and the network stack over e1000 (netstack needs the driver's
network-device impl to pass its tests).

## Environment

- **ThinkPad** (this machine): x86_64, 12 cores, KVM available. The fuchsia
  fork clone (`../fuchsia`, apple-t8122/macos-aarch64-host branch) may still
  be mid-clone/build — check `/tmp/fuchsia-fullbuild.log`. The old checkout
  is at `../fuchsia-legacy` (has the e1af0ce0 build tree with the baseline
  images + full source for FIDL/driver reference).
- zCore builds: `ZCORE_CMDLINE="LOG=info ROOTPROC=userboot kernel.fuchsia-userboot=true" cargo xtask bin -m fuchsia-bringup.qemu-x86_64` then
  `tools/x86-bootimage/.../x86-bootimage target/.../kernel target/.../boot.img`
  (or plain `cargo xtask qemu -m fuchsia-bringup.qemu-x86_64` for interactive).
- Detached-boot + `info pci` + marker-wait: `/tmp/opencode/pci-boot.sh`;
  serial-receipt: `/tmp/opencode/pci-serial.sh`.

## Key lessons (don't relearn these)

- Real Fuchsia's bringup virtcon session never attaches — the serial console
  is the interactive console. Don't chase virtcon keyboard echo.
- Count COMPLETED syscalls, not entered ones — blocked-forever syscalls are
  invisible to a completed-syscall counter.
- `pkill -f 'qemu-system-x86_64 ...'` matches YOUR OWN shell command line —
  use a `[b]racket` in the pattern, and never `pkill -f qemu-system` while a
  core-tests run is up (it kills the suite's QEMU too).
- Kernel log macros are LTO-stripped in release; at LOG=info they survive —
  use `hal_impl::console::console_write_fmt` only for must-survive lines.
- The zCore per-object `handle_count` is table-handles-only: kernel-created
  handles written into bootstrap messages carry no count credit (pre-existing
  wart, benign: close wraps the count, Drop still destroys).
- FIDL ordinals: `int.from_bytes(hashlib.sha256(b"library/Protocol.Method").digest()[:8], "little") & 0x7fffffffffffffff`
- Every userspace component is prebuilt Fuchsia — if it misbehaves, the
  difference is in zCore's kernel syscall layer or timing, not the userspace
  code. This held for all three PCI layers.
- `make pre-push` before pushing. Always.

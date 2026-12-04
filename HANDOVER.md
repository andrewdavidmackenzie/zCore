# Handover: #523 Phase C complete → Phase D (PCI BAR allocation, freeze, boot perf)

Pick up from here. Everything you need is in this doc. Issue: https://github.com/andrewdavidmackenzie/zCore/issues/523

## What just landed (this session, all merged to master)

1. **Serial console works** (#958): the interactive bringup console — `echo` over serial returns output + prompt. Root cause: `EventInterrupt::create` configured the IOAPIC line BEFORE registration; the uart16550 driver's failed create on the kernel's edge-high COM1 line reprogrammed it to edge-low, killing the kernel console's RX forever. Fix: register-first ordering.
2. **Syscall log parity with Zircon** (#959): console carries events, not syscall traffic. Success → trace!, routine polling errors (SHOULD_WAIT/BUFFER_TOO_SMALL/PEER_CLOSED/TIMED_OUT/NOT_FOUND/ALREADY_EXISTS) → trace!, real errors → error!. The SHOULD_WAIT-at-error flood (60 lines/sec from one virtcon render loop) is gone.
3. **10ms drain poll** (#960): the interrupt drain task's 1ms poll was making the timer fire at 1kHz (100× natural rate) — the avx-test CI flake's pressure source.
4. Earlier layers (#949-#955): IRQ modes, executor liveness, re-poll guards, watchdog, Arc-before-lock, deferred interrupt delivery.

## The 1:1 baseline methodology (use this for everything)

Boot the **real Fuchsia kernel** with the byte-identical image zCore uses:
- Image: `prebuilt/fuchsia/x86_64/fuchsia.zbi` (sha `1ca2fcee…`)
- Boot shim: `tools/x86-bootimage` output + `kernel.phys32/linux-x86-boot-shim.bin` from a Fuchsia build
- QEMU: `-kernel <shim> -initrd <zbi>` + the same machine flags zCore uses
- Real Fuchsia boots in **14-16s** (zCore: 38s warn / 144s info — see issue #956)

Then diff behavior: `ps` over both serial consoles, sendkey + screendump, syscall traces. This methodology cracked the serial console (real Fuchsia's virtcon session never attaches either — the serial console IS the interactive console).

## What's next (in priority order)

### 1. PCI BAR allocation — the 21-vs-22 process gap (#943 RCA posted)
e1000.cm and ahci.cm crash at startup on zCore; their driver hosts exit. Both fail in the PCI device protocol:
- ahci: `GetBar failed: ZX_ERR_NOT_FOUND` — the bus-pci driver's `bars_[bar_id]` is nullopt
- e1000: `cannot enable bus mastering -20 (BAD_STATE)`

The bus-pci driver (prebuilt, in driver-host-root) builds BAR state during its probe: reads BARs from config space (PIO 0xCF8/0xCFC — the port grant succeeds), then allocates via the Root Allocation APIs backed by pciroot (platform-bus). The RCA needs: which step fails. Instrument: extend the channel-write peek to 32 bytes (the FIDL error status sits at offset 24+); trace the bus-pci probe's FIDL to platform-bus in a LOG=info boot.

### 2. Residual ~3/8 mid-boot freeze (#943 audit chains remain)
The `[frozen]` watchdog fires on ~37% of boots. Remaining audit chains: console-input chain, VMO reparent path (vmo/mod.rs:2953). The freeze is timing-dependent — may need TCG (not KVM) to reproduce the wider windows.

### 3. Boot performance (#956)
zCore is 2.5-10× slower than real Fuchsia to Bootup completed. Contributors: the (now-fixed) thread loss, coroutine-per-syscall design, and (now-fixed) log flood. Re-measure post-#959.

### 4. Lockgraph extension to spin locks (type-mechanism work)
Extend the compile-time lock ordering to spin locks + SPIN_DEPTH runtime guards.

## Instrumentation tools (in the zircon-syscall channel-write peek pattern)

The write-peek (`channel.write peek: handle=…, len=…, hex=…` in `sys_channel_write_etc`) is currently uncommitted scratch — it logs the first 24 bytes of every channel write, enough to decode FIDL ordinals. To use: build with `ZCORE_CMDLINE="LOG=info …"` and grep the serial log. FIDL ordinals are SHA-256 of the method name (first 8 bytes LE, top bit cleared) — decode with Python.

The thread probes (`[threadspawn]`, `[threadgo]`, `[threadrun]`, `[threadenter]`, `[threadback]`) were also scratch — they trace every thread's spawn → first poll → userspace entry → trap return cycle. The key lesson: **count COMPLETED syscalls, not entered ones** — blocked-forever syscalls are invisible to a completed-syscall counter, which produced the false "lost threads" theory that cost a day.

## Environment

- **ThinkPad** (this machine): x86_64, 12 cores, KVM available. The Fuchsia fork (apple-t8122 branch) is cloning/building — check `/tmp/fuchsia-fullbuild.log`. The old checkout is at `fuchsia-legacy` (has the e1af0ce0 build tree with the baseline images).
- **Mac**: has the working fork clone at `../fuchsia` (macos-aarch64-host branch) + all the scratch scripts in `$TMPDIR/opencode/`.
- zCore builds: `PETAL_ZBI=<abs-path>/fuchsia.zbi cargo xtask bin -m fuchsia-bringup.qemu-x86_64` then `tools/x86-bootimage/…/x86-bootimage target/…/kernel target/…/boot.img`

## Key lessons (don't relearn these)

- Real Fuchsia's bringup virtcon session never attaches — the serial console is the interactive console. Don't chase virtcon keyboard echo.
- The "N threads never run" census is a measurement artifact unless you count syscall ENTRY (detail lines), not completion (result lines).
- FIDL ordinals: `int.from_bytes(hashlib.sha256(b"library/Protocol.Method").digest()[:8], "little") & 0x7fffffffffffffff`
- Every userspace component is prebuilt Fuchsia — if it misbehaves, the difference is in zCore's kernel syscall layer or timing, not the userspace code.
- `make pre-push` before pushing. Always. The ~3min quick check doesn't cover QEMU products.

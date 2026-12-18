# Fuchsia Zircon Prebuilt Binaries (aarch64)

Prebuilt binaries from the Fuchsia project for running Zircon core tests
against zCore on aarch64.

## Architecture

These are **aarch64 only**. CI jobs that use these binaries must run on
aarch64 runners.

## Contents

| File | Size | Description |
|------|------|-------------|
| `core-tests-standalone` | 10M | Zircon core syscall test suite (1,776 tests, 110 test cases). Rebuilt from `05738a03cac8` + the zCore patch below (skips `ExceptionsTest.SPMisalignment` and `TopByteIgnoreTests.TaggedFARWatchpoint` under QEMU TCG (aarch64-only tests)). |
| `ld.so.1` | 853K | Fuchsia dynamic linker (musl fork, uses only Zircon syscalls) |
| `libc.so` | 47K | Fuchsia C library (musl-based) |
| `libc++.so.2` | 1.0M | C++ standard library |
| `libc++abi.so.1` | 202K | C++ ABI support library |
| `libinspector.so` | 474K | Debug introspection (backtraces, registers, memory) |
| `libmini-process.so` | 29K | Minimal child process helper for testing |
| `libtrace-engine.so` | 50K | Tracing engine |
| `libunwind.so.1` | 53K | Stack unwinder |
| `libzircon.so` | 15K | stub vDSO trampolines (superseded at rootfs staging by the real vDSO; see below) |
| `libzircon-vdso.so` | 60K | **real** Fuchsia aarch64 vDSO (wired into the loader and staged as `libzircon.so`) |
| `libzircon-vdso-stripped.so` | 60K | same vDSO; the Fuchsia aarch64 vDSO is already section-stripped, so byte-identical |
| `vdso-code.h` | 96K | generated vDSO code (kernel) |
| `zx-syscall-numbers.h` | 13K | generated syscall number definitions |
| `standalone-elf-load-test-module.arm64.so` | 2K | load-test module |

## Status: stub vs. real vDSO

On x86_64 `libzircon.so` **is** the real Fuchsia vDSO, and zCore's
`zircon-loader` embeds `libzircon-vdso.so` from this directory.

On aarch64, `zircon-loader` now uses the real Fuchsia vDSO
(`libzircon-vdso.so`) and the core-tests rootfs stages it as
`libzircon.so`, mirroring x86_64. This is required by prebuilt binaries
that use Fuchsia's fixed `VDSO_SYSCALL_*` offsets (e.g.
`ChannelInternalTest`), which do not match a generated vDSO layout.

## Provenance

- Base: `../fuchsia` (`apple-t8122`) revision `05738a03cac8`, product
  `core.qemu-arm64-balanced` (balanced).
- zCore patch: `ae53bdea8482`..`aaf6694f9dc9` (both documented TCG-environment
  skips, approved), merged into `apple-t8122` as `7972b885b04a` via
  `andrewdavidmackenzie/fuchsia` PR #8. The prebuilt's tree matches the merged
  branch tip (re-import from `apple-t8122` rather than the side branch). It skips
  `ExceptionsTest.SPMisalignment`: QEMU TCG deliberately omits the
  `SCTLR_EL1.SA0` stack-pointer alignment check, so the test can only
  pass under KVM or on real aarch64 hardware. QEMU's
  `gen_check_sp_alignment()` hook is empty by design; the source comment
  records this. Our GitHub-hosted aarch64 CI has no `/dev/kvm`, so the
  suite runs under TCG and would otherwise fail one test for an
  emulator limitation.
- Rebuild:
  `fx set core.qemu-arm64 --balanced --with-test //zircon/system/utest/core:core-tests-standalone`
  then `fx build //zircon/system/utest/core:core-tests-standalone`.

## Dependency chain

```
core-tests-standalone
  PT_INTERP: ld.so.1
  NEEDED: libmini-process.so, libinspector.so,
          libc++.so.2, libc++abi.so.1, libc.so, libzircon.so

ld.so.1 (dynamic linker)
  NEEDED: libzircon.so (only dependency)

libzircon.so (vDSO)
  Each exported function (e.g. _zx_channel_read) is a trampoline:
    mov syscall_num, register
    svc #0
    ret
```

Everything bottoms out at `libzircon.so` -> hardware trap -> kernel.

## Fuchsia source info

- **Fuchsia revision** (`apple-t8122` at import): `05738a03cac8`
- **Build product**: `core.qemu-arm64-balanced` (release)
- **vDSO**: `libzircon-vdso.so` sha256
  `2230b8413c46dad12e37e1818ddea8467c50ec31ec629d2eff2a290f0e82d280`,
  byte-identical to the `zircon/vdso` item in the core ZBI and to
  `prebuilt/fuchsia/aarch64/vdso.elf`.
- The other core-tests binaries/libraries were imported earlier from an
  aarch64 Fuchsia build (see the x86_64 README for the general
  `boot_tests` build recipe).

### How to regenerate the vDSO artifacts

```bash
cd $FUCHSIA_DIR
fx set core.qemu-arm64 --release
fx build
FOUT=out/core.qemu-arm64-balanced

cp $FOUT/user.basic_arm64-shared/libzircon.so \
   prebuilt/zircon-test/aarch64/libzircon-vdso.so
cp $FOUT/user.basic_arm64-shared/libzircon.so \
   prebuilt/zircon-test/aarch64/libzircon-vdso-stripped.so
cp $FOUT/gen/zircon/kernel/lib/userabi/vdso-code.h \
   prebuilt/zircon-test/aarch64/vdso-code.h
cp $FOUT/fidling/gen/zircon/vdso/zx/zither/kernel/lib/syscalls/zx-syscall-numbers.h \
   prebuilt/zircon-test/aarch64/zx-syscall-numbers.h
```

## Related

- Issue: https://github.com/andrewdavidmackenzie/zCore/issues/523

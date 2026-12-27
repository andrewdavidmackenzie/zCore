#!/usr/bin/env bash
#
# Zircon boot smoke test: build petal programs, run each in QEMU,
# check for expected output.
#
# aarch64: builds kernel once + rootfs with all petals, runs QEMU 8
#          times with -append to select the test binary at runtime.
# x86_64:  builds kernel per-petal (UEFI has no -append equivalent).
#          With rust-cache, the relink is near-instant.
#
# Usage: tools/scripts/zircon-boot-test.sh <product.board> <arch>
#   selection: e.g. zircon-hello.qemu-aarch64
#   arch: aarch64, x86_64
#
# Exit code 0 = all tests passed
# Exit code 1 = any test failed

set -euo pipefail

CONFIG="${1:?Usage: $0 <product.board> <arch>}"
ARCH="${2:?Usage: $0 <product.board> <arch>}"
BOARD="${CONFIG##*.}"
# On macOS, QEMU runs x86_64 via emulation (no KVM) on aarch64 hosts,
# which is significantly slower. Increase timeout to avoid flaky failures.
if [ "$(uname -s)" = "Darwin" ]; then
  TIMEOUT=144
else
  TIMEOUT=72
fi

# Read core count from board config
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "$BOARD")

# #1101: request acceleration on x86_64 hosts (KVM; CI runners
# without /dev/kvm get TCG — identical to the previous behavior).
# QEMU_ACCEL=none still forces TCG. aarch64 resolves its accel inside
# launch_qemu via qemu-aarch64-args.sh (#1108).
if [ "$ARCH" = x86_64 ]; then
    QEMU_ACCEL_CPU=""
    # Re-apply the caller's documented override (none/hvf/kvm) only
    # if the aarch64 helper already consumed it into
    # _QEMU_ACCEL_OVERRIDE (replacing QEMU_ACCEL with flag-form
    # output); otherwise keep the caller's original value intact
    # (#1101 review).
    if [ -n "${_QEMU_ACCEL_OVERRIDE:-}" ]; then
        QEMU_ACCEL="$_QEMU_ACCEL_OVERRIDE"
    fi
    source "$(dirname "$0")/qemu-accel.sh" "x86_64"
    accel_banner
fi

# Per-architecture configuration.
case "$ARCH" in
  aarch64)
    RUST_TARGET="aarch64-unknown-none-softfloat"
    KERNEL="target/${CONFIG}/release/kernel"
    KERNEL_BIN="target/${CONFIG}/release/kernel.bin"
    ;;
  x86_64)
    RUST_TARGET="x86_64-unknown-none"
    KERNEL="target/${CONFIG}/release/kernel"
    ;;
  *)
    echo "ERROR: zircon-boot-test.sh does not support arch '$ARCH'"
    exit 1
    ;;
esac

USERSTART="target/userstart/${RUST_TARGET}/release/userstart"

# Build userstart as a static PIE with PIC codegen.
echo "Building userstart for $ARCH..."
if ! CARGO_ENCODED_RUSTFLAGS="-Crelocation-model=pic" \
  cargo build -p userstart \
  --target "$RUST_TARGET" \
  --release --target-dir target/userstart \
  -Z build-std=core,alloc; then
  echo "ERROR: userstart build failed."
  exit 1
fi

# x86_64 needs the bootimage tool and OVMF firmware.
if [ "$ARCH" = "x86_64" ]; then
  echo "Building x86-bootimage tool..."
  cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml

  # Locate OVMF firmware.
  # shellcheck source=tools/scripts/find-ovmf.sh
  . tools/scripts/find-ovmf.sh
  OVMF=$(find_ovmf)
  echo "Using OVMF: $OVMF"
fi

# --- aarch64: build once, run many ---
if [ "$ARCH" = "aarch64" ]; then
  echo "==> Building kernel once (aarch64 rootfs mode)..."

  # Build all petal binaries into the rootfs
  cargo xtask zircon-rootfs --arch "$ARCH"

  ROOTFS_IMG=$(cargo xtask rootfs-image -m "$CONFIG" --print-path)

  # Build one petal ZBI (needed as fallback, but rootfs overrides)
  cargo petal-zbi --arch "$ARCH" --bin hello 2>&1 | tail -1

  ZBI="target/petal/${ARCH}/petal.zbi"

  # Build kernel with default ROOTPROC
  USERSTART_ELF="$(pwd)/$USERSTART" \
    USERSPACE_ZBI="$(pwd)/$ZBI" \
    ZCORE_CMDLINE="LOG=${LOG:-info} ROOTPROC=/bin/hello" \
    cargo zcore-build -m "$CONFIG"

  # Strip ELF to raw binary (QEMU needs raw binary for DTB passthrough)
  OBJCOPY=$(find "$(rustc --print sysroot)" -name llvm-objcopy 2>/dev/null | head -1)
  if [ -n "$OBJCOPY" ]; then
    "$OBJCOPY" --strip-all -O binary "$KERNEL" "$KERNEL_BIN"
  elif command -v llvm-objcopy >/dev/null 2>&1; then
    llvm-objcopy --strip-all -O binary "$KERNEL" "$KERNEL_BIN"
  elif command -v rust-objcopy >/dev/null 2>&1; then
    rust-objcopy --strip-all -O binary "$KERNEL" "$KERNEL_BIN"
  else
    echo "WARNING: no objcopy found, using ELF (DTB may not work)"
    cp "$KERNEL" "$KERNEL_BIN"
  fi
fi

# launch_qemu: start QEMU for the current arch, writing output to $1.
# For aarch64, $2 is the ROOTPROC path (overrides compile-time default).
launch_qemu() {
  local output="$1"
  local rootproc="${2:-}"
  case "$ARCH" in
    aarch64)
      local append_args="ROOTPROC=${rootproc} LOG=${LOG:-warn}"
      # #1108: -machine follows the board; qemu-accel.sh picks
      # HVF/KVM/MTTCG with a hosted-runner-safe TCG fallback.
      source "$(dirname "$0")/qemu-aarch64-args.sh"
      set_qemu_aarch64_args "$ARCH" "$BOARD" "$(pwd)"
      qemu-system-aarch64 \
        $QEMU_ACCEL \
        -m 2G -display none -no-reboot -nographic \
        -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}" -smp "$CORES" \
        -serial mon:stdio \
        -kernel "$KERNEL_BIN" \
        -initrd "$ROOTFS_IMG" \
        -append "$append_args" \
        > "$output" 2>&1 &
      ;;
    x86_64)
      if ! tools/x86-bootimage/target/release/x86-bootimage \
        "$KERNEL" \
        target/${CONFIG}/release/boot.img; then
        echo "ERROR: x86-bootimage failed" >&2
        return 1
      fi
      qemu-system-x86_64 \
        $QEMU_ACCEL \
        -m 4G -display none -no-reboot -nographic \
        -machine q35 -smp "$CORES" \
        -cpu qemu64,+rdrand,+rdtscp,+sse3,+ssse3,+sse4.1,+sse4.2,+popcnt,+cx16 \
        -serial mon:stdio \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF" \
        -drive "format=raw,file=target/${CONFIG}/release/boot.img" \
        > "$output" 2>&1 &
      ;;
  esac
}

# Run a single petal test program.
# Args: bin_name expected_pattern
run_test() {
  local bin_name="$1"
  local expected_pattern="$2"

  echo ""
  echo "==> Testing petal '$bin_name'..."

  if [ "$ARCH" = "x86_64" ]; then
    # x86_64: rebuild kernel per petal (no -append in UEFI boot)
    cargo petal-zbi --arch "$ARCH" --bin "$bin_name" 2>&1 | tail -3

    local ZBI="target/petal/${ARCH}/petal.zbi"

    if ! USERSTART_ELF="$(pwd)/$USERSTART" \
      USERSPACE_ZBI="$(pwd)/$ZBI" \
      ZCORE_CMDLINE="LOG=${LOG:-info}" \
      cargo zcore-build -m "$CONFIG"; then
      echo "FAIL: kernel build failed for '$bin_name'"
      return 1
    fi
  fi

  # Run in QEMU
  local OUTPUT
  OUTPUT=$(mktemp)

  launch_qemu "$OUTPUT" "/bin/$bin_name"
  local QEMU_PID=$!

  local ELAPSED=0
  while [ "$ELAPSED" -lt "$TIMEOUT" ]; do
    # Check if the expected pattern appeared (QEMU may still be running).
    if grep -q "$expected_pattern" "$OUTPUT" 2>/dev/null; then
      kill "$QEMU_PID" 2>/dev/null || true
      wait "$QEMU_PID" 2>/dev/null || true
      echo "PASS: $bin_name (exit=0)"
      rm -f "$OUTPUT"
      return 0
    fi
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
      local QEMU_EXIT=0
      wait "$QEMU_PID" || QEMU_EXIT=$?
      if grep -q "$expected_pattern" "$OUTPUT" 2>/dev/null; then
        echo "PASS: $bin_name (exit=$QEMU_EXIT)"
        rm -f "$OUTPUT"
        return 0
      else
        echo "FAIL: $bin_name - expected pattern not found: '$expected_pattern'"
        echo "--- QEMU output ---"
        cat "$OUTPUT"
        rm -f "$OUTPUT"
        return 1
      fi
    fi
    sleep 1
    ELAPSED=$((ELAPSED + 1))
  done

  echo "FAIL: $bin_name - QEMU did not exit within ${TIMEOUT}s"
  echo "--- QEMU output ---"
  cat "$OUTPUT"
  rm -f "$OUTPUT"
  kill "$QEMU_PID" 2>/dev/null || true
  return 1
}

# Run all petal tests
FAILED=0

# The hello argv check verifies the processargs protocol end-to-end
# (#884): argv[0] is the program name/path as invoked. The rootfs
# path (aarch64) passes the invoked path "/bin/hello"; the ZBI path
# (x86_64 UEFI, per-petal images) forwards the bootfs entry name
# "bin/hello" — matching how Fuchsia's userboot passes e.g.
# "bin/component_manager" as argv[0].
case "$ARCH" in
  aarch64) HELLO_ARGV='argv\[0\]="/bin/hello"' ;;
  x86_64) HELLO_ARGV='argv\[0\]="bin/hello"' ;;
  *) HELLO_ARGV='argv\[0\]=' ;;
esac

run_test "hello" "Hello from Zircon on zCore!" || FAILED=$((FAILED + 1))
run_test "hello" "$HELLO_ARGV" || FAILED=$((FAILED + 1))
run_test "channel-test" "channel_test: PASS" || FAILED=$((FAILED + 1))
run_test "vmo-test" "vmo_test: PASS" || FAILED=$((FAILED + 1))
run_test "vdso-test" "vdso_test: PASS" || FAILED=$((FAILED + 1))
run_test "alloc-test" "alloc_test: PASS" || FAILED=$((FAILED + 1))
run_test "shell" "shell: self-test PASS" || FAILED=$((FAILED + 1))
run_test "process-mem-test" "process_mem_test: PASS" || FAILED=$((FAILED + 1))
run_test "exception-test" "exception_test: PASS" || FAILED=$((FAILED + 1))
# FPU/SIMD preservation across traps (aarch64 fix for #523's scudo
# corruption; x86_64 covered by avx-test).
if [ "$ARCH" = "aarch64" ]; then
  run_test "fpu-test" "fpu_test: PASS" || FAILED=$((FAILED + 1))
fi
# vdso_call_test blocked on #241 (petal ELF loading with data sections)

echo ""
if [ "$FAILED" -eq 0 ]; then
  echo "========================================"
  echo "  All petal tests PASSED ($ARCH)"
  echo "========================================"
  exit 0
else
  echo "========================================"
  echo "  $FAILED petal test(s) FAILED ($ARCH)"
  echo "========================================"
  exit 1
fi

#!/usr/bin/env bash
#
# Run built-in Rust zircon-tests on bare-metal QEMU.
#
# Usage: tools/scripts/rust-tests-qemu.sh <arch> [product.board]
#   arch: aarch64, x86_64, riscv64
#   selection: defaults to rust-tests.qemu-<arch>
#
# The kernel must be built via `make rust-tests-build` (the rust-tests
# product adds the baremetal-test feature).

set -euo pipefail

ARCH="${1:?Usage: $0 <arch> [product.board]}"
CONFIG="${2:-rust-tests.qemu-${ARCH}}"
BOARD="${CONFIG##*.}"
TIMEOUT="${RUST_TESTS_TIMEOUT:-120}"

# Read core count from board config
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "$BOARD")

# #1108: -machine follows the board (gicv3 boards need
# gic-version=3) and qemu-accel.sh picks HVF/KVM/MTTCG with a
# hosted-runner-safe TCG fallback.
source "$(dirname "$0")/qemu-aarch64-args.sh"
set_qemu_aarch64_args "$ARCH" "$BOARD" "$(pwd)"

# #1101: the shared helper is aarch64-focused and leaves x86_64 on
# TCG; request acceleration there too (KVM on capable hosts; CI
# runners without /dev/kvm get TCG — identical to the previous
# behavior). QEMU_ACCEL=none still forces TCG.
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

case "$ARCH" in
  aarch64)
    KERNEL="target/${CONFIG}/release/kernel.bin"
    QEMU_CMD=(
      qemu-system-aarch64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}" -smp "$CORES"
      -kernel "$KERNEL"
      -serial mon:stdio
    )
    ;;
  x86_64)
    KERNEL="target/${CONFIG}/release/boot.img"
    # Find OVMF firmware — use the repo's finder (handles Linux
    # distros AND macOS homebrew), falling back to common paths.
    OVMF=""
    if [ -f "tools/scripts/find-ovmf.sh" ]; then
        OVMF=$(. tools/scripts/find-ovmf.sh && find_ovmf 2>/dev/null || true)
    fi
    for candidate in \
      /usr/share/ovmf/OVMF.fd \
      /usr/share/OVMF/OVMF_CODE.fd \
      /usr/share/edk2/ovmf/OVMF_CODE.fd \
      /usr/share/qemu/OVMF.fd; do
      if [ -f "$candidate" ]; then
        OVMF="$candidate"
        break
      fi
    done
    if [ -z "$OVMF" ]; then
      echo "ERROR: OVMF firmware not found"
      exit 1
    fi
    QEMU_CMD=(
      qemu-system-x86_64
      $QEMU_ACCEL
      -m 4G -display none -no-reboot -nographic
      # +rdrand: the kernel CPRNG executes RDRAND; qemu64 lacks it by
      # default and the instruction raises #UD (found by wiring the
      # cprng suite into the kernel runner, #976).
      -machine q35 -cpu qemu64,+fsgsbase,+rdrand -smp "$CORES"
      -drive "format=raw,file=$KERNEL"
      -serial mon:stdio
      -drive if=pflash,format=raw,readonly=on,file="$OVMF"
    )
    ;;
  riscv64)
    KERNEL="target/${CONFIG}/release/kernel.bin"
    QEMU_CMD=(
      qemu-system-riscv64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine virt -smp "$CORES"
      -bios default
      -kernel "$KERNEL"
      -serial mon:stdio
    )
    ;;
  *)
    echo "ERROR: unsupported arch '$ARCH'"
    exit 1
    ;;
esac

echo "==> Running Rust zircon-tests on $ARCH QEMU (timeout=${TIMEOUT}s, cores=$CORES)..."

# Run QEMU, capture output, look for pass/fail markers.
LOG=$(mktemp /tmp/rust-tests-XXXXXX.log)
trap "rm -f $LOG" EXIT

# Use gtimeout on macOS, timeout on Linux
if command -v gtimeout &>/dev/null; then
  TIMEOUT_CMD=gtimeout
elif command -v timeout &>/dev/null; then
  TIMEOUT_CMD=timeout
else
  # Fallback: background QEMU and kill after timeout
  "${QEMU_CMD[@]}" > "$LOG" 2>&1 &
  QEMU_PID=$!
  sleep "$TIMEOUT" && kill "$QEMU_PID" 2>/dev/null &
  wait "$QEMU_PID" 2>/dev/null || true
  TIMEOUT_CMD=""
fi

if [ -n "$TIMEOUT_CMD" ]; then
  "$TIMEOUT_CMD" "$TIMEOUT" "${QEMU_CMD[@]}" > "$LOG" 2>&1 || true
fi

if grep -q "All tests passed" "$LOG"; then
  echo "PASS: Rust zircon-tests passed on $ARCH"
  exit 0
else
  echo "FAIL: Rust zircon-tests did not complete on $ARCH"
  echo "--- Full QEMU serial output ($ARCH) ---"
  cat "$LOG"
  echo "--- End serial output ---"
  exit 1
fi

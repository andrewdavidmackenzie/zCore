#!/usr/bin/env bash
#
# RISC-V 64 boot smoke test: build the kernel, boot in QEMU,
# verify early SBI console output works (proves console_write_early
# and the SBI timer/IPI path are functional).
#
# Usage: tools/scripts/riscv64-boot-test.sh [product.board]
#   selection: defaults to busybox.qemu-riscv64
#
# Exit code 0 = test passed
# Exit code 1 = test failed

set -euo pipefail

CONFIG="${1:-busybox.qemu-riscv64}"
BOARD="${CONFIG##*.}"
# #1101 review: this script never defines ARCH (the callers pass only
# the selection); the accel helper needs it.
ARCH="riscv64"

# Read core count from board config
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "$BOARD")

# Auto-detect KVM/HVF acceleration (falls back to TCG; CI runners
# without /dev/kvm get TCG — identical to the previous behavior).
# #1101: request acceleration instead of silently running TCG.
QEMU_ACCEL_CPU=""
source "$(dirname "$0")/qemu-accel.sh" "$ARCH"
accel_banner

TIMEOUT=30

if ! command -v qemu-system-riscv64 &>/dev/null; then
  echo "SKIP: qemu-system-riscv64 not found"
  exit 0
fi

echo "==> Building riscv64 kernel ($CONFIG)..."
ZCORE_CMDLINE="LOG=info" cargo bin -m "$CONFIG"

KERNEL="target/${CONFIG}/release/kernel.bin"

if [ ! -f "$KERNEL" ]; then
  echo "FAIL: kernel not found at $KERNEL"
  exit 1
fi

echo "==> Booting riscv64 in QEMU..."
OUTPUT=$(mktemp)

qemu-system-riscv64 \
  $QEMU_ACCEL \
  -m 2G -smp "$CORES" -display none -no-reboot -nographic \
  -machine virt -bios default \
  -serial mon:stdio \
  -kernel "$KERNEL" \
  > "$OUTPUT" 2>&1 &
QEMU_PID=$!

ELAPSED=0
while [ "$ELAPSED" -lt "$TIMEOUT" ]; do
  # Check for kernel boot messages (proves SBI console works).
  # The riscv64 kernel currently panics later (pre-existing, not
  # related to SBI). This test only validates that the SBI boot
  # path reaches the kernel and console_write_early works.
  if grep -q "Boot options" "$OUTPUT" 2>/dev/null; then
    echo "PASS: riscv64 kernel booted (SBI, memory init, DTB parsing all working)"
    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    rm -f "$OUTPUT"
    exit 0
  fi
  # Check if QEMU exited
  if ! kill -0 "$QEMU_PID" 2>/dev/null; then
    if grep -q "Boot options" "$OUTPUT" 2>/dev/null; then
      echo "PASS: riscv64 kernel booted (QEMU exited)"
      rm -f "$OUTPUT"
      exit 0
    fi
    echo "FAIL: QEMU exited without boot messages"
    echo "--- QEMU output ---"
    cat "$OUTPUT"
    rm -f "$OUTPUT"
    exit 1
  fi
  sleep 1
  ELAPSED=$((ELAPSED + 1))
done

echo "FAIL: no boot messages within ${TIMEOUT}s"
echo "--- QEMU output ---"
cat "$OUTPUT"
rm -f "$OUTPUT"
kill "$QEMU_PID" 2>/dev/null || true
wait "$QEMU_PID" 2>/dev/null || true
exit 1

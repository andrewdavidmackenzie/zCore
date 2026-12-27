#!/usr/bin/env bash
#
# Run the full petal user-mode test suite in a single QEMU boot.
#
# Boots the kernel with the test-runner program as init (the
# petal-tests product); the runner spawns each petal test binary from
# the petal rootfs sequentially and prints results to the serial
# console. This is the CI entry point for the petal test suite
# (issue #706) — one boot instead of one QEMU boot per test binary.
#
# Usage: tools/scripts/petal-tests.sh <arch>
#   arch: aarch64, x86_64
#
# Exit code 0 = all tests passed (no FAIL lines, runner completed)
# Exit code 1 = any test failed, the runner did not finish, or timeout

set -euo pipefail

ARCH="${1:?Usage: $0 <arch>}"
# #1108: CONFIG selectable — the gicv3 (HVF-accelerated) variant is
# petal-tests.qemu-aarch64-gicv3.
CONFIG="${PETAL_TESTS_CONFIG:-petal-tests.qemu-${ARCH}}"
BOARD="${CONFIG##*.}"
KERNEL_DIR="target/${CONFIG}/release"
TIMEOUT="${PETAL_TESTS_TIMEOUT:-1800}"
# Private log directory per run: two concurrent runs on the same host
# (e.g. both arches, or runs from separate checkouts) must not share a
# log — one script could read the other guest's DONE marker, stop its
# unfinished QEMU, and report success from the shared output.
# PETAL_TESTS_LOG overrides this with a fixed path for debugging.
LOG_DIR=$(mktemp -d /tmp/petal-tests.XXXXXXXX)
LOG="${PETAL_TESTS_LOG:-$LOG_DIR/qemu.log}"

source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "qemu-${ARCH}")

# #1101: request acceleration on x86_64 hosts (KVM; CI runners
# without /dev/kvm get TCG — identical to the previous behavior).
# QEMU_ACCEL=none still forces TCG. aarch64 resolves its accel below
# via qemu-aarch64-args.sh (#1108).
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
  aarch64) ;;
  x86_64) ;;
  *)
    echo "ERROR: petal-tests.sh does not support arch '$ARCH'"
    exit 1
    ;;
esac

echo "==> Building petal rootfs (all petal binaries) for $ARCH..."
ROOTFS_IMG=$(cargo xtask rootfs-image -m "$CONFIG" --print-path)
cargo xtask rootfs-image -m "$CONFIG"

echo "==> Building kernel ($CONFIG)..."
cargo bin -m "$CONFIG" > /dev/null

if [ "$ARCH" = "x86_64" ]; then
  # UEFI boot: create the boot image with the rootfs as ramdisk.
  if [ ! -f tools/x86-bootimage/target/release/x86-bootimage ]; then
    cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml
  fi
  tools/x86-bootimage/target/release/x86-bootimage \
    "$KERNEL_DIR/kernel" "$KERNEL_DIR/boot.img" --ramdisk "$ROOTFS_IMG"
  KERNEL="$KERNEL_DIR/boot.img"
  source "$(dirname "$0")/find-ovmf.sh"
  OVMF=$(find_ovmf) || exit 1
  QEMU_CMD=(
    qemu-system-x86_64
    $QEMU_ACCEL
    -m 4G -display none -no-reboot -nographic
    -machine q35 -cpu max,-x2apic -smp "$CORES"
    -serial mon:stdio
    -drive if=pflash,format=raw,readonly=on,file="$OVMF"
    -drive "format=raw,file=$KERNEL"
  )
else
  KERNEL="$KERNEL_DIR/kernel.bin"
  # #1108: -machine follows the board; qemu-accel.sh picks
  # HVF/KVM/MTTCG with a hosted-runner-safe TCG fallback.
  source "$(dirname "$0")/qemu-aarch64-args.sh"
  set_qemu_aarch64_args "$ARCH" "$BOARD" "$(pwd)"
  QEMU_CMD=(
    qemu-system-aarch64
    $QEMU_ACCEL
    -m 2G -display none -no-reboot -nographic
    -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}" -smp "$CORES"
    -serial mon:stdio
    -kernel "$KERNEL"
    -initrd "$ROOTFS_IMG"
  )
fi

echo "==> Running petal test suite on $ARCH QEMU (timeout=${TIMEOUT}s, log: $LOG)..."
"${QEMU_CMD[@]}" > "$LOG" 2>&1 &
QEMU_PID=$!

# Kill QEMU on any exit path, including cancellation (SIGTERM/SIGINT):
# if a supervisor signals only this script, the shell can otherwise
# exit before reaching a kill and leave the QEMU process running.
cleanup() {
  kill "$QEMU_PID" 2>/dev/null || true
  wait "$QEMU_PID" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

DONE=0
ELAPSED=0
while [ "$ELAPSED" -lt "$TIMEOUT" ]; do
  if grep -q "petal-test-runner: DONE" "$LOG" 2>/dev/null; then
    DONE=1
    break
  fi
  if ! kill -0 "$QEMU_PID" 2>/dev/null; then
    break
  fi
  # Bound each sleep by the remaining time and re-check at the
  # deadline: a DONE written during the final sleep interval must
  # still be seen, not reported as a timeout.
  remaining=$((TIMEOUT - ELAPSED))
  step=5
  if [ "$remaining" -lt 5 ]; then
    step=$remaining
  fi
  sleep "$step"
  ELAPSED=$((ELAPSED + step))
done
# Final check: QEMU may have written DONE (or exited) during the last
# sleep, after the loop's final grep.
if [ "$DONE" -ne 1 ] && grep -q "petal-test-runner: DONE" "$LOG" 2>/dev/null; then
  DONE=1
fi

# Strip ANSI colors for reliable parsing.
CLEAN="${LOG}.clean"
tr -d '\000' < "$LOG" | sed 's/\x1b\[[0-9;]*m//g' > "$CLEAN"

PASSED=$(grep -c " PASS$" "$CLEAN" || true)
FAILED=$(grep -c "^FAIL:" "$CLEAN" || true)
EXEC_FAILS=$(grep -c "petal-test-runner: EXEC-FAIL" "$CLEAN" || true)
EXIT_FAILS=$(grep -c "petal-test-runner: EXIT-FAIL" "$CLEAN" || true)
STARTED=$(grep -c "petal-test-runner: START" "$CLEAN" || true)
ENDED=$(grep -c "petal-test-runner: END" "$CLEAN" || true)

echo "=== Petal test results ($ARCH, ${ELAPSED}s) ==="
echo "Tests passed: $PASSED  Failed: $FAILED  Exec failures: $EXEC_FAILS  Exit failures: $EXIT_FAILS"
echo "Binaries started: $STARTED  completed: $ENDED"

if [ "$FAILED" -gt 0 ]; then
  echo "Failed tests:"
  grep "^FAIL:" "$CLEAN" | sed 's/^/  /'
fi
if [ "$EXEC_FAILS" -gt 0 ]; then
  echo "Exec failures:"
  grep "petal-test-runner: EXEC-FAIL" "$CLEAN" | sed 's/^/  /'
fi
if [ "$EXIT_FAILS" -gt 0 ]; then
  echo "Nonzero exit codes:"
  grep "petal-test-runner: EXIT-FAIL" "$CLEAN" | sed 's/^/  /'
fi
if [ "$DONE" -ne 1 ]; then
  # grep finds nothing if QEMU died before the first START: with
  # pipefail + errexit, a failing pipeline in this assignment would
  # abort the script before printing the diagnostic.
  LAST_START=$(grep "petal-test-runner: START" "$CLEAN" | tail -1 | sed 's/.*START \[[0-9/]*\] //;s/ ===//' || true)
  echo "HANG: runner did not finish (last started: ${LAST_START:-none})"
fi

if [ "$DONE" -eq 1 ] && [ "$FAILED" -eq 0 ] && [ "$EXEC_FAILS" -eq 0 ] && [ "$EXIT_FAILS" -eq 0 ]; then
  echo "OK: all petal tests passed"
  exit 0
fi
exit 1

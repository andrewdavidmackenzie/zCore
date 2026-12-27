#!/usr/bin/env bash
#
# Run a petal test binary on bare-metal QEMU.
#
# Usage: tools/scripts/petal-test.sh <arch> <binary_name>
#   arch: aarch64, x86_64
#   binary_name: e.g., vmar_test, vmo_test
#
# Uses the zircon-hello product (Zircon-only) on the qemu-<arch> board.
#
# Builds the petal binary, creates a rootfs with it, boots QEMU,
# and checks for PASS/FAIL output.

set -euo pipefail

ARCH="${1:?Usage: $0 <arch> <binary_name>}"
# Cargo bin targets use dashes (counter-test); accept underscores too
# (counter_test) since docs and scripts use both spellings.
BIN="${2:?Usage: $0 <arch> <binary_name>}"
BIN="${BIN//_/-}"
TIMEOUT="${PETAL_TEST_TIMEOUT:-30}"

CONFIG="zircon-hello.qemu-${ARCH}"
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "qemu-${ARCH}")

# Auto-detect KVM/HVF acceleration (falls back to TCG; CI runners
# without /dev/kvm get TCG — identical to the previous behavior).
# #1101: request acceleration instead of silently running TCG.
QEMU_ACCEL_CPU=""
source "$(dirname "$0")/qemu-accel.sh" "$ARCH"
accel_banner

echo "==> Building petal $BIN for $ARCH..."

if [ -n "${QEMU_ACCEL_CPU:-}" ]; then
  CPU_ARG=(-cpu "$QEMU_ACCEL_CPU")
else
  CPU_ARG=(-cpu cortex-a72)
fi

case "$ARCH" in
  aarch64)
    RUST_TARGET="aarch64-unknown-none-softfloat"
    KERNEL="target/${CONFIG}/release/kernel.bin"
    QEMU_CMD=(
      qemu-system-aarch64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine virt "${CPU_ARG[@]}" -smp "$CORES"
      -serial mon:stdio
    )
    ;;
  x86_64)
    RUST_TARGET="x86_64-unknown-none"
    KERNEL="target/${CONFIG}/release/boot.img"
    # Locate OVMF firmware — location varies by distro/package.
    source "$(dirname "$0")/find-ovmf.sh"
    OVMF=$(find_ovmf) || exit 1
    QEMU_CMD=(
      qemu-system-x86_64
      $QEMU_ACCEL
      -m 4G -display none -no-reboot -nographic
      -machine q35 -cpu max,-x2apic -smp "$CORES"
      -serial mon:stdio
      -drive if=pflash,format=raw,readonly=on,file="$OVMF"
    )
    ;;
  riscv64)
    RUST_TARGET="riscv64gc-unknown-none-elf"
    KERNEL="target/${CONFIG}/release/kernel.bin"
    QEMU_CMD=(
      qemu-system-riscv64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine virt -smp "$CORES"
      -bios default
      -serial mon:stdio
    )
    ;;
  *)
    echo "ERROR: unsupported arch '$ARCH'"
    exit 1
    ;;
esac

# Build the petal test binary as a ZBI, then build the kernel
# with ROOTPROC pointing to it.
cargo petal-zbi --arch "$ARCH" --bin "$BIN"
cargo clean -p kernel 2>/dev/null || true
USERSPACE_ZBI="$(pwd)/target/petal/$ARCH/petal.zbi" \
  ZCORE_CMDLINE="LOG=warn ROOTPROC=/bin/$BIN" \
  cargo zcore-build -m "$CONFIG"

# Strip kernel ELF to raw binary for QEMU
if [ "$ARCH" != "x86_64" ]; then
  OBJCOPY=$(find "$(rustc --print sysroot)" -name llvm-objcopy 2>/dev/null | head -1)
  if [ -n "$OBJCOPY" ]; then
    "$OBJCOPY" -O binary "target/${CONFIG}/release/kernel" "$KERNEL"
  elif command -v llvm-objcopy >/dev/null 2>&1; then
    llvm-objcopy -O binary "target/${CONFIG}/release/kernel" "$KERNEL"
  fi
else
  # x86_64 boots via UEFI: create the boot image from the kernel ELF.
  # The petal ZBI is embedded in the kernel; no ramdisk is needed.
  if [ ! -f tools/x86-bootimage/target/release/x86-bootimage ]; then
    cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml
  fi
  tools/x86-bootimage/target/release/x86-bootimage \
    "target/${CONFIG}/release/kernel" "$KERNEL"
fi

echo "==> Running petal $BIN on $ARCH QEMU (timeout=${TIMEOUT}s)..."
LOG=$(mktemp /tmp/petal-test-XXXXXX.log)
trap "rm -f $LOG" EXIT

if [ "$ARCH" = "x86_64" ]; then
  QEMU_CMD+=(-drive "format=raw,file=$KERNEL")
else
  # The petal ZBI is embedded in the kernel binary (via USERSPACE_ZBI env var
  # during build). No separate initrd needed.
  QEMU_CMD+=(-kernel "$KERNEL")
fi

"${QEMU_CMD[@]}" > "$LOG" 2>&1 &
QEMU_PID=$!

ELAPSED=0
while [ "$ELAPSED" -lt "$TIMEOUT" ]; do
  if grep -q "PASS" "$LOG" 2>/dev/null; then
    echo "PASS: $BIN completed successfully"
    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    exit 0
  fi
  if grep -q "FAIL" "$LOG" 2>/dev/null; then
    echo "FAIL: $BIN reported failure"
    cat "$LOG"
    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    exit 1
  fi
  sleep 1
  ELAPSED=$((ELAPSED + 1))
done

echo "TIMEOUT: $BIN didn't complete in ${TIMEOUT}s"
kill "$QEMU_PID" 2>/dev/null || true
wait "$QEMU_PID" 2>/dev/null || true
tail -20 "$LOG"
exit 1

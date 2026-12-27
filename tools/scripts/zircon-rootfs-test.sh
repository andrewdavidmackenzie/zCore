#!/usr/bin/env bash
#
# Zircon rootfs boot test: build petal programs into an SFS rootfs
# image, boot QEMU with it via --rootfs-image, verify the init
# program runs successfully.
#
# Usage: tools/scripts/zircon-rootfs-test.sh <product.board> <arch>
#   selection: e.g. zircon-hello.qemu-aarch64
#   arch: aarch64 (others may be added later)
#
# Exit code 0 = test passed
# Exit code 1 = test failed

set -euo pipefail

CONFIG="${1:?Usage: $0 <product.board> <arch>}"
ARCH="${2:?Usage: $0 <product.board> <arch>}"
BOARD="${CONFIG##*.}"
TIMEOUT=30

# Read core count from board config
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "$BOARD")

# Auto-detect KVM/HVF acceleration (falls back to TCG; CI runners
# without /dev/kvm get TCG — identical to the previous behavior).
# #1101: request acceleration instead of silently running TCG.
QEMU_ACCEL_CPU=""
source "$(dirname "$0")/qemu-accel.sh" "$ARCH"
accel_banner

if [ -n "${QEMU_ACCEL_CPU:-}" ]; then
  CPU_ARG=(-cpu "$QEMU_ACCEL_CPU")
else
  CPU_ARG=(-cpu cortex-a72)
fi

case "$ARCH" in
  aarch64)
    RUST_TARGET="aarch64-unknown-none-softfloat"
    KERNEL="target/${CONFIG}/release/kernel.bin"
    QEMU_BASE_CMD=(
      qemu-system-aarch64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine virt "${CPU_ARG[@]}" -smp "$CORES"
      -serial mon:stdio
    )
    ;;
  *)
    echo "ERROR: zircon-rootfs-test.sh does not yet support arch '$ARCH'"
    exit 1
    ;;
esac

echo "==> Building Zircon rootfs image..."
cargo xtask zircon-rootfs --arch "$ARCH"
ROOTFS_IMG=$(cargo xtask rootfs-image -m "$CONFIG" --print-path)

if [ ! -f "$ROOTFS_IMG" ]; then
  echo "FAIL: rootfs image not found at $ROOTFS_IMG"
  exit 1
fi

echo "==> Building kernel (Zircon mode)..."
# Build userstart as a static PIE with PIC codegen.
# Must match tools/xtask/src/petal.rs build_userstart() flags.
CARGO_ENCODED_RUSTFLAGS="-Crelocation-model=pic" \
  cargo build -p userstart \
  --target "$RUST_TARGET" \
  --release --target-dir target/userstart \
  -Z build-std=core,alloc

USERSTART="target/userstart/${RUST_TARGET}/release/userstart"

cargo petal-zbi --arch "$ARCH" --bin hello 2>&1 | tail -1

ZBI="target/petal/${ARCH}/petal.zbi"

# Build the kernel with rootfs ROOTPROC set to /bin/hello
USERSTART_ELF="$(pwd)/$USERSTART" \
  USERSPACE_ZBI="$(pwd)/$ZBI" \
  ZCORE_CMDLINE="LOG=${LOG:-info} ROOTPROC=/bin/hello" \
  cargo zcore-build -m "$CONFIG"

# Strip ELF to raw binary (QEMU needs raw binary for DTB passthrough)
OBJCOPY=$(find "$(rustc --print sysroot)" -name llvm-objcopy 2>/dev/null | head -1)
if [ -n "$OBJCOPY" ]; then
  "$OBJCOPY" --strip-all -O binary "target/${CONFIG}/release/kernel" "$KERNEL"
elif command -v llvm-objcopy >/dev/null 2>&1; then
  llvm-objcopy --strip-all -O binary "target/${CONFIG}/release/kernel" "$KERNEL"
elif command -v rust-objcopy >/dev/null 2>&1; then
  rust-objcopy --strip-all -O binary "target/${CONFIG}/release/kernel" "$KERNEL"
else
  echo "WARNING: no objcopy found, using ELF (DTB may not work)"
  cp "target/${CONFIG}/release/kernel" "$KERNEL"
fi

echo "==> Running Zircon rootfs boot test..."
OUTPUT=$(mktemp)

# Boot with the rootfs image via VirtIO block device
"${QEMU_BASE_CMD[@]}" \
  -kernel "$KERNEL" \
  -initrd "${ROOTFS_IMG}" \
  > "$OUTPUT" 2>&1 &
QEMU_PID=$!

ELAPSED=0
while [ "$ELAPSED" -lt "$TIMEOUT" ]; do
  # Check for BOTH the rootfs mount message AND the petal output.
  # This ensures we're testing the rootfs path, not the ZBI fallback.
  # The argv check verifies the processargs protocol end-to-end:
  # argv[0] must be the program path as invoked (Fuchsia semantics,
  # #884).
  if grep -q "Zircon rootfs boot: loading" "$OUTPUT" 2>/dev/null && \
     grep -q "Hello from Zircon on zCore!" "$OUTPUT" 2>/dev/null && \
     grep -q 'argv\[0\]="/bin/hello"' "$OUTPUT" 2>/dev/null; then
    echo "PASS: Zircon rootfs boot (pattern found after ${ELAPSED}s)"
    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    rm -f "$OUTPUT"
    exit 0
  fi
  # Check if QEMU exited
  if ! kill -0 "$QEMU_PID" 2>/dev/null; then
    QEMU_EXIT=0
    wait "$QEMU_PID" || QEMU_EXIT=$?
    if grep -q "Zircon rootfs boot: loading" "$OUTPUT" 2>/dev/null && \
       grep -q "Hello from Zircon on zCore!" "$OUTPUT" 2>/dev/null && \
       grep -q 'argv\[0\]="/bin/hello"' "$OUTPUT" 2>/dev/null; then
      echo "PASS: Zircon rootfs boot (exit=$QEMU_EXIT)"
      rm -f "$OUTPUT"
      exit 0
    else
      echo "FAIL: expected rootfs boot + petal output not found"
      echo "--- QEMU output ---"
      cat "$OUTPUT"
      rm -f "$OUTPUT"
      exit 1
    fi
  fi
  sleep 1
  ELAPSED=$((ELAPSED + 1))
done

echo "FAIL: pattern not found within ${TIMEOUT}s"
echo "--- QEMU output ---"
cat "$OUTPUT"
rm -f "$OUTPUT"
kill "$QEMU_PID" 2>/dev/null || true
wait "$QEMU_PID" 2>/dev/null || true
exit 1

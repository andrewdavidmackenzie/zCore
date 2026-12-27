#!/usr/bin/env bash
#
# Run Fuchsia Zircon core tests against zCore on x86_64.
#
# This script:
#   1. Copies prebuilt Fuchsia test binaries into the Zircon rootfs
#   2. Builds the kernel + rootfs SFS image
#   3. Boots QEMU with the rootfs
#   4. Runs core-tests-standalone and reports results
#
# Usage: tools/scripts/zircon-core-test.sh
#
# Requires: qemu-system-x86_64, OVMF firmware

set -euo pipefail

ARCH="x86_64"

# Read core count from board config
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "qemu-$ARCH")

# Auto-detect KVM/HVF acceleration (falls back to TCG; CI runners
# without /dev/kvm get TCG — identical to the previous behavior).
# #1101: request acceleration instead of silently running TCG.
QEMU_ACCEL_CPU=""
source "$(dirname "$0")/qemu-accel.sh" "$ARCH"
accel_banner
CONFIG="core-tests.qemu-$ARCH"
PREBUILT_DIR="prebuilt/zircon-test/x86_64"
ROOTFS_DIR="target/rootfs/core-tests/$ARCH"
SESSION_TIMEOUT=300  # 5 minutes for the full test suite

# Verify prebuilts exist
if [ ! -f "$PREBUILT_DIR/core-tests-standalone" ]; then
    echo "ERROR: Prebuilt binaries not found at $PREBUILT_DIR/"
    echo "See $PREBUILT_DIR/README.md for how to obtain them."
    exit 1
fi

# Step 1: Set up rootfs with test binaries
echo "==> Setting up Zircon rootfs with Fuchsia test binaries..."
mkdir -p "$ROOTFS_DIR/bin"
mkdir -p "$ROOTFS_DIR/lib"

# Copy test binary
cp "$PREBUILT_DIR/core-tests-standalone" "$ROOTFS_DIR/bin/"

# Copy shared libraries (dynamic linker + dependencies)
for lib in ld.so.1 libc.so libzircon.so libc++.so.2 libc++abi.so.1 libinspector.so libmini-process.so; do
    cp "$PREBUILT_DIR/$lib" "$ROOTFS_DIR/lib/"
done

echo "   Copied test binary + 7 shared libraries to rootfs"

# Step 2: Build rootfs SFS image (increased size for test binaries)
echo "==> Building rootfs SFS image..."
# The xtask zircon-rootfs command builds petal programs too, but we
# just need the SFS image. Force rebuild by removing the old image.
ROOTFS_IMG="target/rootfs/images/core-tests-$ARCH.img"
rm -f "$ROOTFS_IMG"
cargo xtask zircon-rootfs --arch "$ARCH" --manifest core-tests 2>&1 | tail -3

if [ ! -f "$ROOTFS_IMG" ]; then
    echo "ERROR: rootfs image not found at $ROOTFS_IMG"
    exit 1
fi

# Step 3: Build kernel for Zircon mode
echo "==> Building kernel..."
cargo bin -m "$CONFIG" 2>&1 | tail -3

KERNEL_ELF="target/$CONFIG/release/kernel"
BOOT_IMG="target/$CONFIG/release/boot.img"

# Build UEFI boot image with rootfs embedded
BOOTIMAGE_TOOL="tools/x86-bootimage/target/release/x86-bootimage"
if [ ! -f "$BOOTIMAGE_TOOL" ]; then
    cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml
fi
"$BOOTIMAGE_TOOL" "$KERNEL_ELF" "$BOOT_IMG" --ramdisk "$ROOTFS_IMG"

# Find OVMF firmware
source "$(dirname "$0")/find-ovmf.sh"
OVMF=$(find_ovmf) || { echo "ERROR: OVMF not found"; exit 1; }

# Step 4: Run tests in QEMU
echo "==> Running Zircon core tests in QEMU (timeout=${SESSION_TIMEOUT}s)..."
TMPDIR_QEMU=$(mktemp -d)
OUTPUT="$TMPDIR_QEMU/output"
touch "$OUTPUT"

qemu-system-x86_64 \
  $QEMU_ACCEL \
    -m 4G -display none -no-reboot -nographic \
    -machine q35 -smp "$CORES" -cpu qemu64,+rdrand,+rdtscp,+sse3,+ssse3,+sse4.1,+sse4.2,+popcnt,+cx16 \
    -serial mon:stdio \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF" \
    -drive "format=raw,file=$BOOT_IMG" \
    > "$OUTPUT" 2>&1 &
PID=$!

# Wait for completion or timeout
W=0
completed=false
saw_summary=false
while [ "$W" -lt "$SESSION_TIMEOUT" ]; do
    if ! kill -0 "$PID" 2>/dev/null; then
        completed=true
        break
    fi
    # Check for the final suite summary line that marks all tests done.
    # Match "N tests from M test suites ran" to avoid matching the header.
    if grep -q '\[==========\].*test.*ran' "$OUTPUT" 2>/dev/null; then
        # Give it a moment to finish output
        sleep 5
        completed=true
        saw_summary=true
        kill "$PID" 2>/dev/null || true
        break
    fi
    sleep 2
    W=$((W + 2))
done

timed_out=false
if ! $completed && kill -0 "$PID" 2>/dev/null; then
    echo "WARNING: QEMU session timed out after ${SESSION_TIMEOUT}s"
    kill "$PID" 2>/dev/null || true
    timed_out=true
fi
wait "$PID" 2>/dev/null
qemu_status=$?

# Step 5: Parse and report results
echo ""
echo "========================================"
echo "  Zircon Core Test Results"
echo "========================================"

# Show the raw output (last 50 lines)
tail -50 "$OUTPUT"
echo ""

# Check for failures before cleaning up temp files
test_failed=false
if grep -q 'FAILED' "$OUTPUT" 2>/dev/null; then
    test_failed=true
fi

rm -rf "$TMPDIR_QEMU"

# Exit with failure if tests failed or timed out
if $timed_out; then
    echo "FAILED: test session timed out."
    exit 1
fi
if $test_failed; then
    echo "FAILED: some tests did not pass."
    exit 1
fi
# Detect QEMU crashing before the test suite finishes.
if $completed && ! $saw_summary && ! $timed_out; then
    echo "FAILED: QEMU exited before test suite summary appeared (status $qemu_status)."
    exit 1
fi
# Don't treat our own kill of QEMU as a test failure.
# QEMU exits non-zero when killed by signal (128+signal).
if [ "$qemu_status" -ne 0 ] && ! $completed && ! $timed_out; then
    echo "FAILED: QEMU exited unexpectedly with status $qemu_status."
    exit "$qemu_status"
fi
echo "Done."

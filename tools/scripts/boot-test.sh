#!/usr/bin/env bash
#
# Boot smoke test: start zCore in QEMU, wait for the shell prompt,
# run "poweroff -f" to verify clean shutdown, then exit.
#
# Usage: tools/scripts/boot-test.sh <product.board> <arch>
#   selection: e.g. busybox.qemu-aarch64
#   arch:      aarch64, x86_64, riscv64
#
# Exit code 0 = shell prompt reached and clean shutdown (boot success)
# Exit code 1 = timeout or error (boot failure)

set -euo pipefail

CONFIG="${1:?Usage: $0 <product.board> <arch>}"
ARCH="${2:?Usage: $0 <product.board> <arch>}"
BOARD="${CONFIG##*.}"
KERNEL_DIR="target/${CONFIG}/release"
TIMEOUT=60
PROMPT_PATTERN='/ # '

# Read core count from board config
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "$BOARD")

# Auto-detect KVM/HVF acceleration (falls back to TCG).
QEMU_ACCEL_CPU=""
source "$(dirname "$0")/qemu-accel.sh" "$ARCH"
accel_banner

# Resolve the rootfs image for the selection's product manifest.
ROOTFS_IMG=$(cargo xtask rootfs-image -m "$CONFIG" --print-path)

case "$ARCH" in
  aarch64)
    KERNEL="$KERNEL_DIR/kernel.bin"
    IMAGE="$ROOTFS_IMG"
    # When accelerating (KVM/HVF) the CPU must be "host"; TCG uses the
    # emulated cortex-a72 for reproducibility.
    if [ -n "${QEMU_ACCEL_CPU:-}" ]; then
      CPU_ARG=(-cpu "$QEMU_ACCEL_CPU")
    else
      CPU_ARG=(-cpu cortex-a72)
    fi
    QEMU_CMD=(
      qemu-system-aarch64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine virt "${CPU_ARG[@]}" -smp "$CORES"
      -kernel "$KERNEL"
      -serial mon:stdio
      -initrd "$IMAGE"
    )
    ;;
  x86_64)
    # x86_64 uses a BIOS bootable disk image that bundles kernel + rootfs.
    # Build the boot image from the kernel ELF + rootfs SFS image.
    KERNEL_ELF="$KERNEL_DIR/kernel"
    BOOT_IMG="$KERNEL_DIR/boot.img"
    BOOTIMAGE_TOOL="tools/x86-bootimage/target/release/x86-bootimage"

    if [ ! -f "$BOOTIMAGE_TOOL" ]; then
      echo "Building x86-bootimage tool..."
      cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml
    fi
    BOOTIMAGE_ARGS=("$KERNEL_ELF" "$BOOT_IMG")
    if [ -f "$ROOTFS_IMG" ]; then
      BOOTIMAGE_ARGS+=(--ramdisk "$ROOTFS_IMG")
    fi
    "$BOOTIMAGE_TOOL" "${BOOTIMAGE_ARGS[@]}"

    KERNEL="$BOOT_IMG"
    # Find OVMF UEFI firmware
    source "$(dirname "$0")/find-ovmf.sh"
    OVMF=$(find_ovmf) || exit 1
    QEMU_CMD=(
      qemu-system-x86_64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine q35 -smp "$CORES" -cpu qemu64,+rdrand
      -serial mon:stdio
      -drive if=pflash,format=raw,readonly=on,file="$OVMF"
      -drive "format=raw,file=$BOOT_IMG"
    )
    ;;
  riscv64)
    KERNEL="$KERNEL_DIR/kernel.bin"
    IMAGE="$ROOTFS_IMG"
    QEMU_CMD=(
      qemu-system-riscv64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine virt -smp "$CORES"
      -kernel "$KERNEL"
      -bios default
      -serial mon:stdio
      -initrd "$IMAGE"
    )
    ;;
  *)
    echo "ERROR: boot-test.sh does not yet support arch '$ARCH'"
    exit 1
    ;;
esac

# Verify required files exist
for f in "$KERNEL"; do
  if [ ! -f "$f" ]; then
    echo "ERROR: $f not found. Run 'make build CONFIG=$CONFIG' first."
    exit 1
  fi
done

echo "Starting QEMU (timeout=${TIMEOUT}s)..."

# Create a temp file for QEMU output and a FIFO for QEMU stdin
OUTPUT=$(mktemp)
QEMU_IN=$(mktemp -u)
mkfifo "$QEMU_IN"
trap 'rm -f "$OUTPUT" "$QEMU_IN"; kill "$QEMU_PID" 2>/dev/null || true' EXIT

# Start QEMU with stdin from the FIFO
"${QEMU_CMD[@]}" < "$QEMU_IN" > "$OUTPUT" 2>&1 &
QEMU_PID=$!

# Keep the FIFO open for writing (background cat holds it open)
exec 3>"$QEMU_IN"

# Poll for the shell prompt
ELAPSED=0
while [ "$ELAPSED" -lt "$TIMEOUT" ]; do
  if grep -q "$PROMPT_PATTERN" "$OUTPUT" 2>/dev/null; then
    echo "Shell prompt reached in ${ELAPSED}s"

    # Verify the shell can execute a command.
    # Use printf to construct the marker at runtime inside the guest
    # shell, so the serial echo of the command itself won't match.
    echo "Sending test command..."
    printf '%s\n' "printf '%s%s\\n' boot_test_ ok" >&3
    sleep 2
    if ! grep -q "boot_test_ok" "$OUTPUT" 2>/dev/null; then
      echo "FAIL: shell did not execute test command"
      echo "--- QEMU output ---"
      cat "$OUTPUT"
      exec 3>&- 2>/dev/null || true
      kill "$QEMU_PID" 2>/dev/null || true
      exit 1
    fi
    echo "Shell command executed successfully"

    # Send poweroff command and wait for QEMU to exit cleanly
    echo "Sending 'poweroff -f'..."
    echo "poweroff -f" >&3
    exec 3>&-  # close the FIFO write end

    # Wait up to 10s for QEMU to exit
    for i in $(seq 1 10); do
      if ! kill -0 "$QEMU_PID" 2>/dev/null; then
        wait "$QEMU_PID" || true
        echo "PASS: boot + poweroff completed successfully"
        exit 0
      fi
      sleep 1
    done

    echo "FAIL: QEMU did not exit after poweroff"
    echo "--- QEMU output ---"
    cat "$OUTPUT"
    kill "$QEMU_PID" 2>/dev/null || true
    exit 1
  fi

  # Check if QEMU exited early (crash / panic)
  if ! kill -0 "$QEMU_PID" 2>/dev/null; then
    echo "FAIL: QEMU exited before shell prompt was reached"
    echo "--- QEMU output ---"
    cat "$OUTPUT"
    exec 3>&- 2>/dev/null || true
    exit 1
  fi

  sleep 1
  ELAPSED=$((ELAPSED + 1))
done

# Timeout
echo "FAIL: shell prompt not reached within ${TIMEOUT}s"
echo "--- QEMU output ---"
cat "$OUTPUT"
exec 3>&- 2>/dev/null || true
kill "$QEMU_PID" 2>/dev/null || true
exit 1

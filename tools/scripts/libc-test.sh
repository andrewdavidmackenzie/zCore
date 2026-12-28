#!/usr/bin/env bash
#
# Run musl libc-test functional tests inside zCore on QEMU.
#
# Usage: tools/scripts/libc-test.sh <arch>
#
# This script:
#   1. Builds static libc-test binaries (if not already built)
#   2. Copies them into the rootfs
#   3. Rebuilds the rootfs image
#   4. Runs ALL tests in a single QEMU session (batched for speed)
#   5. Prints a summary
#
# All tests run in one QEMU boot, with a host-side timeout on the
# entire session. This avoids ~70 separate QEMU boots.
#
# Always exits 0 — reports pass rate as a progress metric.

set -euo pipefail

CONFIG="${1:?Usage: $0 <product.board> <arch>}"
ARCH="${2:?Usage: $0 <product.board> <arch>}"
BOARD="${CONFIG##*.}"
# Timeout for the entire QEMU session (all tests combined).
# Should be generous enough for boot + all tests. Some tests (socket,
# pthread) may hang on unimplemented syscalls, so this is a hard limit.
SESSION_TIMEOUT=120

# Read core count from board config
source "$(dirname "$0")/get-target-cores.sh"
CORES=$(get_target_cores "$BOARD")

# Resolve the rootfs image for the selection's product manifest.
ROOTFS_IMG=$(cargo xtask rootfs-image -m "$CONFIG" --print-path)

# #1101: request acceleration on x86_64 hosts (KVM; CI runners
# without /dev/kvm get TCG — identical to the previous behavior).
# QEMU_ACCEL=none still forces TCG. aarch64 resolves its accel inside
# the case arm below via qemu-aarch64-args.sh (#1108).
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
    IMAGE="$ROOTFS_IMG"
    CROSS_COMPILE="aarch64-linux-musl-"
    # Find musl cross-compiler: macOS uses Homebrew, Linux has it in PATH
    MUSL_BIN=""
    if command -v brew >/dev/null 2>&1; then
      MUSL_PREFIX="$(brew --prefix musl-cross 2>/dev/null || true)"
      if [ -n "$MUSL_PREFIX" ] && [ -d "$MUSL_PREFIX/libexec/bin" ]; then
        MUSL_BIN="$MUSL_PREFIX/libexec/bin"
      fi
    fi
    # #1108: -machine follows the board; qemu-accel.sh picks
    # HVF/KVM/MTTCG with a hosted-runner-safe TCG fallback.
    source "$(dirname "$0")/qemu-aarch64-args.sh"
    set_qemu_aarch64_args "$ARCH" "$BOARD" "$(pwd)"
    QEMU_CMD=(
      qemu-system-aarch64
      $QEMU_ACCEL
      -m 2G -display none -no-reboot -nographic
      -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}" -smp "$CORES"
      -kernel "$KERNEL"
      -serial mon:stdio
      -initrd "$IMAGE"
    )
    ;;
  x86_64)
    KERNEL_ELF="target/${CONFIG}/release/kernel"
    BOOT_IMG="target/${CONFIG}/release/boot.img"
    IMAGE="$ROOTFS_IMG"
    CROSS_COMPILE="x86_64-linux-musl-"
    # Find musl cross-compiler: macOS uses Homebrew, Linux has it in PATH
    MUSL_BIN=""
    if command -v brew >/dev/null 2>&1; then
      MUSL_PREFIX="$(brew --prefix musl-cross 2>/dev/null || true)"
      if [ -n "$MUSL_PREFIX" ] && [ -d "$MUSL_PREFIX/libexec/bin" ]; then
        MUSL_BIN="$MUSL_PREFIX/libexec/bin"
      fi
    fi
    # x86_64 uses a UEFI disk image with embedded ramdisk
    KERNEL="$BOOT_IMG"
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
    # Flag to rebuild boot image after rootfs changes
    X86_REBUILD_BOOTIMG=1
    ;;
  *)
    echo "ERROR: libc-test.sh does not yet support arch '$ARCH'"
    exit 1
    ;;
esac

# Step 1: Build libc-test static binaries
echo "==> Building libc-test static binaries..."
if [ ! -f kernel/tests/libc-test/src/functional/argv-static.exe ]; then
  cp kernel/tests/libc-test/config.mak.def kernel/tests/libc-test/config.mak
  echo 'CFLAGS += -static' >> kernel/tests/libc-test/config.mak
  echo 'LDFLAGS += -static' >> kernel/tests/libc-test/config.mak
  PATH="${MUSL_BIN:+$MUSL_BIN:}$PATH" \
    make -C kernel/tests/libc-test ARCH="$ARCH" CROSS_COMPILE="$CROSS_COMPILE" -j"$(nproc 2>/dev/null || sysctl -n hw.ncpu)" 2>&1 | tail -3
fi

# Collect all static test binaries
TESTS=()
for exe in kernel/tests/libc-test/src/functional/*-static.exe; do
  [ -f "$exe" ] && TESTS+=("$exe")
done
echo "   Found ${#TESTS[@]} static test binaries"

# Step 2: Copy into rootfs
echo "==> Copying tests into rootfs..."
TEST_DIR="target/rootfs/linux/$ARCH/bin/kernel/tests/libc-test"
mkdir -p "$TEST_DIR"
for exe in "${TESTS[@]}"; do
  name=$(basename "$exe" -static.exe)
  cp "$exe" "$TEST_DIR/$name"
  "${CROSS_COMPILE}strip" "$TEST_DIR/$name" 2>/dev/null || \
    PATH="${MUSL_BIN:+$MUSL_BIN:}$PATH" "${CROSS_COMPILE}strip" "$TEST_DIR/$name" 2>/dev/null || true
done

# Tests that hang indefinitely because they depend on unimplemented
# features (AF_UNIX sockets, POSIX semaphores, pthreads, crypt, etc.).
# These are skipped to avoid blocking the test session. Tracked in
# issue #16 for future implementation.
SKIP_TESTS="crypt fcntl fdopen ipc_msg ipc_sem ipc_shm memstream popen \
pthread_cancel pthread_cancel-points pthread_cond pthread_mutex \
pthread_mutex_pi pthread_robust pthread_tsd raise-race sem_init sem_open \
setjmp socket spawn vfork"

# Step 2b: Generate test runner script in the rootfs.
# Embedding the test list in a script avoids sending a long command
# through the serial console. Busybox reads stdin character-by-character
# via poll(), so long commands take a very long time to process.
echo "==> Generating test runner script..."
RUNNER="target/rootfs/linux/$ARCH/bin/run-tests.sh"
RUN_COUNT=0
SKIP_COUNT=0
{
  for exe in "${TESTS[@]}"; do
    name=$(basename "$exe" -static.exe)
    if echo " $SKIP_TESTS " | grep -Fq " $name "; then
      SKIP_COUNT=$((SKIP_COUNT + 1))
      continue
    fi
    RUN_COUNT=$((RUN_COUNT + 1))
    echo "/bin/kernel/tests/libc-test/$name && echo PASS:$name || echo FAIL:$name"
  done
  echo 'echo ALL_TESTS_DONE'
  echo 'poweroff -f'
} > "$RUNNER"
chmod +x "$RUNNER"
echo "   $RUN_COUNT tests in runner (skipping $SKIP_COUNT known-hanging)"

# Step 3: Rebuild image
echo "==> Rebuilding rootfs image..."
rm -f "$IMAGE"
cargo image --arch "$ARCH" 2>&1 | tail -2

# Step 3b: For x86_64, rebuild the boot image with the updated rootfs
if [ "${X86_REBUILD_BOOTIMG:-}" = "1" ]; then
  echo "==> Rebuilding x86_64 boot image with test rootfs..."
  BOOTIMAGE_TOOL="tools/x86-bootimage/target/release/x86-bootimage"
  if [ ! -f "$BOOTIMAGE_TOOL" ]; then
    cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml
  fi
  "$BOOTIMAGE_TOOL" "$KERNEL_ELF" "$BOOT_IMG" --ramdisk "$IMAGE"
fi

# Step 4: Verify kernel exists
if [ ! -f "$KERNEL" ]; then
  echo "ERROR: $KERNEL not found. Run 'make build CONFIG=$CONFIG' first."
  exit 1
fi

# Step 5: Run ALL tests in a single QEMU session
echo "==> Running ${#TESTS[@]} tests in QEMU (one session)..."

TMPDIR_QEMU=$(mktemp -d)
OUTPUT="$TMPDIR_QEMU/output"
QEMU_IN="$TMPDIR_QEMU/qemu_in"
touch "$OUTPUT"
mkfifo "$QEMU_IN"

"${QEMU_CMD[@]}" < "$QEMU_IN" > "$OUTPUT" 2>&1 &
PID=$!
exec 3>"$QEMU_IN"

# Wait for shell prompt
ELAPSED=0
BOOT_TIMEOUT=10
prompt_found=false
while [ "$ELAPSED" -lt "$BOOT_TIMEOUT" ]; do
  if grep -q '/ # ' "$OUTPUT" 2>/dev/null; then prompt_found=true; break; fi
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 1
  ELAPSED=$((ELAPSED + 1))
done

if ! $prompt_found; then
  exec 3>&- 2>/dev/null || true
  kill "$PID" 2>/dev/null || true
  wait "$PID" 2>/dev/null || true
  rm -rf "$TMPDIR_QEMU"
  echo "ERROR: QEMU failed to boot (no shell prompt after ${BOOT_TIMEOUT}s)"
  exit 0
fi

echo "Shell prompt reached in ${ELAPSED}s"

# Wait for the shell to be ready to accept input by sending a short
# probe command and waiting for its output. The shell prompt may appear
# in the serial output before busybox has fully initialized its input
# handler. Without this handshake, a long command sent immediately
# after the prompt can be partially or fully lost.
echo "echo READY" >&3 2>/dev/null || true
READY_WAIT=0
ready_ok=false
while [ "$READY_WAIT" -lt 10 ]; do
  if grep -q "READY" "$OUTPUT" 2>/dev/null; then ready_ok=true; break; fi
  sleep 1
  READY_WAIT=$((READY_WAIT + 1))
done
if ! $ready_ok; then
  echo "ERROR: shell readiness probe failed (READY not received after 10s)"
  exec 3>&- 2>/dev/null || true
  kill "$PID" 2>/dev/null || true
  wait "$PID" 2>/dev/null || true
  rm -rf "$TMPDIR_QEMU"
  exit 0
fi

# Run the embedded test script via sh. This sends only ~30 bytes
# through the serial console instead of a 500+ byte for-loop.
# (zCore doesn't support #! shebangs, so we invoke sh explicitly.)
echo "/bin/sh /bin/run-tests.sh" >&3 2>/dev/null || true

# Wait for QEMU to exit or session timeout
W=0
completed=false
timed_out=false
while [ "$W" -lt "$SESSION_TIMEOUT" ]; do
  if ! kill -0 "$PID" 2>/dev/null; then completed=true; break; fi
  # Check if all tests completed
  if grep -q "ALL_TESTS_DONE" "$OUTPUT" 2>/dev/null; then
    completed=true
    # Give poweroff a moment to terminate QEMU
    sleep 2
    if kill -0 "$PID" 2>/dev/null; then
      kill "$PID" 2>/dev/null || true
    fi
    break
  fi
  sleep 1
  W=$((W + 1))
done

# Kill QEMU if session timed out without completing
if ! $completed && kill -0 "$PID" 2>/dev/null; then
  timed_out=true
  kill "$PID" 2>/dev/null || true
fi
wait "$PID" 2>/dev/null || true

# Close the pipe write end now that QEMU has exited
exec 3>&- 2>/dev/null || true

# Step 6: Parse results from the combined output
# Strip ANSI escape sequences for reliable parsing.
# Write to a temp file instead of a variable to handle large outputs.
CLEAN_FILE="$TMPDIR_QEMU/clean_output"
sed 's/\x1b\[[0-9;]*m//g' "$OUTPUT" > "$CLEAN_FILE"

PASSED=0
FAILED=0
HUNG=0
SKIPPED=0
FAIL_LIST=""
TOTAL=${#TESTS[@]}

for exe in "${TESTS[@]}"; do
  name=$(basename "$exe" -static.exe)
  if echo " $SKIP_TESTS " | grep -Fq " $name "; then
    SKIPPED=$((SKIPPED + 1))
    FAIL_LIST+="  SKIP: $name\n"
  elif grep -Fq -- "PASS:$name" "$CLEAN_FILE"; then
    PASSED=$((PASSED + 1))
  elif grep -Fq -- "FAIL:$name" "$CLEAN_FILE"; then
    FAILED=$((FAILED + 1))
    FAIL_LIST+="  FAIL: $name\n"
  else
    HUNG=$((HUNG + 1))
    FAIL_LIST+="  HANG: $name\n"
  fi
done

rm -rf "$TMPDIR_QEMU"

if [ "$TOTAL" -gt 0 ]; then
  PCT=$(( PASSED * 100 / TOTAL ))
else
  PCT=0
fi

if $timed_out; then
  echo ""
  echo "WARNING: QEMU session timed out after ${SESSION_TIMEOUT}s"
  echo "Some tests may not have run."
fi

echo ""
echo "========================================"
echo "  libc-test results: $PASSED/$TOTAL passed ($PCT%)"
echo "  ($FAILED failed, $SKIPPED skipped, $HUNG hung/not-run)"
echo "========================================"

if [ -n "$FAIL_LIST" ]; then
  echo ""
  echo "Failed/hung tests:"
  printf '%b' "$FAIL_LIST"
fi

# Ratchet: enforce a minimum pass count so regressions are caught.
# Update MIN_PASS when fixes increase the pass count.
# Set to -1 for architectures without an established baseline.
# Thresholds are per-OS because QEMU behavior differs (e.g. timer
# resolution, pipe handling) between macOS and Linux hosts.
HOST_OS="$(uname -s)"
case "$ARCH/$HOST_OS" in
  aarch64/Darwin) MIN_PASS=1 ;; # macOS: 1-48 depending on load/timing (#340)
  aarch64/Linux)  MIN_PASS=-1 ;; # 8 pass locally; CI gets 0 due to serial input issue (#340)
  x86_64/*)       MIN_PASS=-1 ;; # TODO: establish x86_64 baseline
  *)              MIN_PASS=-1 ;;
esac

if [ "$MIN_PASS" -ge 0 ] && [ "$PASSED" -lt "$MIN_PASS" ]; then
  echo ""
  echo "REGRESSION: $PASSED passed < minimum $MIN_PASS for $ARCH"
  echo "A recent change broke libc-tests. Investigate before merging."
  exit 1
fi

exit 0

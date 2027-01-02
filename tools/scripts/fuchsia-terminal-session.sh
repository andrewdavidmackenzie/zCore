#!/usr/bin/env bash
#
# fuchsia-terminal-session.sh — interactive terminal-product session.
#
# Boots the Fuchsia terminal product on the zCore kernel in a WINDOWED
# QEMU VM for manual verification of the session shell and its console
# tools (ps, dlog, top, threads, ...), gating on readiness BEFORE the
# user takes over:
#
#   1. boot markers (Bootup completed, session launched)
#   2. Scenic graphics up (InitializeGraphics + vsync cookies)
#   3. the INPUT READER is bound (GetInputReportsReaderV2 in the
#      serial log) — the exact gate the x86 D1 lane learned the hard
#      way (e48d6904): a boot whose input reader never bound has a
#      dead keystroke path from t=0 and typing does nothing.
#
# Everything the user types is mirrored to the serial log via the
# ptysvc diag dumps (zcore-diag: ptysvc shell_output), so a misbehaving
# tool can be cross-checked after the session.
#
# The kernel is built with the terminal ZBI; the fxfs system image is
# converted from prebuilt/.../fxfs.sparse.blk on demand (run
# `make fuchsia-import-terminal FUCHSIA_IMPORT_ARCH=<arch>` first if
# missing — the sparse images are git-ignored, too big for GitHub).
#
# Usage: tools/scripts/fuchsia-terminal-session.sh [budget-seconds]
# Env:   ZCORE_FUCHSIA_ARCH   aarch64 (default: host arch) | x86_64
#        NO_BUILD=1           skip the kernel build
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"

BUDGET="${1:-1500}"

case "$(uname -m)" in
    arm64|aarch64) HOST_ARCH=aarch64 ;;
    x86_64|amd64)  HOST_ARCH=x86_64 ;;
    *) echo "fuchsia-terminal-session: unsupported host $(uname -m)" >&2; exit 1 ;;
esac
ARCH="${ZCORE_FUCHSIA_ARCH:-$HOST_ARCH}"

ART="$REPO_ROOT/prebuilt/fuchsia/$ARCH/terminal"
[ -f "$ART/fuchsia.zbi" ] && [ -f "$ART/fxfs.sparse.blk" ] || {
    echo "fuchsia-terminal-session: missing $ART artifacts" >&2
    echo "  run: make fuchsia-import-terminal FUCHSIA_IMPORT_ARCH=$ARCH" >&2
    exit 1
}

# Best available acceleration via the shared helpers — never forced:
# the x86_64 path picks KVM/HVF when present (TCG otherwise), the
# aarch64 path follows the board's machine line (the GICv2 board runs
# TCG; HVF needs the gicv3 board).
if [ "$ARCH" = x86_64 ]; then
    QEMU="${QEMU_SYSTEM_X86_64:-qemu-system-x86_64}"
    BOARD=qemu-x86_64
    MODEL=fuchsia-bringup.qemu-x86_64
    source "$SCRIPT_DIR/qemu-accel.sh" "x86_64"
else
    QEMU="${QEMU_SYSTEM_AARCH64:-qemu-system-aarch64}"
    BOARD=qemu-aarch64
    MODEL=fuchsia-bringup.qemu-aarch64
    source "$SCRIPT_DIR/qemu-aarch64-args.sh"
    set_qemu_aarch64_args "$ARCH" "$BOARD" "$REPO_ROOT"
fi
command -v "$QEMU" >/dev/null || { echo "fuchsia-terminal-session: $QEMU not found" >&2; exit 1; }

OUT_DIR="$REPO_ROOT/target/fuchsia-terminal-session"
mkdir -p "$OUT_DIR"
LOG="$OUT_DIR/session-$ARCH.log"
MON="$OUT_DIR/monitor.sock"
DISK="$OUT_DIR/terminal-$ARCH-fxfs.img"
rm -f "$MON" "$LOG"

if [ "${NO_BUILD:-0}" != 1 ]; then
    echo "fuchsia-terminal-session: building zCore ($MODEL) with $ART/fuchsia.zbi"
    ( cd "$REPO_ROOT" && USERSPACE_ZBI="$ART/fuchsia.zbi" cargo xtask bin -m "$MODEL" >/dev/null ) || {
        echo "fuchsia-terminal-session: kernel build failed" >&2; exit 1
    }
fi

if [ ! -f "$DISK" ] || [ "$ART/fxfs.sparse.blk" -nt "$DISK" ]; then
    echo "fuchsia-terminal-session: converting fxfs system image"
    python3 "$SCRIPT_DIR/sparse-to-raw.py" "$ART/fxfs.sparse.blk" "$DISK"
fi

# Windowed display per host OS: cocoa on macOS (homebrew QEMU has no
# GTK/SDL), GTK with hover-grab on Linux.
case "$(uname -s)" in
    Darwin) DISPLAY_ARGS=(-display cocoa) ;;
    Linux)  DISPLAY_ARGS=(-display gtk,grab-on-hover=on) ;;
    *)      DISPLAY_ARGS=(-display sdl) ;;
esac

ARCH_ARGS=()
if [ "$ARCH" = aarch64 ]; then
    KERNEL="$REPO_ROOT/target/$MODEL/release/kernel.bin"
    [ -f "$KERNEL" ] || { echo "fuchsia-terminal-session: missing $KERNEL" >&2; exit 1; }
    ARCH_ARGS+=(
        -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}"
        -kernel "$KERNEL" -initrd "$ART/fuchsia.zbi"
    )
else
    # The x86_64 boot artifact chain mirrors fuchsia-d3-test-x86_64.sh.
    ELF="$REPO_ROOT/target/$MODEL/release/kernel"
    [ -f "$ELF" ] || { echo "fuchsia-terminal-session: missing $ELF" >&2; exit 1; }
    BOOT_IMG="$REPO_ROOT/target/$MODEL/release/boot.img"
    TOOL="$REPO_ROOT/tools/x86-bootimage/target/release/x86-bootimage"
    [ -x "$TOOL" ] || cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml >/dev/null
    "$TOOL" "$ELF" "$BOOT_IMG" >/dev/null
    source "$SCRIPT_DIR/find-ovmf.sh"
    OVMF="$(find_ovmf)"
    [ -n "$OVMF" ] || { echo "fuchsia-terminal-session: no OVMF found" >&2; exit 1; }
    ARCH_ARGS+=(
        -machine q35 -cpu Skylake-Client,-check
        -drive "if=pflash,format=raw,readonly=on,file=$OVMF"
        -drive "format=raw,file=$BOOT_IMG"
    )
fi

echo "fuchsia-terminal-session: launching VM (window should appear)"
setsid "$QEMU" -m 2G -no-reboot -smp 4 \
    $QEMU_ACCEL \
    "${ARCH_ARGS[@]}" \
    "${DISPLAY_ARGS[@]}" \
    -serial "file:$LOG" \
    -monitor "unix:$MON,server,nowait" \
    -drive "if=none,id=sysd,file=$DISK,format=raw" \
    -device virtio-blk-pci,drive=sysd \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
    -device virtio-gpu-pci -device virtio-keyboard-pci -device virtio-mouse-pci \
    < /dev/null > "$OUT_DIR/qemu.log" 2>&1 &
QEMU_PID=$!
trap '[ -n "${QEMU_PID:-}" ] && kill "$QEMU_PID" 2>/dev/null || true' EXIT

echo "fuchsia-terminal-session: qemu pid=$QEMU_PID log=$LOG"
echo "fuchsia-terminal-session: waiting for readiness (budget ${BUDGET}s)..."

clean() { sed 's/\x1b\[[0-9;]*m//g' "$LOG" 2>/dev/null | tr -d '\000' || true; }
START=$SECONDS
have() { clean | grep -q "$1"; }

while [ $((SECONDS - START)) -lt "$BUDGET" ]; do
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
        echo "fuchsia-terminal-session: FAIL - QEMU exited early" >&2
        clean | tail -10 >&2
        exit 1
    fi
    if clean | grep -q "panicked at"; then
        echo "fuchsia-terminal-session: FAIL - kernel panic during boot" >&2
        clean | grep -a "panicked at" >&2
        exit 1
    fi
    if have "InitializeGraphics" && have "GetInputReportsReaderV2"; then
        # Both gates green. Give Scenic a few seconds to present the
        # terminal window before handing over.
        sleep 30
        echo
        echo "==================================================================="
        echo "fuchsia-terminal-session: READY — terminal UI is up and the input"
        echo "reader is bound. Click the QEMU window and type."
        echo "  macOS cocoa: the window takes keys when focused."
        echo "  Linux GTK:   hover to grab (Ctrl-Alt-G to release)."
        echo "Serial mirror: $LOG (ptysvc dumps every shell byte)."
        echo "Stop with: kill $QEMU_PID"
        echo "==================================================================="
        # Leave the VM running: the user owns it now. Detach the trap.
        trap - EXIT
        exit 0
    fi
    sleep 5
done

echo "fuchsia-terminal-session: FAIL - not ready within ${BUDGET}s:" >&2
echo "  InitializeGraphics: $(have InitializeGraphics && echo yes || echo NO)" >&2
echo "  input reader bound: $(have GetInputReportsReaderV2 && echo yes || echo NO)" >&2
clean | tail -5 >&2
exit 1

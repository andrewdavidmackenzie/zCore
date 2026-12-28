#!/usr/bin/env bash
#
# Boot a Fuchsia *system-image* product (core or terminal) on zCore
# (issue #523 phase D2).
#
# These products boot from a ZBI (userboot + bootfs) plus an fxfs system
# image attached as a virtio-blk disk: fshost mounts it, pkg-cache reads
# the package blobs, and the product's services start from them. This is
# exactly what the D2 milestone ("core/terminal products") is about.
#
# Prerequisites (once):
#   make fuchsia-import-core        # prebuilt/fuchsia/x86_64/core/
#   make fuchsia-import-terminal    # prebuilt/fuchsia/x86_64/terminal/
#
# Usage: tools/scripts/fuchsia-d2-boot.sh [product] [seconds]
#   product: core (default) | terminal | workbench
#   seconds: wall-clock budget (default 300; set 0 to only build)
#
# Env:
#   D2_ARCH=aarch64 boot the aarch64 product (default: x86_64)
#   D2_NET=0        do not attach a virtio-net NIC (default: attached)
#   D2_HOSTPORT=N   hostfwd tcp:127.0.0.1:N -> guest:22 (default: none)
#   D2_MEM=2G       guest RAM
#   D2_SMP=N        guest vCPUs (default: the board config's cores
#                   — 8 on qemu-x86_64). Under TCG, 8 vCPUs contend
#                   on the host (Bootup 70 s vs 57 s at 4 measured);
#                   set D2_SMP=4 on TCG-constrained hosts. KVM runs
#                   the full 8 without contention.
#
# Exit: 0 = image built and (if seconds>0) Bootup completed; 1 otherwise.
# The serial log is left at target/fuchsia-d2/<product>-<arch>.log (and .clean).
set -u

PRODUCT="${1:-core}"
SECONDS_BUDGET="${2:-300}"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ARCH="${D2_ARCH:-x86_64}"

# #1101: request the best available acceleration (KVM/HVF when the
# host has it; TCG otherwise). QEMU_ACCEL=none forces TCG for
# timing-sensitive runs; D2_ACCEL=<flags> overrides entirely.
# aarch64 defers its default to the boot branch below — the board
# decides there (#1113: the gicv3 board is HVF-capable, gicv2 is not).
if [ -z "${D2_ACCEL:-}" ] && [ "$ARCH" = x86_64 ]; then
    # qemu-accel.sh enables errexit/pipefail for its own body; this
    # script previously ran with only nounset, so restore its options
    # after sourcing (a failed `kill` on an early QEMU exit must not
    # abort before the markers are printed).
    set +e
    set +o pipefail 2>/dev/null || true
    QEMU_ACCEL_CPU=""
    # shellcheck source=tools/scripts/qemu-accel.sh
    . "$REPO_ROOT/tools/scripts/qemu-accel.sh" "$ARCH"
    accel_banner
    D2_ACCEL="$QEMU_ACCEL"
fi
case "$ARCH" in
    x86_64|aarch64) ;;
    *)
        echo "fuchsia-d2-boot: unknown arch '$ARCH' (x86_64|aarch64)" >&2
        exit 1
        ;;
esac
ART="$REPO_ROOT/prebuilt/fuchsia/$ARCH/$PRODUCT"
LOG_DIR="$REPO_ROOT/target/fuchsia-d2"
LOG="$LOG_DIR/$PRODUCT-$ARCH.log"
CLEAN="$LOG_DIR/$PRODUCT-$ARCH.clean"

case "$PRODUCT" in
    core|terminal|workbench) ;;
    *)
        echo "fuchsia-d2-boot: unknown product '$PRODUCT' (core|terminal|workbench)" >&2
        exit 1
        ;;
esac
for f in fuchsia.zbi fxfs.sparse.blk; do
    if [ ! -f "$ART/$f" ]; then
        echo "fuchsia-d2-boot: missing $ART/$f" >&2
        echo "  import it first: make fuchsia-import-$PRODUCT" >&2
        exit 1
    fi
done

mkdir -p "$LOG_DIR"

if [ "$ARCH" = aarch64 ]; then
    # #1113: D2_BOARD selects the board (default: the GICv2 TCG
    # board). qemu-aarch64-gicv3 is the HVF-compatible board
    # (timer=virtual — the physical-timer MSR traps under HVF) and
    # makes the D2 boot loop ~5x faster on arm64 macOS.
    AARCH64_BOARD="${D2_BOARD:-qemu-aarch64}"
    MODEL="fuchsia-bringup.$AARCH64_BOARD"
    CORES_BOARD="$AARCH64_BOARD"
else
    MODEL="fuchsia-bringup.qemu-$ARCH"
    CORES_BOARD="${D2_BOARD:-qemu-x86_64}"
fi
# #523: the SMP default follows the board the kernel BUILDS for (the
# single source of truth — 8 on qemu-x86_64, 4 on qemu-aarch64), like
# every other lane; resolving it from the x86 default gave an aarch64
# boot -smp 8, which that board documents as panic-prone. D2_SMP
# overrides. The lookup runs from REPO_ROOT — get-target-cores
# resolves configs/boards relative to the CWD and silently returns 1
# otherwise — and the board name goes in as a positional argument,
# never interpolated into the script text. Fallback 4: the old
# TCG-contention default, for a failed lookup.
if [ -z "${D2_SMP:-}" ]; then
    D2_SMP="$(cd "$REPO_ROOT" && bash -c '. tools/scripts/get-target-cores.sh && get_target_cores "$1"' _ "$CORES_BOARD")"
    [ -n "$D2_SMP" ] || D2_SMP=4
fi
echo "fuchsia-d2-boot: building zCore ($MODEL) with $ART/fuchsia.zbi"
(
    cd "$REPO_ROOT" &&
    USERSPACE_ZBI="$ART/fuchsia.zbi" \
        cargo xtask bin -m "$MODEL"
) || { echo "fuchsia-d2-boot: kernel build failed" >&2; exit 1; }

BOOT_IMG="$LOG_DIR/$PRODUCT-$ARCH-boot.img"
DISK="$LOG_DIR/$PRODUCT-$ARCH-fxfs.img"

if [ "$ARCH" = x86_64 ]; then
    KERNEL="$REPO_ROOT/target/$MODEL/release/kernel"
    "$REPO_ROOT/tools/x86-bootimage/target/release/x86-bootimage" \
        "$KERNEL" "$BOOT_IMG" >/dev/null || {
        echo "fuchsia-d2-boot: boot image failed" >&2
        exit 1
    }
else
    KERNEL="$REPO_ROOT/target/$MODEL/release/kernel.bin"
fi
rm -f "$DISK"
python3 "$REPO_ROOT/tools/scripts/sparse-to-raw.py" \
    "$ART/fxfs.sparse.blk" "$DISK" >/dev/null || {
    echo "fuchsia-d2-boot: disk conversion failed" >&2
    exit 1
}

if [ "$SECONDS_BUDGET" -eq 0 ]; then
    if [ "$ARCH" = x86_64 ]; then
        echo "fuchsia-d2-boot: built $BOOT_IMG + $DISK (boot skipped)"
    else
        echo "fuchsia-d2-boot: built $KERNEL + $DISK (boot skipped)"
    fi
    exit 0
fi

GPU_ARGS=()
if [ "${D2_GPU:-0}" != 0 ]; then
    # D3: expose a virtio-gpu so the bootfs virtio-gpu-display driver and
    # the package msd-virtio-gpu can bind. Headless: the framebuffer can
    # still be read with QMP screendump.
    GPU_ARGS=(-device virtio-gpu-pci -device virtio-keyboard-pci -device virtio-mouse-pci)
fi

NET_ARGS=()
if [ "${D2_NET:-1}" != 0 ]; then
    NET_ARGS=(-netdev "user,id=n0${D2_HOSTPORT:+,hostfwd=tcp:127.0.0.1:$D2_HOSTPORT-:22}"
              -device virtio-net-pci,netdev=n0)
fi

rm -f "$LOG"
echo "fuchsia-d2-boot: booting $PRODUCT ($ARCH) for ${SECONDS_BUDGET}s (log $LOG)"
if [ "$ARCH" = x86_64 ]; then
    # shellcheck source=tools/scripts/find-ovmf.sh
    . "$REPO_ROOT/tools/scripts/find-ovmf.sh"
    OVMF="$(find_ovmf)"
    qemu-system-x86_64 $D2_ACCEL -m "${D2_MEM:-2G}" -no-reboot -display none -nographic \
        -monitor none -smp "${D2_SMP}" -machine q35 -cpu Skylake-Client,-check \
        -serial "file:$LOG" \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF" \
        -drive "format=raw,file=$BOOT_IMG" \
        -drive if=none,id=sysd,"file=$DISK",format=raw \
        -device virtio-blk-pci,drive=sysd \
        "${NET_ARGS[@]}" "${GPU_ARGS[@]}" \
        < /dev/null >"$LOG_DIR/$PRODUCT.qemu" 2>&1 &
else
    # #1113: -machine follows the board (gic-version=3 for the gicv3
    # board). The helper derives BOTH the machine and the accel:
    # D2_ACCEL=<flags> (if the user set it) overrides the accel
    # entirely, but the machine is still derived — AARCH64_MACHINE
    # must never be unset (set -u would abort the launch). With a
    # user accel, the CPU stays the default cortex-a72: the helper's
    # `host` pairs only with its own -accel hvf/kvm (#1126 review).
    # shellcheck source=tools/scripts/qemu-aarch64-args.sh
    source "$REPO_ROOT/tools/scripts/qemu-aarch64-args.sh"
    set_qemu_aarch64_args aarch64 "$AARCH64_BOARD" "$REPO_ROOT"
    if [ -z "${D2_ACCEL:-}" ]; then
        D2_ACCEL="$QEMU_ACCEL"
    else
        QEMU_ACCEL_CPU=""
    fi
    qemu-system-aarch64 $D2_ACCEL -m "${D2_MEM:-2G}" -no-reboot -display none \
        -monitor none -smp "${D2_SMP}" \
        -machine "$AARCH64_MACHINE" -cpu "${D2_CPU:-${QEMU_ACCEL_CPU:-cortex-a72}}" \
        -kernel "$KERNEL" -initrd "$ART/fuchsia.zbi" \
        -serial "file:$LOG" \
        -drive if=none,id=sysd,"file=$DISK",format=raw \
        -device virtio-blk-pci,drive=sysd \
        "${NET_ARGS[@]}" "${GPU_ARGS[@]}" \
        < /dev/null >"$LOG_DIR/$PRODUCT-$ARCH.qemu" 2>&1 &
fi
QPID=$!
sleep "$SECONDS_BUDGET"
kill -9 "$QPID" 2>/dev/null
wait 2>/dev/null
tr -d '\000' <"$LOG" | sed 's/\x1b\[[0-9;]*m//g' >"$CLEAN"

echo "=== D2 markers ($PRODUCT)"
if [ "$PRODUCT" = workbench ]; then
    MARKERS=("Mounted device_size" "Bootup completed" "virtio_gpu"
             "display" "scene_manager" "flatland" "Scenic")
else
    MARKERS=("Mounted device_size" "Bootup completed" "loaded base drivers"
             "found new network device" "interface .* online" "DHCPv4 client")
fi
for m in "${MARKERS[@]}"; do
    printf '  %-32s %s\n' "$m" "$(grep -acE "$m" "$CLEAN")"
done

if grep -aq "Bootup completed" "$CLEAN"; then
    exit 0
fi
echo "fuchsia-d2-boot: $PRODUCT did not reach Bootup completed" >&2
tail -5 "$CLEAN" | cut -c1-160 >&2
exit 1

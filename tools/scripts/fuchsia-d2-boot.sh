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
#   D2_NET=0        do not attach a virtio-net NIC (default: attached)
#   D2_HOSTPORT=N   hostfwd tcp:127.0.0.1:N -> guest:22 (default: none)
#   D2_MEM=2G       guest RAM
#   D2_SMP=4        guest vCPUs (default 4). Under TCG, 8 vCPUs contend on
#                   the host and make the whole boot ~1.2x slower
#                   (Bootup 70 s vs 57 s measured); 1-2 vCPUs are faster
#                   still (31 s at 1) but the virtio-blk completion path
#                   then stalls, so the script defaults to 4.
#
# Exit: 0 = image built and (if seconds>0) Bootup completed; 1 otherwise.
# The serial log is left at target/fuchsia-d2/<product>.log (and .clean).
set -u

PRODUCT="${1:-core}"
SECONDS_BUDGET="${2:-300}"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ARCH=x86_64
ART="$REPO_ROOT/prebuilt/fuchsia/$ARCH/$PRODUCT"
LOG_DIR="$REPO_ROOT/target/fuchsia-d2"
LOG="$LOG_DIR/$PRODUCT.log"
CLEAN="$LOG_DIR/$PRODUCT.clean"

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

echo "fuchsia-d2-boot: building zCore with $ART/fuchsia.zbi"
(
    cd "$REPO_ROOT" &&
    USERSPACE_ZBI="$ART/fuchsia.zbi" \
        cargo xtask bin -m fuchsia-bringup.qemu-x86_64
) || { echo "fuchsia-d2-boot: kernel build failed" >&2; exit 1; }

KERNEL="$REPO_ROOT/target/fuchsia-bringup.qemu-x86_64/release/kernel"
BOOT_IMG="$LOG_DIR/$PRODUCT-boot.img"
DISK="$LOG_DIR/$PRODUCT-fxfs.img"

"$REPO_ROOT/tools/x86-bootimage/target/release/x86-bootimage" \
    "$KERNEL" "$BOOT_IMG" >/dev/null || {
    echo "fuchsia-d2-boot: boot image failed" >&2
    exit 1
}
rm -f "$DISK"
python3 "$REPO_ROOT/tools/scripts/sparse-to-raw.py" \
    "$ART/fxfs.sparse.blk" "$DISK" >/dev/null || {
    echo "fuchsia-d2-boot: disk conversion failed" >&2
    exit 1
}

if [ "$SECONDS_BUDGET" -eq 0 ]; then
    echo "fuchsia-d2-boot: built $BOOT_IMG + $DISK (boot skipped)"
    exit 0
fi

# shellcheck source=tools/scripts/find-ovmf.sh
. "$REPO_ROOT/tools/scripts/find-ovmf.sh"
OVMF="$(find_ovmf)"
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
echo "fuchsia-d2-boot: booting $PRODUCT for ${SECONDS_BUDGET}s (log $LOG)"
qemu-system-x86_64 -m "${D2_MEM:-2G}" -no-reboot -display none -nographic \
    -monitor none -smp "${D2_SMP:-4}" -machine q35 -cpu Skylake-Client,-check \
    -serial "file:$LOG" \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF" \
    -drive "format=raw,file=$BOOT_IMG" \
    -drive if=none,id=sysd,"file=$DISK",format=raw \
    -device virtio-blk-pci,drive=sysd \
    "${NET_ARGS[@]}" "${GPU_ARGS[@]}" \
    < /dev/null >"$LOG_DIR/$PRODUCT.qemu" 2>&1 &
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

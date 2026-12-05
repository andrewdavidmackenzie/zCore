#!/usr/bin/env bash
#
# Boot-loop measurement for #523 D1: boot fuchsia-bringup N times, record
# the time to `Bootup completed` (wall clock and the kernel's own serial
# timestamp) and the failure mode of any boot that does not get there.
#
# Serves two purposes:
#   - #943 reliability: the success rate (the boot freeze shows as a
#     `[frozen] cpu=... weak=0` serial line);
#   - #956 performance: the same-image baseline comparison — run with
#     `baseline` to boot the real Fuchsia kernel with the byte-identical
#     ZBI and compare the guest timestamps.
#
# Usage: tools/scripts/fuchsia-boot-loop.sh [zcore|baseline] [runs]
#        (default: zcore 5)
#
# Env: NO_BUILD=1   skip the zCore kernel + boot-image build
#      MAXWAIT=<s>  per-boot marker timeout (default 240)
#
# Logs land in target/fuchsia/bootloop/run-<n>-<mode>.log.

set -euo pipefail

MODE="${1:-zcore}"
RUNS="${2:-5}"
MAXWAIT="${MAXWAIT:-240}"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"

OUT_DIR="target/fuchsia/bootloop"
mkdir -p "$OUT_DIR"

SELECTION="fuchsia-bringup.qemu-x86_64"
KERNEL="target/$SELECTION/release/kernel"
BOOTIMG="target/$SELECTION/release/boot.img"
ZBI="prebuilt/fuchsia/x86_64/fuchsia.zbi"
SHIM="../fuchsia-legacy/fuchsia/fuchsia/out/bringup.x64-balanced/kernel.phys32/linux-x86-boot-shim.bin"

if [ "$MODE" != zcore ] && [ "$MODE" != baseline ]; then
    echo "usage: $0 [zcore|baseline] [runs]" >&2
    exit 2
fi

source "$REPO_ROOT/tools/scripts/find-ovmf.sh"

if [ "$MODE" = zcore ] && [ "${NO_BUILD:-0}" != 1 ]; then
    echo "fuchsia-boot-loop: building kernel + boot image ($SELECTION)"
    cargo xtask bin -m "$SELECTION" >/dev/null
    if [ ! -x tools/x86-bootimage/target/release/x86-bootimage ]; then
        cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml >/dev/null
    fi
    tools/x86-bootimage/target/release/x86-bootimage "$KERNEL" "$BOOTIMG" >/dev/null
fi

if [ "$MODE" = baseline ]; then
    for f in "$ZBI" "$SHIM"; do
        [ -f "$f" ] || { echo "fuchsia-boot-loop: missing $f" >&2; exit 1; }
    done
else
    [ -f "$BOOTIMG" ] || { echo "fuchsia-boot-loop: missing $BOOTIMG" >&2; exit 1; }
fi

# setsid when available; macOS bash 3.2 makes an empty-array expansion under
# `set -u` an error, so keep the array non-empty.
if command -v setsid >/dev/null 2>&1; then
    LAUNCH=(setsid nohup)
else
    LAUNCH=(nohup)
fi

QEMU_PID=""
cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT

# Boot once; echo "PASS guest=<s> wall=<s>" or "FAIL reason=<...>".
boot_once() {
    local log="$1"
    rm -f "$log"
    : > "$log"

    if [ "$MODE" = baseline ]; then
        "${LAUNCH[@]}" qemu-system-x86_64 -m 2G -no-reboot \
            -display none -nographic -smp 8 -machine q35 -cpu Skylake-Client,-check \
            -serial "file:$log" -kernel "$SHIM" -initrd "$ZBI" \
            < /dev/null > /dev/null 2>&1 &
    else
        "${LAUNCH[@]}" qemu-system-x86_64 -m 2G -no-reboot \
            -display none -nographic -smp 8 -machine q35 -cpu Skylake-Client,-check \
            -serial "file:$log" \
            -drive if=pflash,format=raw,readonly=on,file="$(find_ovmf)" \
            -drive format=raw,file="$BOOTIMG" \
            < /dev/null > /dev/null 2>&1 &
    fi
    QEMU_PID=$!

    local start=$SECONDS found=0
    while [ $((SECONDS - start)) -lt "$MAXWAIT" ]; do
        if ! kill -0 "$QEMU_PID" 2>/dev/null; then
            break
        fi
        if grep -aq "Bootup completed" "$log" 2>/dev/null; then
            found=1
            break
        fi
        sleep 1
    done
    local wall=$((SECONDS - start))
    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    QEMU_PID=""

    # Strip NULs/ANSI once for parsing.
    local clean="$log.clean"
    tr -d '\000' < "$log" | sed 's/\x1b\[[0-9;]*m//g' > "$clean"

    if [ "$found" = 1 ]; then
        # The marker line carries the kernel serial timestamp, e.g.
        # "[00040.800] 03006:03007> [driver_manager.cm] INFO: Bootup completed."
        local guest
        guest=$(grep "Bootup completed" "$clean" | tail -1 | sed -E 's/^\[0*([0-9]+\.[0-9]+)\].*/\1/')
        echo "PASS guest=${guest} wall=${wall}"
        return 0
    fi

    local reason="no-marker"
    if grep -aq '\[frozen\]' "$clean"; then
        reason="frozen"
    elif grep -aq 'panic\|PANIC\|FatalPageFault' "$clean"; then
        reason="panic"
    fi
    echo "FAIL reason=${reason} wall=${wall}"
    return 1
}

pass=0
fail=0
guest_times=()
echo "fuchsia-boot-loop: mode=$MODE runs=$RUNS maxwait=${MAXWAIT}s"
for i in $(seq 1 "$RUNS"); do
    log="$OUT_DIR/run-$i-$MODE.log"
    result=$(boot_once "$log" || true)
    echo "  run $i/$RUNS: $result  ($log)"
    case "$result" in
        PASS*) pass=$((pass + 1)); guest_times+=("$(echo "$result" | sed -E 's/.*guest=([0-9.]+).*/\1/')") ;;
        *) fail=$((fail + 1)) ;;
    esac
done

echo "fuchsia-boot-loop: PASS $pass/$RUNS, FAIL $fail/$RUNS"
if [ "${#guest_times[@]}" -gt 0 ]; then
    sorted=$(printf '%s\n' "${guest_times[@]}" | sort -n)
    min=$(echo "$sorted" | head -1)
    max=$(echo "$sorted" | tail -1)
    median=$(echo "$sorted" | awk '{a[NR]=$1} END {print (NR%2 ? a[(NR+1)/2] : (a[NR/2]+a[NR/2+1])/2)}')
    echo "fuchsia-boot-loop: guest time to 'Bootup completed' (s): min=$min median=$median max=$max"
fi
[ "$fail" = 0 ]

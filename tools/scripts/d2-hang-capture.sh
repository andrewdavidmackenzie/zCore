#!/usr/bin/env bash
# Reproduce the aarch64 core D2 "silent after Bootup" hang and capture all
# vCPU stacks when it happens. Stops as soon as one hang is captured.
#
# Usage: tools/scripts/d2-hang-capture.sh [runs] [seconds]
set -u

RUNS="${1:-6}"
BUDGET="${2:-240}"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MODEL=fuchsia-bringup.qemu-aarch64
KERNEL="$REPO_ROOT/target/$MODEL/release/kernel.bin"
ELF="$REPO_ROOT/target/$MODEL/release/kernel"
PRODUCT="${D2_PRODUCT:-core}"
ZBI="$REPO_ROOT/prebuilt/fuchsia/aarch64/$PRODUCT/fuchsia.zbi"
SPARSE="$REPO_ROOT/prebuilt/fuchsia/aarch64/$PRODUCT/fxfs.sparse.blk"
GDB="${GDB:-}"
OUT="$REPO_ROOT/target/fuchsia-d2/hang-capture"
mkdir -p "$OUT"

# Serialize harness runs: two concurrent boots contend for host CPUs under
# TCG and make "hangs" meaningless.
LOCK="$OUT/.lock"
if ! mkdir "$LOCK" 2>/dev/null; then
    echo "another d2-hang-capture is already running ($LOCK)" >&2
    exit 1
fi
QPID_CURRENT=0
trap 'kill -9 "$QPID_CURRENT" 2>/dev/null; rmdir "$LOCK" 2>/dev/null || true' EXIT

# #1101: request the best available acceleration (KVM on capable
# hosts, HVF/TCG elsewhere) before the capture loop. Resolve it in a
# child bash — plain `source` would also import the helper's
# `set -euo pipefail`, which could stop the loop when a `kill`/`wait`
# fails on an already-dead QEMU.
ACCEL_VARS="$(bash -c 'source "$1" aarch64 >/dev/null 2>&1; printf "%s\n%s\n" "${QEMU_ACCEL:-}" "${QEMU_ACCEL_CPU:-}"' _ "$REPO_ROOT/tools/scripts/qemu-accel.sh")"
QEMU_ACCEL="$(sed -n 1p <<<"$ACCEL_VARS")"
QEMU_ACCEL_CPU="$(sed -n 2p <<<"$ACCEL_VARS")"
ACCEL="${QEMU_ACCEL:--accel tcg}"
ACCEL_CPU="${QEMU_ACCEL_CPU:-cortex-a72}"

if [ ! -x "$KERNEL" ] || [ ! -x "$ELF" ]; then
    echo "build first: USERSPACE_ZBI=$ZBI cargo xtask bin -m $MODEL" >&2
    exit 1
fi

capture() {
    local log="$1" mon="$2" tag="$3"
    {
        echo "=== hang captured: $tag"
        python3 - "$mon" <<'PY'
import re
import socket
import sys
import time

sock = socket.socket(socket.AF_UNIX)
sock.connect(sys.argv[1])
sock.settimeout(2.0)

def cmd(command: str) -> str:
    sock.sendall((command + "\n").encode())
    time.sleep(0.4)
    data = b""
    try:
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            data += chunk
    except Exception:
        pass
    return data.decode(errors="replace")

def fp_walk(fp: int) -> list[int]:
    """Walk the aarch64 frame-pointer chain: [saved x29, saved x30]."""
    addrs = []
    seen = set()
    for _ in range(12):
        if fp == 0 or fp in seen or fp < 0xFFFF000000000000:
            break
        seen.add(fp)
        out = cmd(f"xp /2gx 0x{fp:x}")
        words = re.findall(r"0x([0-9a-f]+)", out)
        if len(words) < 2:
            break
        fp = int(words[0], 16)
        addrs.append(int(words[1], 16))
    return addrs

print(cmd("info cpus"))
for cpu in range(4):
    print(f"--- cpu {cpu}")
    print(cmd(f"cpu {cpu}"))
    regs = cmd("info registers")
    print(regs)
    match = re.search(r"\bx29\s+0x([0-9a-f]+)", regs)
    if match:
        chain = fp_walk(int(match.group(1), 16))
        print("fp-chain:", " ".join(f"0x{a:x}" for a in chain))
    if cpu == 0:
        # The spinning vCPU is inside TicketMutex::lock; dump candidate
        # `self` pointers plus the lock header (ticket, serving, holder).
        for reg in ("x19", "x20", "x21", "x22", "x23", "x26", "x28"):
            m = re.search(rf"\b{reg}\s+0x([0-9a-f]+)", regs)
            if m:
                addr = int(m.group(1), 16)
                if addr >= 0xFFFF000000000000:
                    print(f"mem[{reg}=0x{addr:x}]:", cmd(f"xp /8gx 0x{addr:x}"))
PY
    } >"$OUT/$tag.regs" 2>&1
    tr -d '\000' <"$log" | sed 's/\x1b\[[0-9;]*m//g' >"$OUT/$tag.clean"
    {
        echo "=== symbolized PCs ($tag)"
        {
            grep -oE '\bPC=[0-9a-f]+' "$OUT/$tag.regs" | cut -d= -f2
            grep '^fp-chain:' "$OUT/$tag.regs" | grep -oE '0x[0-9a-f]+' | sed 's/^0x//'
        } | sort -u | while read -r pc; do
            printf '%s ' "$pc"
            llvm-addr2line -f -C -e "$ELF" "0x$pc" 2>/dev/null | paste -sd' ' -
        done
    } >"$OUT/$tag.symbols" 2>&1
    echo "registers: $OUT/$tag.regs"
    echo "symbols:   $OUT/$tag.symbols"
}

for i in $(seq 1 "$RUNS"); do
    tag="run$i-$(date +%H%M%S)"
    log="$OUT/$tag.log"
    disk="$OUT/$tag-fxfs.img"
    mon="$OUT/$tag.mon"
    rm -f "$disk" "$log" "$mon"
    python3 "$REPO_ROOT/tools/scripts/sparse-to-raw.py" "$SPARSE" "$disk" >/dev/null

    qemu-system-aarch64 -m 2G -no-reboot -display none \
        $ACCEL \
        -monitor "unix:$mon,server,nowait" -smp 4 \
        -machine "virt,highmem-ecam=off" -cpu "$ACCEL_CPU" \
        -kernel "$KERNEL" -initrd "$ZBI" \
        -serial "file:$log" \
        -drive if=none,id=sysd,"file=$disk",format=raw \
        -device virtio-blk-pci,drive=sysd \
        -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
        < /dev/null >"$OUT/$tag.qemu" 2>&1 &
    qpid=$!
    QPID_CURRENT=$qpid

    result=timeout
    deadline=$(( $(date +%s) + BUDGET ))
    bootup_at=0
    last_size=0
    last_change=$(date +%s)
    while [ "$(date +%s)" -lt "$deadline" ]; do
        sleep 3
        if grep -aq "DHCPv4 client" "$log" 2>/dev/null; then
            result=ok
            break
        fi
        size=$(wc -c <"$log" 2>/dev/null || echo 0)
        if grep -aq "Bootup completed" "$log" 2>/dev/null; then
            [ "$bootup_at" -eq 0 ] && bootup_at=$(date +%s)
            if [ "$size" -ne "$last_size" ]; then
                last_size=$size
                last_change=$(date +%s)
            elif [ $(( $(date +%s) - last_change )) -ge 45 ]; then
                result=hang
                break
            fi
        fi
        last_size=$size
    done

    if [ "$result" = hang ]; then
        capture "$log" "$mon" "$tag"
    fi
    kill -9 "$qpid" 2>/dev/null
    wait "$qpid" 2>/dev/null
    rm -f "$OUT/$tag-fxfs.img" "$OUT/$tag.mon"
    echo "run $i: $result (log $log)"
    if [ "$result" = hang ]; then
        exit 0
    fi
done
echo "no hang reproduced in $RUNS runs"
exit 1

#!/bin/bash
# Real-Fuchsia PCI baseline (the 1:1 comparison for #523 phase D).
#
# Boots the REAL Fuchsia kernel with the byte-identical image zCore uses
# (prebuilt/fuchsia/x86_64/fuchsia.zbi) via the linux-x86-boot-shim, on
# the same QEMU machine flags as zCore's qemu-x86_64 board. Waits for
# "Bootup completed", dumps `info pci` from the QEMU monitor for BAR
# comparison with zCore boots (tools: pci-boot.sh pattern), then kills.
#
# Usage: fuchsia-pci-baseline.sh [serial-log]   (default /tmp/fuchsia-baseline.log)
#
# Requirements:
#   - ../fuchsia built (bringup.x64-balanced; scripts/bootstrap.sh + fx build)
#   - qemu-system-x86_64
set -u
LOG="${1:-/tmp/fuchsia-baseline.log}"
MON=/tmp/fuchsia-baseline.mon.sock
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
source "$SCRIPT_DIR/fuchsia-env.sh"
ZBI="$REPO_ROOT/prebuilt/fuchsia/x86_64/fuchsia.zbi"
# The boot shim lives in the product bundle, not a fixed -balanced dir:
# resolve it from the selected output (honours FUCHSIA_OUT and the
# -release/-balanced/plain discovery in fuchsia-env.sh).
SHIM="$(find "$FUCHSIA_OUT" -name linux-x86-boot-shim.bin -type f 2>/dev/null | head -1)"
[ -n "$SHIM" ] || SHIM="$FUCHSIA_ROOT/out/bringup.x64-balanced/kernel.phys32/linux-x86-boot-shim.bin"

for f in "$ZBI" "$SHIM"; do
  if [ ! -f "$f" ]; then
    echo "missing $f (set FUCHSIA_ROOT=<path> if the Fuchsia checkout lives elsewhere)" >&2
    exit 1
  fi
done

rm -f "$LOG" "$MON" /tmp/fuchsia-baseline-pci.txt
setsid nohup qemu-system-x86_64 -m 2G -no-reboot \
  -display none -nographic \
  -smp 8 -machine q35 -cpu Skylake-Client,-check \
  -serial "file:$LOG" \
  -monitor "unix:$MON,server,nowait" \
  -kernel "$SHIM" -initrd "$ZBI" \
  < /dev/null > /tmp/fuchsia-baseline-qemu.log 2>&1 &
QPID=$!
echo "QEMU pid=$QPID, waiting for 'Bootup completed' (max 300s)"

FOUND=0
for i in $(seq 1 300); do
  sleep 1
  if tr -d '\000' < "$LOG" 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep -aq "Bootup completed"; then
    echo "COMPLETED at ~${i}s"; FOUND=1; break
  fi
  kill -0 $QPID 2>/dev/null || { echo "QEMU died at ~${i}s"; break; }
done
[ "$FOUND" = 1 ] || { echo "=== NO COMPLETION; serial tail:"; tr -d '\000' < "$LOG" | sed 's/\x1b\[[0-9;]*m//g' | tail -10; }

sleep 15
python3 - "$MON" << 'PYEOF'
import socket, sys, time
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(5)
try:
    s.connect(sys.argv[1])
except Exception as e:
    print('monitor connect failed:', e); raise SystemExit
def hmp(cmd, wait=3.0):
    s.sendall((cmd + '\n').encode()); time.sleep(wait)
    out = b''
    try:
        while True:
            d = s.recv(65536)
            if not d: break
            out += d
    except Exception: pass
    return out.decode(errors='replace').replace('\r', '')
time.sleep(0.5); hmp('')
info = hmp('info pci', 4.0)
open('/tmp/fuchsia-baseline-pci.txt', 'w').write(info)
print(info)
PYEOF

kill -TERM -- -$(ps -o pgid= $QPID | tr -d ' ') 2>/dev/null || kill $QPID 2>/dev/null
sleep 1
echo "=== baseline PCI-related lines:"
tr -d '\000' < "$LOG" | sed 's/\x1b\[[0-9;]*m//g' | grep -aiE "pciroot|bus-pci|e1000|ahci|bus mastering" | head -30

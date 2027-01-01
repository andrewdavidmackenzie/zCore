#!/usr/bin/env bash
#
# fuchsia-d3-test-x86_64.sh — x86_64 phase-D3 (GUI) verification lane.
# The x86_64 counterpart of fuchsia-d3-test-aarch64.sh: boots the
# Fuchsia *terminal* product on the zCore x86_64 kernel with a
# virtio-gpu + virtio-keyboard + virtio-mouse attached, waits for the
# Scenic/display stack to present frames (serial markers), then
# asserts the closed loop:
#
#   1. the terminal UI renders to the virtio-gpu scanout (non-black)
#   2. typed keystrokes reach the shell (frame content changes after
#      typing, and the ptysvc relay logs the bytes server-side)
#
# MODES
#   default: headless closed-loop validation (CI-style, no window)
#   D3_WINDOW=1: same boot, but with a GTK window — after the
#      assertions pass, the script LEAVES THE VM RUNNING and prints
#      that the user may take over the keyboard.
#
# Evidence (screendumps + serial log) lands in target/fuchsia-d3/.
# Usage: tools/scripts/fuchsia-d3-test-x86_64.sh [budget-seconds]
# Env:   D3_TEST_TEXT — the command typed into the terminal (default: help)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SECONDS_BUDGET="${1:-900}"
TEST_TEXT="${D3_TEST_TEXT:-help}"
WINDOW="${D3_WINDOW:-0}"

ART="$REPO_ROOT/prebuilt/fuchsia/x86_64/terminal"
for f in fuchsia.zbi; do
    [ -f "$ART/$f" ] || { echo "fuchsia-d3-test: missing $ART/$f" >&2; exit 1; }
done
[ -f "$REPO_ROOT/target/fuchsia-d2/terminal-x86_64-fxfs.img" ] || {
    echo "fuchsia-d3-test: missing target/fuchsia-d2/terminal-x86_64-fxfs.img" \
         "(run: make fuchsia-d2-boot PRODUCT=terminal SECONDS=0)" >&2
    exit 1
}

MODEL="fuchsia-bringup.qemu-x86_64"
OUT_DIR="$REPO_ROOT/target/fuchsia-d3"
mkdir -p "$OUT_DIR"
LOG="$OUT_DIR/terminal-x86_64.log"
MON="$OUT_DIR/monitor.sock"
BOOT_IMG="$REPO_ROOT/target/fuchsia-d2/terminal-x86_64-boot.img"
DISK="$REPO_ROOT/target/fuchsia-d2/terminal-x86_64-fxfs.img"
rm -f "$MON" "$LOG"

# A stale cached boot image would silently test an old kernel: the
# image embeds the kernel ELF at build time. Rebuild when the kernel
# is newer than the image (or the image is missing).
KERNEL_ELF="$REPO_ROOT/target/$MODEL/release/kernel"
if [ ! -f "$BOOT_IMG" ] || [ "$KERNEL_ELF" -nt "$BOOT_IMG" ]; then
    echo "fuchsia-d3-test: building zCore ($MODEL) with the terminal ZBI"
    ( cd "$REPO_ROOT" && USERSPACE_ZBI="$ART/fuchsia.zbi" \
        cargo xtask bin -m "$MODEL" ) || { echo "kernel build failed" >&2; exit 1; }
    ( cd "$REPO_ROOT" && make fuchsia-d2-boot PRODUCT=terminal SECONDS=0 >/dev/null ) \
        || { echo "boot image build failed" >&2; exit 1; }
fi

. "$REPO_ROOT/tools/scripts/find-ovmf.sh"
OVMF="$(find_ovmf)"
[ -n "$OVMF" ] || { echo "no OVMF" >&2; exit 1; }

DISPLAY_ARGS=(-display none)
if [ "$WINDOW" = 1 ]; then
    DISPLAY_ARGS=(-display gtk,grab-on-hover=on)
fi

qemu-system-x86_64 -accel kvm -m 2G -no-reboot \
    "${DISPLAY_ARGS[@]}" -vga none \
    -monitor "unix:$MON,server,nowait" \
    -smp 8 -machine q35 -cpu Skylake-Client,-check \
    -serial "file:$LOG" \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF" \
    -drive format=raw,file="$BOOT_IMG" \
    -drive if=none,id=sysd,file="$DISK",format=raw \
    -device virtio-blk-pci,drive=sysd \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
    -device virtio-gpu-pci,id=gpu0 \
    -device virtio-keyboard-pci,id=kb0 \
    -device virtio-mouse-pci \
    < /dev/null >"$OUT_DIR/qemu.out" 2>&1 &
QEMU_PID=$!
trap '[ -n "$QEMU_PID" ] && kill "$QEMU_PID" 2>/dev/null || true' EXIT

echo "fuchsia-d3-test: qemu pid=$QEMU_PID log=$LOG"

# Wait for the graphics stack to come up: Scenic presents + the shell
# prompt flows through the ptysvc relay (the 2-byte "$ " write).
MARK_DISPLAY="zcore-diag: DisplayManager creating Display"
MARK_PROMPT="ptysvc write_to_server len=2"

python3 - "$LOG" "$SECONDS_BUDGET" "$MON" "$TEST_TEXT" "$WINDOW" "$QEMU_PID" <<'PYEOF'
import os, socket, sys, time

log_path, budget, mon, text, window, qemu_pid = (
    sys.argv[1], float(sys.argv[2]), sys.argv[3], sys.argv[4],
    sys.argv[5], sys.argv[6])

def serial_has(marker):
    try:
        with open(log_path, 'rb') as f:
            data = f.read().replace(b'\x00', b'')
        return marker.encode() in data
    except FileNotFoundError:
        return False

start = time.time()
print('fuchsia-d3-test: waiting for the graphics stack...', flush=True)

def relay_count():
    """Count of ptysvc relay events so far — the typing check must see
    this GROW, not merely exist (the boot's own '$ ' prompt write
    pre-exists and would spuriously pass)."""
    try:
        with open(log_path, 'rb') as f:
            data = f.read().replace(b'\x00', b'')
        return data.count(b'write_to_server') + data.count(b'server_read')
    except FileNotFoundError:
        return 0

while time.time() - start < budget:
    if serial_has('DisplayManager creating Display') and \
       serial_has('ptysvc write_to_server len=2'):
        break
    time.sleep(5)
else:
    raise SystemExit('fuchsia-d3-test: FAIL - graphics markers never appeared')

# Let the input-focus chain settle: input-pipeline → scene_manager →
# scenic focus → terminal. The #1062 session's working injection ran
# at t=140s "well after the freeze point" — typing at the first
# marker (~50s) produced no shell response (focus chain not ready).
time.sleep(90)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(0.4)
s.connect(mon)

def hmp(cmd, wait=0.3):
    s.sendall((cmd + '\n').encode())
    time.sleep(wait)
    try:
        while s.recv(65536):
            pass
    except socket.timeout:
        pass

def shot(path):
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    hmp(f'screendump {path} gpu0', wait=1.0)
    for _ in range(50):
        try:
            with open(path, 'rb') as f:
                data = f.read()
            fields, idx = [], 0
            while len(fields) < 4:
                while idx < len(data) and data[idx:idx+1].isspace():
                    idx += 1
                st = idx
                while idx < len(data) and not data[idx:idx+1].isspace():
                    idx += 1
                fields.append(data[st:idx])
            w, h = int(fields[1]), int(fields[2])
            idx += 1
            pix = data[idx:idx+w*h*3]
            assert len(pix) == w*h*3, 'truncated'
            return w, h, pix
        except (FileNotFoundError, ValueError, AssertionError, IndexError):
            time.sleep(0.2)
    raise SystemExit(f'fuchsia-d3-test: screendump failed: {path}')

def nonblack(pix):
    return sum(1 for o in range(0, len(pix), 3)
               if pix[o] or pix[o+1] or pix[o+2])

failures = []
def check(cond, msg):
    print(('  PASS  ' if cond else '  FAIL  ') + msg, flush=True)
    if not cond:
        failures.append(msg)

# 1. The terminal UI renders to the virtio-gpu scanout. The dark
#    theme's idle frame is genuinely sparse (a "$ " prompt on black
#    measures as low as ~68 px at 1280x800; window chrome adds
#    hundreds more but renders late) — the threshold asserts the
#    scanout is LIVE and driven, not fully populated. The typing
#    round-trip below is the substantive proof.
w, h, pix1 = shot(os.path.dirname(log_path) + '/fzst3-idle.ppm')
n1 = nonblack(pix1)
check(n1 > 20,
      f'terminal UI renders to the scanout ({w}x{h}, non-black={n1})')

# 2. Typed input reaches the shell. Retry loop: the
# keystroke→focus→terminal→shell→pty→render chain under load exceeds
# one window and keystrokes can be lost — each attempt re-types the
# whole line (Enter keeps the shell clean) and requires BOTH a frame
# change AND NEW ptysvc relay traffic (the pre-existing prompt write
# would spuriously satisfy a mere marker check).
names = {' ': 'spc', '-': 'minus', '\n': 'ret', '/': 'slash', '.': 'dot'}
relay_before = relay_count()
typed_ok = False
diff, n2 = 0, n1
for attempt in range(5):
    for ch in (text + '\n'):
        hmp('sendkey ' + names.get(ch, ch), wait=0.3)
    # silent window: the chain needs contiguous guest runtime
    # (each screendump stops the VM)
    time.sleep(45)
    w2, h2, pix2 = shot(os.path.dirname(log_path) + '/fzst3-typed.ppm')
    n2 = nonblack(pix2)
    diff = sum(1 for a, b in zip(pix1, pix2) if a != b)
    if diff > 0 and relay_count() > relay_before:
        typed_ok = True
        break

check(typed_ok,
      f'frames advance on typed input (differing bytes={diff}, '
      f'non-black {n1}->{n2})')
check(relay_count() > relay_before,
      'ptysvc relay observed NEW keystroke traffic after typing')

if failures:
    raise SystemExit('fuchsia-d3-test: FAIL — ' + '; '.join(failures))
print('fuchsia-d3-test: PASS — terminal UI renders and processes input',
      flush=True)
PYEOF

if [ "$WINDOW" = 1 ]; then
    echo "fuchsia-d3-test: window mode — VM stays up until you close the QEMU window."
    wait "$QEMU_PID" || true
fi

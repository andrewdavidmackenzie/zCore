#!/usr/bin/env bash
#
# fuchsia-d3-test-aarch64.sh — aarch64 phase-D3 (GUI) verification lane.
#
# The aarch64 counterpart of fuchsia-display-test.sh (the x86 D3/C5
# lane). Boots the Fuchsia *terminal* product on the zCore aarch64
# kernel headless with a virtio-gpu + virtio-keyboard + virtio-mouse
# attached, waits for Scenic to initialize its Vulkan renderer
# (lavapipe/llvmpipe — msd-virtio is rejected by driver_host), then
# asserts the x86-style evidence chain:
#
#   1. the terminal UI renders to the framebuffer (non-black screendump)
#   2. typed keystrokes reach the shell (frame content changes after
#      typing, matching #1062's frames-advance-on-input evidence)
#
# Evidence (screendumps + serial log) lands in target/fuchsia-d3/.
#
# Usage: tools/scripts/fuchsia-d3-test-aarch64.sh [budget-seconds]
# Env:   D3_TEST_TEXT — the command typed into the terminal (default: help)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SECONDS_BUDGET="${1:-900}"
TEST_TEXT="${D3_TEST_TEXT:-help}"

ART="$REPO_ROOT/prebuilt/fuchsia/aarch64/terminal"
[ -f "$ART/fuchsia.zbi" ] && [ -f "$ART/fxfs.sparse.blk" ] || {
    echo "fuchsia-d3-test: missing $ART artifacts (make fuchsia-import-terminal FUCHSIA_IMPORT_ARCH=aarch64)" >&2
    exit 1
}

MODEL="fuchsia-bringup.qemu-aarch64"
OUT_DIR="$REPO_ROOT/target/fuchsia-d3"
mkdir -p "$OUT_DIR"
LOG="$OUT_DIR/terminal-aarch64.log"
MON="$OUT_DIR/monitor.sock"
DISK="$OUT_DIR/terminal-aarch64-fxfs.img"
rm -f "$MON" "$DISK" "$LOG"

echo "fuchsia-d3-test: building zCore ($MODEL) with $ART/fuchsia.zbi"
(
    cd "$REPO_ROOT" &&
    USERSPACE_ZBI="$ART/fuchsia.zbi" cargo xtask bin -m "$MODEL"
) || { echo "fuchsia-d3-test: kernel build failed" >&2; exit 1; }
KERNEL="$REPO_ROOT/target/$MODEL/release/kernel.bin"

python3 "$REPO_ROOT/tools/scripts/sparse-to-raw.py" "$ART/fxfs.sparse.blk" "$DISK" >/dev/null

# Same QEMU recipe as fuchsia-d2-boot.sh (aarch64 lane): the helper
# derives machine+accel; TCG on hosts without a matching hypervisor.
# shellcheck source=tools/scripts/qemu-aarch64-args.sh
source "$REPO_ROOT/tools/scripts/qemu-aarch64-args.sh"
set_qemu_aarch64_args aarch64 qemu-aarch64 "$REPO_ROOT"
D3_SMP="$(cd "$REPO_ROOT" && bash -c '. tools/scripts/get-target-cores.sh && get_target_cores qemu-aarch64' 2>/dev/null || true)"
[ -n "$D3_SMP" ] || D3_SMP=4

qemu-system-aarch64 $QEMU_ACCEL -m 2G -no-reboot -display none \
    -monitor "unix:$MON,server,nowait" -smp "$D3_SMP" \
    -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}" \
    -kernel "$KERNEL" -initrd "$ART/fuchsia.zbi" \
    -serial "file:$LOG" \
    -drive if=none,id=sysd,file="$DISK",format=raw \
    -device virtio-blk-pci,drive=sysd \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
    -device virtio-gpu-pci -device virtio-keyboard-pci -device virtio-mouse-pci \
    < /dev/null > "$OUT_DIR/qemu.log" 2>&1 &
QEMU_PID=$!
trap 'kill -9 $QEMU_PID 2>/dev/null || true' EXIT

clean() { sed 's/\x1b\[[0-9;]*m//g' "$LOG" 2>/dev/null | tr -d '\000' || true; }

# Graphics-ready marker: Scenic has an actual Vulkan device (llvmpipe)
# and InitializeGraphics has run. Earlier markers (Bootup completed)
# happen long before the GPU stack settles under TCG.
echo "fuchsia-d3-test: waiting for Scenic InitializeGraphics (budget ${SECONDS_BUDGET}s)..."
START=$SECONDS
FOUND=0
while [ $((SECONDS - START)) -lt "$SECONDS_BUDGET" ]; do
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
        echo "fuchsia-d3-test: FAIL - QEMU exited before graphics init" >&2
        clean | tail -10 >&2
        exit 1
    fi
    if clean | grep -q "InitializeGraphics"; then
        FOUND=1
        echo "fuchsia-d3-test: graphics initialized at ~$((SECONDS - START))s"
        break
    fi
    if clean | grep -q "panicked at"; then
        echo "fuchsia-d3-test: FAIL - kernel panic before graphics init" >&2
        clean | grep -a "panicked at" >&2
        exit 1
    fi
    sleep 2
done
[ "$FOUND" = 1 ] || {
    echo "fuchsia-d3-test: FAIL - no InitializeGraphics within ${SECONDS_BUDGET}s" >&2
    clean | tail -10 >&2
    exit 1
}

# Run the screendump + keystroke assertions (same PPM plumbing as the
# x86 display test, driven over the HMP unix monitor).
D3_TEST_TEXT="$TEST_TEXT" python3 - "$MON" "$OUT_DIR" <<'PYEOF'
import os, socket, sys, time

MON, OUT = sys.argv[1], sys.argv[2]
TEXT = os.environ['D3_TEST_TEXT']
TAG = os.path.join(OUT, 'd3-aarch64')

def read_ppm(path):
    with open(path, 'rb') as f:
        data = f.read()
    fields, idx = [], 0
    while len(fields) < 4:
        while idx < len(data) and data[idx:idx+1].isspace(): idx += 1
        if idx >= len(data): raise ValueError('truncated PPM header')
        start = idx
        while idx < len(data) and not data[idx:idx+1].isspace(): idx += 1
        if idx >= len(data): raise ValueError('truncated PPM header')
        fields.append(data[start:idx])
    if fields[0] != b'P6': raise ValueError(f'not P6: {fields[0]!r}')
    w, h = int(fields[1]), int(fields[2])
    idx += 1
    pix = data[idx:idx+w*h*3]
    if len(pix) != w*h*3: raise ValueError('truncated PPM payload')
    return w, h, pix

def nonblack(pix, w):
    return sum(1 for o in range(0, len(pix), 3) if pix[o] or pix[o+1] or pix[o+2])

def diff_pixels(a, b):
    return sum(1 for x, y in zip(a, b) if x != y)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(0.4)
s.connect(MON)

def hmp(cmd):
    s.sendall((cmd + '\n').encode())
    time.sleep(0.15)
    try:
        while s.recv(65536): pass
    except socket.timeout:
        pass

def shot(name):
    path = f'{TAG}-{name}.ppm'
    hmp(f'screendump {path}')
    for _ in range(50):
        try:
            return read_ppm(path)
        except (FileNotFoundError, ValueError):
            time.sleep(0.1)
    raise SystemExit(f'missing or truncated screendump {path}')

def type_keys(text):
    names = {' ': 'spc', '-': 'minus', '\n': 'ret', '/': 'slash', '.': 'dot'}
    for ch in text:
        hmp('sendkey ' + names.get(ch, ch))
        time.sleep(0.05)

failures = []
def check(cond, msg):
    print(('  PASS  ' if cond else '  FAIL  ') + msg)
    if not cond: failures.append(msg)

# Let the render loop settle: the first frames land right after
# InitializeGraphics; give scenic a few seconds to present.
time.sleep(30)

# 1. The terminal UI renders (tiling_wm frame + terminal window +
#    shell prompt). The terminal product uses a dark theme — the prompt
#    is sparse on a black background (~70 px), so the threshold is low.
w, h, pix = shot('idle')
n_idle = nonblack(pix, w)
check(n_idle > 50, f'terminal UI renders to the framebuffer (non-black={n_idle} of {w*h})')

# 2. Typed input reaches the shell: type a command; the rendered
#    content must change (echoed keystrokes and/or command output).
type_keys(TEXT + '\n')
time.sleep(20)
w2, h2, pix2 = shot('typed')
n_typed = nonblack(pix2, w2)
d = diff_pixels(pix, pix2)
check(d > 0, f'frames advance on typed input (differing pixels={d}, non-black idle→typed={n_idle}→{n_typed})')

# 3. The shell executed the command: the typed frame shows the
#    command and its output (for "help": the "Eval error: ..." line +
#    a fresh prompt), not just the echoed keystrokes.
check(n_typed > n_idle + 4000 or n_typed > 4000,
      f'shell execution produced output (non-black typed={n_typed})')

print(f'fuchsia-d3-test: screendumps in {TAG}-*.ppm')
if failures:
    raise SystemExit('fuchsia-d3-test: FAIL — ' + '; '.join(failures))
print('fuchsia-d3-test: PASS — terminal UI renders and processes keyboard input')
PYEOF
#!/usr/bin/env bash
#
# Automated verification of the #523 C5 milestone: the virtual text
# terminal (virtual-console.cm / virtcon) renders to the QEMU display
# AND accepts PS/2 keyboard input, on zCore's fuchsia-bringup product.
#
# What it proves, end to end:
#   1. Framebuffer / display chain: virtcon draws the tab strip and the
#      Fuchsia logo into the bochs-display framebuffer (screendump is
#      non-black).
#   2. Keyboard chain: an injected Alt+F3 (PS/2 -> i8042 -> input
#      driver -> virtcon) switches to the shell terminal `<2>`; the logo
#      disappears and a shell prompt is rendered.
#   3. Input round-trip: typed keys are echoed by the shell, and Enter
#      executes `echo c5-ok`; the output row's glyph cells must be
#      bit-identical to the same glyphs echoed on the command row, so a
#      dropped keystroke or an error line fails the check.
#
# The image is real Fuchsia userspace (the same byte-identical bringup
# ZBI as the Phase A baseline); only the kernel is zCore.
#
# Usage: tools/scripts/fuchsia-display-test.sh
#   Boots a headless QEMU (monitor over a unix socket, serial to a file),
#   builds the kernel + UEFI boot image first unless NO_BUILD=1.
#
# Env: NO_BUILD=1     skip `cargo xtask bin` + boot-image build
#      MAXWAIT=<s>    boot marker timeout (default 300)
#
# Artifacts (screendumps + serial log) land in target/fuchsia/display/.
# Exit 0 = render + tab-switch + typed echo + command output all seen.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"

SELECTION="fuchsia-bringup.qemu-x86_64"
OUT_DIR="target/fuchsia/display"
MAXWAIT="${MAXWAIT:-300}"
mkdir -p "$OUT_DIR"

KERNEL="target/$SELECTION/release/kernel"
BOOTIMG="target/$SELECTION/release/boot.img"
LOG="$OUT_DIR/serial.log"
MON="$OUT_DIR/monitor.sock"
TAG="$OUT_DIR/frame"

if [ "${NO_BUILD:-0}" != 1 ]; then
    echo "fuchsia-display-test: building kernel + boot image ($SELECTION)"
    cargo xtask bin -m "$SELECTION" >/dev/null
    if [ ! -x tools/x86-bootimage/target/release/x86-bootimage ]; then
        cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml >/dev/null
    fi
    tools/x86-bootimage/target/release/x86-bootimage "$KERNEL" "$BOOTIMG" >/dev/null
fi
[ -f "$BOOTIMG" ] || { echo "fuchsia-display-test: missing $BOOTIMG" >&2; exit 1; }

rm -f "$LOG" "$MON" "$TAG"-*.ppm
: > "$LOG"   # pre-create: the marker loop redirects from it before QEMU opens it

QEMU_PID=""
cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT

# Same QEMU recipe as the board (configs/boards/qemu-x86_64.toml): q35,
# Skylake-Client TCG, 8 CPUs, 2G, UEFI via OVMF, PS/2 keyboard present.
# #1101: request the best available acceleration (KVM on capable hosts;
# CI runners without /dev/kvm get TCG — identical to the previous
# behavior). QEMU_ACCEL=none forces TCG for timing-sensitive runs.
QEMU_ACCEL_CPU=""
source "$REPO_ROOT/tools/scripts/qemu-accel.sh" "x86_64"
accel_banner
source "$REPO_ROOT/tools/scripts/find-ovmf.sh"
OVMF="$(find_ovmf)"

# setsid isolates QEMU from terminal signals where available (util-linux
# on Linux); macOS has no setsid, so fall back to a plain background
# launch — the PID recorded below is killed by the cleanup trap either way.
# Build the launch prefix as a never-empty array: macOS ships bash 3.2,
# where expanding an empty array under `set -u` is an unbound-variable error.
if command -v setsid >/dev/null 2>&1; then
    LAUNCH=(setsid nohup)
else
    LAUNCH=(nohup)
fi

"${LAUNCH[@]}" qemu-system-x86_64 -m 2G -no-reboot \
    $QEMU_ACCEL \
    -display none -nographic -smp 8 -machine q35 -cpu Skylake-Client,-check \
    -serial "file:$LOG" \
    -monitor "unix:$MON,server,nowait" \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF" \
    -drive format=raw,file="$BOOTIMG" \
    < /dev/null > "$OUT_DIR/qemu.log" 2>&1 &
QEMU_PID=$!
echo "fuchsia-display-test: qemu pid=$QEMU_PID log=$LOG"

# Wait for driver_manager to report boot completion (the point after
# which virtcon has bound the display and drawn its first frame).
FOUND=0
START=$SECONDS
while [ $((SECONDS - START)) -lt "$MAXWAIT" ]; do
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
        echo "fuchsia-display-test: FAIL - QEMU exited before boot completion" >&2
        tail -10 "$LOG" | sed 's/^/  /' >&2
        exit 1
    fi
    # grep reads to EOF (no -q): with pipefail, an early exit would SIGPIPE
    # sed/tr and turn a match into a pipeline failure.
    if tr -d '\000' < "$LOG" 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep "Bootup completed" >/dev/null; then
        FOUND=1
        echo "fuchsia-display-test: boot completed at ~$((SECONDS - START))s"
        break
    fi
    sleep 1
done
if [ "$FOUND" != 1 ]; then
    echo "fuchsia-display-test: FAIL - no 'Bootup completed' within ${MAXWAIT}s" >&2
    if grep -aq '\[frozen\]' "$LOG" 2>/dev/null; then
        echo "fuchsia-display-test: NOTE - serial shows the known #943 boot freeze" >&2
        echo "fuchsia-display-test:        ('[frozen] cpu=... weak=0'); not a display failure - retry." >&2
    fi
    tail -10 "$LOG" | sed 's/^/  /' >&2
    exit 1
fi

# Let the render loop settle/draw, then drive the terminal and assert.
python3 - "$MON" "$TAG" << 'PYEOF'
import socket, sys, time

mon, tag = sys.argv[1], sys.argv[2]

# virtcon renders 7px-wide, 12px-tall glyphs on a 16px line pitch; text
# rows start at y=18, under the 16px tab strip.
CELL_W = 7
LINE_H = 16
ROW0 = 18              # first text row top: "$ <command>"
ROW1 = ROW0 + LINE_H   # next row: command output
PROMPT_CELLS = 2       # the shell prompt is "$ "
CMD = 'echo c5-ok'     # typed command (keep in sync with type_keys below)
OUT = 'c5-ok'          # expected output (last token of CMD)
LOGO_BOX = (0, 16, 300, 400)  # logo tab content region (x0,y0,x1,y1)

def read_ppm(path):
    with open(path, 'rb') as f:
        data = f.read()
    # P6 <w> <h> <maxval>\n then RGB bytes (QEMU writes no comments).
    # Raise on truncated input so shot() retries; never spin at EOF.
    fields, idx = [], 0
    while len(fields) < 4:
        while idx < len(data) and data[idx:idx+1].isspace():
            idx += 1
        if idx >= len(data):
            raise ValueError('truncated PPM header')
        start = idx
        while idx < len(data) and not data[idx:idx+1].isspace():
            idx += 1
        if idx >= len(data):
            raise ValueError('truncated PPM header')
        fields.append(data[start:idx])
    if fields[0] != b'P6':
        raise ValueError(f'not a P6 PPM: {fields[0]!r}')
    w, h, maxval = int(fields[1]), int(fields[2]), int(fields[3])
    idx += 1  # single whitespace byte after maxval
    pix = data[idx:idx + w*h*3]
    if len(pix) != w*h*3:
        raise ValueError('truncated PPM payload')
    return w, h, pix

def nonblack(pix, w, box=None):
    x0, y0, x1, y1 = box if box else (0, 0, w, len(pix)//(w*3))
    n = 0
    for y in range(y0, y1):
        row = (y*w + x0) * 3
        for x in range(x1 - x0):
            o = row + x*3
            if pix[o] or pix[o+1] or pix[o+2]:
                n += 1
    return n

def cell_bits(pix, w, row_top, cell):
    """Bitmap of one 7x16 glyph cell, as a tuple of 0/1 ink flags."""
    bits = []
    for y in range(row_top, row_top + LINE_H):
        for x in range(cell*CELL_W, (cell+1)*CELL_W):
            o = (y*w + x) * 3
            bits.append(1 if (pix[o] or pix[o+1] or pix[o+2]) else 0)
    return tuple(bits)

def output_glyph_mismatches(pix, w):
    """Differing bits between the output row's glyphs and the same glyphs
    as echoed on the command row. 0 = the rendered row is exactly OUT."""
    start = PROMPT_CELLS + len(CMD) - len(OUT)
    total = 0
    for i in range(len(OUT)):
        a = cell_bits(pix, w, ROW1, i)
        b = cell_bits(pix, w, ROW0, start + i)
        total += sum(1 for x, y in zip(a, b) if x != y)
    return total

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(0.4)
s.connect(mon)

def hmp(cmd):
    s.sendall((cmd + '\n').encode())
    time.sleep(0.15)
    try:
        while s.recv(65536):
            pass
    except socket.timeout:
        pass

def shot(name):
    path = f'{tag}-{name}.ppm'
    hmp(f'screendump {path}')
    for _ in range(50):
        try:
            return read_ppm(path)
        except (FileNotFoundError, ValueError):
            time.sleep(0.1)
    raise SystemExit(f'missing or truncated screendump {path}')

def type_keys(text):
    names = {' ': 'spc', '-': 'minus', '\n': 'ret'}
    for ch in text:
        hmp('sendkey ' + names.get(ch, ch))

failures = []
def check(cond, msg):
    print(('  PASS  ' if cond else '  FAIL  ') + msg)
    if not cond:
        failures.append(msg)

time.sleep(20)  # render settle: virtcon runs a ~30ms render loop

def shot_until(predicate, name, timeout=30, interval=1.5):
    """Screendump repeatedly until predicate(pix, w) holds or timeout."""
    deadline = time.time() + timeout
    last = None
    while True:
        w, h, pix = shot(name)
        last = (w, h, pix)
        if predicate(pix, w):
            return last
        if time.time() >= deadline:
            return last
        time.sleep(interval)

# 1. Logo tab renders (framebuffer + display chain alive).
w, h, pix = shot('logo')
logo_total = nonblack(pix, w)
logo_box = nonblack(pix, w, LOGO_BOX)
check(logo_total > 3000, f'virtcon renders to the framebuffer (non-black={logo_total})')

# 2. Alt+F3 switches to the shell terminal (keyboard input path works);
#    wait for the logo content to disappear and a prompt to be drawn.
hmp('sendkey alt-f3')
def shell_ready(pix, w):
    return (nonblack(pix, w, LOGO_BOX) < logo_box // 4
            and nonblack(pix, w, (0, ROW0, w, ROW0 + LINE_H)) > 20)
w, h, pix = shot_until(shell_ready, 'shell', timeout=25)
logo_box_after = nonblack(pix, w, LOGO_BOX)
prompt_px = nonblack(pix, w, (0, ROW0, w, ROW0 + LINE_H))
check(logo_box_after < logo_box // 4,
      f'Alt+F3 switched away from the logo tab (logo px {logo_box}->{logo_box_after})')
check(prompt_px > 20, f'shell prompt rendered on the active terminal (px={prompt_px})')

# 3. Typed keys echo into the terminal (PS/2 -> i8042 -> virtcon -> sh),
#    then Enter executes and the output row must render exactly OUT.
type_keys(CMD + '\n')
def output_ready(pix, w):
    return (nonblack(pix, w, (0, ROW1, w, ROW1 + LINE_H)) > 60
            and output_glyph_mismatches(pix, w) == 0)
w, h, pix = shot_until(output_ready, 'result', timeout=30)
row0 = nonblack(pix, w, (0, ROW0, w, ROW0 + LINE_H))
row1 = nonblack(pix, w, (0, ROW1, w, ROW1 + LINE_H))
glyphs = output_glyph_mismatches(pix, w)
check(row0 > prompt_px + 150, f'typed command echoed (row0 px {prompt_px}->{row0})')
check(row1 > 60, f'command output row non-empty (row1 px={row1})')
check(glyphs == 0,
      f'output renders the same "{OUT}" glyphs as the echoed command (differing bits={glyphs})')

s.close()
print(f'fuchsia-display-test: screendumps in {tag}-*.ppm')
if failures:
    print(f'fuchsia-display-test: FAIL - {len(failures)} check(s) failed', file=sys.stderr)
    sys.exit(1)
PYEOF

echo "fuchsia-display-test: PASS - virtcon renders and accepts keyboard input"

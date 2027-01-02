#!/usr/bin/env bash
#
# D1 verification on zCore (issue #523): boot the bringup image on
# zCore's kernel (NOT the real-Fuchsia baseline used by fuchsia-test.sh)
# and prove the console and driver_manager are usable:
#
#   * the serial console shell accepts `ps`
#   * `ps` lists the full userspace: component_manager, driver_manager,
#     driver-host-root, sh:console, ...
#   * driver_manager/driver-index discover the virtio devices and match
#     them to composite node specs
#
# The architecture is selected from the host (aarch64/arm64 or
# x86_64/amd64); override with ZCORE_FUCHSIA_ARCH. The matching
# prebuilt/fuchsia/<arch>/fuchsia.zbi and qemu-system-<arch> are used.
#
# The kernel is built (and packaged for the target) by this script; set
# ZCORE_KERNEL to an existing boot artifact to skip the build.
#
# Usage: tools/scripts/fuchsia-zcore-test.sh [timeout-seconds]
# Exit 0 = all D1 assertions passed.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ZCORE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
source "$SCRIPT_DIR/get-target-cores.sh"

TIMEOUT="${1:-900}"

die() { echo "fuchsia-zcore-test: $*" >&2; exit 1; }

# Host architecture -> target architecture.
case "$(uname -m)" in
    arm64|aarch64) HOST_ARCH=aarch64 ;;
    x86_64|amd64)  HOST_ARCH=x86_64 ;;
    *) die "unsupported host architecture: $(uname -m)" ;;
esac
ARCH="${ZCORE_FUCHSIA_ARCH:-$HOST_ARCH}"

case "$ARCH" in
    aarch64)
        BOARD=qemu-aarch64
        QEMU="${QEMU_SYSTEM_AARCH64:-qemu-system-aarch64}"
        ;;
    x86_64)
        BOARD=qemu-x86_64
        QEMU="${QEMU_SYSTEM_X86_64:-qemu-system-x86_64}"
        ;;
    *) die "unsupported ZCORE_FUCHSIA_ARCH=$ARCH" ;;
esac
# Guest vCPUs come from the board definition (the kernel's ZCORE_MAX_CPUS).
CORES="$(get_target_cores "$BOARD")"

# #1101/#1108: board-aware acceleration selection, resolved here so
# the aarch64 QEMU args below can use the board's machine + accel CPU
# (the petal-tests.sh pattern). x86_64: plain helper (KVM on capable
# hosts, TCG on CI runners). aarch64: qemu-aarch64-args.sh keeps the
# GICv2 TCG board on TCG (its gic-400 kernel cannot boot accelerated)
# and derives -machine from the board toml. QEMU_ACCEL=none forces
# TCG for timing-sensitive runs. The aarch64 helper prints its own
# accel banner (it sources qemu-accel.sh in a subshell — accel_banner
# is not defined in this shell).
QEMU_ACCEL_CPU=""
if [ "$ARCH" = x86_64 ]; then
    source "$SCRIPT_DIR/qemu-accel.sh" "x86_64"
    accel_banner
else
    source "$SCRIPT_DIR/qemu-aarch64-args.sh"
    set_qemu_aarch64_args "$ARCH" "$BOARD" "$ZCORE_ROOT"
fi

MACHINE="fuchsia-bringup.$BOARD"
PREBUILT="$ZCORE_ROOT/prebuilt/fuchsia/$ARCH"
OUT="$ZCORE_ROOT/target/$MACHINE/release"

command -v "$QEMU" >/dev/null 2>&1 || die "$QEMU not found"
command -v python3 >/dev/null 2>&1 || die "python3 not found"
[ -f "$PREBUILT/fuchsia.zbi" ] || die "missing $PREBUILT/fuchsia.zbi"

KERNEL="${ZCORE_KERNEL:-}"
if [ -z "$KERNEL" ]; then
    command -v cargo >/dev/null 2>&1 || die "cargo not found (or set ZCORE_KERNEL)"
    echo "fuchsia-zcore-test: building zCore $ARCH bringup ($MACHINE)"
    ( cd "$ZCORE_ROOT" && cargo xtask bin -m "$MACHINE" ) || die "kernel build failed"
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/fuchsia-zcore-test.XXXXXX")"
SOCK="$WORK/serial.sock"
MON="$WORK/monitor.sock"
LOG="$WORK/serial.log"
DISK="$WORK/disk.raw"
QEMU_PID=""

cleanup() {
    if [ -n "$SERIAL_TEE_PID" ] && kill -0 "$SERIAL_TEE_PID" 2>/dev/null; then
        kill "$SERIAL_TEE_PID" 2>/dev/null || true
        wait "$SERIAL_TEE_PID" 2>/dev/null || true
    fi
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    if [ "${ZCORE_TEST_KEEP:-0}" = 1 ]; then
        echo "fuchsia-zcore-test: serial log kept at $LOG" >&2
    else
        rm -rf "$WORK"
    fi
}
trap cleanup EXIT

: > "$DISK"
truncate -s 64M "$DISK"

# Per-arch boot artifact + QEMU firmware/machine arguments.
QEMU_ARCH_ARGS=()
if [ "$ARCH" = aarch64 ]; then
    KERNEL="${KERNEL:-$OUT/kernel.bin}"
    [ -f "$KERNEL" ] || die "missing $KERNEL"
    DISPLAY_ARTIFACT="$KERNEL"
    QEMU_ARCH_ARGS+=(
        -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}"
        -kernel "$KERNEL"
    )
else
    ELF="${KERNEL:-$OUT/kernel}"
    BOOTIMG="$WORK/boot.img"
    [ -f "$ELF" ] || die "missing $ELF"
    TOOL="$ZCORE_ROOT/tools/x86-bootimage/target/release/x86-bootimage"
    if [ ! -x "$TOOL" ]; then
        echo "fuchsia-zcore-test: building x86-bootimage"
        ( cd "$ZCORE_ROOT" && cargo build --release \
            --manifest-path tools/x86-bootimage/Cargo.toml ) \
            || die "x86-bootimage build failed"
    fi
    "$TOOL" "$ELF" "$BOOTIMG" || die "x86 boot image creation failed"
    # UEFI firmware. Prefer a split CODE/VARS pair (Ubuntu's `ovmf`
    # package ships OVMF_CODE_4M.fd + OVMF_VARS_4M.fd); fall back to a
    # single-image OVMF.fd via -bios.
    OVMF_CODE=""
    for f in /opt/homebrew/share/qemu/edk2-x86_64-code.fd \
             /usr/share/qemu/edk2-x86_64-code.fd \
             /usr/share/OVMF/OVMF_CODE_4M.fd \
             /usr/share/OVMF/OVMF_CODE.fd \
             /usr/share/edk2/ovmf/OVMF_CODE.fd; do
        if [ -f "$f" ]; then OVMF_CODE="$f"; break; fi
    done
    OVMF_VARS=""
    if [ -n "$OVMF_CODE" ]; then
        OVMF_DIR="$(dirname "$OVMF_CODE")"
        for f in "$OVMF_DIR/OVMF_VARS_4M.fd" "$OVMF_DIR/OVMF_VARS.fd"; do
            if [ -f "$f" ]; then OVMF_VARS="$f"; break; fi
        done
    fi
    OVMF_BIOS=""
    if [ -z "$OVMF_CODE" ]; then
        for f in /usr/share/ovmf/OVMF.fd /usr/share/OVMF/OVMF.fd \
                 /usr/share/qemu/OVMF.fd; do
            if [ -f "$f" ]; then OVMF_BIOS="$f"; break; fi
        done
    fi
    [ -n "$OVMF_CODE" ] || [ -n "$OVMF_BIOS" ] \
        || die "UEFI firmware not found (install OVMF/edk2)"
    DISPLAY_ARTIFACT="$BOOTIMG"
    QEMU_ARCH_ARGS+=(-machine q35 -cpu Skylake-Client,-check)
    if [ -n "$OVMF_CODE" ]; then
        QEMU_ARCH_ARGS+=(-drive "if=pflash,format=raw,readonly=on,file=$OVMF_CODE")
        if [ -n "$OVMF_VARS" ]; then
            cp "$OVMF_VARS" "$WORK/OVMF_VARS.fd"
            QEMU_ARCH_ARGS+=(-drive "if=pflash,format=raw,file=$WORK/OVMF_VARS.fd")
        fi
    else
        QEMU_ARCH_ARGS+=(-bios "$OVMF_BIOS")
    fi
    QEMU_ARCH_ARGS+=(-drive "format=raw,file=$BOOTIMG")
fi

echo "fuchsia-zcore-test: arch=$ARCH boot=$DISPLAY_ARTIFACT timeout=${TIMEOUT}s"

# start_qemu/stop_qemu: the x86_64 display phase retries a fresh boot
# when the input stack never binds (see the display phase's input
# gate) — the flake is per-boot, not per-keystroke.
start_qemu() {
    "$QEMU" \
        -m 2G -no-reboot -display none -smp "$CORES" \
        $QEMU_ACCEL \
        "${QEMU_ARCH_ARGS[@]}" \
        -drive if=none,id=hd0,file="$DISK",format=raw \
        -device virtio-blk-pci,drive=hd0 \
        -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
        -chardev "socket,id=ser0,path=$SOCK,server=on,wait=off" \
        -serial chardev:ser0 \
        -monitor "unix:$MON,server,nowait" \
        >"$WORK/qemu.out" 2>&1 &
    QEMU_PID=$!
}

stop_qemu() {
    if [ -n "${SERIAL_TEE_PID:-}" ] && kill -0 "$SERIAL_TEE_PID" 2>/dev/null; then
        kill "$SERIAL_TEE_PID" 2>/dev/null || true
        wait "$SERIAL_TEE_PID" 2>/dev/null || true
        SERIAL_TEE_PID=""
    fi
    if [ -n "${QEMU_PID:-}" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
        QEMU_PID=""
    fi
    rm -f "$SOCK" "$MON"
}

start_qemu

# Passive serial tee from t=0 (x86_64): the chardev discards output
# when no client is connected, so without this the boot's debuglog is
# lost. STRICTLY read-only — typing into the serial console diverts
# keyboard focus away from virtcon (measured: Alt+F3 never reaches
# virtcon after serial `ps\n` typing, works before it). Killed by the
# EXIT trap / stop_qemu.
start_tee() {
    SERIAL_TEE_PID=""
    if [ "$ARCH" = x86_64 ]; then
        python3 - "$SOCK" "$LOG" <<'PYTEE' &
import socket, sys, time
import socket, sys, time

sock_path, log_path = sys.argv[1], sys.argv[2]

s = None
deadline = time.time() + 60
while time.time() < deadline:
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(0.5)
        s.connect(sock_path)
        break
    except OSError:
        s = None
        time.sleep(0.2)

if s is None:
    sys.exit(0)

log = open(log_path, 'wb')
try:
    while True:
        try:
            d = s.recv(65536)
            if not d:
                break
            log.write(d)
            log.flush()
        except socket.timeout:
            continue
        except OSError:
            break
finally:
    log.close()
PYTEE
        SERIAL_TEE_PID=$!
    fi
}

start_tee

# Display phase FIRST (x86_64 only): the serial phase's `ps\n` typing
# into the serial console DIVERTS keyboard focus away from virtcon —
# keystrokes injected after serial typing never reach the terminal
# (observed under both KVM and TCG; the display-test lane, whose
# serial goes to a file, never hit it). The display phase is
# self-gated on the pixel mode-switch (no serial dependency), so it
# runs before any serial typing. The serial phase then reads the
# already-accumulated log.
#
# Boot retry: the input stack (virtcon's i8042 reader binding) fails
# to come up on a minority of boots — every keystroke is then dropped
# and the phase can only fail confusingly. The phase's input gate
# detects this (no GetInputReportsReaderV2 in the serial log) and
# exits with code 3; a fresh boot usually binds the reader. Up to 3
# boots; any other failure is fatal (no retry — a real regression
# must not be retried into a green).
if [ "$ARCH" = x86_64 ]; then
    GOLDEN_DIR="${ZCORE_ROOT}/tools/scripts/golden/fuchsia-display"
    mkdir -p "$GOLDEN_DIR"
    DISPLAY_RC=0
    for BOOT_ATTEMPT in 1 2 3; do
        if [ "$BOOT_ATTEMPT" -gt 1 ]; then
            echo "fuchsia-zcore-test: input stack never came up on boot" \
                 "$((BOOT_ATTEMPT-1)); retrying with a fresh boot"
            stop_qemu
            : > "$LOG"
            start_qemu
            start_tee
        fi
        DISPLAY_RC=0
        MON="$MON" GOLDEN_DIR="$GOLDEN_DIR" SERIAL_LOG="$LOG" \
        ZCORE_DISPLAY_SCANOUTS="$(sed -n 's/^display-scanouts *= *\[\(.*\)\]/\1/p' \
            "$ZCORE_ROOT/configs/boards/qemu-x86_64.toml" | tr -d '"' | tr -d ' ')" \
        ZCORE_DISPLAY_CAPTURE="${ZCORE_DISPLAY_CAPTURE:-0}" \
        python3 - <<'PY2' || DISPLAY_RC=$?
import os, socket, sys, time
mon = os.environ['MON']
golden_dir = os.environ['GOLDEN_DIR']
capture = os.environ['ZCORE_DISPLAY_CAPTURE'] == '1'

# Board-declared scanout sizes (configs/boards/qemu-x86_64.toml
# `display-scanouts`): the scanout is OVMF's ramfb default, which
# differs between firmware builds (Ubuntu's CI ovmf: 1280x800;
# Fedora's OVMF_CODE.fd: 1024x768). Fallback if the board key is
# absent: both known sizes.
_scanouts = [s.strip() for s in os.environ.get('ZCORE_DISPLAY_SCANOUTS', '').split(',')
             if s.strip()]
SCANOUTS = [tuple(int(v) for v in s.split('x')) for s in _scanouts] \
    or [(1280, 800), (1024, 768)]

# virtcon geometry: 7px-wide, 12px-tall glyphs on a 16px line pitch;
# text rows start at y=18 under the 16px tab strip (matches
# fuchsia-display-test.sh, from which this phase is ported).
CELL_W = 7
LINE_H = 16
ROW0 = 18
ROW1 = ROW0 + LINE_H
PROMPT_CELLS = 2
CMD = 'echo c5-ok'
OUT = 'c5-ok'
LOGO_BOX = (0, 16, 300, 400)
GOLDEN_BUDGET_PCT = 2.0

def read_ppm(path):
    with open(path, 'rb') as f:
        data = f.read()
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
    idx += 1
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
    bits = []
    for y in range(row_top, row_top + LINE_H):
        for x in range(cell*CELL_W, (cell+1)*CELL_W):
            o = (y*w + x) * 3
            bits.append(1 if (pix[o] or pix[o+1] or pix[o+2]) else 0)
    return tuple(bits)

def output_glyph_mismatches(pix, w):
    start = PROMPT_CELLS + len(CMD) - len(OUT)
    total = 0
    for i in range(len(OUT)):
        a = cell_bits(pix, w, ROW1, i)
        b = cell_bits(pix, w, ROW0, start + i)
        total += sum(1 for x, y in zip(a, b) if x != y)
    return total

def pixel_diff(a, b):
    return sum(1 for i in range(0, len(a), 3)
               if a[i] != b[i] or a[i+1] != b[i+1] or a[i+2] != b[i+2])

def monitor_connect():
    deadline = time.time() + 30
    while time.time() < deadline:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(0.4)
            s.connect(mon)
            return s
        except OSError:
            time.sleep(0.5)
    raise SystemExit('fuchsia-zcore-test: monitor socket never appeared')

s = monitor_connect()

# Serial-stall rescue (#1142): under TCG, QEMU's MTTCG event plumbing
# can lose the kick that wakes parked vCPU threads — the guest freezes
# (0% host CPU, serial truncated mid-line) until a monitor stop/cont
# re-kicks them (verified live on a boot stalled mid-BdsDxe for 15
# min: it reached the shell 14s after one stop/cont). Watch the tee's
# serial log; a 120s growth gap (the kernel's scan diagnostics emit
# every ~20s on a live boot) triggers one stop/cont cycle.
import threading
mon_lock = threading.Lock()

def hmp_locked(cmd, wait):
    s.sendall((cmd + '\n').encode())
    time.sleep(wait)
    try:
        while True:
            d = s.recv(65536)
            if not d:
                break
    except socket.timeout:
        pass

def stall_rescue():
    while True:
        time.sleep(15)
        try:
            size = os.path.getsize(os.environ.get('SERIAL_LOG', '/dev/null'))
        except FileNotFoundError:
            continue
        if size == getattr(stall_rescue, 'last', -1):
            with mon_lock:
                print(f'fuchsia-zcore-test: [stall-rescue] serial stalled at '
                      f'{size} bytes — monitor stop/cont', flush=True)
                hmp_locked('stop', 1.5)
                hmp_locked('cont', 0.5)
        stall_rescue.last = size

threading.Thread(target=stall_rescue, daemon=True).start()

def hmp(cmd, wait=0.15):
    with mon_lock:
        s.sendall((cmd + '\n').encode())
        time.sleep(wait)
        resp = b''
        try:
            while True:
                d = s.recv(65536)
                if not d:
                    break
                resp += d
        except socket.timeout:
            pass
    # #1141 debug: log monitor command/response traffic
    with open('/tmp/fzst-monitor-debug.log', 'ab') as f:
        f.write(b'>>> ' + cmd.encode() + b'\n<<< ' + resp + b'\n')
    return resp

def shot(path):
    # A failed screendump must not serve a previous run's file: the
    # paths are fixed, so unlink first (review #1141: a monitor error
    # silently reused stale frames).
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    hmp(f'screendump {path}')
    for _ in range(50):
        try:
            return read_ppm(path)
        except (FileNotFoundError, ValueError):
            time.sleep(0.1)
    raise SystemExit(f'fuchsia-zcore-test: missing/truncated screendump {path}')

def type_keys(text):
    # 0.3s per key: under TCG the guest's i8042 drain rate is ~10x
    # slower than KVM — faster pacing overruns the controller's
    # output buffer and loses keystrokes.
    names = {' ': 'spc', '-': 'minus', '\n': 'ret'}
    for ch in text:
        hmp('sendkey ' + names.get(ch, ch), wait=0.3)

failures = []
def check(cond, msg):
    print(('  PASS  ' if cond else '  FAIL  ') + msg, flush=True)
    if not cond:
        failures.append(msg)

def golden_compare(stage, w, h, pix):
    """Capture mode: save the frame as the new golden.
    Compare mode: diff against the committed golden within budget.

    Goldens are per-resolution (frame-<stage>-<W>x<H>.ppm): the
    scanout is OVMF's ramfb default, a FIRMWARE property that differs
    between the CI container's ovmf (1280x800) and other builds
    (1024x768). The board config (configs/boards/qemu-x86_64.toml
    `display-scanouts`) is the source of truth for which sizes the
    lane accepts; a golden must exist for each."""
    gpath = os.path.join(golden_dir, f'frame-{stage}-{w}x{h}.ppm')
    if capture:
        if failures:
            print(f'  SKIP capture {gpath}: earlier checks failed — '
                  'a failed stage must not become the reference',
                  flush=True)
            return
        with open(gpath, 'wb') as f:
            f.write(b'P6\n%d %d\n255\n' % (w, h))
            f.write(pix)
        print(f'  CAPTURE {gpath} ({w}x{h})', flush=True)
        return
    if not os.path.exists(gpath):
        check(False, f'golden frame missing: {gpath} '
              f'(boot this firmware once with ZCORE_DISPLAY_CAPTURE=1 '
              f'to cut the {w}x{h} goldens; board display-scanouts '
              f'lists the accepted sizes)')
        return
    gw, gh, gpix = read_ppm(gpath)
    if (gw, gh) != (w, h):
        check(False, f'{stage}: golden is {gw}x{gh}, live frame is {w}x{h}')
        return
    d = pixel_diff(gpix, pix)
    budget = int(w*h*GOLDEN_BUDGET_PCT/100)
    check(d <= budget,
          f'{stage}: golden match within budget (diff={d} px of {w*h}, budget={budget})')

# Wait for the input stack BEFORE any keyboard injection. The gate is
# the boot log (written by the serial tee): "Loaded driver 'i8042'"
# (the PS/2 driver host is up) plus "console.shell: enabled" (the
# shell is running). Injecting before the driver binds loses the
# keystrokes — the emulated buffer contents go stale.
def log_has(marker):
    try:
        with open(os.environ.get('SERIAL_LOG', '/dev/null'), 'rb') as f:
            return marker.encode() in f.read().replace(b'\x00', b'')
    except FileNotFoundError:
        return False

print('fuchsia-zcore-test: display phase waiting for the input stack...', flush=True)
deadline = time.time() + 900
while time.time() < deadline:
    if log_has("Loaded driver 'i8042'") and log_has('console.shell: enabled'):
        break
    time.sleep(3)
# The reader binding is the keystroke path: without it every injected
# keystroke is dropped (observed on a minority of boots — the phase
# then fails Alt+F3/typing confusingly). Its absence is a per-boot
# flake, not a regression: exit 3 so the caller retries a fresh boot.
print('fuchsia-zcore-test: display phase waiting for the i8042 input reader...', flush=True)
deadline = time.time() + 600
while time.time() < deadline:
    if log_has('GetInputReportsReaderV2'):
        break
    time.sleep(3)
if not log_has('GetInputReportsReaderV2'):
    print('fuchsia-zcore-test: input reader never bound '
          '(no GetInputReportsReaderV2 in the serial log) — boot flake',
          file=sys.stderr, flush=True)
    sys.exit(3)

print('fuchsia-zcore-test: display phase waiting for virtcon...', flush=True)
# Wait for the SETTLED mode: the OVMF ramfb starts at the firmware
# default (1280x800 on Ubuntu's ovmf) and the guest's display stack
# mode-switches to a board-declared scanout (1024x768) as driver
# bring-up completes — under CI load that switch can take >300s, so
# this gate gives it 900s and logs transient sizes for diagnosis.
deadline = time.time() + 900
seen_sizes = set()
while True:
    w, h, pix = shot('/tmp/fzst-logo.ppm')
    if (w, h) not in seen_sizes:
        seen_sizes.add((w, h))
        print(f'fuchsia-zcore-test: display frame size {w}x{h}', flush=True)
    if (w, h) in SCANOUTS and nonblack(pix, w) > 3000:
        break
    if time.time() >= deadline:
        break
    time.sleep(5)

# 1. Logo tab renders (framebuffer + display chain alive).
logo_total = nonblack(pix, w)
logo_box = nonblack(pix, w, LOGO_BOX)
check((w, h) in SCANOUTS,
      f'virtcon mode-switched to a board-declared scanout '
      f'(frame is {w}x{h}, accepted: {SCANOUTS})')
check(logo_total > 3000, f'virtcon renders to the framebuffer (non-black={logo_total})')
golden_compare('logo', w, h, pix)

# 2. Alt+F3 switches to the shell terminal (PS/2 keyboard path).
# Retry pattern: send the keystroke, then a SILENT window (each
# screendump stops the VM; the input-to-render chain needs contiguous
# guest runtime), then one screendump. Under CI's parallel-lane host
# contention the chain can exceed one window and keystrokes can be
# lost — re-send. Idempotent: alt-f3 on the shell tab stays on the
# shell tab.
switched = False
for attempt in range(4):
    hmp('sendkey alt-f3', wait=2.0)
    time.sleep(60)
    w, h, pix = shot('/tmp/fzst-shell.ppm')
    logo_box_after = nonblack(pix, w, LOGO_BOX)
    prompt_px = nonblack(pix, w, (0, ROW0, w, ROW0 + LINE_H))
    if logo_box_after < logo_box // 4 and prompt_px > 20:
        switched = True
        break
check(switched,
      f'Alt+F3 switched away from the logo tab (logo px {logo_box}->{logo_box_after})')
check(prompt_px > 20, f'shell prompt rendered on the active terminal (px={prompt_px})')
golden_compare('shell', w, h, pix)

# 3. Typed keys echo, Enter executes, output glyphs must match the
# echo. Retry: re-type the whole line (a lost keystroke garbles the
# echo; each attempt terminates with \n so the shell is clean).
ok = False
for attempt in range(3):
    type_keys(CMD + '\n')
    time.sleep(30)
    w, h, pix = shot('/tmp/fzst-result.ppm')
    row0 = nonblack(pix, w, (0, ROW0, w, ROW0 + LINE_H))
    row1 = nonblack(pix, w, (0, ROW1, w, ROW1 + LINE_H))
    glyphs = output_glyph_mismatches(pix, w)
    if row1 > 60 and glyphs == 0:
        ok = True
        break
check(row0 > prompt_px + 150, f'typed command echoed (row0 px {prompt_px}->{row0})')
check(row1 > 60, f'command output row non-empty (row1 px={row1})')
check(glyphs == 0,
      f'output renders the same "{OUT}" glyphs as the echoed command (differing bits={glyphs})')
golden_compare('result', w, h, pix)

s.close()
if failures:
    print(f'fuchsia-zcore-test: display phase FAIL - {len(failures)} check(s) failed',
          file=sys.stderr)
    sys.exit(1)
print('fuchsia-zcore-test: display phase OK (render + input + golden match)')
PY2
        if [ "$DISPLAY_RC" = 3 ]; then
            continue
        fi
        break
    done
    if [ "$DISPLAY_RC" -ne 0 ]; then
        if [ "$DISPLAY_RC" = 3 ]; then
            echo "fuchsia-zcore-test: FAIL - input stack never bound on 3 boots" >&2
        fi
        exit 1
    fi
fi

if [ "$ARCH" = x86_64 ]; then
    # The display phase's typed `echo c5-ok` proved console usability
    # through the real input pipeline (stronger than ps rows). The
    # serial socket is owned by the tee; the ps typing that the
    # aarch64 serial phase does would divert keyboard focus if it ran
    # on this boot. Validate the boot markers from the tee's log.
    python3 - "$LOG" "$TIMEOUT" <<'PYX' || exit 1
import sys, time

log_path, timeout = sys.argv[1], float(sys.argv[2])
REQUIRED = ['console.shell: enabled',
            "Matched 'fuchsia-boot:///virtio_block#meta/virtio_block.cm' to composite node spec",
            "Matched 'fuchsia-boot:///virtio_netdevice#meta/virtio_netdevice.cm' to composite node spec"]
deadline = time.time() + timeout
missing = list(REQUIRED)
while time.time() < deadline:
    try:
        text = open(log_path, 'rb').read().replace(b'\x00', b'').decode('utf-8', 'replace')
    except FileNotFoundError:
        time.sleep(2)
        continue
    missing = [m for m in REQUIRED if m not in text]
    if not missing:
        break
    time.sleep(5)
if missing:
    print('fuchsia-zcore-test: MISSING boot markers: %s' % '; '.join(missing), file=sys.stderr)
    sys.exit(1)
print('fuchsia-zcore-test: virtio discovery OK (boot log)')
PYX
    echo "fuchsia-zcore-test: PASS — zCore bringup console usable (display, virtio)"
    exit 0
fi

PROBE_STATUS=0
python3 - "$SOCK" "$LOG" "$TIMEOUT" <<'PY' || PROBE_STATUS=$?
import os, re, socket, sys, time

sock_path, log_path, timeout = sys.argv[1], sys.argv[2], float(sys.argv[3])
start = time.time()
log = open(log_path, 'wb')

def connect():
    deadline = time.time() + 30
    while time.time() < deadline:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(0.5)
            s.connect(sock_path)
            return s
        except OSError:
            time.sleep(0.1)
    raise SystemExit('serial socket never appeared')

s = connect()
buf = b''
sent_ps = False
ps_deadline = None

# The driver-host component/process name differs by arch:
#   aarch64: driver-host-root (zCore's single boot driver host)
#   x86_64:  driver_host.cm (and/or driver-host-root inside it)
PS_REQUIRED = [
    ['bin/component_manager'],
    ['driver_manager.cm'],
    ['driver-host-root', 'driver_host.cm', 'driver-host.cm'],
    ['sh:console'],
]
# Arch-agnostic: the composite spec name depends on the PCI slot, so
# match on the driver URL and the fact that it was matched to a spec.
VIRTIO_REQUIRED = [
    "Matched 'fuchsia-boot:///virtio_block#meta/virtio_block.cm' to composite node spec",
    "Matched 'fuchsia-boot:///virtio_netdevice#meta/virtio_netdevice.cm' to composite node spec",
]

def ps_rows(text):
    rows = []
    for line in text.splitlines():
        if re.match(r'^\s*[jp]:\s*\d+', line):
            rows.append(line)
    return rows

try:
    while time.time() - start < timeout:
        try:
            d = s.recv(65536)
            if not d:
                break
            buf += d
            log.write(d)
            log.flush()
        except socket.timeout:
            pass
        except OSError:
            break

        text = buf.decode('utf-8', 'replace')
        if not sent_ps and b'console.shell: enabled' in buf:
            sent_ps = True
            last_ps = 0.0
            ps_deadline = time.time() + 600
            print('fuchsia-zcore-test: shell enabled, probing ps', flush=True)
        if sent_ps:
            # Re-send `ps` periodically rather than once: `ps` is a
            # snapshot, and under TCG the bring-up keeps going for
            # minutes after the shell comes up (the DFv1 compat driver
            # host is the last thing to start, and can take ~6 minutes on
            # aarch64). One early snapshot reported `driver-host-root`
            # missing on a healthy boot — a false failure that no re-run
            # could fix, because the snapshot was always taken too early.
            now = time.time()
            if now - last_ps >= 30:
                time.sleep(2)
                try:
                    s.sendall(b'ps\n')
                except OSError:
                    break
                last_ps = now
                if now - start >= 30:
                    print('fuchsia-zcore-test: re-sent ps', flush=True)

        if sent_ps:
            rows = ps_rows(text)
            have_ps = all(
                any(any(req in r for req in group) for r in rows)
                for group in PS_REQUIRED
            )
            have_virtio = all(req in text for req in VIRTIO_REQUIRED)
            if have_ps and have_virtio:
                time.sleep(2)
                print('fuchsia-zcore-test: zCore D1 markers observed', flush=True)
                break
            # `ps` should appear quickly; if it never does, stop early.
            # Once `ps` is satisfied, keep waiting for the virtio match
            # up to the overall timeout.
            if not have_ps and ps_deadline and time.time() > ps_deadline:
                break
finally:
    log.close()
    try:
        s.close()
    except OSError:
        pass

text = open(log_path, 'rb').read().decode('utf-8', 'replace')
rows = ps_rows(text)
missing_ps = ['/'.join(group) for group in PS_REQUIRED
              if not any(any(req in line for req in group) for line in rows)]
missing_virtio = [r for r in VIRTIO_REQUIRED if r not in text]

def dump_diagnostics():
    print('---- ps rows ----', file=sys.stderr)
    for line in rows:
        print('  %s' % line, file=sys.stderr)
    print('---- virtio/PCI lines ----', file=sys.stderr)
    for line in text.splitlines():
        if any(k in line for k in ('Matched', 'Built composite', 'Binding',
                                   'virtio', 'pci0', 'Bootup')):
            print('  %s' % line[-200:], file=sys.stderr)

if missing_ps:
    print('fuchsia-zcore-test: MISSING ps entries: %s' % ', '.join(missing_ps), file=sys.stderr)
    dump_diagnostics()
    sys.exit(1)
if missing_virtio:
    print('fuchsia-zcore-test: MISSING virtio match lines: %s'
          % '; '.join(missing_virtio), file=sys.stderr)
    dump_diagnostics()
    sys.exit(1)

print('fuchsia-zcore-test: ps OK (%d rows)' % len(rows))
print('fuchsia-zcore-test: virtio discovery OK')
PY

if [ "$PROBE_STATUS" -ne 0 ]; then
    echo "fuchsia-zcore-test: probe failed (status $PROBE_STATUS)" >&2
    echo "---- qemu stdout/stderr ----" >&2
    cat "$WORK/qemu.out" >&2 || true
    echo "---- serial log tail ----" >&2
    if [ -f "$LOG" ]; then
        tail -60 "$LOG" | sed 's/\x1b\[[0-9;]*[A-Za-z]//g' >&2 || true
    else
        echo "(no serial log)" >&2
    fi
    exit 1
fi


echo "fuchsia-zcore-test: PASS — zCore bringup console usable (ps, virtio)"

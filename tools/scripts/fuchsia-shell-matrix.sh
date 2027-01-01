#!/usr/bin/env bash
#
# fuchsia-shell-matrix.sh — #1142: the /boot/bin shell-tool matrix.
#
# Boots the Fuchsia bringup ZBI on the zCore kernel (same build as the
# Fuchsia Test lanes) and drives the boot-realm console shell over the
# QEMU *serial* port (console-launcher's sh:console reads and writes
# the debuglog console, which zCore mirrors to serial — the same path
# `make fuchsia-zcore-test` already proves on both x86_64 and aarch64
# TCG CI runners).
#
# Every /boot/bin tool (tools/scripts/shell-matrix.txt, the extracted
# bootfs minus sh itself) is typed into the shell; each tool's output
# is captured from the serial stream between `echo` delimiters and
# classified against tools/scripts/shell-matrix-expectations.txt
# (per-tool expected pattern) plus a global list of kernel-error
# markers. Exit 0 = every tool meets its expectation; exit 1 = at
# least one regression; exit 2 after BOOT_ATTEMPTS retries = the boot
# itself never came up (#943/#1103 boot-death flake).
#
# Why bringup and not the terminal product: the tools are *console*
# tools. In the terminal product the shell the user types into is the
# session-realm terminal app, whose component does not `use`
# fuchsia.kernel.RootJob etc. by default — the PEER_CLOSED failures
# there are stock-Fuchsia product routing (fixed product-side by the
# capability-routing patches; see #1142). The boot-realm console shell
# — the environment where these tools are supported — is what the
# bringup product provides, with the near-identical bootfs.
#
# Arch: follows the host (x86_64/amd64 → x86_64, arm64/aarch64 →
# aarch64) so each CI lane runs same-arch TCG; override with
# ZCORE_FUCHSIA_ARCH. The aarch64 bootfs is identical except it lacks
# `ufsutil`, which is skipped there.
#
# Evidence lands in target/fuchsia-shell-matrix-<arch>/ (serial.log,
# matrix-results.txt, verdicts.txt).
#
# Usage: tools/scripts/fuchsia-shell-matrix.sh [boot-budget-seconds]
# Env:  NO_BUILD=1     skip the kernel build
#       MATRIX_LIST=file   tool list (default: the committed list)
#       MATRIX_SELECT=re   restrict to tools whose name matches the regex
#       BOOT_ATTEMPTS=n    boot retries on the boot-death flake (default 3)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"
source "$SCRIPT_DIR/get-target-cores.sh"

MAXWAIT="${1:-${MAXWAIT:-1200}}"
ATTEMPTS="${BOOT_ATTEMPTS:-3}"
LIST_FILE="${MATRIX_LIST:-$REPO_ROOT/tools/scripts/shell-matrix.txt}"
EXPECT_FILE="$REPO_ROOT/tools/scripts/shell-matrix-expectations.txt"

[ -f "$LIST_FILE" ] || { echo "fuchsia-shell-matrix: missing list $LIST_FILE" >&2; exit 1; }
[ -f "$EXPECT_FILE" ] || { echo "fuchsia-shell-matrix: missing expectations $EXPECT_FILE" >&2; exit 1; }

# Host architecture -> target architecture (same-arch TCG lanes).
case "$(uname -m)" in
    arm64|aarch64) HOST_ARCH=aarch64 ;;
    x86_64|amd64)  HOST_ARCH=x86_64 ;;
    *) echo "fuchsia-shell-matrix: unsupported host $(uname -m)" >&2; exit 1 ;;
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
    *) echo "fuchsia-shell-matrix: unsupported ZCORE_FUCHSIA_ARCH=$ARCH" >&2; exit 1 ;;
esac
MODEL="fuchsia-bringup.$BOARD"
CORES="$(get_target_cores "$BOARD")"
PREBUILT="$REPO_ROOT/prebuilt/fuchsia/$ARCH"
OUT_DIR="target/fuchsia-shell-matrix-$ARCH"
mkdir -p "$OUT_DIR"
rm -f "$OUT_DIR"/serial.log "$OUT_DIR"/matrix-*.txt "$OUT_DIR"/verdicts.txt

command -v "$QEMU" >/dev/null 2>&1 || { echo "fuchsia-shell-matrix: $QEMU not found" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "fuchsia-shell-matrix: python3 not found" >&2; exit 1; }
[ -f "$PREBUILT/fuchsia.zbi" ] || { echo "fuchsia-shell-matrix: missing $PREBUILT/fuchsia.zbi" >&2; exit 1; }

# #1101: best available acceleration (KVM when present, TCG on CI).
# aarch64 keeps the GICv2 TCG board on TCG (qemu-aarch64-args.sh).
QEMU_ACCEL_CPU=""
if [ "$ARCH" = x86_64 ]; then
    source "$SCRIPT_DIR/qemu-accel.sh" "x86_64"
    accel_banner
else
    source "$SCRIPT_DIR/qemu-aarch64-args.sh"
    set_qemu_aarch64_args "$ARCH" "$BOARD" "$REPO_ROOT"
fi
# The accel helpers enable errexit/pipefail for their own body; this
# script needs to keep going after non-fatal probe failures below.
set +e
set +o pipefail 2>/dev/null || true

MON="$OUT_DIR/monitor.sock"
SOCK="$OUT_DIR/serial.sock"
LOG="$OUT_DIR/serial.log"

if [ "${NO_BUILD:-0}" != 1 ]; then
    echo "fuchsia-shell-matrix: building zCore ($MODEL)"
    cargo xtask bin -m "$MODEL" >/dev/null || {
        echo "fuchsia-shell-matrix: kernel build failed" >&2; exit 1
    }
fi

# Per-arch boot artifact + firmware arguments (mirrors
# fuchsia-zcore-test.sh: aarch64 boots kernel.bin directly; x86_64
# wraps the kernel ELF in a UEFI boot image).
QEMU_ARCH_ARGS=()
if [ "$ARCH" = aarch64 ]; then
    KERNEL="target/$MODEL/release/kernel.bin"
    [ -f "$KERNEL" ] || { echo "fuchsia-shell-matrix: missing $KERNEL (build first)" >&2; exit 1; }
    QEMU_ARCH_ARGS+=(
        -machine "$AARCH64_MACHINE" -cpu "${QEMU_ACCEL_CPU:-cortex-a72}"
        -kernel "$KERNEL"
    )
else
    ELF="target/$MODEL/release/kernel"
    [ -f "$ELF" ] || { echo "fuchsia-shell-matrix: missing $ELF (build first)" >&2; exit 1; }
    BOOT_IMG="target/$MODEL/release/boot.img"
    TOOL="$REPO_ROOT/tools/x86-bootimage/target/release/x86-bootimage"
    if [ ! -x "$TOOL" ]; then
        cargo build --release --manifest-path tools/x86-bootimage/Cargo.toml >/dev/null || {
            echo "fuchsia-shell-matrix: x86-bootimage build failed" >&2; exit 1
        }
    fi
    "$TOOL" "$ELF" "$BOOT_IMG" >/dev/null || {
        echo "fuchsia-shell-matrix: boot image creation failed" >&2; exit 1
    }
    # shellcheck source=tools/scripts/find-ovmf.sh
    source "$SCRIPT_DIR/find-ovmf.sh"
    OVMF="$(find_ovmf)"
    [ -n "$OVMF" ] || { echo "fuchsia-shell-matrix: no OVMF found" >&2; exit 1; }
    QEMU_ARCH_ARGS+=(
        -machine q35 -cpu Skylake-Client,-check
        -drive "if=pflash,format=raw,readonly=on,file=$OVMF"
        -drive "format=raw,file=$BOOT_IMG"
    )
fi

# The aarch64 bringup bootfs is identical to x86_64 except it lacks
# `ufsutil` (an x86-only bootfs entry); verified by extraction.
ARCH_EXCLUDE=""
if [ "$ARCH" = aarch64 ]; then
    ARCH_EXCLUDE='^(ufsutil)$'
fi

rc=1
for attempt in $(seq 1 "$ATTEMPTS"); do
    rm -f "$MON" "$SOCK" "$LOG"
    : > "$LOG"

    setsid "$QEMU" -m 2G -no-reboot -display none -smp "$CORES" \
        $QEMU_ACCEL \
        "${QEMU_ARCH_ARGS[@]}" \
        -serial "unix:$SOCK,server,nowait" \
        -monitor "unix:$MON,server,nowait" \
        < /dev/null > "$OUT_DIR/qemu.log" 2>&1 &
    QEMU_PID=$!
    trap '[ -n "${QEMU_PID:-}" ] && kill "$QEMU_PID" 2>/dev/null || true' EXIT
    echo "fuchsia-shell-matrix: [$ARCH boot $attempt/$ATTEMPTS] qemu pid=$QEMU_PID sock=$SOCK"

    python3 - "$SOCK" "$MON" "$LOG" "$OUT_DIR" "$MAXWAIT" "$LIST_FILE" \
        "$EXPECT_FILE" "${MATRIX_SELECT:-}" "$ARCH_EXCLUDE" \
        << 'PYEOF' && rc=0 || rc=$?
import re, socket, sys, time

sock_path, mon_path, log_path, out_dir, maxwait, list_file, expect_file, select_re, exclude_re = sys.argv[1:10]
maxwait = float(maxwait)

# --- monitor socket: only used to detect a dead QEMU quickly ---
deadline = time.time() + 10
while True:
    try:
        mon = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        mon.settimeout(0.4)
        mon.connect(mon_path)
        break
    except OSError:
        if time.time() > deadline:
            raise SystemExit(f'fuchsia-shell-matrix: monitor socket never appeared: {mon_path}')
        time.sleep(0.2)

def hmp_alive():
    try:
        mon.sendall(b'info status\n')
        time.sleep(0.05)
        mon.recv(65536)
        return True
    except OSError:
        return False

# --- serial socket (the console the shell runs on) ---
deadline = time.time() + 30
while True:
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(0.5)
        s.connect(sock_path)
        break
    except OSError:
        if time.time() > deadline:
            raise SystemExit('fuchsia-shell-matrix: serial socket never appeared')
        time.sleep(0.1)

buf = b''
log_f = open(log_path, 'wb')
sh_started = None

def pump():
    """Read everything available from the serial into buf + log."""
    global buf
    try:
        while True:
            d = s.recv(65536)
            if not d:
                return False
            buf += d
            log_f.write(d)
            log_f.flush()
    except socket.timeout:
        pass
    return True

def text():
    return buf.decode('utf-8', 'replace')

def send(line):
    s.sendall(line.encode() + b'\n')

# --- wait for the shell (with the boot-death early abort) ---
start = time.time()
while True:
    if not pump():
        raise SystemExit('fuchsia-shell-matrix: FAIL - serial closed before shell')
    t = text()
    if 'launching /boot/bin/sh' in t:
        sh_started = time.time() - start
        break
    if 'lost-wake' in t and time.time() - start > 120:
        print('fuchsia-shell-matrix: lost-wake livelock (#1103 family) — abort boot', flush=True)
        raise SystemExit(2)
    if not hmp_alive():
        raise SystemExit('fuchsia-shell-matrix: FAIL - QEMU exited before the shell started')
    if time.time() - start > maxwait:
        # A boot that never reaches the shell is the known #943/#1103
        # boot-death flake — retryable, not a tool failure.
        print(f'fuchsia-shell-matrix: no shell in {maxwait:.0f}s — abort boot', flush=True)
        raise SystemExit(2)
    time.sleep(2)

print(f'fuchsia-shell-matrix: sh launched at ~{sh_started:.0f}s', flush=True)
time.sleep(5)

# --- get a live shell: probe with echo ---
def probe(tag):
    before = len(buf)
    send(f'echo PROBE{tag}')
    time.sleep(6)
    pump()
    return f'PROBE{tag}' in buf[before:].decode('utf-8', 'replace')

ready = False
for attempt in range(5):
    if probe(attempt):
        ready = True
        break
    print(f'fuchsia-shell-matrix: probe {attempt} failed', flush=True)
if not ready:
    raise SystemExit('fuchsia-shell-matrix: FAIL - shell not responding on serial')

print('fuchsia-shell-matrix: shell is consuming input; starting matrix', flush=True)

# --- the tool list (bringup ZBI bootfs, minus sh itself) ---
cmds = [l.strip() for l in open(list_file) if l.strip() and not l.startswith('#')]
if exclude_re:
    cmds = [c for c in cmds if not re.search(exclude_re, c)]
if select_re:
    cmds = [c for c in cmds if re.search(select_re, c)]

# --- expectations: "<name> <regex>" per line, '#' comments ---
expectations = {}
for line in open(expect_file):
    line = line.strip()
    if not line or line.startswith('#'):
        continue
    name, _, pattern = line.partition(' ')
    expectations[name] = re.compile(pattern)

results = {}
for i, name in enumerate(cmds):
    begin = f'echo MARK-{name}-BEGIN'
    end = f'echo MARK-{name}-END'
    before = len(buf)
    send(begin)
    time.sleep(0.4)
    pump()
    send(f'/boot/bin/{name}')
    time.sleep(14)          # let it run / print
    s.sendall(b'\x03')      # ctrl-c: stop refreshers (top) / waiters
    time.sleep(1.5)
    s.sendall(b'\x03')
    time.sleep(1)
    send(end)
    time.sleep(2.5)
    pump()
    window = buf[before:].decode('utf-8', 'replace')
    m = re.search(rf'MARK-{name}-BEGIN\r?\n(.*?)\r?\n?MARK-{name}-END', window, re.S)
    body = m.group(1) if m else window
    # strip the echoed command itself: the console echoes what we type
    body = body.replace(f'/boot/bin/{name}\r\n', '', 1)
    body = body.replace(f'/boot/bin/{name}\n', '', 1)
    results[name] = body
    one = ' '.join(body.split())[:150]
    print(f'[{i+1:02d}/{len(cmds)}] {name:24s} | {one}', flush=True)

with open(f'{out_dir}/matrix-results.txt', 'w') as f:
    for name, body in results.items():
        f.write(f'===== {name} =====\n{body}\n\n')

with open(f'{out_dir}/matrix-stream.txt', 'w') as f:
    f.write(text())

# --- classification ---
# Global failure markers that must NEVER appear in a tool's output,
# regardless of its per-tool expectation. Context-dependent error
# codes (NOT_FOUND for absent devices, INVALID_ARGS from usage
# errors, UNAVAILABLE, ACCESS_DENIED...) are NOT here — they are
# legitimate output for some tools and belong in each tool's own
# expectation pattern.
BAD = [
    'ZX_ERR_PEER_CLOSED', 'ZX_ERR_BAD_HANDLE', 'ZX_ERR_WRONG_TYPE',
    'ZX_ERR_INTERNAL', 'ZX_ERR_NO_RESOURCES',
    'kernel panic', 'ZIRCON KERNEL PANIC',
]
fails = []
with open(f'{out_dir}/verdicts.txt', 'w') as f:
    for name, body in results.items():
        bad = [b for b in BAD if b in body]
        exp = expectations.get(name)
        note = ''
        if bad:
            verdict = 'FAIL'
            note = 'error markers: ' + ','.join(bad)
        elif exp is not None:
            if exp.search(body):
                verdict = 'PASS'
            else:
                verdict = 'FAIL'
                note = f'no match for expectation {exp.pattern!r}'
        else:
            verdict = 'UNEXPECTED'
            note = 'no expectation defined (see first full run)'
        f.write(f'{verdict:11s} {name:24s} {note}\n')
        print(f'{verdict:11s} {name:24s} {note}', flush=True)
        if verdict == 'FAIL':
            fails.append(name)

unexpected = [n for n in results if n not in expectations]
if unexpected:
    print(f'shell-matrix: WARNING - {len(unexpected)} tools without expectations: '
          + ', '.join(sorted(unexpected)), flush=True)

print(f'shell-matrix: {len(results)} tools, {len(fails)} failures', flush=True)
if fails:
    raise SystemExit(1)
print('shell-matrix: PASS', flush=True)
PYEOF

    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    QEMU_PID=""
    if [ "$rc" = 0 ] || [ "$rc" != 2 ]; then
        break
    fi
    echo "fuchsia-shell-matrix: boot attempt $attempt hit the boot-death flake; retrying" >&2
    sleep 5
done

exit "$rc"

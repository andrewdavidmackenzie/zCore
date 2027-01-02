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
# With cross-boot resume, an attempt = one boot + survey-until-wedge
# (~15-25 tools before the #1103 serve-path wedge); 5 boots cover the
# full 61-tool survey with margin. The workflow step timeout is the
# hard bound.
ATTEMPTS="${BOOT_ATTEMPTS:-5}"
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

# Per-arch boot artifact + firmware arguments. The x86_64 boot matches
# the Fuchsia Test lane's proven-good invocation (fuchsia-zcore-test.sh)
# exactly: split OVMF code + a WRITABLE copy of the VARS varstore, the
# 64 MB scratch virtio-blk disk, the virtio-net NIC, and a chardev
# serial socket. Diverging from that invocation (bare read-only CODE
# pflash, no devices) is an untested combination — the Fuchsia Test
# lane is the single source of truth for how this kernel boots in CI.
# aarch64 boots kernel.bin directly.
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
    read -r OVMF_CODE OVMF_VARS _ <<< "$(find_ovmf_split)"
    [ -n "$OVMF_CODE" ] || OVMF_CODE="$(find_ovmf)" \
        || { echo "fuchsia-shell-matrix: no OVMF found" >&2; exit 1; }
    if [ -n "${OVMF_VARS:-}" ]; then
        # A private writable copy: the varstore must not be shared
        # between boots (OVMF writes boot-state into it).
        cp "$OVMF_VARS" "$OUT_DIR/OVMF_VARS.fd"
        QEMU_ARCH_ARGS+=(
            -machine q35 -cpu Skylake-Client,-check
            -drive "if=pflash,format=raw,readonly=on,file=$OVMF_CODE"
            -drive "if=pflash,format=raw,file=$OUT_DIR/OVMF_VARS.fd"
        )
    else
        # Combined single image (homebrew OVMF.fd): -bios, not a
        # read-only pflash split CODE without varstore.
        OVMF_BIOS="$(find_ovmf)"
        [ -n "$OVMF_BIOS" ] || { echo "fuchsia-shell-matrix: no OVMF found" >&2; exit 1; }
        QEMU_ARCH_ARGS+=(
            -machine q35 -cpu Skylake-Client,-check
            -bios "$OVMF_BIOS"
        )
    fi
    QEMU_ARCH_ARGS+=(-drive "format=raw,file=$BOOT_IMG")
fi

# Both arches boot with the scratch disk + NIC attached: the settle
# gate below waits for the virtio composite matches (the D1 lane's
# boot-health markers), and fshost/driver bring-up exercises the same
# device paths the Fuchsia Test lanes prove. Without the disk the
# virtio_block match can never land and every boot is a false
# boot-death (observed on aarch64: 3/3 retries burned).
DISK="$OUT_DIR/disk.raw"
: > "$DISK"
truncate -s 64M "$DISK"
QEMU_ARCH_ARGS+=(
    -drive "if=none,id=hd0,file=$DISK,format=raw"
    -device virtio-blk-pci,drive=hd0
    -netdev user,id=net0 -device virtio-net-pci,netdev=net0
)

# The aarch64 bringup bootfs is identical to x86_64 except it lacks
# `ufsutil` (an x86-only bootfs entry); verified by extraction.
ARCH_EXCLUDE=""
if [ "$ARCH" = aarch64 ]; then
    ARCH_EXCLUDE='^(ufsutil)$'
fi

# Cross-boot survey resume (#1103 wedge tolerance): a boot's console
# serve path can wedge mid-survey (frozen-serve-task family) — the
# python ends that boot (exit 2) and this driver re-boots, surveying
# only the tools that have not passed yet. Verdicts accumulate in
# matrix-boot.txt; the merged table lands in verdicts.txt. When a
# boot dies before the shell, capture QEMU host-side diagnostics
# (freeze vs spin) for the RCA log.
: > "$OUT_DIR/matrix-boot.txt"
: > "$OUT_DIR/matrix-results.txt"
PASSED_LIST="$OUT_DIR/passed.txt"
: > "$PASSED_LIST"
ALL_TOOLS="$OUT_DIR/all-tools.txt"
grep -v '^#' "$LIST_FILE" | sed 's/#.*//' | awk 'NF' > "$ALL_TOOLS"
if [ -n "$ARCH_EXCLUDE" ]; then
    grep -vE "$ARCH_EXCLUDE" "$ALL_TOOLS" > "$ALL_TOOLS.tmp" && mv "$ALL_TOOLS.tmp" "$ALL_TOOLS"
fi
if [ -n "${MATRIX_SELECT:-}" ]; then
    grep -E "$MATRIX_SELECT" "$ALL_TOOLS" > "$ALL_TOOLS.tmp" && mv "$ALL_TOOLS.tmp" "$ALL_TOOLS"
fi
TOTAL_TOOLS=$(wc -l < "$ALL_TOOLS")

# x86_64 boots with single-threaded TCG (`-accel tcg,thread=single`),
# overriding the board's accel selection. QEMU's MTTCG kick machinery
# loses vCPU wakes under this workload — two GDB-verified stall
# classes: vCPU threads parked in qemu_process_cpu_events while
# flagged running (kernel-stage stalls), and guests genuinely halted
# in OVMF waiting for a timer whose kick never arrives (the
# mid-BdsDxe 280-byte serial signature; neither stop/cont nor a full
# gdbstub interrupt/detach re-kicks them). Every CI matrix boot froze
# this way (9/9 across 3 runs) while the identical kernel boots in
# the Fuchsia Test lanes — MTTCG's cross-thread kick plumbing is the
# only difference that matters. Single-threaded TCG runs all vCPUs on
# ONE host thread: the kick mechanism between threads does not
# exist, so the stall classes are structurally eliminated — verified
# 3/3 boots to the shell (~17 guest-seconds, no slower than MTTCG:
# the boot is mostly idle). The Fuchsia Test lanes keep MTTCG (SMP
# host-thread behavior stays covered there). aarch64 hosted runners
# never showed the stall (~30s to shell, every run).
if [ "$ARCH" = x86_64 ]; then
    QEMU_ACCEL="-accel tcg,thread=single"
fi

rc=1
for attempt in $(seq 1 "$ATTEMPTS"); do
    # The remaining tools: everything not yet passed.
    comm -23 <(sort "$ALL_TOOLS") <(sort "$PASSED_LIST") | sort > "$OUT_DIR/remaining.txt"
    REMAINING=$(wc -l < "$OUT_DIR/remaining.txt")
    if [ "$REMAINING" -eq 0 ]; then
        echo "fuchsia-shell-matrix: survey complete"
        rc=0
        break
    fi
    REMAINING_LIST="$OUT_DIR/remaining-list.txt"
    cp "$OUT_DIR/remaining.txt" "$REMAINING_LIST"
    echo "fuchsia-shell-matrix: [$ARCH boot $attempt/$ATTEMPTS] $REMAINING/$TOTAL_TOOLS tools left"

    rm -f "$MON" "$SOCK" "$LOG"
    : > "$LOG"

    setsid "$QEMU" -m 2G -no-reboot -display none -smp "$CORES" \
        $QEMU_ACCEL \
        "${QEMU_ARCH_ARGS[@]}" \
        -chardev "socket,id=ser0,path=$SOCK,server=on,wait=off" \
        -serial chardev:ser0 \
        -monitor "unix:$MON,server,nowait" \
        -gdb tcp:127.0.0.1:1237 \
        < /dev/null > "$OUT_DIR/qemu.log" 2>&1 &
    QEMU_PID=$!
    trap '[ -n "${QEMU_PID:-}" ] && kill "$QEMU_PID" 2>/dev/null || true' EXIT
    echo "fuchsia-shell-matrix: [$ARCH boot $attempt/$ATTEMPTS] qemu pid=$QEMU_PID sock=$SOCK"

    python3 - "$SOCK" "$MON" "$LOG" "$OUT_DIR" "$MAXWAIT" "$REMAINING_LIST" \
        "$EXPECT_FILE" "${MATRIX_SELECT:-}" "$ARCH_EXCLUDE" \
        << 'PYEOF' && rc=0 || rc=$?
import re, socket, sys, threading, time

sock_path, mon_path, log_path, out_dir, maxwait, list_file, expect_file, select_re, exclude_re = sys.argv[1:10]
maxwait = float(maxwait)

# --- monitor socket: shared by the stall-rescue thread and the
# boot-liveness probe, serialized by a lock ---
mon = None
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

# Serial-stall rescue (#1142): under TCG, QEMU's MTTCG event plumbing
# can lose the kick that wakes parked vCPU threads — the guest freezes
# (all vCPUs in qemu_process_cpu_events cond_wait, 0% host CPU, serial
# output truncated mid-line) until a monitor stop/cont re-kicks them.
# Verified live: a boot stalled mid-BdsDxe for 15 min reached
# "launching /boot/bin/sh" 14s after one stop/cont. This watchdog
# turns that boot-killer into a ~60s hiccup: if the serial stream
# produces nothing for RESCUE_AFTER_SECS while QEMU runs, issue one
# stop/cont cycle. Legit quiet periods never reach 90s (the kernel's
# scan diagnostics emit every ~20s; each tool's END marker echo lands
# within ~35s).
mon_lock = threading.Lock()
last_growth = [time.time()]

def hmp_locked(cmd, wait=0.15):
    mon.sendall((cmd + '\n').encode())
    time.sleep(wait)
    try:
        while True:
            d = mon.recv(65536)
            if not d:
                break
    except socket.timeout:
        pass

# gdbstub kick: the QEMU MTTCG kick-loss leaves vCPU threads parked
# in qemu_process_cpu_events that a monitor stop/cont does NOT
# re-kick (dozens of stop/cont rescues never recovered a stalled
# boot), but a gdbstub interrupt+detach cycle DOES (verified twice
# under GDB: stalled boots resumed the moment the stub detached —
# the attach forces every vCPU to synchronize state, which clears
# the lost run-flag). The stub port is loopback-only inside the
# job's own network namespace.
GDBSTUB_PORT = 1237

def gdbstub_kick():
    try:
        g = socket.create_connection(('127.0.0.1', GDBSTUB_PORT), timeout=2)
    except OSError:
        return False
    try:
        g.sendall(b'\x03')                # interrupt: stop all vCPUs
        g.settimeout(1.0)
        try:
            g.recv(4096)                  # stop-reply packet
        except OSError:
            pass
        g.sendall(b'$D#44')               # detach: resume
        try:
            g.recv(4096)                  # OK
        except OSError:
            pass
    finally:
        g.close()
    return True

def stall_rescue():
    # 45s: tighter than the original 90s — a stalled boot gets a jolt
    # roughly every 45s instead of grinding the whole budget away,
    # while healthy quiet stretches never reach 45s (the kernel's
    # portdiag/leakdiag diagnostics emit every ~30s; each tool's END
    # marker echo lands within ~35s).
    RESCUE_AFTER_SECS = 45
    while True:
        time.sleep(10)
        if time.time() - last_growth[0] > RESCUE_AFTER_SECS:
            with mon_lock:
                print(f'fuchsia-shell-matrix: [stall-rescue] no serial for '
                      f'{time.time()-last_growth[0]:.0f}s — gdbstub kick',
                      flush=True)
                gdbstub_kick()
                hmp_locked('stop', 1.5)
                hmp_locked('cont', 0.5)
            last_growth[0] = time.time()

threading.Thread(target=stall_rescue, daemon=True).start()

def hmp_alive():
    try:
        with mon_lock:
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

def pump(deadline_s=1.0):
    """Read everything available from the serial into buf + log.

    Bounded: returns once the deadline passes even when data keeps
    arriving — an unbounded drain (recv timeout applies per call)
    would never return under a log storm, freezing the wait loops
    and MAXWAIT enforcement."""
    global buf
    end = time.time() + deadline_s
    grew = False
    try:
        while time.time() < end:
            d = s.recv(65536)
            if not d:
                return False
            buf += d
            log_f.write(d)
            log_f.flush()
            grew = True
    except socket.timeout:
        pass
    if grew:
        last_growth[0] = time.time()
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

# --- settle gate: driver bring-up must finish before typing ---
# The D1 lane's markers: the virtio block/net composite matches land
# at the END of driver bring-up. Typing during the boot storm loses
# input and buries tool output (observed: first probe responses
# interleaved with the "Found driver" flood). Same markers the
# `make fuchsia-zcore-test` serial phase asserts.
VIRTIO_MARKERS = [
    b"Matched 'fuchsia-boot:///virtio_block#meta/virtio_block.cm' to composite node spec",
    b"Matched 'fuchsia-boot:///virtio_netdevice#meta/virtio_netdevice.cm' to composite node spec",
]
# aarch64 TCG bring-up is slow (the DFv1 compat driver host takes
# minutes; the Fuchsia Test lane gives its marker checks the full
# 900s), so the settle gate gets 900s after the shell marker.
deadline = time.time() + 900
while time.time() < deadline:
    if all(m in buf for m in VIRTIO_MARKERS):
        break
    if not pump():
        raise SystemExit('fuchsia-shell-matrix: FAIL - serial closed during settle')
    time.sleep(2)
if not all(m in buf for m in VIRTIO_MARKERS):
    # The virtio composite matches never landed: driver bring-up is
    # wedged (the frozen-driver-host boot-death family — observed as
    # "1 unfinished start requests: platform-bus" plus a stuck
    # pthread_create thread). A survey through a wedged boot measures
    # the wedge, not the tools — retry with a fresh boot.
    print('fuchsia-shell-matrix: driver bring-up never completed — abort boot', flush=True)
    raise SystemExit(2)
print(f'fuchsia-shell-matrix: driver bring-up settled '
      f'(~{time.time() - start - sh_started:.0f}s after shell)', flush=True)
time.sleep(30)

# --- get a live shell: probe with echo ---
# Under TCG the serial→pty→sh→console→serial round trip takes tens
# of seconds while driver bring-up is still churning (observed:
# first responses ~70s after the shell launched on a loaded host).
# Each probe waits for ITS OWN marker before giving up.
def probe(tag, wait_s):
    marker = f'PROBE{tag}'
    before = len(buf)
    send(f'echo {marker}')
    deadline = time.time() + wait_s
    while time.time() < deadline:
        time.sleep(2)
        pump()
        if marker in buf[before:].decode('utf-8', 'replace'):
            return True
    return False

ready = False
for attempt in range(8):
    if probe(attempt, 25):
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

def run_window(name):
    """Type one tool, capture its window. Returns (body, complete)."""
    begin = f'echo MARK-{name}-BEGIN'
    end = f'echo MARK-{name}-END'
    before = len(buf)
    send(begin)
    time.sleep(0.4)
    pump()
    send(f'/boot/bin/{name}')
    time.sleep(20)         # let it run / print (TCG + boot churn is slow)
    s.sendall(b'\x03')      # ctrl-c: stop refreshers (top) / waiters
    time.sleep(2)
    s.sendall(b'\x03')
    time.sleep(1.5)
    send(end)
    # Wait for the shell to process the END marker (its echo appears
    # when the shell consumed the tool command). Under TCG + boot
    # churn the round trip takes tens of seconds; a fixed sleep cut
    # windows short and lost tool output.
    end_marker = f'MARK-{name}-END'.encode()
    deadline = time.time() + 30
    while time.time() < deadline:
        if not pump():
            break
        if end_marker in buf[before:]:
            break
        time.sleep(1)
    alive = pump()
    window = buf[before:].decode('utf-8', 'replace')
    # The serial stream carries ANSI color codes (kernel log lines are
    # colored); strip them so tool windows and expectations match
    # plain text.
    window = re.sub(r'\x1b\[[0-9;]*m', '', window)
    m = re.search(rf'MARK-{name}-BEGIN\r?\n(.*?)\r?\n?MARK-{name}-END', window, re.S)
    body = m.group(1) if m else window
    # strip the echoed command itself: the console echoes what we type
    body = body.replace(f'/boot/bin/{name}\r\n', '', 1)
    body = body.replace(f'/boot/bin/{name}\n', '', 1)
    complete = m is not None and alive
    return body, complete

# Global failure markers that must NEVER appear in a tool's output.
# ONLY kernel-panic markers belong here: error CODES
# (PEER_CLOSED/BAD_HANDLE/INTERNAL/…) appear in normal boot and
# component-teardown noise on every healthy boot (netsvc's debuglog
# redirect, sysmem's metrics probing, uart16550's known ACPI-IRQ gap),
# so a global code check would fail tools whose windows merely
# overlap that noise. A tool that regresses to an error output is
# caught by its own expectation not matching.
BAD = [
    'panic cpu=', 'panicked at', 'ZIRCON KERNEL PANIC',
    'KERNEL PANIC',
]

def tool_verdict(name, body, complete):
    """(verdict, note) for one tool window.

    A window whose content matches the tool's expectation is a PASS
    even if the END marker was slow (component_manager's abort kills
    the boot realm before the shell can echo the END marker — its
    usage text is still proof it ran). A SILENT-expectation tool has
    no content to match, so its PASS requires a complete capture —
    the only evidence it ran."""
    exp = expectations.get(name)
    bad = [b for b in BAD if b in body]
    if bad:
        return 'FAIL', 'error markers: ' + ','.join(bad)
    if exp is None:
        return 'UNEXPECTED', 'no expectation defined (see first full run)'
    if exp.pattern == 'SILENT':
        if complete:
            return 'PASS', ''
        return 'FAIL', 'SILENT tool but capture incomplete'
    if exp.search(body):
        return 'PASS', ''
    return 'FAIL', f'no match for expectation {exp.pattern!r}'

results = {}
recent = []            # sliding window of recent verdicts
for i, name in enumerate(cmds):
    # The console.cm pty serve task a spawned tool gets is per-spawn
    # dice under the #1103 wake-loss family: a tool's output can be
    # silently lost while the tool itself runs fine (RCA #1142). Give
    # each tool two attempts on this boot — the driver's cross-boot
    # resume is the real retry: a tool that never passes here gets
    # fresh spawns on the next boot.
    best = None
    for attempt in range(2):
        body, complete = run_window(name)
        verdict, note = tool_verdict(name, body, complete)
        if best is None or verdict == 'PASS':
            best = (body, verdict, note)
        if verdict == 'PASS':
            break
        print(f'    retry {name} (attempt {attempt+1}: {note or "no match"})', flush=True)
    body, verdict, note = best
    results[name] = (body, verdict, note)
    one = ' '.join(body.split())[:150]
    print(f'[{i+1:02d}/{len(cmds)}] {name:24s} | {one}', flush=True)
    # Boot-wedge detection (sliding window): once at least 8 tools
    # have been surveyed, 4 failures among the last 6 means the
    # console serve path is mostly-wedged (the #1103 family — some
    # spawns still land, but surveying measures the wedge more than
    # the tools). End this boot: the driver re-boots and resumes from
    # the tools that have not passed.
    recent.append(verdict == 'PASS')
    recent = recent[-6:]
    if len(results) >= 8 and recent.count(False) >= 4:
        print('fuchsia-shell-matrix: shell serve path mostly wedged '
              f'({recent.count(False)}/last {len(recent)} failed) — end boot, resume later',
              flush=True)
        break

with open(f'{out_dir}/matrix-boot.txt', 'a') as f:
    for name, (body, verdict, note) in results.items():
        f.write(f'{verdict:11s} {name:24s} {note}\n')
with open(f'{out_dir}/matrix-results.txt', 'a') as f:
    for name, (body, verdict, note) in results.items():
        f.write(f'===== {name} =====\n{body}\n\n')

# Exit code 2 = this boot is done (wedged or finished-with-failures);
# the bash driver merges verdicts and re-boots for the remaining
# tools. Exit 0 only when every tool on THIS boot's list passed.
all_pass = all(v == 'PASS' for _, v, _ in results.values())
raise SystemExit(0 if all_pass else 2)
PYEOF

    # Merge this boot's verdicts into the accumulated tables.
    while read -r verdict tname note; do
        case "$verdict" in
            PASS) grep -qx "$tname" "$PASSED_LIST" || echo "$tname" >> "$PASSED_LIST" ;;
        esac
    done < "$OUT_DIR/matrix-boot.txt"

    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    QEMU_PID=""

    if [ "$rc" = 0 ]; then
        break
    fi
    if [ "$rc" = 2 ]; then
        # Boot ended without finishing (wedge mid-survey, or boot
        # death). Diagnostics for the RCA log: QEMU host-side state
        # distinguishes a frozen guest (0 CPU, vCPUs parked — the
        # kick-loss stall) from a spinning one.
        {
            echo "--- boot $attempt ended rc=$rc (remaining: $(wc -l < "$OUT_DIR/remaining.txt") of $TOTAL_TOOLS) ---"
            tail -c 400 "$LOG" | tr -d '\000'
            echo "--- qemu.log ---"
            cat "$OUT_DIR/qemu.log"
        } >> "$OUT_DIR/boot-deaths.log"
        echo "fuchsia-shell-matrix: boot $attempt ended (rc=$rc); continuing with a fresh boot" >&2
        sleep 5
        continue
    fi
    break
done

# Final merged verdict table: a tool passes if ANY boot saw it pass.
{
    while read -r tname; do
        if grep -qx "$tname" "$PASSED_LIST"; then
            echo "PASS        $tname"
        else
            echo "FAIL        $tname  (no passing window on any boot — see matrix-boot.txt)"
        fi
    done < "$ALL_TOOLS"
} > "$OUT_DIR/verdicts.txt"

echo "fuchsia-shell-matrix: $(grep -c '^' "$PASSED_LIST")/$TOTAL_TOOLS tools passed (over all boots)"
FAILED=$(comm -23 <(sort "$ALL_TOOLS") <(sort "$PASSED_LIST") | wc -l)
if [ "$FAILED" -gt 0 ]; then
    cat "$OUT_DIR/verdicts.txt"
    exit 1
fi
echo "shell-matrix: PASS"
exit 0

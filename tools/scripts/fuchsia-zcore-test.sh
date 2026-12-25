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
LOG="$WORK/serial.log"
DISK="$WORK/disk.raw"
QEMU_PID=""

cleanup() {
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
        -machine virt,highmem-ecam=off -cpu cortex-a72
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

# #1093 convention + #1099 review: pass the accelerator EXPLICITLY.
# QEMU's own default is TCG even when /dev/kvm exists (KVM requires
# -accel kvm / -enable-kvm), so a bare invocation silently runs TCG
# while /dev/kvm-based banners misreport KVM. Default here to the
# actual behavior (TCG) so the banner can never lie; QEMU_ACCEL=kvm
# opts into real KVM; QEMU_ACCEL=none is an accepted alias for TCG
# (matches the other lanes' force-TCG override).
# The array is always populated: no empty-expansion edge under
# `set -u` (CodeRabbit #1099).
ACCEL_ARGS=(-accel tcg)
ACCEL_LABEL="TCG (explicit default — matches QEMU's own default)"
if [ "${QEMU_ACCEL:-}" = "kvm" ]; then
    ACCEL_ARGS=(-accel kvm)
    ACCEL_LABEL="KVM (explicit, QEMU_ACCEL=kvm)"
elif [ "${QEMU_ACCEL:-}" = "none" ]; then
    ACCEL_LABEL="TCG (forced by QEMU_ACCEL=none)"
fi
echo "fuchsia-zcore-test: ACCELERATION: $ACCEL_LABEL"

"$QEMU" \
    -m 2G -no-reboot -display none -smp "$CORES" \
    "${ACCEL_ARGS[@]}" \
    "${QEMU_ARCH_ARGS[@]}" \
    -drive if=none,id=hd0,file="$DISK",format=raw \
    -device virtio-blk-pci,drive=hd0 \
    -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
    -chardev "socket,id=ser0,path=$SOCK,server=on,wait=off" \
    -serial chardev:ser0 \
    >"$WORK/qemu.out" 2>&1 &
QEMU_PID=$!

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

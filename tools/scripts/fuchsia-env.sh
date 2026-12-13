#!/usr/bin/env bash
#
# Shared configuration for running real Fuchsia builds in QEMU.
#
# Sources (does not execute anything by itself). Sets:
#   FUCHSIA_ROOT  - jiri checkout root (contains out/, prebuilt/)
#   FUCHSIA_OUT   - build output dir (contains images.json)
#   FUCHSIA_ARCH  - guest arch: x86_64 or aarch64 (inferred from
#                   FUCHSIA_OUT's name, e.g. bringup.qemu-arm64-*)
#   FUCHSIA_ZBI   - full boot image (zircon-a ZBI)
#   FUCHSIA_QEMU_KERNEL - QEMU boot shim (qemu-kernel image)
#   FUCHSIA_QEMU_BIN    - qemu-system-<arch> binary
#   FUCHSIA_KVM   - "1" if KVM acceleration is available (Linux)
#   FUCHSIA_HVF   - "1" if HVF acceleration is available (macOS)
#   FUCHSIA_ENTROPY    - random hex string for kernel.entropy-mixin
#   FUCHSIA_CMDLINE    - kernel command line (serial, entropy, halt-on-panic)
#
# Override defaults via environment: FUCHSIA_ROOT, FUCHSIA_OUT,
# FUCHSIA_ARCH, FUCHSIA_QEMU_BIN, FUCHSIA_MEMORY, FUCHSIA_SMP.
#
# The default FUCHSIA_ROOT is ../fuchsia — the checkout we build in
# (a bare git clone made buildable by scripts/bootstrap.sh).

# Resolve the zCore workspace root (parent of tools/).
ZCORE_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ZCORE_ROOT/tools/scripts/get-target-cores.sh"

fuchsia_default_root() {
    # ../fuchsia is the checkout the artifacts are built in and imported
    # from (git clone + scripts/bootstrap.sh). Override with FUCHSIA_ROOT.
    printf '%s' "$ZCORE_ROOT/../fuchsia"
}
FUCHSIA_ROOT="${FUCHSIA_ROOT:-$(fuchsia_default_root)}"

# Guest arch and build directory resolve together:
#   FUCHSIA_ARCH (env) wins; else it is inferred from FUCHSIA_OUT's
#   name (bringup.qemu-arm64-* -> aarch64); else x86_64.
#   FUCHSIA_OUT (env) wins; else it is derived from the arch
#   (bringup.qemu-arm64-balanced for aarch64, bringup.x64-balanced
#   otherwise).
if [ -n "${FUCHSIA_OUT:-}" ] && [ -z "${FUCHSIA_ARCH:-}" ]; then
    case "$(basename "$FUCHSIA_OUT")" in
        *arm64*) FUCHSIA_ARCH=aarch64 ;;
        *)       FUCHSIA_ARCH=x86_64 ;;
    esac
fi
FUCHSIA_ARCH="${FUCHSIA_ARCH:-x86_64}"

# Fuchsia's build-directory naming: product.board with Fuchsia's arch
# spelling (x64, arm64), plus a variant suffix chosen by `fx set`
# (e.g. --release -> "-release"; CI builders used "-balanced"). Pick the
# first existing candidate so the scripts work with any of them, and
# keep the -release path as the default for error messages.
fuchsia_arch_spelling() {
    case "$FUCHSIA_ARCH" in
        aarch64) printf 'arm64' ;;
        *)       printf 'x64' ;;
    esac
}

fuchsia_pick_out() {
    local prefix="$1" cand
    for cand in \
        "$FUCHSIA_ROOT/out/$prefix-release" \
        "$FUCHSIA_ROOT/out/$prefix-balanced" \
        "$FUCHSIA_ROOT/out/$prefix"; do
        if [ -d "$cand" ]; then
            printf '%s' "$cand"
            return 0
        fi
    done
    printf '%s' "$FUCHSIA_ROOT/out/$prefix-release"
}

if [ -z "${FUCHSIA_OUT:-}" ]; then
    if [ "$FUCHSIA_ARCH" = aarch64 ]; then
        # QEMU bringup build (bringup.qemu-arm64) on arm64 hosts.
        FUCHSIA_OUT="$(fuchsia_pick_out "bringup.qemu-$(fuchsia_arch_spelling)")"
        [ -d "$FUCHSIA_OUT" ] || FUCHSIA_OUT="$(fuchsia_pick_out "bringup.$(fuchsia_arch_spelling)")"
    else
        FUCHSIA_OUT="$(fuchsia_pick_out "bringup.$(fuchsia_arch_spelling)")"
    fi
fi

# The core product (issue #523 phase D2) is built separately from the
# bringup image; its system_a artifacts are imported by
# `make fuchsia-import-core`. On arm64 the core build targets the
# QEMU board (core.qemu-arm64) before the generic one.
if [ -z "${FUCHSIA_CORE_OUT:-}" ]; then
    if [ "$FUCHSIA_ARCH" = aarch64 ]; then
        FUCHSIA_CORE_OUT="$(fuchsia_pick_out "core.qemu-$(fuchsia_arch_spelling)")"
        [ -d "$FUCHSIA_CORE_OUT" ] || FUCHSIA_CORE_OUT="$(fuchsia_pick_out "core.$(fuchsia_arch_spelling)")"
    else
        FUCHSIA_CORE_OUT="$(fuchsia_pick_out "core.$(fuchsia_arch_spelling)")"
    fi
fi

fuchsia_die() {
    echo "fuchsia: $*" >&2
    exit 1
}

# Resolve the zircon-a ZBI path from images.json (robust across
# product/board renames; mirrors what `fx qemu` consumes).
# Usage: fuchsia_resolve_zbi
fuchsia_resolve_zbi() {
    [ -f "$FUCHSIA_OUT/images.json" ] ||
        fuchsia_die "no images.json in FUCHSIA_OUT='$FUCHSIA_OUT'
  Point FUCHSIA_ROOT/FUCHSIA_OUT at a built Fuchsia tree, e.g.:
    export FUCHSIA_ROOT=/path/to/fuchsia   # jiri checkout root
  or build it there: fx set bringup.x64 && fx build"
    local json
    json="$(python3 - "$FUCHSIA_OUT/images.json" <<'EOF'
import json, sys
images = json.load(open(sys.argv[1]))
zbi = next(
    (img["path"] for img in images
     if img.get("name") == "zircon-a" and img.get("type") == "zbi"),
    None,
)
if not zbi:
    sys.exit("no zircon-a zbi image in images.json")
print(zbi)
EOF
    )" || fuchsia_die "failed to parse images.json"
    FUCHSIA_ZBI="$FUCHSIA_OUT/$json"
    [ -f "$FUCHSIA_ZBI" ] || fuchsia_die "ZBI not found: $FUCHSIA_ZBI"
}

# Resolve the ZBI and the QEMU boot shim. The shim is required by the
# run/test targets: QEMU's -kernel boots the shim, which implements
# the Linux boot protocol and hands the ZBI (-initrd) to the Fuchsia
# kernel. Without it there is no direct-boot path. (Artifact import
# only needs the ZBI — see fuchsia_resolve_zbi.)
# Usage: fuchsia_resolve_images
fuchsia_resolve_images() {
    fuchsia_resolve_zbi
    local shim
    shim="$(python3 - "$FUCHSIA_OUT/images.json" <<'EOF'
import json, sys
images = json.load(open(sys.argv[1]))
print(next(
    (img["path"] for img in images if img.get("name") == "qemu-kernel"),
    "",
))
EOF
    )" || fuchsia_die "failed to parse images.json"
    if [ -z "$shim" ]; then
        fuchsia_die "no qemu-kernel (boot shim) in images.json — this build
  cannot be booted directly by QEMU. Build a full product (e.g.
  fx set bringup.x64 && fx build) or point FUCHSIA_OUT at one."
    fi
    FUCHSIA_QEMU_KERNEL="$FUCHSIA_OUT/$shim"
    [ -f "$FUCHSIA_QEMU_KERNEL" ] || fuchsia_die "boot shim not found: $FUCHSIA_QEMU_KERNEL"
}

# Pick a QEMU binary for the guest arch: FUCHSIA_QEMU_BIN override,
# else the Fuchsia tree's own prebuilt (feature-matched to what Fuchsia
# tests against), else the system one. On macOS the prebuilt needs
# /usr/lib on the dylib search path to satisfy its @rpath lookups.
fuchsia_resolve_qemu() {
    local sysbin="qemu-system-x86_64"
    if [ "$FUCHSIA_ARCH" = aarch64 ]; then
        sysbin="qemu-system-aarch64"
    fi
    local prebuilt=""
    local candidate
    for candidate in "$FUCHSIA_ROOT"/prebuilt/third_party/qemu/*/bin/"$sysbin"; do
        if [ -x "$candidate" ]; then
            prebuilt="$candidate"
            break
        fi
    done
    if [ -n "$prebuilt" ]; then
        if [ "$(uname -s)" = Darwin ]; then
            export DYLD_LIBRARY_PATH="/usr/lib${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}"
        fi
        FUCHSIA_QEMU_BIN="${FUCHSIA_QEMU_BIN:-$prebuilt}"
    else
        FUCHSIA_QEMU_BIN="${FUCHSIA_QEMU_BIN:-$(command -v "$sysbin" || true)}"
    fi
    [ -n "$FUCHSIA_QEMU_BIN" ] ||
        fuchsia_die "$sysbin not found; install qemu or set FUCHSIA_QEMU_BIN"
    FUCHSIA_KVM=0
    FUCHSIA_HVF=0
    if [ -w /dev/kvm ]; then
        FUCHSIA_KVM=1
    fi
    if [ "$(uname -s)" = Darwin ] \
       && [ "$(sysctl -n kern.hv_support 2>/dev/null)" = 1 ] \
       && "$FUCHSIA_QEMU_BIN" -accel help 2>/dev/null | grep -q hvf; then
        FUCHSIA_HVF=1
    fi
}

# Random entropy for the kernel CSPRNG (sha256sum on Linux, shasum on macOS).
fuchsia_gen_entropy() {
    if command -v sha256sum >/dev/null 2>&1; then
        FUCHSIA_ENTROPY="$(head -c 32 /dev/urandom | sha256sum | awk '{print $1}')"
    else
        FUCHSIA_ENTROPY="$(head -c 32 /dev/urandom | shasum -a 256 | awk '{print $1}')"
    fi
}

fuchsia_build_cmdline() {
    fuchsia_gen_entropy
    local serial=""
    if [ "$FUCHSIA_ARCH" = x86_64 ]; then
        # kernel.serial=legacy : console on the legacy COM1 ioport.
        # (aarch64's PL011 UART is the console unconditionally.)
        serial="kernel.serial=legacy"
    fi
    # halt-on-panic : don't reboot-loop on kernel panic (CI-friendly)
    FUCHSIA_CMDLINE="$serial kernel.entropy-mixin=$FUCHSIA_ENTROPY kernel.halt-on-panic=true"
}

# Common QEMU arguments. The x86_64 flags mirror
# zircon/scripts/run-zicorn x64 defaults; the aarch64 flags mirror its
# arm64 ones (the virt machine with GICv3, booted via the same
# Linux-boot-protocol shim: -kernel shim, -initrd fuchsia.zbi).
# virt-9.2 + highmem-ecam=off until the kernel supports the high PCIe
# aperture (run-zircon's TODO(fxbug.dev/42131826)).
# Usage: fuchsia_qemu_args
fuchsia_qemu_args() {
    fuchsia_resolve_qemu
    fuchsia_build_cmdline
    FUCHSIA_MEMORY="${FUCHSIA_MEMORY:-8192}"
    # SMP comes from the board definition (single source of truth).
    FUCHSIA_SMP="${FUCHSIA_SMP:-$(get_target_cores "qemu-$FUCHSIA_ARCH")}"
    if [ "$FUCHSIA_ARCH" = aarch64 ]; then
        FUCHSIA_QEMU_ARGS=(
            -machine "virt-9.2,highmem-ecam=off,gic-version=3"
            -m "$FUCHSIA_MEMORY"
            -smp "$FUCHSIA_SMP"
            -kernel "$FUCHSIA_QEMU_KERNEL"
            -initrd "$FUCHSIA_ZBI"
            -no-reboot
        )
        if [ "$FUCHSIA_HVF" = 1 ]; then
            FUCHSIA_QEMU_ARGS+=(-machine accel=hvf -cpu host)
        elif [ "$FUCHSIA_KVM" = 1 ]; then
            FUCHSIA_QEMU_ARGS+=(-enable-kvm -cpu host)
        else
            # Ask for all of the features TCG emulates, including
            # FEAT_RNG for the kernel CSPRNG.
            FUCHSIA_QEMU_ARGS+=(-machine virtualization=true -cpu max)
        fi
    else
        FUCHSIA_QEMU_ARGS=(
            -machine q35,smbios-entry-point-type=32
            -device isa-debug-exit,iobase=0xf4,iosize=0x04
            # Keep SeaBIOS from printing a terminal reset on start.
            -fw_cfg name=etc/sercon-port,string=0
            -m "$FUCHSIA_MEMORY"
            -smp "$FUCHSIA_SMP"
            -kernel "$FUCHSIA_QEMU_KERNEL"
            -initrd "$FUCHSIA_ZBI"
            -no-reboot
        )
        if [ "$FUCHSIA_KVM" = 1 ]; then
            FUCHSIA_QEMU_ARGS+=(-enable-kvm -cpu host,migratable=no,+invtsc)
        else
            FUCHSIA_QEMU_ARGS+=(-cpu Skylake-Client,-check)
        fi
    fi
}

# CI trigger marker (runs did not start for c36ce499)

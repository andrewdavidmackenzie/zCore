#!/usr/bin/env bash
# Detect and echo the best available QEMU acceleration flag.
# Source or call: QEMU_ACCEL=$(tools/scripts/qemu-accel.sh <arch>)
#
# Priority per arch:
#   aarch64 (macOS): hvf → tcg
#   aarch64 (Linux): kvm (aarch64 host only — TCG on x86 hosts) → tcg
#   x86_64  (Linux): kvm → tcg
#   riscv64:         tcg (no kvm support in QEMU for riscv guests yet)
#
# Env override: QEMU_ACCEL=none to force TCG (timing-sensitive lanes).

set -euo pipefail

# Args: <arch> [virtual-timer]
#   virtual-timer — the caller's board uses timer=virtual (the gicv3
#   board), i.e. the board is HVF-compatible on macOS. Without it,
#   Darwin/aarch64 stays on TCG unless QEMU_ACCEL=hvf is forced.
ARCH="${1:?Usage: $0 <arch> [virtual-timer]}"
VIRTUAL_TIMER="${2:-}"
OS="$(uname -s)"
# Always initialize: sourced consumers run under this file's `set -u`,
# and the early-return and TCG paths below must not leave it unset.
QEMU_ACCEL_CPU=""

# Print the acceleration mode clearly (CI visibility): KVM is ~10-30x
# faster than TCG; a lane's wall time is dominated by which one QEMU
# got. Sourced scripts get QEMU_ACCEL/QEMU_ACCEL_CPU; the banner goes
# to stderr so it never pollutes command substitution.
accel_banner() {
    if [ "${QEMU_ACCEL:-}" = "-accel kvm" ]; then
        echo "ACCELERATION: KVM ($(uname -m) host, $(nproc) CPUs)" >&2
    elif [ "${QEMU_ACCEL:-}" = "-accel hvf" ]; then
        echo "ACCELERATION: HVF ($(uname -m) host)" >&2
    else
        echo "ACCELERATION: TCG (no hardware virtualization — expect 10-30x slowdown)" >&2
    fi
}

if [ "${QEMU_ACCEL:-}" = "none" ]; then
    QEMU_ACCEL="-accel tcg"
    # Work both sourced (return) and executed (exit).
    (return 0 2>/dev/null) && return 0 || exit 0
fi

case "$OS:$ARCH" in
  Darwin:aarch64)
    # HVF hides EL2 and traps the physical timer (msr CNTP_CVAL_EL0 →
    # Unsupported trap storm). Only boards that use timer=virtual (the
    # gicv3 board, or any board whose cmdline includes it) can
    # accelerate. #1094: callers on a known-good board pass
    # "virtual-timer" as the second arg — HVF is then auto-selected.
    # QEMU_ACCEL=none still forces TCG for timing-sensitive lanes
    # (handled by the early return above).
    #
    # The case label is the GUEST arch: HVF only accelerates
    # same-arch guests, so an Intel Mac (x86_64 host) running an
    # aarch64 guest must stay on TCG. Only an explicit QEMU_ACCEL=hvf
    # overrides that (#1119 review).
    if [ "${QEMU_ACCEL:-}" = "hvf" ]; then
        QEMU_ACCEL_CPU="host"
        QEMU_ACCEL="-accel hvf"
    elif [ "$(uname -m)" = "arm64" ] && [ "$VIRTUAL_TIMER" = "virtual-timer" ]; then
        QEMU_ACCEL_CPU="host"
        QEMU_ACCEL="-accel hvf"
    else
        QEMU_ACCEL="-accel tcg"
    fi
    ;;
  Linux:aarch64)
    # KVM only works for aarch64 guests on aarch64 hosts.
    if [ -e /dev/kvm ] && [ "$(uname -m)" = "aarch64" ] && [ -w /dev/kvm ]; then
        QEMU_ACCEL_CPU="host"
        QEMU_ACCEL="-accel kvm"
    else
        QEMU_ACCEL="-accel tcg"
    fi
    ;;
  Linux:x86_64)
    # #1101 review: KVM cannot execute a foreign-architecture guest —
    # only select it when the HOST is x86_64 too (an aarch64 Linux
    # host with /dev/kvm must keep x86_64 guests on TCG).
    if [ -e /dev/kvm ] && [ -w /dev/kvm ] && [ "$(uname -m)" = "x86_64" ]; then
        QEMU_ACCEL_CPU="host"
        QEMU_ACCEL="-accel kvm"
    else
        QEMU_ACCEL="-accel tcg"
    fi
    ;;
  *)
    QEMU_ACCEL="-accel tcg"
    ;;
esac

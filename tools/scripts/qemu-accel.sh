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

ARCH="${1:?Usage: $0 <arch>}"
OS="$(uname -s)"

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
    return 0
fi

case "$OS:$ARCH" in
  Darwin:aarch64)
    # HVF hides EL2 and traps the physical timer (msr CNTP_CVAL_EL0 →
    # Unsupported trap storm). Only boards that use timer=virtual (the
    # gicv3 board, or any board whose cmdline includes it) can
    # accelerate; the default GICv2 board cannot yet. Force with
    # QEMU_ACCEL=hvf for known-good boards.
    if [ "${QEMU_ACCEL:-}" = "hvf" ]; then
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
    if [ -e /dev/kvm ] && [ -w /dev/kvm ]; then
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

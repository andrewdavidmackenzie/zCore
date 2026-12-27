#!/usr/bin/env bash
# #1108: shared aarch64 QEMU machine + acceleration derivation.
#
# Sourced by the aarch64 lanes' scripts (rust-tests-qemu, petal-tests,
# libc-test, zircon-boot-test, busybox-test). Mirrors the core-tests
# Makefile pattern from #1107:
#
#   - -machine follows the board (the gicv3 board needs
#     gic-version=3; the GICv2 board must not get it)
#   - qemu-accel.sh picks HVF (virtual-timer boards) / KVM / MTTCG
#     with a hosted-runner-safe fallback to plain TCG
#
# Usage: set_qemu_aarch64_args <arch> <board> <repo-root>
# Sets:  AARCH64_MACHINE, QEMU_ACCEL, QEMU_ACCEL_CPU
#
# The accel banner (stderr) from qemu-accel.sh passes through so the
# lane log always names the acceleration it got.

# shellcheck shell=bash

set_qemu_aarch64_args() {
  local arch="$1" board="$2" root="$3"
  # QEMU_ACCEL is BOTH qemu-accel.sh's override env var and this
  # helper's output variable, and lanes call this helper once per
  # test in a loop. Two hazards, one fix:
  #
  #  1. Assigning a variable that came in from the environment keeps
  #     it exported, so the default assignment below would leak
  #     "-accel tcg" into the qemu-accel.sh subshell and destroy the
  #     caller's QEMU_ACCEL=none override.
  #  2. After the first call, QEMU_ACCEL holds this helper's OUTPUT
  #     (flag form "-accel tcg"), which must never be mistaken for
  #     an override on a later call.
  #
  # So: sniff only the documented override VALUES (bare none/hvf/kvm
  # — the output is always flag-form) and persist the result in a
  # dedicated variable that survives the output assignment.
  if [ -z "${_QEMU_ACCEL_OVERRIDE:-}" ]; then
    case "${QEMU_ACCEL:-}" in
      none | hvf | kvm) _QEMU_ACCEL_OVERRIDE="${QEMU_ACCEL:-}" ;;
    esac
  fi
  local accel_override="${_QEMU_ACCEL_OVERRIDE:-}"
  AARCH64_MACHINE="virt,highmem-ecam=off"
  QEMU_ACCEL="-accel tcg"
  QEMU_ACCEL_CPU=""
  [ "$arch" = aarch64 ] || return 0

  # -machine from the board toml (the single source of truth, same
  # rule as -smp). QEMU's virt default is GICv2 — only the board's
  # machine line opts into gic-version=3.
  if [ -f "$root/configs/boards/${board}.toml" ]; then
    local m
    m=$(sed -n 's/^machine = "\(.*\)"/\1/p' "$root/configs/boards/${board}.toml" | head -1)
    [ -n "$m" ] && AARCH64_MACHINE="$m"
  fi

  if [ -f "$root/tools/scripts/qemu-accel.sh" ]; then
    # Virtual-timer boards (gicv3) auto-select HVF on arm64 macOS and
    # KVM on Linux; QEMU_ACCEL=none forces plain TCG for
    # timing-sensitive lanes. #1108 constraint: GICv2-board kernels
    # CANNOT run accelerated (gic-400 driver + physical timer), so
    # without an explicit override a non-virtual-timer board forces
    # TCG — otherwise a KVM-capable arm64 Linux host would
    # auto-select KVM for them and fail at boot (#1119 review).
    # accel_banner writes to stderr (visible in the lane log); the
    # values are captured from stdout.
    # The checkout path is passed as a positional argument — never
    # interpolated — so paths containing apostrophes stay valid
    # (#1119 review).
    local vt=""
    [ "$board" = qemu-aarch64-gicv3 ] && vt=virtual-timer
    local accel="$accel_override"
    if [ -z "$accel" ] && [ -z "$vt" ]; then
      accel=none
    fi
    local vals
    vals=$(ARCH="$arch" QEMU_ACCEL="$accel" bash -c '
      source "$1/tools/scripts/qemu-accel.sh" "$2" "$3" 2>/dev/null
      accel_banner
      printf "%s\n%s\n" "$QEMU_ACCEL" "${QEMU_ACCEL_CPU:-}"
    ' qemu-aarch64-args "$root" "$arch" "$vt")
    QEMU_ACCEL=$(sed -n 1p <<<"$vals")
    QEMU_ACCEL_CPU=$(sed -n 2p <<<"$vals")
    [ -n "$QEMU_ACCEL" ] || QEMU_ACCEL="-accel tcg"
  fi
}

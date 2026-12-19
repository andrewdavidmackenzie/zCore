#!/usr/bin/env bash
# Install CI packages via apt, but only the ones that are missing.
#
# GitHub-hosted runners are fresh VMs: every check fails, so this runs the
# same `apt-get update && apt-get install -y <pkgs>` the workflows always
# ran. Self-hosted runners persist and have no passwordless sudo: when a
# package's tools are already on the machine (checked by a per-package
# probe below), the install is skipped entirely so no sudo is needed.
#
# A package without a probe is always installed — never guess that an
# unmapped package is present.
set -euo pipefail

# Probe: what binary/file proves this package is installed?
probe() {
    case "$1" in
        qemu-system-x86)  command -v qemu-system-x86_64 >/dev/null ;;
        qemu-system-arm)  command -v qemu-system-aarch64 >/dev/null ;;
        qemu-system-misc) command -v qemu-system-riscv64 >/dev/null ;;
        qemu-system-riscv) command -v qemu-system-riscv64 >/dev/null ;;
        qemu-utils)       command -v qemu-img >/dev/null ;;
        # find-ovmf.sh and fuchsia-zcore-test.sh accept either file.
        ovmf)             [ -f /usr/share/OVMF/OVMF_CODE.fd ] ||
                          [ -f /usr/share/OVMF/OVMF_CODE_4M.fd ] ;;
        wget)             command -v wget >/dev/null ;;
        *)                return 1 ;;
    esac
}

missing=()
for pkg in "$@"; do
    if ! probe "$pkg"; then
        missing+=("$pkg")
    fi
done

if [ "${#missing[@]}" -eq 0 ]; then
    echo "ci-apt: all packages present ($*); skipping apt (no sudo needed)"
    exit 0
fi

echo "ci-apt: installing: ${missing[*]}"
# In job containers there is no sudo (the job runs as root); bare
# runners need it.
if [ "$(id -u)" = 0 ]; then
    apt-get update
    apt-get install -y "${missing[@]}"
else
    sudo apt-get update
    sudo apt-get install -y "${missing[@]}"
fi

#!/usr/bin/env bash
# Find OVMF UEFI firmware for x86_64 QEMU.
# Source this script or call find_ovmf() to get the path.

find_ovmf() {
    for candidate in \
        /opt/homebrew/Cellar/qemu/*/share/qemu/edk2-x86_64-code.fd \
        /usr/share/OVMF/OVMF_CODE.fd \
        /usr/share/OVMF/OVMF_CODE_4M.fd \
        /usr/share/ovmf/OVMF.fd \
        /usr/share/edk2/x64/OVMF_CODE.fd \
        /usr/share/qemu/edk2-x86_64-code.fd \
        /usr/share/edk2-ovmf/OVMF_CODE.fd; do
        if [ -f "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    # Last resort: search common locations
    local found
    found=$(find /usr/share -name "OVMF_CODE*.fd" -o -name "OVMF.fd" -o -name "edk2-x86_64-code.fd" 2>/dev/null | head -1)
    if [ -n "$found" ]; then
        echo "$found"
        return 0
    fi
    echo "ERROR: OVMF UEFI firmware not found. Install qemu or ovmf package." >&2
    return 1
}

# Find a split OVMF firmware PAIR (CODE + VARS), like
# fuchsia-zcore-test.sh boots with. Pairing the CODE image with a
# writable VARS pflash drive matches the invocation the Fuchsia Test
# lane proves boots reliably in CI; a bare read-only CODE drive is an
# untested firmware state on the CI container (Ubuntu ovmf ships only
# the 4M split pair), and OVMF's variable services have no varstore
# to write to. Callers wanting the proven-good configuration should
# copy the VARS file somewhere writable and attach it as a second
# pflash drive (see fuchsia-zcore-test.sh / fuchsia-shell-matrix.sh).
#
# Prints "<code> <vars>" when a pair exists, "<code>" for a split CODE
# with no VARS found, or nothing when no split CODE exists. Callers
# must copy the VARS file somewhere writable and attach it as a
# second pflash drive (see fuchsia-zcore-test.sh /
# fuchsia-shell-matrix.sh).
find_ovmf_split() {
    for code in \
        /usr/share/OVMF/OVMF_CODE_4M.fd \
        /usr/share/OVMF/OVMF_CODE.fd \
        /usr/share/edk2/x64/OVMF_CODE.fd \
        /usr/share/edk2-ovmf/OVMF_CODE.fd \
        /usr/share/qemu/edk2-x86_64-code.fd \
        /opt/homebrew/share/qemu/edk2-x86_64-code.fd; do
        if [ -f "$code" ]; then
            dir="$(dirname "$code")"
            for base in OVMF_VARS_4M.fd OVMF_VARS.fd edk2-x86_64-vars.fd; do
                if [ -f "$dir/$base" ]; then
                    echo "$code $dir/$base"
                    return 0
                fi
            done
            # Homebrew's edk2 images live in separate dirs.
            if [ -f "$dir/edk2-x86_64-vars.fd" ]; then
                echo "$code $dir/edk2-x86_64-vars.fd"
                return 0
            fi
            echo "$code"
            return 0
        fi
    done
    return 1
}

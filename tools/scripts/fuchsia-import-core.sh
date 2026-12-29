#!/usr/bin/env bash
#
# Import the *core* product's system image artifacts into zCore's
# prebuilt/ tree (issue #523 phase D2).
#
# The bringup import (`make fuchsia-import`, tools/scripts/
# fuchsia-import.sh) snapshots the ZBI/userboot/vDSO needed to boot
# Fuchsia's userspace. The core product additionally ships a **system
# image** (an fxfs volume carrying the package blobs) that fshost mounts
# and pkg-cache reads. zCore's D2 boot attaches that image as a block
# device, so it must be snapshotted too.
#
# Source (built in $FUCHSIA_ROOT, e.g. ../fuchsia):
#   out/core.x64-balanced/obj/products/core/product_bundle.x64/
#       product_bundle/system_a/fuchsia.zbi
#       product_bundle/system_a/fxfs.sparse.blk
#
# Destination:
#   prebuilt/fuchsia/<arch>/core/fuchsia.zbi
#   prebuilt/fuchsia/<arch>/core/fxfs.sparse.blk
#   prebuilt/fuchsia/<arch>/core/PROVENANCE.md   (rev + sha256)
#
# Build the source with:
#   (cd ../fuchsia && scripts/bootstrap.sh)
#   (cd ../fuchsia && fx set core.x64 --release && fx build)
# (`make fuchsia-bootstrap` runs the bootstrap step.)
#
# Usage: tools/scripts/fuchsia-import-core.sh [arch] [product]
#   arch:    x86_64 (default) — the prebuilt/fuchsia/<arch>/ subdir.
#   product: core (default) | terminal | workbench — which product bundle
#            to import. `workbench` is built as `workbench_eng.x64`.
#            Both ship a ZBI + an fxfs system image, so both use this
#            importer; the destination is prebuilt/fuchsia/<arch>/<product>/.
#
# Exit code 0 = artifacts imported
# Exit code 1 = missing build/artifacts or copy failure

set -euo pipefail

# Remember an explicit override: sourcing fuchsia-env.sh fills
# FUCHSIA_CORE_OUT with an x86_64 default, which must not override the
# arch requested on the command line.
EXPLICIT_CORE_OUT="${FUCHSIA_CORE_OUT:-}"
source "$(dirname "$0")/fuchsia-env.sh"

ARCH="${1:-x86_64}"
KIND="${2:-core}"
case "$KIND" in
    core|terminal|workbench) ;;
    *)
        echo "fuchsia-import-core: unknown product '$KIND' (core|terminal|workbench)" >&2
        exit 1
        ;;
esac
case "$ARCH" in
    x86_64)
        SPELL=x64
        if [ "$KIND" = workbench ]; then
            PRODUCT=workbench_eng.x64
        else
            PRODUCT="$KIND.x64"
        fi
        ;;
    aarch64)
        SPELL=arm64
        # The QEMU board is what the D2/arm64 lane builds.
        if [ "$KIND" = core ]; then
            PRODUCT=core.qemu-arm64
        else
            PRODUCT="$KIND.qemu-arm64"
        fi
        ;;
    *)
        echo "fuchsia-import-core: unknown arch '$ARCH'" >&2
        exit 1
        ;;
esac
if [ -n "$EXPLICIT_CORE_OUT" ]; then
    OUT="$EXPLICIT_CORE_OUT"
elif [ "$ARCH" = aarch64 ]; then
    OUT="$(fuchsia_pick_out "$KIND.qemu-$SPELL")"
    [ -d "$OUT" ] || OUT="$(fuchsia_pick_out "$KIND.$SPELL")"
else
    OUT="$(fuchsia_pick_out "$KIND.$SPELL")"
fi

if [ ! -d "$OUT" ]; then
    echo "fuchsia-import-core: no $KIND build at $OUT" >&2
    echo "  build it first:" >&2
    echo "    (cd $FUCHSIA_ROOT && scripts/bootstrap.sh)" >&2
    echo "    (cd $FUCHSIA_ROOT && fx set $PRODUCT --release && fx build)" >&2
    exit 1
fi

# Locate the product bundle's system_a directory. The bundle path carries
# the target name (product_bundle.x64), so discover it rather than
# hard-coding.
SYSTEM_A="$(find "$OUT/obj/products" -path '*product_bundle*/system_a' -type d 2>/dev/null | head -1)"
if [ -z "$SYSTEM_A" ]; then
    echo "fuchsia-import-core: no product_bundle/*/system_a under $OUT/obj/products" >&2
    exit 1
fi
ZBI="$SYSTEM_A/fuchsia.zbi"
FXFS="$SYSTEM_A/fxfs.sparse.blk"
for f in "$ZBI" "$FXFS"; do
    [ -f "$f" ] || { echo "fuchsia-import-core: missing $f" >&2; exit 1; }
done

DEST="$ZCORE_ROOT/prebuilt/fuchsia/$ARCH/$KIND"
echo "fuchsia-import-core: source=$SYSTEM_A"
echo "fuchsia-import-core: dest=$DEST"

REV=""
if git -C "$FUCHSIA_ROOT" rev-parse --git-dir >/dev/null 2>&1; then
    REV="$(git -C "$FUCHSIA_ROOT" log -1 --format='%H (%cd %s)' --date=short)"
fi

# Stage on the DESTINATION filesystem, then swap directories, so a
# failure (e.g. ENOSPC during the 135 MB image copy) leaves the previous
# bundle intact instead of publishing a new zbi with a truncated image.
DEST_PARENT="$(dirname "$DEST")"
mkdir -p "$DEST_PARENT"
STAGE="$DEST_PARENT/.staging.$$"
OLD="$DEST_PARENT/.previous.$$"
rm -rf "$STAGE" "$OLD"
mkdir -p "$STAGE"
cleanup() {
    rm -rf "$STAGE"
    # If the swap started but did not finish, put the old bundle back.
    if [ -d "$OLD" ] && [ ! -d "$DEST" ]; then
        mv "$OLD" "$DEST"
    fi
    rm -rf "$OLD"
}
trap cleanup EXIT
cp -f "$ZBI" "$STAGE/fuchsia.zbi"
cp -f "$FXFS" "$STAGE/fxfs.sparse.blk"

{
    echo "# $KIND product system image (issue #523 phase D2)"
    echo
    echo "Imported by \`make fuchsia-import-$KIND\` from \`$SYSTEM_A\`."
    echo
    if [ -n "$REV" ]; then
        echo "- Fuchsia revision: $REV"
    fi
    echo
    echo '| artifact | bytes | sha256 |'
    echo '|---|---|---|'
    for f in fuchsia.zbi fxfs.sparse.blk; do
        # POSIX byte count (GNU stat -f means "filesystem status"; BSD
        # stat has no -c). wc -c works on both without extra tools.
        bytes="$(wc -c < "$STAGE/$f" | tr -d ' ')"
        # macOS ships shasum, not sha256sum.
        if command -v sha256sum >/dev/null 2>&1; then
            sha="$(sha256sum "$STAGE/$f" | cut -d' ' -f1)"
        else
            sha="$(shasum -a 256 "$STAGE/$f" | cut -d' ' -f1)"
        fi
        echo "| $f | $bytes | $sha |"
    done
} > "$STAGE/PROVENANCE.md"

# Publish atomically: previous bundle aside, staged bundle in, then drop
# the previous one (the EXIT trap restores it if the swap fails).
if [ -d "$DEST" ]; then
    mv "$DEST" "$OLD"
fi
if ! mv "$STAGE" "$DEST"; then
    echo "fuchsia-import-core: failed to publish $DEST" >&2
    exit 1
fi
rm -rf "$OLD"
echo "fuchsia-import-core: imported $(du -sh "$DEST" | cut -f1) into $DEST"

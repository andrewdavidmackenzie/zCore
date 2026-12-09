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
# Usage: tools/scripts/fuchsia-import-core.sh [arch]
#   arch: x86_64 (default) — the prebuilt/fuchsia/<arch>/ subdir.
#
# Exit code 0 = artifacts imported
# Exit code 1 = missing build/artifacts or copy failure

set -euo pipefail

source "$(dirname "$0")/fuchsia-env.sh"

ARCH="${1:-x86_64}"
case "$ARCH" in
    x86_64) PRODUCT_DIR="core.x64-balanced"; PRODUCT="core.x64" ;;
    aarch64) PRODUCT_DIR="core.qemu-arm64-balanced"; PRODUCT="core.qemu-arm64" ;;
    *) echo "fuchsia-import-core: unknown arch '$ARCH'" >&2; exit 1 ;;
esac
OUT="${FUCHSIA_CORE_OUT:-$FUCHSIA_ROOT/out/$PRODUCT_DIR}"

if [ ! -d "$OUT" ]; then
    echo "fuchsia-import-core: no core build at $OUT" >&2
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

DEST="$ZCORE_ROOT/prebuilt/fuchsia/$ARCH/core"
echo "fuchsia-import-core: source=$SYSTEM_A"
echo "fuchsia-import-core: dest=$DEST"

REV=""
if git -C "$FUCHSIA_ROOT" rev-parse --git-dir >/dev/null 2>&1; then
    REV="$(git -C "$FUCHSIA_ROOT" log -1 --format='%H (%cd %s)' --date=short)"
fi

# Stage everything, then move into place only when complete.
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
cp -f "$ZBI" "$STAGE/fuchsia.zbi"
cp -f "$FXFS" "$STAGE/fxfs.sparse.blk"

{
    echo "# Core product system image (issue #523 phase D2)"
    echo
    echo "Imported by \`make fuchsia-import-core\` from \`$SYSTEM_A\`."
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

mkdir -p "$DEST"
mv -f "$STAGE/fuchsia.zbi" "$DEST/fuchsia.zbi"
mv -f "$STAGE/fxfs.sparse.blk" "$DEST/fxfs.sparse.blk"
mv -f "$STAGE/PROVENANCE.md" "$DEST/PROVENANCE.md"
echo "fuchsia-import-core: imported $(du -sh "$DEST" | cut -f1) into $DEST"

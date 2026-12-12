#!/usr/bin/env bash
#
# Import the *terminal* product's system image into zCore's prebuilt/
# tree (issue #523 phase D2: "core/terminal products"). Same artifact
# shape as core (ZBI + fxfs system image), so this is the core importer
# with the product selected.
#
# Source: $FUCHSIA_ROOT/out/terminal.<spell>/obj/products/terminal/
#         product_bundle.<spell>/product_bundle/system_a/{fuchsia.zbi,fxfs.sparse.blk}
# Destination:
#   prebuilt/fuchsia/<arch>/terminal/{fuchsia.zbi,fxfs.sparse.blk,PROVENANCE.md}
#
# Build with: (cd ../fuchsia && fx set terminal.x64 --release && fx build)
#
# Usage: tools/scripts/fuchsia-import-terminal.sh [arch]
exec "$(dirname "$0")/fuchsia-import-core.sh" "${1:-x86_64}" terminal

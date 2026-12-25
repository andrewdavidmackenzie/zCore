#!/usr/bin/env bash
# Patch the Homebrew musl-cross formula to fetch config.sub from a
# GitHub mirror instead of git.savannah.gnu.org.
#
# Why: the formula pins
#   https://git.savannah.gnu.org/gitweb/?p=config.git;a=blob_plain;f=config.sub;hb=3d5db9ebe860
# That host is unreachable from GitHub's macOS runners (TCP connect
# timeouts), and the URL has also rotted upstream (it redirects to a
# host that returns 502/404). The mirror below is the same config.git
# commit 3d5db9ebe860; its content is byte-identical to the formula's
# pinned sha256, so only the URL needs changing.
set -euo pipefail

SAVANNAH_URL='https://git.savannah.gnu.org/gitweb/?p=config.git;a=blob_plain;f=config.sub;hb=3d5db9ebe860'
MIRROR_URL='https://raw.githubusercontent.com/gnu-mirror-unofficial/config/3d5db9ebe860/config.sub'
EXPECTED_SHA='75d5d255a2a273b6e651f82eecfabf6cbcd8eaeae70e86b417384c8f4a58d8d3'

# Ensure CA bundle is fresh for ftpmirror.gnu.org fetches (curl
# verification failures are a known macOS runner flake for
# musl-cross 0.9.11). Best-effort — failures surface later in the
# install step with full context.
brew list ca-certificates >/dev/null 2>&1 || brew install ca-certificates || true
brew reinstall ca-certificates >/dev/null 2>&1 || true

# Retry the tap: the clone flakes on GitHub's hosted macOS runners,
# and the old `|| true` silenced the error so cold runners died 50s
# into the lane with "formula not found". Visible errors + backoff.
# The tap's layout has varied over time: the formula lived at the
# tap root, then moved under Formula/. Probe both on every attempt.
FORMULA=""
for attempt in 1 2 3 4 5; do
    if brew tap FiloSottile/musl-cross; then
        TAP_DIR="$(brew --repo FiloSottile/musl-cross)"
        for cand in "$TAP_DIR/musl-cross.rb" "$TAP_DIR/Formula/musl-cross.rb"; do
            if [ -f "$cand" ]; then
                FORMULA="$cand"
                break
            fi
        done
        if [ -n "$FORMULA" ]; then
            break
        fi
        echo "patch-musl-cross: tap present but formula missing (attempt ${attempt})" >&2
    else
        echo "patch-musl-cross: brew tap attempt ${attempt} failed; retrying" >&2
    fi
    sleep $((attempt * 10))
done

if [ -z "$FORMULA" ]; then
    # Tolerable on the cache-hit path: the toolchain was restored
    # from the actions cache and no build runs here. A cache-miss
    # build fails loudly in the install step instead.
    echo "patch-musl-cross: formula unavailable after 5 tap attempts — skipping (no-op if the toolchain came from cache)" >&2
    exit 0
fi

FORMULA="$FORMULA" SAVANNAH_URL="$SAVANNAH_URL" MIRROR_URL="$MIRROR_URL" \
python3 - <<'PY'
import os
import pathlib
import sys

path = pathlib.Path(os.environ["FORMULA"])
old = os.environ["SAVANNAH_URL"]
new = os.environ["MIRROR_URL"]
text = path.read_text()
if old in text:
    path.write_text(text.replace(old, new))
    print(f"patch-musl-cross: rewrote config.sub URL to {new}")
elif new in text:
    print("patch-musl-cross: config.sub URL already patched")
else:
    sys.exit("patch-musl-cross: could not find the config.sub URL in the formula")
PY

# The mirror must serve exactly the content the formula pins.
actual_sha="$(curl -fsSL "$MIRROR_URL" | shasum -a 256 | awk '{print $1}')"
if [ "$actual_sha" != "$EXPECTED_SHA" ]; then
    echo "patch-musl-cross: mirror sha256 $actual_sha != $EXPECTED_SHA" >&2
    exit 1
fi
if ! grep -qF "sha256 \"$EXPECTED_SHA\"" "$FORMULA"; then
    echo "patch-musl-cross: formula does not pin the expected sha256" >&2
    exit 1
fi
echo "patch-musl-cross: config.sub mirror verified ($EXPECTED_SHA)"

# Also rewrite the big tarball URLs away from ftgmirror.gnu.org.
# Why: ftgmirror.gnu.org redirects to a per-request CDN edge
# (frequently mirrors.kernel.org), which from GitHub's macOS runners
# has had repeated SSL verification failures and connection resets —
# 5 lane failures in one day (Bare-metal macOS + kernel-headers
# fallback). ftp.gnu.org is the same content from the GNU project's
# own server, no redirect hop.
FTPMIRROR_OLD='https://ftpmirror.gnu.org/gnu/'
FTPMIRROR_NEW='https://ftp.gnu.org/gnu/'
FORMULA="$FORMULA" FTPMIRROR_OLD="$FTPMIRROR_OLD" FTPMIRROR_NEW="$FTPMIRROR_NEW" \
python3 - <<'PY'
import os
import pathlib

path = pathlib.Path(os.environ["FORMULA"])
old = os.environ["FTPMIRROR_OLD"]
new = os.environ["FTPMIRROR_NEW"]
text = path.read_text()
count = text.count(old)
if count > 0:
    path.write_text(text.replace(old, new))
    print(f"patch-musl-cross: rewrote {count} ftgmirror.gnu.org URL(s) to ftp.gnu.org")
else:
    print("patch-musl-cross: ftgmirror URLs already patched (or absent)")
PY

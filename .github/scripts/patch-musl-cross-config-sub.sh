#!/usr/bin/env bash
# Patch the Homebrew musl-cross formula for CI.
#
# 1. Fetch config.sub from a GitHub mirror instead of git.savannah.gnu.org.
#    The formula pins
#      https://git.savannah.gnu.org/gitweb/?p=config.git;a=blob_plain;f=config.sub;hb=3d5db9ebe860
#    That host is unreachable from GitHub's macOS runners (TCP connect
#    timeouts), and the URL has also rotted upstream (it redirects to a
#    host that returns 502/404). The mirror below is the same config.git
#    commit 3d5db9ebe860; its content is byte-identical to the formula's
#    pinned sha256, so only the URL needs changing.
#
# 2. Move the binutils-2.44 patch out of Homebrew's `patch do` phase and
#    into `install`, because that phase fails on hosted macOS runners with
#      Errno::EEXIST: File exists @ dir_s_mkdir - .../var/homebrew/locks
#    The patch URL and sha256 are unchanged.
set -euo pipefail

# Keep the tap checkout stable: Homebrew must not reset our formula edits.
export HOMEBREW_NO_AUTO_UPDATE=1

SAVANNAH_URL='https://git.savannah.gnu.org/gitweb/?p=config.git;a=blob_plain;f=config.sub;hb=3d5db9ebe860'
MIRROR_URL='https://raw.githubusercontent.com/gnu-mirror-unofficial/config/3d5db9ebe860/config.sub'
EXPECTED_SHA='75d5d255a2a273b6e651f82eecfabf6cbcd8eaeae70e86b417384c8f4a58d8d3'

brew tap FiloSottile/musl-cross >/dev/null 2>&1 || true

FORMULA="$(brew --repo FiloSottile/musl-cross)/musl-cross.rb"
if [ ! -f "$FORMULA" ]; then
    echo "patch-musl-cross: formula not found at $FORMULA" >&2
    exit 1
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

# --- Pull the musl release tarball from a Debian mirror ---
#
# musl.libc.org (the formula's musl resource URL) suffers extended
# outages — observed Dec 17 2026: connection failures from both GitHub's
# macOS runners and local hosts, breaking fresh musl-cross installs.
# Debian's pool serves the byte-identical upstream release tarball
# (verified below against the formula's pinned sha256), so only the URL
# changes.
MUSL_ORIG_URL='https://musl.libc.org/releases/musl-1.2.5.tar.gz'
MUSL_MIRROR_URL='https://deb.debian.org/debian/pool/main/m/musl/musl_1.2.5.orig.tar.gz'
MUSL_SHA='a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4'

FORMULA="$FORMULA" MUSL_ORIG_URL="$MUSL_ORIG_URL" MUSL_MIRROR_URL="$MUSL_MIRROR_URL" \
python3 - <<'PY'
import os
import pathlib
import sys

path = pathlib.Path(os.environ["FORMULA"])
old = os.environ["MUSL_ORIG_URL"]
new = os.environ["MUSL_MIRROR_URL"]
text = path.read_text()
if old in text:
    path.write_text(text.replace(old, new))
    print(f"patch-musl-cross: rewrote musl tarball URL to {new}")
elif new in text:
    print("patch-musl-cross: musl tarball URL already patched")
else:
    sys.exit("patch-musl-cross: could not find the musl tarball URL in the formula")
PY

actual_musl_sha="$(curl -fsSL "$MUSL_MIRROR_URL" | shasum -a 256 | awk '{print $1}')"
if [ "$actual_musl_sha" != "$MUSL_SHA" ]; then
    echo "patch-musl-cross: musl mirror sha256 $actual_musl_sha != $MUSL_SHA" >&2
    exit 1
fi
if ! grep -qF "sha256 \"$MUSL_SHA\"" "$FORMULA"; then
    echo "patch-musl-cross: formula does not pin the expected musl sha256" >&2
    exit 1
fi
echo "patch-musl-cross: musl tarball mirror verified ($MUSL_SHA)"

# --- Route GNU project tarballs around the ftpmirror redirector ---
#
# ftpmirror.gnu.org is a redirector that picks a random mirror per
# request; some targets are broken in ways that fail curl's TLS
# verification (observed Dec 17 2026 on the macOS runners: binutils
# and gcc downloads failing "curl failed to verify the legitimacy of
# the server"). Point the six GNU resources at kernel.org's mirror
# directly. The formula's pinned sha256s verify each resource at
# install time, so any host serving identical bytes is fine.
GNU_ORIG_PREFIX='https://ftpmirror.gnu.org/gnu/'
GNU_MIRROR_PREFIX='https://mirrors.kernel.org/gnu/'

FORMULA="$FORMULA" GNU_ORIG_PREFIX="$GNU_ORIG_PREFIX" GNU_MIRROR_PREFIX="$GNU_MIRROR_PREFIX" \
python3 - <<'PY'
import os
import pathlib
import sys

path = pathlib.Path(os.environ["FORMULA"])
old = os.environ["GNU_ORIG_PREFIX"]
new = os.environ["GNU_MIRROR_PREFIX"]
text = path.read_text()
count = text.count(old)
if count:
    path.write_text(text.replace(old, new))
    print(f"patch-musl-cross: rewrote {count} GNU tarball URLs to {new}")
else:
    if new in text:
        print("patch-musl-cross: GNU tarball URLs already patched")
    else:
        sys.exit("patch-musl-cross: could not find ftpmirror.gnu.org URLs in the formula")
PY

# --- Work around Homebrew's formula-patch phase on hosted macOS runners ---
#
# Homebrew 7 on GitHub's macOS runners aborts while applying the formula's
# binutils patch:
#
#   Errno::EEXIST: File exists @ dir_s_mkdir - /opt/homebrew/var/homebrew/locks
#
# That happens inside Homebrew's patch machinery, before `install` runs, and is
# not fixed by clearing the lock directory. Declare the same patch as an
# ordinary resource and apply it at the start of `install` with plain patch(1).
# URL and sha256 are unchanged.
PATCH_URL='https://github.com/richfelker/musl-cross-make/commit/83b03366.patch?full_index=1'
PATCH_SHA='cb89de12c43d2fedf6cba2ad92505e3e2a609cc8339fb08700c90b1103963b33'

FORMULA="$FORMULA" PATCH_URL="$PATCH_URL" PATCH_SHA="$PATCH_SHA" \
python3 - <<'PY'
import os
import pathlib
import re
import sys

path = pathlib.Path(os.environ["FORMULA"])
url = os.environ["PATCH_URL"]
sha = os.environ["PATCH_SHA"]
text = path.read_text()
marker = "CI workaround: apply the formula patch in install"

if marker in text:
    print("patch-musl-cross: formula patch already moved into install")
    sys.exit(0)

block = re.compile(
    r"\n  patch do # add hash and forward-ported patches for binutils 2\.44\n"
    r".*?\n  end\n",
    re.S,
)
resource = (
    '\n  resource "binutils-2.44-patch" do\n'
    f'    url "{url}"\n'
    f'    sha256 "{sha}"\n'
    '  end\n'
)
new, count = block.subn(lambda _: resource, text, count=1)
if count != 1:
    sys.exit("patch-musl-cross: could not find the binutils patch block")
if "  def install\n" not in new:
    sys.exit("patch-musl-cross: could not find def install")

manual = (
    "  def install\n"
    f"    # {marker} because Homebrew's patch phase fails on hosted macOS runners.\n"
    '    system "patch", "-p1", "-N", "-i", resource("binutils-2.44-patch").fetch\n'
)
new = new.replace("  def install\n", manual, 1)
path.write_text(new)
print("patch-musl-cross: moved binutils patch from Homebrew patch phase into install")
PY

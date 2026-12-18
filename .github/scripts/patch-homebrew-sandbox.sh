#!/usr/bin/env bash
# Stop Homebrew 7's install sandbox from denying access to its own lock dir.
#
# `Sandbox#protect_homebrew_state` does:
#     deny_write_path HOMEBREW_LOCKS
#     deny_read_path HOMEBREW_LOCKS
#
# The sandboxed child that runs `install` re-acquires formula locks. Because
# reads of HOMEBREW_LOCKS are denied, `File.directory?` returns false, so
# `LockFile#lock` -> `path.dirname.mkpath` calls `Dir.mkdir` on the existing
# directory and dies with
#
#   Errno::EEXIST: File exists @ dir_s_mkdir -
#   /opt/homebrew/var/homebrew/locks
#
# This breaks any source-built formula on the hosted macOS runners (bottles
# are poured without that install sandbox, which is why only musl-cross fails).
# Comment out those two rules; the temp-Cellar protection stays.
#
# The edit is reversible ("# CI: lock-dir rules disabled: <original line>"),
# which matters in two ways:
#  * Homebrew's sandbox.rb layout changes across releases. On some versions
#    the rules sit inside a larger expression, so commenting them out is a
#    Ruby syntax error. We keep the original next to the file and restore it
#    when the patched version does not parse: that Homebrew release may not
#    carry the bug at all, and a working brew beats a patched sandbox.
#  * Self-hosted runners persist. An earlier, blunter version of this script
#    left such a broken file behind with no backup (and its marker in place).
#    The marker edit is reverted here to repair the machine, so a persistent
#    runner heals itself instead of failing every macOS job forever.
set -euo pipefail

export HOMEBREW_NO_AUTO_UPDATE=1

repo="$(brew --repository 2>/dev/null | tail -n 1)"
sandbox_rb="$repo/Library/Homebrew/sandbox.rb"
if [ ! -f "$sandbox_rb" ]; then
    echo "patch-homebrew-sandbox: not found: $sandbox_rb" >&2
    exit 1
fi
backup="${sandbox_rb}.ci-orig"

# Validate with the Ruby Homebrew itself uses when the portable one is
# installed: sandbox.rb ships with Homebrew 7 and may use syntax the
# system Ruby rejects, in which case a "broken" verdict from the system
# Ruby is meaningless.
ruby_bin="ruby"
portable="$repo/Library/Homebrew/vendor/portable-ruby/current/bin/ruby"
if [ -x "$portable" ]; then
    ruby_bin="$portable"
fi
parse_ok() {
    "$ruby_bin" -c "$1" >/dev/null 2>&1
}
parse_report() {
    echo "patch-homebrew-sandbox: validator: $("$ruby_bin" -v 2>&1)" >&2
    "$ruby_bin" -c "$1" 2>&1 | head -n 5 >&2 || true
}

SANDBOX_RB="$sandbox_rb" python3 - <<'PY'
import os
import pathlib
import shutil
import sys

path = pathlib.Path(os.environ["SANDBOX_RB"])
text = path.read_text()
marker = "CI: lock-dir rules disabled"
prefix = f"# {marker}: "
reverted = False

def disable(line: str) -> str:
    return line.replace(line.strip(), prefix + line.strip())

# Repair path: the file already carries our marker. That means this script
# (or, on a persistent runner, an older version of it) already ran. Revert
# the marker edits first so the *original* content becomes the backup; the
# patch below is then applied on top of a known-good original.
if marker in text:
    restored = "".join(
        line.replace(prefix, "", 1) if prefix in line else line
        for line in text.splitlines(keepends=True)
    )
    path.write_text(restored)
    text = restored
    reverted = True
    print("patch-homebrew-sandbox: reverted an earlier marker edit")

changed = False
out = []
for line in text.splitlines(keepends=True):
    if line.strip() in ("deny_write_path HOMEBREW_LOCKS", "deny_read_path HOMEBREW_LOCKS"):
        out.append(disable(line))
        changed = True
    else:
        out.append(line)

if not changed:
    if reverted:
        # The marker was undone; the rules are not in this Homebrew release.
        # Leave the restored original in place and let the caller validate it.
        print("patch-homebrew-sandbox: restored the original; this Homebrew"
              " release has no HOMEBREW_LOCKS rules")
        sys.exit(0)
    sys.exit("patch-homebrew-sandbox: could not find the HOMEBREW_LOCKS rules")

shutil.copy2(path, path.with_suffix(".rb.ci-orig"))
path.write_text("".join(out))
print("patch-homebrew-sandbox: disabled sandbox rules on HOMEBREW_LOCKS")
PY

# The file must still parse; a syntax error would break every brew invocation.
if command -v ruby >/dev/null 2>&1; then
    if ! parse_ok "$sandbox_rb"; then
        parse_report "$sandbox_rb"
        if [ -f "$backup" ]; then
            echo "patch-homebrew-sandbox: patched sandbox.rb does not parse;" \
                 "restoring the original and continuing unpatched (this" \
                 "Homebrew release may not have the lock-dir bug)" >&2
            cp "$backup" "$sandbox_rb"
            if parse_ok "$sandbox_rb"; then
                exit 0
            fi
            # The unpatched original is already broken. That is a broken
            # Homebrew checkout on this (persistent) runner, not something
            # this patch caused or can repair: continuing unpatched leaves
            # the machine exactly as we found it, and the brew step that
            # needs it will report the real error. Failing here would block
            # every macOS job with a misleading message.
            echo "patch-homebrew-sandbox: the ORIGINAL sandbox.rb does not" \
                 "parse either; this Homebrew checkout needs 'brew update'" \
                 "on the machine. Continuing unpatched." >&2
            parse_report "$sandbox_rb" || true
            exit 0
        fi
        echo "patch-homebrew-sandbox: sandbox.rb does not parse and there is" \
             "no backup; run 'brew update' on this machine" >&2
        exit 1
    fi
fi
echo "patch-homebrew-sandbox: verified $sandbox_rb"

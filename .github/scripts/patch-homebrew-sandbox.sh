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
set -euo pipefail

export HOMEBREW_NO_AUTO_UPDATE=1

repo="$(brew --repository 2>/dev/null | tail -n 1)"
sandbox_rb="$repo/Library/Homebrew/sandbox.rb"
if [ ! -f "$sandbox_rb" ]; then
    echo "patch-homebrew-sandbox: not found: $sandbox_rb" >&2
    exit 1
fi

SANDBOX_RB="$sandbox_rb" python3 - <<'PY'
import os
import pathlib
import shutil
import sys

path = pathlib.Path(os.environ["SANDBOX_RB"])
text = path.read_text()
marker = "CI: lock-dir rules disabled"

def disable(line: str) -> str:
    return line.replace(line.strip(), f"# {marker}: {line.strip()}")

changed = False
lines = text.splitlines(keepends=True)
out = []
for line in lines:
    stripped = line.strip()
    if stripped in ("deny_write_path HOMEBREW_LOCKS", "deny_read_path HOMEBREW_LOCKS"):
        out.append(disable(line))
        changed = True
    else:
        out.append(line)

new = "".join(out)
if not changed:
    if marker in new:
        print("patch-homebrew-sandbox: lock rules already disabled")
        sys.exit(0)
    sys.exit("patch-homebrew-sandbox: could not find the HOMEBREW_LOCKS rules")

# Keep the unpatched original: Homebrew's sandbox.rb layout changes across
# releases, and on some versions the rules live inside a larger expression
# where commenting them out is a syntax error. The caller restores this
# backup and skips the patch when the patched file does not parse.
shutil.copy2(path, path.with_suffix(".rb.ci-orig"))
path.write_text(new)
print("patch-homebrew-sandbox: disabled sandbox rules on HOMEBREW_LOCKS")
PY

# The file must still parse; a syntax error would break every brew invocation.
if command -v ruby >/dev/null 2>&1; then
    if ! ruby -c "$sandbox_rb" >/dev/null 2>&1; then
        backup="${sandbox_rb}.ci-orig"
        if [ -f "$backup" ]; then
            echo "patch-homebrew-sandbox: patched sandbox.rb does not parse;" \
                 "restoring the original and continuing unpatched (the" \
                 "lock-dir bug may not exist on this Homebrew release)" >&2
            cp "$backup" "$sandbox_rb"
            exit 0
        fi
        echo "patch-homebrew-sandbox: patched sandbox.rb does not parse" >&2
        exit 1
    fi
fi
echo "patch-homebrew-sandbox: verified $sandbox_rb"

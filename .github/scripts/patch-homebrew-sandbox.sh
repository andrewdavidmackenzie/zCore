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
# This breaks any source-built formula on the macOS runners (bottles are
# poured without that install sandbox, which is why only musl-cross fails).
#
# The two statements are replaced by `nil`, not commented out: `nil` is a
# valid expression in every Ruby context, so the substitution cannot break
# syntax even when Homebrew nests the rules inside a larger expression
# (commenting them out there produced "unexpected ')'"). Each edit records
# the original statement after a marker, so it is reversible:
#
#     nil  # CI: lock-dir rules disabled: deny_write_path HOMEBREW_LOCKS
#
# Reversibility matters because self-hosted runners persist: an earlier
# version of this script commented the rules out and left one machine's
# sandbox.rb broken. The marker edits are reverted here before re-patching,
# so a persistent runner heals itself.
#
# The patched file is validated with Ruby before use. When it does not
# parse, the original is restored and the job continues unpatched (that
# Homebrew release may not carry the bug). When even the unpatched original
# does not parse, the checkout itself is damaged - not something this script
# can repair - so report it and continue: the brew step that needs it will
# surface the real error instead of every macOS job dying here.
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
# installed: sandbox.rb ships with Homebrew 7 and may use syntax the system
# Ruby rejects, in which case a "broken" verdict from the system Ruby is
# meaningless.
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

SANDBOX_RB="$sandbox_rb" SANDBOX_BACKUP="$backup" python3 - <<'PY'
import os
import pathlib

import sys

path = pathlib.Path(os.environ["SANDBOX_RB"])
backup = pathlib.Path(os.environ["SANDBOX_BACKUP"])

marker = "CI: lock-dir rules disabled"
old_comment = f"# {marker}: "   # how the first version of this script patched
nil_marker = f"  # {marker}: "  # how this version patches
rules = ("deny_write_path HOMEBREW_LOCKS", "deny_read_path HOMEBREW_LOCKS")

original = []
had_nil_marker = False
for line in path.read_text().splitlines(keepends=True):
    stripped = line.strip()
    # Undo a `nil`-style edit (this version): restore the original statement
    # so the patch below is computed from the real original text.
    if nil_marker in line and stripped.startswith("nil"):
        had_nil_marker = True
        head, _, statement = line.partition(nil_marker)
        indent = head[: len(head) - len(head.lstrip())]
        eol = "\n" if line.endswith("\n") else ""
        line = f"{indent}{statement.strip()}{eol}"
    # Undo a comment-style edit left by the first version of this script.
    if old_comment in line:
        line = line.replace(old_comment, "", 1)
    original.append(line)

patched = []
for line in original:
    stripped = line.strip()
    if stripped in rules:
        indent = line[: len(line) - len(line.lstrip())]
        eol = "\n" if line.endswith("\n") else ""
        patched.append(f"{indent}nil{nil_marker}{stripped}{eol}")
    else:
        patched.append(line)

changed = patched != original
if changed:
    # Only keep the first backup: it is the true original, and later runs
    # (which see the marker) must never overwrite it with a patched file.
    # Write the reverted original, not whatever was on disk: on a runner
    # left broken by the first version of this script the on-disk copy
    # still carries the (possibly syntax-breaking) comment marker.
    if not backup.exists():
        backup.write_text("".join(original))
    path.write_text("".join(patched))
    if had_nil_marker:
        print("patch-homebrew-sandbox: lock rules already disabled")
    else:
        print("patch-homebrew-sandbox: disabled the lock-dir rules on HOMEBREW_LOCKS")
else:
    text = "".join(original)
    if marker in text:
        print("patch-homebrew-sandbox: lock rules already disabled")
    else:
        # Put the original back before reporting: a stale marker edit must
        # not stay in place when the rules are not where we expect them.
        path.write_text(text)
        print("patch-homebrew-sandbox: no HOMEBREW_LOCKS rules in this Homebrew"
              " release; leaving the file untouched")
PY

# The file must still parse; a syntax error would break every brew invocation.
if command -v "$ruby_bin" >/dev/null 2>&1; then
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
            # The unpatched original is already broken: a damaged Homebrew
            # checkout on this (persistent) runner. Continuing unpatched
            # leaves the machine exactly as found; the brew step that needs
            # sandbox.rb reports the real error. Failing here would block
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

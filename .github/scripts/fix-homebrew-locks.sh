#!/usr/bin/env bash
# Ensure Homebrew's lock directory is a real, writable directory.
#
# GitHub's macOS runner images can leave
#   $(brew --prefix)/var/homebrew/locks
# as a dangling symlink. Homebrew's LockFile#lock calls
#   path.dirname.mkpath
# which raises
#   Errno::EEXIST: File exists @ dir_s_mkdir - .../var/homebrew/locks
# for a dangling symlink (Ruby's FileUtils.mkdir_p only tolerates an
# existing *directory*), so every brew install fails.
set -euo pipefail

export HOMEBREW_NO_AUTO_UPDATE=1

# `brew --prefix` can emit warnings; take the last line as the path.
prefix="$(brew --prefix 2>/dev/null | tail -n 1)"
if [ -z "$prefix" ] || [ ! -d "$prefix" ]; then
    echo "fix-homebrew-locks: unexpected brew prefix: '$prefix'" >&2
    exit 1
fi

locks="$prefix/var/homebrew/locks"
echo "fix-homebrew-locks: before: $(ls -ld "$locks" 2>&1 || true)"

if [ -L "$locks" ] || [ ! -d "$locks" ]; then
    # Use sudo only if the unprivileged removal fails (root-owned state).
    rm -rf "$locks" 2>/dev/null || sudo rm -rf "$locks"
    mkdir -p "$locks"
fi

echo "fix-homebrew-locks: after: $(ls -ld "$locks" 2>&1 || true)"
if [ ! -d "$locks" ] || [ -L "$locks" ]; then
    echo "fix-homebrew-locks: could not create a real lock directory at $locks" >&2
    exit 1
fi

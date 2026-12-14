#!/usr/bin/env bash
#
# Reject CI soft-fail directives.
#
# A soft-failed test lane reports a green check while its test command
# failed. That already hid a real failure (the aarch64 core-tests suite
# stopped at test 5 while the job showed success), so the flag is
# prohibited. See AGENTS.md, "CI must not soft-fail tests".
#
# The only allowed occurrence is a comment documenting the prohibition.

set -euo pipefail

cd "$(dirname "$0")/../.."

status=0

# `continue-on-error` as a workflow/job/step key (ignore comment lines).
hits=$(grep -rn --include='*.yml' --include='*.yaml' 'continue-on-error' \
    .github/workflows/ 2>/dev/null \
    | grep -vE ':[0-9]+:[[:space:]]*#' || true)
if [ -n "$hits" ]; then
    echo "ERROR: 'continue-on-error' is prohibited in .github/workflows/." >&2
    echo "       A test lane must gate. See AGENTS.md, 'CI must not soft-fail tests'." >&2
    echo "$hits" | sed 's/^/  /' >&2
    status=1
fi

# A test command soft-failed on its workflow line.
hits=$(grep -rn --include='*.yml' --include='*.yaml' -E \
    'run:.*(make (test|pre-push|core-tests|rust-tests|petal-tests|libc-test)|cargo test).*\|\| *true' \
    .github/workflows/ 2>/dev/null || true)
if [ -n "$hits" ]; then
    echo "ERROR: a test command is soft-failed with '|| true' in .github/workflows/." >&2
    echo "$hits" | sed 's/^/  /' >&2
    status=1
fi

if [ "$status" -eq 0 ]; then
    echo "OK: no CI soft-fail directives."
fi
exit "$status"

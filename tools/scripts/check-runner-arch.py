#!/usr/bin/env python3
"""
Enforce the runner-arch mapping rule for QEMU boot lanes.

Cross-ISA QEMU TCG (an x86_64 guest on an arm64 host, or an aarch64
guest on an x86_64 host) is an order of magnitude slower than
same-ISA TCG. The lane/runner assignments in .github/workflows/
avoid this today by accident; this lint makes it a rule so a future
lane shuffle cannot silently regress wall-time 10x. See issue #1115
and CI.md, "Runner pool / ISA rule".

Rule:
  - A job (or matrix include entry) that runs a `qemu-system-<arch>`
    binary must run on a host of the same ISA:
      guest aarch64  -> ubuntu-*-arm / arm64 self-hosted / macos-latest
      guest x86_64   -> ubuntu-latest / ubuntu-24.04 (x86_64 hosted)
      guest riscv64  -> exempt (no riscv64 runners exist; always
                         emulated — any host is equally "wrong")
  - Compile-only lanes (bare-metal builds, clippy, unit tests) are
    arch-agnostic for the HOST and are not checked (nothing to check:
    they invoke no qemu-system-*).
  - Exceptions: append `# runner-arch: exception <reason>` to the
    offending include/runs-on line.

Exit status: 0 = all lanes same-ISA (or exempt/excepted), 1 = at
least one cross-ISA assignment.
"""

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent
WORKFLOWS = REPO / ".github" / "workflows"

# Guest arch (from the qemu-system-<x> binary/package name) -> handler.
# 'misc' and 'riscv' package names both mean riscv64 (qemu-system-misc
# on Ubuntu carries the riscv target).
GUEST_ARCH = {
    "arm": "aarch64",
    "aarch64": "aarch64",
    "x86": "x86_64",
    "x86_64": "x86_64",
    "riscv": "riscv64",
    "riscv64": "riscv64",
    "misc": "riscv64",
}

EXEMPT_ARCHES = {"riscv64"}

# runs-on values that are ARM64 hosts (aarch64 guests allowed, x86_64
# guests forbidden). Everything else that is a known Linux/macOS
# GitHub-hosted label is treated as x86_64.
ARM64_RUNNER_MARKERS = ("-arm", "-arm64", "macos-latest", "macos-14", "macos-15")
# Self-hosted labels must opt in explicitly via these markers.
ARM64_SELFHOSTED_MARKERS = ("mini",)


def runs_on_allows(runs_on: str, guest: str) -> bool:
    """True if every host this runs-on expression can resolve to is
    same-ISA for `guest`."""
    low = runs_on.lower()
    is_arm64 = any(m in low for m in ARM64_RUNNER_MARKERS) or any(
        m in low for m in ARM64_SELFHOSTED_MARKERS
    )
    if guest == "aarch64":
        return is_arm64
    if guest == "x86_64":
        return not is_arm64
    return True  # exempt arches never get here


def lint_job(workflow: Path, job: str, guest: str, runs_on: str, exceptions: set):
    if guest in EXEMPT_ARCHES:
        return True
    key = f"{workflow.name}:{job}"
    if key in exceptions:
        return True
    if runs_on is None:
        print(f"ERROR: {workflow.name}: job '{job}' runs qemu-system-{guest} "
              f"but has no runs-on to check", file=sys.stderr)
        return False
    if not runs_on_allows(runs_on, guest):
        print(
            f"ERROR: {workflow.name}: job '{job}' runs qemu-system-{guest} "
            f"(guest {guest}) on '{runs_on}' — cross-ISA QEMU TCG. QEMU boot "
            f"lanes must run same-ISA (see CI.md 'Runner pool / ISA rule'). "
            f"Add '# runner-arch: exception <reason>' if this is deliberate.",
            file=sys.stderr,
        )
        return False
    return True


def main() -> int:
    ok = True
    for workflow in sorted(WORKFLOWS.glob("*.yml")) + sorted(WORKFLOWS.glob("*.yaml")):
        text = workflow.read_text()
        # Exception markers, keyed by job.
        exceptions = set()
        for m in re.finditer(
            r"^\s*(?:-\s+)?(?:arch:.*|runs-on:.*)?#\s*runner-arch:\s*exception",
            text,
            re.M,
        ):
            # Attribute the exception to the job block it sits in.
            job = find_enclosing_job(text, m.start())
            if job:
                exceptions.add(f"{workflow.name}:{job}")

        # Pass 1: jobs with a direct qemu-system-<arch> reference and a
        # literal runs-on. Jobs whose runs-on resolves through
        # `matrix.runner` are validated per-include-entry in pass 2 —
        # the job-level expression alone cannot name the runner.
        for job, runs_on, guests in scan_jobs(text):
            if runs_on and "matrix.runner" in runs_on:
                continue
            for guest_src in guests:
                guest = GUEST_ARCH.get(guest_src)
                if not guest:
                    continue
                ok = lint_job(workflow, job, guest, runs_on, exceptions) and ok

        # Pass 2: matrix include entries pairing arch: with runner:.
        # These belong to the job whose strategy block they sit in;
        # the arch/runner pairing is checked per entry (the job-level
        # runs-on expression references matrix.runner).
        for job, arch, runner, exc in scan_matrix_includes(text):
            guest = GUEST_ARCH.get(arch, arch)
            if guest in EXEMPT_ARCHES:
                continue
            key = f"{workflow.name}:{job}"
            if key in exceptions or key in exc:
                continue
            if runner and not runs_on_allows(runner, guest):
                print(
                    f"ERROR: {workflow.name}: job '{job}' matrix entry "
                    f"(arch {arch} -> runner {runner}) is cross-ISA QEMU TCG. "
                    f"See CI.md 'Runner pool / ISA rule'.",
                    file=sys.stderr,
                )
                ok = False
    return 0 if ok else 1


def find_enclosing_job(text: str, pos: int) -> str | None:
    prefix = text[:pos]
    jobs = list(re.finditer(r"^  ([a-zA-Z0-9_-]+):\s*$", prefix, re.M))
    return jobs[-1].group(1) if jobs else None


def scan_jobs(text: str):
    """Yield (job, runs_on, [qemu arch tokens]) for each top-level job."""
    job_re = re.compile(r"^  ([a-zA-Z0-9_-]+):\s*$", re.M)
    marks = list(job_re.finditer(text))
    for i, m in enumerate(marks):
        start = m.end()
        end = marks[i + 1].start() if i + 1 < len(marks) else len(text)
        block = text[start:end]
        # Nested keys (strategy/matrix) are indented deeper than
        # 'runs-on'; the job's own runs-on is the first one at 4-space
        # indent.
        runs_on = None
        rm = re.search(r"^    runs-on:\s*(.+?)\s*$", block, re.M)
        if rm:
            runs_on = rm.group(1)
        guests = re.findall(r"qemu-system-([a-z0-9]+)", block)
        if guests:
            yield m.group(1), runs_on, guests


def scan_matrix_includes(text: str):
    """Yield (job, arch, runner, exceptions_in_job) for matrix include
    entries that pair `arch:` with `runner:`."""
    job_re = re.compile(r"^  ([a-zA-Z0-9_-]+):\s*$", re.M)
    marks = list(job_re.finditer(text))
    for i, m in enumerate(marks):
        start = m.end()
        end = marks[i + 1].start() if i + 1 < len(marks) else len(text)
        block = text[start:end]
        exc = set()
        if re.search(r"^\s*#\s*runner-arch:\s*exception", block, re.M):
            exc.add(f"{text and ''}")
        # include entries: "- arch: X" ... "runner: Y" within the item.
        for entry in re.finditer(
            r"-\s+arch:\s*(\S+)(.*?)runner:\s*([^\s#]+)", block, re.S
        ):
            arch, runner = entry.group(1), entry.group(3)
            yield m.group(1), arch, runner, exc


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Fails when the name of the template Trakkt was built from, "tane", appears in a
# tracked text file or in a tracked file name.
#
# What counts as the name, ignoring case:
#
#   * "tane" not preceded by a letter: "tane", "Tane", "TANE-42", "tane_test",
#     "prose-tane", "TaneError", "tane.dev".
#   * a camel-case hump: "useTane".
#
# Ordinary words that merely contain those letters ("instantaneous",
# "simultaneous", "spontaneity", "octane") have a letter before them and pass.
# The price is that a lower-case run-together such as "mytane" passes too.
#
# Words inside pictures cannot be searched: binary files are checked by file name
# only, so a new image has to be looked at.
#
# Run it locally before pushing:  scripts/check-old-name.py
# After changing this script:     scripts/check-old-name.py --self-test

import os
import re
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

NAME_RE = re.compile(r"(?<![A-Za-z])(?i:tane)|(?<=[a-z])Tane")

# This script has to spell the name to search for it and to test itself.
EXEMPT_FILES = {
    "scripts/check-old-name.py": "the check itself: its pattern and self-test cases",
}

# Exact lines that are allowed, per file. Anything else in the same file fails.
EXEMPT_LINES = {
    # sqlx stores a checksum of each applied migration and refuses to start when
    # the file no longer matches it, so even this comment cannot change.
    "apps/server/migrations-sqlite/20260502000000_baseline.sql": {
        "-- Tane baseline migration — SQLite variant for personal/self-hosted mode.",
    },
}


def findings_for(path: str, content: bytes) -> list[str]:
    """Every use of the old name in one tracked file, as printable findings."""
    found = []
    if NAME_RE.search(path):
        found.append(f"{path}: the file name contains the old name")
    # Git's own test for a binary file: a NUL in the first 8000 bytes.
    if path in EXEMPT_FILES or b"\0" in content[:8000]:
        return found
    allowed = EXEMPT_LINES.get(path, set())
    lines = content.decode("utf-8", errors="replace").splitlines()
    for number, line in enumerate(lines, start=1):
        if line not in allowed and NAME_RE.search(line):
            found.append(f"{path}:{number}: {line.strip()[:160]}")
    return found


def tracked_files() -> list[str]:
    out = subprocess.run(
        ["git", "ls-files", "-z"], cwd=REPO_ROOT, check=True, capture_output=True
    ).stdout
    return [os.fsdecode(p) for p in out.split(b"\0") if p]


def read_tracked(path: str) -> bytes:
    full = REPO_ROOT / path
    # A symlink is tracked as its target text, not as the file it points to.
    if full.is_symlink():
        return os.fsencode(os.readlink(full))
    return full.read_bytes()


def self_test() -> int:
    baseline = "apps/server/migrations-sqlite/20260502000000_baseline.sql"
    allowed_line = next(iter(EXEMPT_LINES[baseline]))
    # (description, path, content, number of findings expected)
    cases = [
        ("plain word", "a.md", b"run tane now", 1),
        ("capitalised", "a.md", b"# Tane Coding Standards", 1),
        ("upper case", "a.md", b"issue TANE-42", 1),
        ("snake case", "a.rs", b"postgres://tane_test@localhost", 1),
        ("hyphenated", "a.css", b".prose-tane {}", 1),
        ("type name", "a.rs", b"struct TaneError;", 1),
        ("camel hump", "a.js", b"useTane()", 1),
        ("domain", "a.md", b"https://tane.dev", 1),
        ("one finding per line", "a.md", b"tane\nok\ntane tane", 2),
        ("ordinary words", "a.md",
         b"instantaneous simultaneously Instantaneous spontaneity octane", 0),
        ("file name", "public/tane_logo.svg", b"<svg/>", 1),
        ("binary file name", "tane.png", b"\x89PNG\0tane", 1),
        ("binary content", "a.png", b"\x89PNG\0 tane ", 0),
        ("exempt line", baseline, allowed_line.encode() + b"\nSELECT 1;", 0),
        ("other line in exempt file", baseline,
         allowed_line.encode() + b"\n-- tane again", 1),
        ("exempt line elsewhere", "a.sql", allowed_line.encode(), 1),
    ]
    failed = 0
    for description, path, content, expected in cases:
        got = len(findings_for(path, content))
        if got != expected:
            print(f"::error::self-test '{description}': expected {expected} "
                  f"finding(s), got {got}")
            failed += 1
    if failed:
        return 1
    print(f"Self-test passed: {len(cases)} cases.")
    return 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return self_test()

    files = tracked_files()
    if not files:
        print("::error::git lists no tracked files — this check cannot guard files "
              "it cannot see.")
        return 1

    findings = [f for path in files for f in findings_for(path, read_tracked(path))]
    if findings:
        for finding in findings:
            print(finding)
        print(f"::error::{len(findings)} use(s) of the retired name 'tane'. "
              "Trakkt is the product name.")
        return 1

    print(f"Old name check passed: {len(files)} tracked files.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Checks the license file next to a built adc binary.

Usage: check-licenses.py <directory>...
Each directory holds adc (or adc.exe) and THIRD_PARTY_LICENSES. Every crate whose source path is
in the binary must have an entry with a license text.
"""
import pathlib
import re
import sys

# Panic messages keep the path of the source file, also in a stripped binary. The list that
# cargo-auditable embeds is no help: it has optional dependencies that are never compiled.
CRATE_PATH = re.compile(rb"[/\\]registry[/\\]src[/\\][^/\\]+[/\\]([A-Za-z0-9_-]+?)-(\d+\.\d+\.\d+[A-Za-z0-9.+-]*)[/\\]")

# The crates in the standard library have no `src` directory in their path, and often no
# separator behind the version.
STD_CRATE_PATH = re.compile(rb"[/\\]registry[/\\][0-9a-f]{16}[/\\]([A-Za-z0-9_-]+?)-(\d+\.\d+\.\d+[A-Za-z0-9.+-]*)")


def check(directory):
    binary = next(path for path in (directory / "adc", directory / "adc.exe") if path.exists())
    content = binary.read_bytes()
    crates = {(name.decode(), version.decode()) for name, version in CRATE_PATH.findall(content)}
    std_crates = {(name.decode(), tail.decode()) for name, tail in STD_CRATE_PATH.findall(content)}
    if not std_crates:
        sys.exit(f"{binary}: found no source paths of the crates in the standard library")
    if len(crates) < 50:
        sys.exit(f"{binary}: found the source paths of only {len(crates)} crates, the check would prove nothing")
    entries = {}
    std_versions = set()
    for section in (directory / "THIRD_PARTY_LICENSES").read_text(encoding="utf-8").split(f"\n{'=' * 80}\nName: ")[1:]:
        name, version, *_ = section.split("\n")
        entries[name, version.removeprefix("Version: ")] = section
        if "\nIncluded in: Rust standard library" in section:
            std_versions.add((name, version.removeprefix("Version: ")))
    missing = sorted(crates - entries.keys())
    if missing:
        sys.exit(f"{directory}: no entry for {missing}")
    missing = sorted(
        (name, tail)
        for name, tail in std_crates
        if not any(name == known and tail.startswith(version) for known, version in std_versions)
    )
    if missing:
        sys.exit(f"{directory}: no entry for the standard library's {missing}")
    if not any(name == "Rust standard library" for name, _ in entries):
        sys.exit(f"{directory}: no entry for the Rust standard library")
    empty = [key for key, section in entries.items() if "\n--- License text (" not in section]
    if empty:
        sys.exit(f"{directory}: no license text for {empty}")
    if not all("Copyright (c) Tokio Contributors" in text for (name, _), text in entries.items() if name == "tokio"):
        sys.exit(f"{directory}: the tokio entry has no copyright notice")
    print(f"{directory}: {len(entries)} entries, with all {len(crates) + len({name for name, _ in std_crates})} crates found in {binary.name}")


if len(sys.argv) < 2:
    sys.exit(__doc__)
for argument in sys.argv[1:]:
    check(pathlib.Path(argument))

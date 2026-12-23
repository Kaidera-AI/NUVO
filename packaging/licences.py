#!/usr/bin/env python3
# Copyright 2026 Kaidera AI
# SPDX-License-Identifier: Apache-2.0
"""Write the licence notices of everything built into one NUVO program.

Usage, from the repository: python3 packaging/licences.py <target> <output file>
Example target: x86_64-unknown-linux-gnu, aarch64-apple-darwin.

It needs no network. It stops when a package has no licence text, so a new
package cannot be left out unseen.
"""

import html
import json
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
NAMES = ("LICEN", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")
# Packages published without their licence text: the text of their project, or
# the licence we chose where the project itself has no file.
MISSING = {
    "jsonschema-regex": "licences/jsonschema.txt",
    "jsonschema-value": "licences/jsonschema.txt",
    "uuid-simd": "licences/simd.txt",
    "vsimd": "licences/simd.txt",
    "unicode-casefold": "../LICENSE",  # MIT/Apache-2.0, used under Apache-2.0
}
# What Rust's own library brings into every program.
RUST = (
    "addr2line", "adler2", "cfg-if", "compiler_builtins", "gimli", "hashbrown", "libc",
    "memchr", "miniz_oxide", "object", "rustc-demangle",
)


def output(*command):
    return subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True).stdout


def texts(folder):
    found = []
    for path in sorted(folder.iterdir()):
        if not path.name.upper().startswith(NAMES):
            continue
        for file in [path] if path.is_file() else sorted(path.rglob("*")):
            if file.is_file():
                found.append(file.read_text("utf-8", "replace").strip())
    return found


def rust_library(target):
    """The notices Rust ships for its own library, cut to what ends up in a program."""
    page = Path(output("rustc", "--print", "sysroot").strip(), "share/doc/rust/COPYRIGHT-library.html")
    if not page.is_file():
        raise SystemExit(f"Rust's own notices are missing: {page}")
    parts = re.split(r"<h3>", page.read_text("utf-8"))
    entries = []
    for part in parts[1:]:
        name = re.sub(r"[^\w.+-]", "", html.unescape(part.split("</h3>")[0]))
        if name.rsplit("-", 1)[0] in RUST:
            words = html.unescape(re.sub(r"<[^>]+>", "", part.split("</h3>", 1)[1]))
            words = re.sub(r"[ \t]+\n", "\n", words)
            entries.append((name, re.sub(r"\n{3,}", "\n\n", words).strip()))
    if not entries:
        raise SystemExit("Rust's own notices could not be read.")
    return entries


def main():
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    target, result = sys.argv[1], Path(sys.argv[2])
    tree = output("cargo", "tree", "--offline", "--locked", "-p", "nuvo-cli", "--edges", "normal",
                  "--target", target, "--prefix", "none", "--format", "{p}")
    used = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    metadata = json.loads(output("cargo", "metadata", "--offline", "--locked", "--format-version", "1",
                                 "--filter-platform", target))
    packages, by_text, without = [], {}, []
    for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
        if package["source"] is None or (package["name"], "v" + package["version"]) not in used:
            continue
        name = f"{package['name']} {package['version']}"
        found = texts(Path(package["manifest_path"]).parent)
        if not found and package["name"] in MISSING:
            found = [(HERE / MISSING[package["name"]]).read_text("utf-8").strip()]
        if not found:
            without.append(name)
        packages.append(f"{name}  ({package['license'] or 'see its text below'})  {package['repository'] or ''}".rstrip())
        for text in found:
            by_text.setdefault(text, []).append(name)
    if without:
        raise SystemExit("No licence text: " + ", ".join(without))
    line = "=" * 78
    out = [
        f"Software built into NUVO for {target}",
        "NUVO's own licence and the code it adapted are in LICENSE and NOTICE.",
        "Where a package offers a choice of licences, any of them may be used.",
        "", f"{len(packages)} packages:", "", *packages, "",
        f"Rust's own library ({output('rustc', '--version').strip()}), Apache-2.0 OR MIT,",
        "copyright The Rust Project Developers, https://thanks.rust-lang.org, with parts under",
        "Unicode-3.0 and these packages: " + ", ".join(name for name, _ in rust_library(target)), "",
    ]
    for text, names in sorted(by_text.items(), key=lambda entry: entry[1]):
        out += [line, "Used by: " + ", ".join(names), line, "", text, ""]
    for name, text in rust_library(target):
        out += [line, f"Used by Rust's own library: {name}", line, "", text, ""]
    result.write_text("\n".join(out) + "\n", "utf-8")
    print(f"{result}: {len(packages)} packages, {len(by_text)} different texts, {result.stat().st_size} bytes")


main()

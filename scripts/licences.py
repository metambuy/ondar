#!/usr/bin/env python3
"""The licences of everything the app includes, in one text (0.1.8, part B3).

    python3 scripts/licences.py           writes src-tauri/resources/licences.txt
    python3 scripts/licences.py --check   fails if that file is older than the two lock files

Writing needs cargo-about (`cargo install cargo-about --locked --version 0.9.3 --features cli`) and
`pnpm install`; the check needs neither, and runs in `pnpm lint`, so in CI. The file carries a digest
of what the locks name: every crate that comes from outside this repository (name, version,
checksum), and pnpm-lock.yaml whole. Our own version is not in it, so a release bump alone does not
make the file old. The digest says that the file was written for these locks, not that it is right.
"""

import hashlib
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
TAURI = ROOT / "src-tauri"
OUT = TAURI / "resources" / "licences.txt"
MARK = "Written for the lock files with the digest "
RULE = "=" * 80


def digest() -> str:
    lock = (TAURI / "Cargo.lock").read_text()
    crates = [b.strip() for b in lock.split("[[package]]")[1:] if "\nsource = " in b]
    named = [re.findall(r'^(?:name|version|source|checksum) = .*$', b, re.M) for b in crates]
    if len(named) < 100:
        sys.exit(f"licences: only {len(named)} crates read from Cargo.lock; its format changed?")
    text = json.dumps(named) + (ROOT / "pnpm-lock.yaml").read_text()
    return hashlib.sha256(text.encode()).hexdigest()


def run(args: list, cwd: pathlib.Path) -> dict:
    done = subprocess.run(args, cwd=cwd, stdout=subprocess.PIPE, text=True)
    if done.returncode != 0:
        sys.exit(f"licences: {args[0]} failed")
    return json.loads(done.stdout)


def rust() -> list:
    """(licence, components, text) for each distinct text among the crates the binary links."""
    about = run(["cargo", "about", "generate", "--format", "json", "--locked", "--fail"], TAURI)
    out = []
    for lic in about["licenses"]:
        users = [u["crate"] for u in lic["used_by"]]
        names = []
        for c in users:
            line = f'{c["name"]} {c["version"]}'
            if not lic.get("source_path"):
                # No licence file in the crate: the text is the standard one, which names nobody.
                line += " (" + (", ".join(c["authors"]) or c.get("repository") or "no author named") + ")"
            if lic["id"] == "MPL-2.0":
                line += f' (source: https://crates.io/crates/{c["name"]}/{c["version"]})'
            names.append(line)
        out.append((lic["name"], sorted(names), lic["text"]))
    return out


def page() -> list:
    """The same for the page's packages, and Vite, whose preload helper is in the built script."""
    found = run(["pnpm", "licenses", "list", "--prod", "--json"], ROOT)
    packages = [(p["name"], v, pathlib.Path(d), p["license"], p.get("author", ""))
                for group in found.values() for p in group for v, d in zip(p["versions"], p["paths"])]
    vite = ROOT / "node_modules" / "vite"
    meta = json.loads((vite / "package.json").read_text())
    packages.append(("vite", meta["version"], vite, meta["license"], "Evan You"))
    out = []
    for name, version, path, licence, author in sorted(packages):
        files = [f for n in ("LICENSE", "LICENSE.md", "LICENSE-MIT", "LICENSE.txt") if (f := path / n).is_file()]
        if not files:
            sys.exit(f"licences: {name} {version} ({licence}, {author}) ships no licence file")
        text = files[0].read_text()
        if name == "vite":
            # Its own licence only: the rest of the file lists what the build tool bundles.
            text = text.split("# Licenses of bundled dependencies")[0]
        out.append((licence, [f"{name} {version}"], text))
    return out


DATA = """\
Natural Earth 10m, v5.1.2 (https://www.naturalearthdata.com). Public domain.
    The map is built from it. Made with Natural Earth.

Unicode CLDR 49.0.0 (https://cldr.unicode.org). Unicode License V3, below.
    The English country names.

Public Suffix List (https://publicsuffix.org/list/). Mozilla Public License 2.0, below.
    Compiled in by the crate psl, which is under the MIT License; used as that crate ships it.
    The list's source: https://publicsuffix.org/list/public_suffix_list.dat

The Rust standard library (https://www.rust-lang.org). MIT or Apache-2.0, both below.
    Copyright (c) The Rust Project contributors.

Station data comes from radio-browser.info while the app runs; none of it is in the app.
"""


def write() -> None:
    entries = rust() + page()
    entries.append(("Unicode License v3", ["Unicode CLDR 49.0.0"],
                    (TAURI / "crates" / "ondar-map-build" / "CLDR-LICENSE").read_text()))
    merged = {}
    for name, users, text in entries:
        text = "\n".join(line.rstrip() for line in text.strip().splitlines())
        merged.setdefault(text, (name, set()))[1].update(users)
    parts = [
        "Ondar: licences of the software and data it includes\n\n"
        "Ondar itself is under the MIT License: https://github.com/metambuy/ondar\n"
        "Each text below applies to the components listed above it.\n"
        "Components under the Mozilla Public License 2.0 are used unchanged; where each one's source\n"
        "is, is beside its name.\n\n"
        f"{MARK}{digest()}\n(scripts/licences.py)\n\n{RULE}\nData, and the language\n{RULE}\n\n{DATA}"
    ]
    for text, (name, users) in sorted(merged.items(), key=lambda e: (e[1][0], sorted(e[1][1]))):
        listed = "\n".join(f"  {u}" for u in sorted(users))
        parts.append(f"{RULE}\n{name}\n{listed}\n{RULE}\n\n{text}\n")
    OUT.write_text("\n".join(parts))
    print(f"licences: {len(merged)} texts, {OUT.stat().st_size // 1024} KB")


def check() -> None:
    if f"{MARK}{digest()}\n" not in OUT.read_text():
        sys.exit("licences: src-tauri/resources/licences.txt is older than a lock file. "
                 "Run: python3 scripts/licences.py")
    print("licences: ok (written for these lock files)")


check() if sys.argv[1:] == ["--check"] else write()

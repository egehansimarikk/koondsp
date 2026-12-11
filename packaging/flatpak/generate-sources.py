#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Lists every crate in Cargo.lock in cargo-sources.json, next to this file.

flatpak-builder downloads them beforehand, checks them against the checksums of Cargo.lock and
then builds without network access. Run this again whenever Cargo.lock has changed. It needs no
network and nothing but Python 3.11 or newer.

Flathub's own flatpak-cargo-generator.py describes the same layout and can be used instead.
"""

import json
import sys
import tomllib
from pathlib import Path

REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
VENDOR = "cargo/vendor"
CONFIG = f"""\
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "{VENDOR}"
"""


def sources(lock):
    for package in lock["package"]:
        name = f"{package['name']}-{package['version']}"
        source = package.get("source")
        if source is None:
            continue  # Part of this workspace
        if source != REGISTRY:
            sys.exit(f"{name} is not from crates.io, which this script does not support")
        checksum = package["checksum"]
        yield {
            "type": "archive",
            "archive-type": "tar-gzip",
            "url": f"https://static.crates.io/crates/{package['name']}/{name}.crate",
            "sha256": checksum,
            "dest": f"{VENDOR}/{name}",
        }
        yield {
            "type": "inline",
            "contents": json.dumps({"package": checksum, "files": {}}),
            "dest": f"{VENDOR}/{name}",
            "dest-filename": ".cargo-checksum.json",
        }
    yield {
        "type": "inline",
        "contents": CONFIG,
        "dest": "cargo",
        "dest-filename": "config.toml",
    }


def main():
    here = Path(__file__).resolve().parent
    lock = tomllib.loads((here / "../../Cargo.lock").read_text(encoding="utf-8"))
    entries = list(sources(lock))
    output = here / "cargo-sources.json"
    output.write_text(json.dumps(entries, indent=1) + "\n", encoding="utf-8")
    print(f"{output}: {len(entries) // 2} crates")


if __name__ == "__main__":
    main()

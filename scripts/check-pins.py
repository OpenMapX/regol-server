#!/usr/bin/env python3
"""Check the locked regol crates and the licence lists."""

import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
CRATES = ("regol", "regol-overpass")


def load(name):
    with open(ROOT / name, "rb") as file:
        return tomllib.load(file)


def main():
    errors = []
    lock, deny, about = (load(name) for name in ("Cargo.lock", "deny.toml", "about.toml"))

    versions = set()
    for crate in CRATES:
        packages = [p for p in lock["package"] if p["name"] == crate]
        if len(packages) != 1 or packages[0].get("source") != REGISTRY:
            errors.append(f"Cargo.lock must resolve {crate} to one crates.io release")
        else:
            versions.add(packages[0]["version"])
    if len(versions) > 1:
        errors.append(f"regol and regol-overpass versions differ: {sorted(versions)}")

    deny_licences = deny.get("licenses", {}).get("allow", [])
    about_licences = about.get("accepted", [])
    if sorted(deny_licences) != sorted(about_licences):
        errors.append(
            f"deny.toml allows {deny_licences} but about.toml accepts {about_licences}"
        )

    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        return 1
    print("regol versions and licence lists agree")
    return 0


if __name__ == "__main__":
    sys.exit(main())

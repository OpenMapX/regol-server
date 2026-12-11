#!/usr/bin/env python3
"""Check what cargo-deny cannot: the locked regol revision and the licence lists.

cargo-deny's `allow-git` matches the repository URL and ignores `?rev=`, so
this script asserts that Cargo.lock resolves regol and regol-overpass to the
revision that Cargo.toml's [patch.crates-io] and deny.toml name. It also checks
that deny.toml's `allow` and about.toml's `accepted` licence lists agree.
"""

import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REPOSITORY = "https://github.com/OpenMapX/regol"
CRATES = ("regol", "regol-overpass")


def load(name):
    with open(ROOT / name, "rb") as file:
        return tomllib.load(file)


def main():
    errors = []
    manifest, lock, deny, about = (
        load(name) for name in ("Cargo.toml", "Cargo.lock", "deny.toml", "about.toml")
    )

    patch = manifest.get("patch", {}).get("crates-io", {})
    revs = {patch.get(crate, {}).get("rev") for crate in CRATES}
    if len(revs) != 1 or None in revs:
        errors.append(f"Cargo.toml must patch {', '.join(CRATES)} to one rev, found {revs}")
    rev = next(iter(revs))

    allowed = deny.get("sources", {}).get("allow-git", [])
    if allowed != [f"{REPOSITORY}?rev={rev}"]:
        errors.append(f"deny.toml allow-git is {allowed}, expected [{REPOSITORY}?rev={rev}]")

    expected = f"git+{REPOSITORY}?rev={rev}#{rev}"
    for crate in CRATES:
        sources = [p.get("source") for p in lock.get("package", []) if p["name"] == crate]
        if sources != [expected]:
            errors.append(f"Cargo.lock resolves {crate} to {sources}, expected [{expected}]")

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
    print(f"regol pinned to {rev}; licence lists agree")
    return 0


if __name__ == "__main__":
    sys.exit(main())

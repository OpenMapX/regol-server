#!/usr/bin/env python3
"""Compare regol-server with Overpass on every entry of a query corpus.

Both engines serve the same extract. For each corpus entry the script posts the
QL to both and compares the normalised elements: the (type, id) keys with their
multiplicity, tags, node coordinates, centres and way geometry within 1e-6
degrees, way `nodes`, and relation members (type, ref, role, and member
geometry when present). Relation members that are absent from the extract are
dropped from Overpass's answer first: regol drops them when it builds the GOL.
Overpass's `bounds` are not compared; regol-server does not emit them.

Every difference must be listed in the allowlist with a reason, or the script
exits 1.

Usage:
  equivalence.py --corpus corpus/openmapx.json --overpass URL --regol URL \
      --allowlist equivalence-allowlist.json --present-ids ids.txt

`--present-ids` lists the extract's objects, one per line, starting with
n<id>, w<id> or r<id>, as `osmium cat <pbf> -f opl` prints them.
"""

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import defaultdict

TOLERANCE = 1e-6
PREFIX = {"n": "node", "w": "way", "r": "relation"}


def post(url, ql):
    data = urllib.parse.urlencode({"data": ql}).encode()
    request = urllib.request.Request(url, data=data, method="POST")
    started = time.monotonic()
    try:
        with urllib.request.urlopen(request, timeout=180) as response:
            body = response.read()
            status = response.status
    except urllib.error.HTTPError as error:
        body = error.read()
        status = error.code
    elapsed = time.monotonic() - started
    try:
        parsed = json.loads(body) if status == 200 else None
    except ValueError:
        parsed = None
    return status, parsed, body, elapsed


def present_ids(path):
    present = set()
    with open(path, encoding="utf-8") as lines:
        for line in lines:
            token = line.split(" ", 1)[0].strip()
            if token[:1] in PREFIX and token[1:].isdigit():
                present.add((PREFIX[token[0]], int(token[1:])))
    return present


def close(a, b):
    return abs(a - b) <= TOLERANCE


def point(value):
    return None if value is None else (value["lat"], value["lon"])


def same_points(a, b):
    if a is None or b is None:
        return a is b
    return len(a) == len(b) and all(
        p is not None and q is not None and close(p[0], q[0]) and close(p[1], q[1])
        for p, q in zip(a, b)
    )


def normalise(element, present):
    members = element.get("members")
    if members is not None and present is not None:
        members = [m for m in members if (m["type"], m["ref"]) in present]
    return {
        "tags": element.get("tags") or {},
        "position": point(element) if "lat" in element else None,
        "center": point(element.get("center")),
        "nodes": element.get("nodes"),
        "geometry": [point(p) for p in element["geometry"]] if "geometry" in element else None,
        "members": None
        if members is None
        else [
            {
                "key": (m["type"], m["ref"], m.get("role", "")),
                "position": point(m) if "lat" in m else None,
                "geometry": [point(p) for p in m["geometry"]] if "geometry" in m else None,
            }
            for m in members
        ],
    }


def element_differences(a, b):
    """Field names in which two normalised elements differ."""
    fields = []
    if a["tags"] != b["tags"]:
        fields.append("tags")
    for field in ("position", "center"):
        if not same_points(
            None if a[field] is None else [a[field]],
            None if b[field] is None else [b[field]],
        ):
            fields.append(field)
    if a["nodes"] != b["nodes"]:
        fields.append("nodes")
    if not same_points(a["geometry"], b["geometry"]):
        fields.append("geometry")
    if (a["members"] is None) != (b["members"] is None):
        fields.append("members")
    elif a["members"] is not None:
        if [m["key"] for m in a["members"]] != [m["key"] for m in b["members"]]:
            fields.append("members")
        elif any(
            not same_points(
                None if x["position"] is None else [x["position"]],
                None if y["position"] is None else [y["position"]],
            )
            or not same_points(x["geometry"], y["geometry"])
            for x, y in zip(a["members"], b["members"])
        ):
            fields.append("member geometry")
    return fields


def by_key(elements, present):
    grouped = defaultdict(list)
    for element in elements:
        grouped[(element["type"], element["id"])].append(normalise(element, present))
    return grouped


def compare(overpass, regol, present):
    differences = []
    if overpass.get("remark") or regol.get("remark"):
        differences.append(
            f"remark: overpass {overpass.get('remark')!r}, regol-server {regol.get('remark')!r}"
        )
    a = by_key(overpass["elements"], present)
    b = by_key(regol["elements"], present=None)
    for key in sorted(set(a) | set(b)):
        name = f"{key[0]}/{key[1]}"
        if key not in b:
            differences.append(f"only in overpass: {name}")
        elif key not in a:
            differences.append(f"only in regol-server: {name}")
        elif len(a[key]) != len(b[key]):
            differences.append(
                f"count: {name} overpass {len(a[key])}, regol-server {len(b[key])}"
            )
        else:
            # Repeated elements come from separate `out` statements; pair them in order.
            for x, y in zip(a[key], b[key]):
                for field in element_differences(x, y):
                    differences.append(f"{field} differ: {name}")
    return differences


def allowed(entry_id, difference, allowlist, used):
    for index, rule in enumerate(allowlist):
        if rule["id"] == entry_id and rule["match"] in difference:
            used.add(index)
            return True
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--corpus", required=True)
    parser.add_argument("--overpass", required=True, help="Overpass /api/interpreter URL")
    parser.add_argument("--regol", required=True, help="regol-server /api/interpreter URL")
    parser.add_argument("--allowlist", required=True)
    parser.add_argument("--present-ids", required=True)
    args = parser.parse_args()

    with open(args.corpus, encoding="utf-8") as corpus_file:
        corpus = json.load(corpus_file)
    with open(args.allowlist, encoding="utf-8") as allowlist_file:
        allowlist = json.load(allowlist_file)
    for rule in allowlist:
        if not rule.get("id") or not rule.get("match") or not str(rule.get("reason", "")).strip():
            sys.exit(f"every allowlist entry needs an id, a match and a reason: {rule}")
    present = present_ids(args.present_ids)

    report = ["| entry | overpass | regol-server | result |", "|---|---|---|---|"]
    failures = []
    used = set()
    for entry in corpus:
        entry_id, ql = entry["id"], entry["ql"]
        o_status, o_json, o_body, o_time = post(args.overpass, ql)
        r_status, r_json, r_body, r_time = post(args.regol, ql)
        if o_status != 200 or o_json is None:
            failures.append(f"{entry_id}: overpass answered {o_status}: {o_body[:300]!r}")
            report.append(f"| {entry_id} | {o_status} | {r_status} | overpass failed |")
            continue
        if r_status != 200 or r_json is None:
            differences = [f"status: overpass {o_status}, regol-server {r_status}"]
            counts = f"{r_status}"
        else:
            differences = compare(o_json, r_json, present)
            counts = f"{len(r_json['elements'])} elements, {r_time * 1000:.0f} ms"
        unexpected = [d for d in differences if not allowed(entry_id, d, allowlist, used)]
        result = "same" if not differences else (
            f"{len(differences)} allowed" if not unexpected else f"{len(unexpected)} unexpected"
        )
        report.append(
            f"| {entry_id} | {len(o_json['elements'])} elements, {o_time * 1000:.0f} ms"
            f" | {counts} | {result} |"
        )
        failures.extend(f"{entry_id}: {d}" for d in unexpected[:50])
        if len(unexpected) > 50:
            failures.append(f"{entry_id}: … and {len(unexpected) - 50} more")

    unused = [rule for index, rule in enumerate(allowlist) if index not in used]
    lines = report + [""]
    if unused:
        lines.append("Allowlist entries that matched nothing (remove them):")
        lines.extend(f"- {rule['id']}: {rule['match']}" for rule in unused)
        lines.append("")
    if failures:
        lines.append("Differences not in the allowlist:")
        lines.extend(f"- {failure}" for failure in failures)
    else:
        lines.append("No unexpected differences.")
    text = "\n".join(lines) + "\n"
    print(text)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as summary_file:
            summary_file.write("## regol-server and Overpass\n\n" + text)
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()

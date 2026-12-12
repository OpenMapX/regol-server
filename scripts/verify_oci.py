#!/usr/bin/env python3
"""Check one BuildKit release layout, including the complete attestation graph."""

import argparse
import base64
import hashlib
import json
import re
from pathlib import Path

INDEX = "application/vnd.oci.image.index.v1+json"
MANIFEST = "application/vnd.oci.image.manifest.v1+json"
CONFIG = "application/vnd.oci.image.config.v1+json"
AMD64 = {"os": "linux", "architecture": "amd64"}
UNKNOWN = {"os": "unknown", "architecture": "unknown"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def verify(layout, expected, revision, version):
    def blob(descriptor, media_type):
        digest = descriptor["digest"]
        require(re.fullmatch("sha256:[0-9a-f]{64}", digest), "invalid digest")
        require(descriptor["mediaType"] == media_type, f"unexpected media type for {digest}")
        require(not descriptor.get("urls"), "external blob")
        data = (layout / "blobs" / "sha256" / digest[7:]).read_bytes()
        require(len(data) == descriptor["size"], f"size mismatch for {digest}")
        require(hashlib.sha256(data).hexdigest() == digest[7:], f"hash mismatch for {digest}")
        if "data" in descriptor:
            require(base64.b64decode(descriptor["data"], validate=True) == data, "inline data")
        return data

    def manifest(descriptor, kind=MANIFEST):
        doc = json.loads(blob(descriptor, kind))
        require(doc["schemaVersion"] == 2 and doc["mediaType"] == kind, "invalid manifest")
        return doc

    # index.json wraps the registry index. Only the latter is published.
    root, = json.loads((layout / "index.json").read_bytes())["manifests"]
    require(root["digest"] == expected, "index differs from build/scan")
    index = manifest(root, INDEX)
    runtime, = [d for d in index["manifests"] if d["platform"] == AMD64]
    attest, = [d for d in index["manifests"] if d["platform"] == UNKNOWN]
    require(len(index["manifests"]) == 2, "unexpected unscanned manifest")
    image = manifest(runtime)
    config = json.loads(blob(image["config"], CONFIG))
    require(all(config[k] == v for k, v in AMD64.items()), "config platform")
    settings = config["config"]
    require(settings["User"] == "nonroot", "runtime user")
    require(settings["Entrypoint"] == ["/regol-server"] and settings["Cmd"] == ["serve"], "command")
    labels = settings["Labels"]
    require(labels["org.opencontainers.image.revision"] == revision, "revision")
    require(labels["org.opencontainers.image.version"] == version, "version")
    require(image["layers"] and len(image["layers"]) == len(config["rootfs"]["diff_ids"]), "layers")
    for layer in image["layers"]:
        blob(layer, "application/vnd.oci.image.layer.v1.tar+gzip")

    annotations = attest["annotations"]
    require(annotations["vnd.docker.reference.type"] == "attestation-manifest", "attestation type")
    require(annotations["vnd.docker.reference.digest"] == runtime["digest"], "attestation link")
    evidence = manifest(attest)
    # BuildKit's OCI artifact form binds the whole attestation manifest to the
    # image. Its individual in-toto subjects can then be empty. Legacy image
    # attestations must carry the image digest in each statement.
    artifact = "artifactType" in evidence
    if artifact or "subject" in evidence:
        subject = evidence.get("subject", {})
        require(all(subject.get(k) == runtime[k] for k in ("mediaType", "digest", "size")),
                "manifest subject")
    if artifact:
        require(evidence["artifactType"] == "application/vnd.docker.attestation.manifest.v1+json",
                "attestation artifact type")
        require(blob(evidence["config"], "application/vnd.oci.empty.v1+json") == b"{}",
                "attestation config")
    else:
        blob(evidence["config"], CONFIG)
    found = set()
    for layer in evidence["layers"]:
        statement = json.loads(blob(layer, "application/vnd.in-toto+json"))
        predicate = statement["predicateType"]
        require(statement.get("predicate"), "empty predicate")
        require(layer["annotations"]["in-toto.io/predicate-type"] == predicate, "predicate mismatch")
        subjects = statement["subject"]
        require(isinstance(subjects, list) and (subjects or artifact) and all(
            item["digest"]["sha256"] == runtime["digest"][7:] for item in subjects
        ), "statement subject")
        if predicate in ("https://slsa.dev/provenance/v0.2", "https://slsa.dev/provenance/v1"):
            found.add("provenance")
        elif predicate == "https://spdx.dev/Document":
            found.add("SBOM")
        else:
            raise ValueError(f"unexpected predicate {predicate}")
    require(found == {"provenance", "SBOM"}, "missing provenance or SBOM")
    return runtime, image


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("layout", type=Path)
    parser.add_argument("digest")
    parser.add_argument("revision")
    parser.add_argument("version")
    parser.add_argument("--scan", type=Path)
    args = parser.parse_args()
    runtime, image = verify(args.layout, args.digest, args.revision, args.version)
    print("index", args.digest, "amd64", runtime["digest"], "config", image["config"]["digest"])
    if args.scan:
        # Trivy sees exactly one manifest, with the original config and layers.
        blobs = args.scan / "blobs" / "sha256"
        blobs.mkdir(parents=True)
        for descriptor in [runtime, image["config"], *image["layers"]]:
            name = descriptor["digest"][7:]
            target = blobs / name
            if not target.exists():
                target.hardlink_to(args.layout / "blobs" / "sha256" / name)
        (args.scan / "oci-layout").write_text(json.dumps({"imageLayoutVersion": "1.0.0"}))
        (args.scan / "index.json").write_text(json.dumps({
            "schemaVersion": 2, "mediaType": INDEX, "manifests": [runtime],
        }))


if __name__ == "__main__":
    main()

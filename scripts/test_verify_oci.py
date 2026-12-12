"""Small synthetic BuildKit layout for the release verifier, without registry access."""

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

from verify_oci import AMD64, CONFIG, INDEX, MANIFEST, UNKNOWN, verify


def candidate(layout, *, user="nonroot", link=None, subject=None, sbom=True, extra=False,
              artifact=False, manifest_link=None, empty_subjects=False, config_data="e30="):
    blobs = layout / "blobs" / "sha256"
    blobs.mkdir(parents=True, exist_ok=True)

    def blob(obj, media_type, **kwargs):
        data = json.dumps(obj).encode()
        digest = hashlib.sha256(data).hexdigest()
        (blobs / digest).write_bytes(data)
        return dict(mediaType=media_type, size=len(data), digest=f"sha256:{digest}", **kwargs)

    def manifest(config, layers, platform, **fields):
        return blob(dict(mediaType=MANIFEST, schemaVersion=2, config=config, layers=layers, **fields),
                    MANIFEST, platform=platform)

    config = blob(dict(**AMD64, rootfs={"diff_ids": ["same"]}, config={
        "User": user, "Entrypoint": ["/regol-server"], "Cmd": ["serve"],
        "Labels": {"org.opencontainers.image.revision": "rev", "org.opencontainers.image.version": "1"},
    }), CONFIG)
    layer = blob("same layer", "application/vnd.oci.image.layer.v1.tar+gzip")
    image = manifest(config, [layer], AMD64)
    kinds = ["https://slsa.dev/provenance/v1"]
    if sbom:
        kinds.append("https://spdx.dev/Document")
    fields = {}
    if artifact:
        fields = dict(artifactType="application/vnd.docker.attestation.manifest.v1+json",
                      subject=dict(mediaType=MANIFEST, size=image["size"],
                                   digest=manifest_link or image["digest"]))
        attestation_config = blob({}, "application/vnd.oci.empty.v1+json", data=config_data)
    else:
        attestation_config = blob({}, CONFIG)
    subjects = [] if empty_subjects else [{"digest": {"sha256": subject or image["digest"][7:]}}]
    attest = manifest(attestation_config, [
        blob(dict(predicateType=kind, predicate={"test": True},
                  subject=subjects),
             "application/vnd.in-toto+json", annotations={"in-toto.io/predicate-type": kind})
        for kind in kinds
    ], UNKNOWN, **fields)
    attest["annotations"] = {"vnd.docker.reference.type": "attestation-manifest",
                             "vnd.docker.reference.digest": link or image["digest"]}
    manifests = [image, attest]
    if extra:
        manifests.append(dict(image, platform={"os": "linux", "architecture": "arm64"}))
    root = blob(dict(mediaType=INDEX, schemaVersion=2, manifests=manifests), INDEX)
    (layout / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [root]}))
    return root["digest"], blobs / layer["digest"][7:]


class Release(unittest.TestCase):
    def test_oci_artifact_binds_empty_statement_subjects_to_the_runtime(self):
        with tempfile.TemporaryDirectory() as work:
            layout = Path(work)
            digest, _ = candidate(layout, artifact=True, empty_subjects=True)
            verify(layout, digest, "rev", "1")
            for changes, reason in [
                ({"artifact": True, "empty_subjects": True, "manifest_link": "other"}, "manifest subject"),
                ({"artifact": True, "subject": "other"}, "statement subject"),
                ({"artifact": True, "config_data": "e30K"}, "inline data"),
                ({"empty_subjects": True}, "statement subject"),
            ]:
                other, _ = candidate(layout, **changes)
                with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, reason):
                    verify(layout, other, "rev", "1")

    def test_only_the_scanned_image_with_linked_evidence(self):
        with tempfile.TemporaryDirectory() as work:
            layout = Path(work)
            digest, layer = candidate(layout)
            verify(layout, digest, "rev", "1")
            with self.assertRaisesRegex(ValueError, "index differs"):
                verify(layout, "sha256:" + "0" * 64, "rev", "1")
            layer.write_bytes(b"x" * layer.stat().st_size)
            with self.assertRaisesRegex(ValueError, "hash mismatch"):
                verify(layout, digest, "rev", "1")
            for changes, reason in [
                ({"user": "0"}, "runtime user"), ({"link": "other"}, "attestation link"),
                ({"subject": "other"}, "statement subject"), ({"sbom": False}, "missing provenance or SBOM"),
                ({"extra": True}, "unscanned manifest"),
            ]:
                other, _ = candidate(layout, **changes)
                with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, reason):
                    verify(layout, other, "rev", "1")


if __name__ == "__main__":
    unittest.main()

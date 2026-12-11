# regol-server

An Apache-2.0 Overpass-compatible HTTP server over [regol](https://regol.org)
GOL files. It answers the Overpass QL subset that OpenMapX uses; other QL gets
an Overpass-style static error. It builds its GOL from one OSM PBF and swaps in
a new one without downtime when the PBF changes.

This repository pins the OpenMapX regol fork (`openmapx-integration` branch)
while its output modifiers, ID filter and intersected way membership changes
await upstream review. Upstream discussion: pending (the owner controls
publication).

## Commands

| Command | Purpose |
| --- | --- |
| `regol-server serve` (the default) | Serve the Overpass API on `REGOL_LISTEN` |
| `regol-server build <pbf> <out> [--memory-limit-mib N]` | Build a GOL; the server runs this as a child process |
| `regol-server healthcheck` | Exit 0 when `/healthz` answers 200 (for the distroless image) |
| `regol-server corpus <file>` | Run every `ql` of a JSON array of `{id, ql}` against the fixture GOL; exit nonzero naming each entry that answered 400 or a remark |

## HTTP

- `POST /api/interpreter` with a form `data=` field or the QL as the body, and
  `GET /api/interpreter?data=`.
- `GET /api/status`: Overpass-like status text plus `regol: data`, `regol: gol`
  and `regol: build` lines. 503 until the first GOL is in service.
- `GET /healthz`: 200 when a GOL is in service, otherwise 503.
- Every response carries `X-OSM-Query-Engine: regol-server`.

Errors use Overpass's wording: a compile error is HTTP 400 with an HTML page; a
timeout and a regol budget limit are HTTP 200 with no elements and the remarks
`runtime error: Query timed out in "query" at line 1 after N seconds.` and
`runtime error: Query run out of memory using about 0 MB of RAM. (regol: …)`.
When all query slots are busy, a request waits up to `REGOL_QUEUE_WAIT_SECONDS`
(never beyond its own timeout) before 429. Without a GOL, queries get 503 with
`Retry-After: 30`. Responses are capped at 64 MiB.

## Configuration

| Environment variable | Default |
| --- | --- |
| `REGOL_OSM_SOURCE` | `/osm/data.osm.pbf` |
| `REGOL_DATA_DIR` | `/var/lib/regol` |
| `REGOL_LISTEN` | `0.0.0.0:8080` |
| `REGOL_MAX_TIMEOUT_SECONDS` | 180 |
| `REGOL_MAX_CONCURRENT_QUERIES` | available CPU count |
| `REGOL_QUEUE_WAIT_SECONDS` | 15 |
| `REGOL_BUILD_MEMORY_MIB` | 60 % of the cgroup `memory.max`; 2048 MiB if unlimited |
| `REGOL_SOURCE_POLL_SECONDS` | 300 |

The server rebuilds when no GOL is in service, when the PBF's device, inode,
size or mtime has changed and stayed the same for two polls, or when the build
fingerprint (server version, regol version, build options) changes. A missing
PBF, as during a relink, changes nothing. A build needs free space of 2.5 × the
PBF; a failed build keeps the current GOL and retries after 5 minutes, doubling
up to 6 hours. `state.json` in the data directory records the GOL in service.

## Image

`ghcr.io/openmapx/regol-server`, `linux/amd64`, distroless, user `nonroot`,
port 8080. It contains `/regol-server`, the fixture GOL at
`/usr/share/regol/fixture.gol` and the crate licences at
`/usr/share/doc/regol-server/THIRD_PARTY_LICENSES.html`.

```sh
docker run --rm -v /path/to/extract-dir:/osm:ro -v regol-data:/var/lib/regol \
  -p 127.0.0.1:8084:8080 ghcr.io/openmapx/regol-server:<version>
```

## Development

Use Rust 1.91: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
`cargo test`, `cargo deny check`. Low-memory machines should set
`CARGO_BUILD_JOBS=1`, and `docker build --build-arg BUILD_JOBS=1`.

`tests/fixtures/area.osm.pbf` covers Kaarst, Neuss and western Düsseldorf (see
its NOTICE for the ODbL attribution). Tests build its GOL once in Cargo's
target directory; no GOL is committed. Regenerate the serialisation goldens with
`UPDATE_GOLDEN=1 cargo test --test serialize` and review the diff.

`corpus/openmapx.json` is a copy of OpenMapX's `scripts/osm-query-corpus.json`.
`tests/corpus.rs` lists the entries the pinned regol cannot run yet; at present
that is `poi-preset-empty`, the empty union `(\n);`, which Overpass answers with
no elements and regol refuses.

## Workflows

- `ci.yml`: fmt, clippy, tests, cargo-deny, and an image build with a size check.
- `release.yml` (tags `v*`): builds by digest with SBOM and provenance, gates on
  fixable HIGH and CRITICAL Trivy findings, then tags
  `ghcr.io/openmapx/regol-server:<version>` and writes the digest to the release.
- `equivalence.yml` (weekly and on dispatch): runs the corpus on Overpass and
  regol-server, both loaded from the fixture extract, and compares the elements
  with `scripts/equivalence.py`. Every allowed difference is listed with its
  reason in `equivalence-allowlist.json`.
- `corpus-weekly.yml` (weekly and on dispatch): runs the corpus from OpenMapX
  `main` and opens an issue when it fails.

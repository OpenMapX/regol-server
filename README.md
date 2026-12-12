# regol-server

An Apache-2.0 Overpass-compatible HTTP server over [regol](https://regol.org)
GOL files. It answers the Overpass QL subset that OpenMapX uses; other QL gets
an Overpass-style static error. It builds its GOL from one OSM PBF and swaps in
a new one without downtime when the PBF changes.

This repository pins the OpenMapX regol fork at
[`f9bb7525`](https://github.com/OpenMapX/regol/commit/f9bb75253fffc8a6acc31ca52c82c36023a05f3b)
on `openmapx-integration` for output modifiers, ID filters and intersected
way membership. ID filters respect the global bounding box. The engine
rejects ID zero and explicit geometry flags on count output. See the
[upstream discussion](https://github.com/regol-gis/regol/issues/25).

The service has no authentication. Run it on a trusted network and restrict
access to trusted clients. Keep the PBF mount read-only. Replace the source
by relinking an immutable file, never by rewriting it in place.

## Commands

| Command | Purpose |
| --- | --- |
| `regol-server serve` (the default) | Serve the Overpass API on `REGOL_LISTEN` |
| `regol-server build <pbf> <out> [--memory-limit-mib N]` | Build a GOL; the server runs this as a child process |
| `regol-server healthcheck` | Exit 0 when `/healthz` answers 200 (for the distroless image) |
| `regol-server corpus <file> [--expectations <file>]` | Run every `ql` of a JSON array of `{id, ql}` against the fixture GOL; exit nonzero naming each entry that answered 400, a remark, or, when an expectations file is given, fewer elements than its `minElements` |

## HTTP

- `POST /api/interpreter` with a form `data=` field or the QL as the body, and
  `GET /api/interpreter?data=`.
- `GET /api/status`: Overpass-like status text plus `regol: data`, `regol: gol`
  and `regol: build` lines. 503 until the first GOL is in service.
- `GET /healthz`: 200 when a GOL is in service, otherwise 503.
- Every response carries `X-OSM-Query-Engine: regol-server`.

Errors use Overpass's wording:

- A compile error is HTTP 400 with an HTML page, `line N: static error: …`.
- A timeout and a regol budget limit are HTTP 200 with no elements and the
  remarks `runtime error: Query timed out in "query" at line 1 after N seconds.`
  and `runtime error: Query run out of memory using about 0 MB of RAM. (regol: …)`.
  No other remark is emitted.
- Every other runtime error is HTTP 400 with `line 1: runtime error: …`. That
  includes internal failures, such as a way whose node IDs and geometry would
  not align, a GOL read error while writing the answer, or a panic; these are
  also logged at error level. A 400 lets OpenMapX move on to a local Overpass,
  where a 500 would end its chain.
- A query's `[timeout:…]` (Overpass's default 180 s, capped by
  `REGOL_MAX_TIMEOUT_SECONDS`) runs from the request's arrival, so the queue wait
  counts against it.
- When all query slots are busy, a request waits for one up to
  `REGOL_QUEUE_WAIT_SECONDS` and at most half its own timeout, and then gets
  429. A request whose slot comes with less than half its timeout left also
  gets 429 instead of running into the timeout remark: a remark would end
  OpenMapX's engine chain, while a 429 lets it move on. At most four requests
  per slot compile or wait; any more get 429 at once.
- A client that disconnects cancels its query, which gives its slot back at
  its next check.
- Without a GOL, queries get 503 with `Retry-After: 30`.
- Request bodies are limited to 1 MiB (413 beyond). Up to four uploads
  per slot may hold a request buffer. Reading a body takes at most 15 s,
  capped by the server timeout, then returns 408. Upload and compilation
  time both count against the query timeout and saturation cutoffs.
- Each query can collect up to 250,000 feature handles across all output
  groups, including repeats. Each response can hold up to 64 MiB. Hitting
  either limit returns the empty budget remark. Responses are buffered so
  an expired query can still return a timeout remark without partial data.
  At most two JSON response buffers per slot can be in use, including
  completed bodies awaiting transmission. Buffer exhaustion returns 429.
- Every output sorts by type (node, way, relation) and ID before applying
  its limit, including `out qt N`. If the executor skips unusable geometry
  or references during selection, the server refuses the partial result
  with a runtime 400.

Output differs from Overpass in a few known ways: `out geom` gives ways and
relations no `bounds`, and relation members outside the extract are missing.
`timestamp_osm_base` is the PBF header's replication timestamp; a PBF without
one, such as an `osmium extract`, gives the file's mtime instead, which the
`regol: data` status line marks with `(the PBF's mtime)`.

## Configuration

| Environment variable | Default |
| --- | --- |
| `REGOL_OSM_SOURCE` | `/osm/data.osm.pbf` |
| `REGOL_DATA_DIR` | `/var/lib/regol` |
| `REGOL_LISTEN` | `0.0.0.0:8080` |
| `REGOL_MAX_TIMEOUT_SECONDS` | 180; at most 3600 |
| `REGOL_MAX_CONCURRENT_QUERIES` | available CPU count |
| `REGOL_QUEUE_WAIT_SECONDS` | 15 |
| `REGOL_BUILD_MEMORY_MIB` | 60 % of the cgroup `memory.max`; 2048 MiB if unlimited |
| `REGOL_BUILD_TIMEOUT_SECONDS` | 21600 (6 hours) |
| `REGOL_SOURCE_POLL_SECONDS` | 300 |

The server rebuilds when no GOL is in service, when the PBF's device, inode,
size or mtime has changed and stayed the same for two polls, or when the build
fingerprint (server version, regol version, build options) changes. A missing
PBF, as during a relink, changes nothing. A build needs free space of 2.5 × the
PBF in addition to the current and previous snapshots. Allow extra space for
spill files. The poll checks the identity again on the opened PBF, reads its
header and passes that descriptor to the child via Linux /proc/self/fd/0.
The pinned library exposes feature bounds only. The smoke check looks up a
known typed ID again inside its bounds and runs a 0.001° count query at their
centre. A sparse box can legitimately contain zero nodes.

Give `REGOL_DATA_DIR` exclusively to this server on a local filesystem with
file locks, hard links and durable rename. For bind mounts, use a private
directory owned by the runtime user (65532 in the image), with mode 0700.
The path and its parents must be trusted. Never modify a mapped GOL. The
server binds its listener first and locks the directory for its lifetime.
A build inherits that lock across exec. On Linux the kernel sends the child
SIGKILL if its parent dies. The child checks the parent PID after arming the
signal so a death during startup cannot leave a stalled builder holding
the lock.

After syncing the new GOL, the server replaces `state.previous.json` and
`state.json` via separate exclusive temporary files, fsyncs and renames.
The first build writes both manifests for the same GOL. Subsequent builds
retain the previous GOL and unlink only the older recorded generation after
both writes succeed. Startup tries the previous manifest if the primary or
its GOL cannot be read. An invalid record without a usable fallback stops
rebuilds. Check the log, restore a known-good manifest and GOL together,
then restart.

Each attempt gets a private `.regol-build-*` directory for the output and
spill files. Once the child has been reaped, the server removes that directory
on failure or links the validated GOL into place and removes the staging
files. A server crash or an unconfirmed child exit can leave staging files.
Unknown GOLs and generations whose manifest publication may have failed
stay on disk. Inspect leftovers offline before removing any. Never infer
freshness from a filename.

The server records an interrupted attempt before spawning the build. A
failure, panic or watchdog timeout keeps the serving GOL and retries after
5 minutes, doubling up to 6 hours. A restart honours the recorded retry time.
A new source, build fingerprint or build memory resets the backoff. The
watchdog and orderly shutdown kill and reap a running build. The server
registers SIGTERM and SIGINT handlers before binding the listener or
locking the data directory. Either signal stops polling and interrupts
the builder, including during startup. The final shutdown check
runs after syncing the new GOL, immediately before creating its hard link.
A shutdown observed by that check leaves the old generation in service.
Once the check passes, publication runs to completion through the hard
link, directory sync, both manifest writes and the in-memory swap.

HTTP connections get up to three seconds to drain. The server then drops
remaining connections and joins the lifecycle thread before exiting.
The HTTP deadline does not cut short a file sync or publication. A lifecycle
thread that terminates unexpectedly causes the server to exit.

`REGOL_BUILD_MEMORY_MIB` controls when the builder spills to disk. RSS can
exceed it. The child requests `oom_score_adj=1000` on Linux as a best-effort
preference for individual OOM kills. An OOM can still kill the server, and
a cgroup-wide kill can terminate both processes.

## Image

`ghcr.io/openmapx/regol-server` runs on `linux/amd64` as `nonroot` (UID 65532)
and listens on port 8080. The Dockerfile pins both `rust:1.91-trixie` and
`gcr.io/distroless/cc-debian13:nonroot` by digest so the builder and runtime
use Debian 13's glibc. Renovate groups digest updates for these two images.

The image includes the following files.

- `/regol-server`;
- the fixture GOL at `/usr/share/regol/fixture.gol`, built from
  `tests/fixtures/area.osm.pbf`. It is OpenStreetMap data, © OpenStreetMap
  contributors, under the ODbL 1.0; its notice is at `/usr/share/regol/NOTICE`;
- the corpus's minimum element counts at
  `/usr/share/regol/corpus-expectations.json`, for
  `corpus --expectations /usr/share/regol/corpus-expectations.json`. `corpus`
  never applies them by default: OpenMapX runs its own, possibly newer, corpus
  against a pinned image, and an entry there that kept its ID but changed its
  query must not fail on this image's counts;
- the crate licences at `/usr/share/doc/regol-server/THIRD_PARTY_LICENSES.html`.

```sh
docker run --rm -v /path/to/extract-dir:/osm:ro -v regol-data:/var/lib/regol \
  -p 127.0.0.1:8084:8080 ghcr.io/openmapx/regol-server:<version>
```

## Development

Use Rust 1.91 and start with `cargo fetch --locked`. The budget tests use
offline metadata for every platform. Run `cargo fmt --check`,
`cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`
and `cargo deny check`. Low-memory machines should set
`CARGO_BUILD_JOBS=1`, and `docker build --build-arg BUILD_JOBS=1`.

`tests/fixtures/area.osm.pbf` covers Kaarst, Neuss and western Düsseldorf (see
its NOTICE for the ODbL attribution). Tests build its GOL once in Cargo's
target directory. The cache key covers the PBF bytes and build fingerprint.
The synthetic edge cases in `tests/fixtures/edges.opl` include winter sports
areas, an unclosed multipolygon and a relation with a member outside the
extract. Rebuild that small fixture with
`osmium cat tests/fixtures/edges.opl -O -o tests/fixtures/edges.osm.pbf`.

The CLI rejects an empty corpus. For the committed queries the Rust tests
also check counts and SHA-256 digests of the JSON element arrays, with object
keys sorted and all array order preserved. To regenerate after an intentional
change, run `UPDATE_GOLDEN=1 cargo test --locked --test serialize --test corpus`,
review the diff and run again without `UPDATE_GOLDEN`.

`corpus/openmapx.json` is a copy of OpenMapX's `scripts/osm-query-corpus.json`;
its format stays OpenMapX's. `corpus/expectations.json` gives each entry a
`minElements`, the element count measured on the fixture GOL, so that an empty
answer fails. `winter-sports-areas` is 0: the fixture area has no
`landuse=winter_sports` or `site=piste` features.
`tests/corpus.rs`, the CI image job and `corpus-weekly.yml` pass this file
with `--expectations` and expect every entry to pass.

regol and regol-overpass come from one revision of the fork, set in
`Cargo.toml`'s `[patch.crates-io]` and in `deny.toml`'s `allow-git`. cargo-deny
matches `allow-git` by repository URL only and ignores `?rev=`, so
`scripts/check-pins.py` (a CI job) asserts that `Cargo.lock` resolves both
crates to that revision, and that `deny.toml`'s licence list matches
`about.toml`'s.

regol-overpass reports its budgets only as message text.
`tests/budget_messages.rs` reads the pinned regol-overpass source and fails
when a limit message appears, disappears or is classified wrongly; classify a
new one in that test and in `BUDGET_MESSAGES` in `src/interpreter.rs`. It does
the same for regol's `Error::Limit` names (`resource limit exceeded: …`): the
work and size budgets of `regol::Limits` are in `REGOL_BUDGET_LIMITS`, while
limits that signal a corrupt GOL or deep nesting, such as `R-tree depth`, stay
runtime-error 400s. The per-feature size limits (`tags`, `relation members`,
`way coordinates` and the like) count as budgets too. At regol's defaults no
valid OSM feature reaches them, so in practice only a damaged GOL would, and
then the remark makes a client shrink its area in vain until the GOL is
rebuilt.

## Before the first release

Configure these GitHub settings before creating a release tag.

- Protect `main` with a branch ruleset requiring reviewed pull requests
  and passing CI, including for changes to workflows. Block force pushes
  and deletion.
- Protect `v*` tags. Restrict creation to release maintainers and disallow
  updates and deletion. Use separate creation and immutability rulesets
  so permission to create a tag cannot bypass the other restrictions.
- Set the default Actions token permissions to read-only.
- Create the `release` environment with required reviewers, allow deployments
  only from matching `v*` tags, and disable administrator bypass. Both the
  package publisher and release notes job use this environment.
- Allow the repository to publish the `openmapx/regol-server` package in
  GHCR. Check organization package creation permissions and grant this
  repository Actions write access if the package already exists. After
  the first publish, make the package public and verify an anonymous pull
  by digest before pinning it in OpenMapX.
- Enable Issues so the weekly corpus job can report failures.

## Workflows

- `ci.yml` checks pins and the OCI verifier, fetches locked dependencies
  from a cold dependency cache, runs fmt, clippy, tests and cargo-deny, and
  builds the image. Its 80 MB limit means strictly fewer than 80,000,000
  bytes in the uncompressed root filesystem tar from `docker export` of
  a newly created container. This includes tar headers and padding.
- `release.yml` runs on version tags. Protect release tags and workflow
  changes and restrict package writes to approved publishers. Verify public
  pull access to the GHCR package before pinning the first release.
  - The check job requires a tag matching Cargo.toml, main ancestry and a
    successful main push CI run for that commit. It also checks the budget
    tests with a fresh locked fetch.
  - The read-only scan job builds one linux/amd64 OCI archive with BuildKit
    SBOM and provenance. It verifies the index, runtime config including
    nonroot user, layers and in-toto subjects. The verified amd64 image
    must pass the same size check as CI, including a successful, nonempty
    export. Trivy checks that manifest for fixable HIGH and CRITICAL
    vulnerabilities. Only a passing archive goes to the publisher.
  - Only the publisher can write packages. It checks the archive checksum
    and index digest supplied by the scan job, revalidates the graph and
    copies it by digest with Skopeo. It downloads the graph again and
    verifies it before assigning the version tag, then checks the tag digest.
  - Only the release notes job can write repository contents.
- `equivalence.yml` (weekly and on dispatch): runs the corpus on Overpass and
  regol-server, both loaded from the fixture extract, and compares the elements
  with `scripts/equivalence.py`. Every allowed difference is listed with its
  reason in `equivalence-allowlist.json`.
- `corpus-weekly.yml` (weekly and on dispatch): runs the corpus from OpenMapX
  `main` with read access. Only the separate reporting job can create or
  update the issue after a fetch, build or validation failure.

Renovate updates the Rust crates, the pinned actions and images, and, through
regex managers, cargo-auditable and cargo-about in the `Dockerfile`, cargo-deny
in `ci.yml` (held below 0.22, which needs Rust 1.95) and the Trivy version in
`release.yml`.

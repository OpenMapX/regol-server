# regol-server

An Apache-2.0 Overpass-compatible HTTP server over [regol](https://regol.org).
Supports the OpenMapX query subset; unsupported QL returns a static error.
This repository pins the OpenMapX regol integration fork while its output modifiers,
ID filters and intersected way membership changes await upstream review.
Upstream discussion: pending (the owner controls publication).

## Commands

`regol-server serve` (the default), `build <pbf> <out> [--memory-limit-mib N]`,
`healthcheck`, and `corpus <file>`.

| Environment variable | Default |
| --- | --- |
| REGOL_OSM_SOURCE | /osm/data.osm.pbf |
| REGOL_DATA_DIR | /var/lib/regol |
| REGOL_LISTEN | 0.0.0.0:8080 |
| REGOL_MAX_TIMEOUT_SECONDS | 180 |
| REGOL_MAX_CONCURRENT_QUERIES | available CPU count |
| REGOL_QUEUE_WAIT_SECONDS | 15 |
| REGOL_BUILD_MEMORY_MIB | 60% of cgroup memory.max; 2048 MiB if unlimited |
| REGOL_SOURCE_POLL_SECONDS | 300 |

The fixture PBF covers Kaarst, Neuss and western Düsseldorf. See its NOTICE for
ODbL attribution. Tests build its GOL once in the Cargo target directory; no GOL
is committed. The runtime image builds and includes the same fixture for corpus
checks. The deployment target is linux/amd64, port 8080 (host 127.0.0.1:8084).

Use Rust 1.91: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
`cargo test`, `cargo deny check`. Low-memory machines should set
`CARGO_BUILD_JOBS=1`.

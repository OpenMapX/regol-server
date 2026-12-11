# syntax=docker/dockerfile:1

# Builder: the server with an embedded dependency list for scanners, the
# third-party licence notices and the fixture GOL for `regol-server corpus`.
FROM rust:1.91-bookworm@sha256:c1e5f19e773b7878c3f7a805dd00a495e747acbdc76fb2337a4ebf0418896b33 AS builder
# Parallel rustc jobs; empty means one per CPU. Low-memory hosts pass 1.
ARG BUILD_JOBS=
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo install --locked ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} cargo-auditable@0.7.8
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo install --locked ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} --features cli cargo-about@0.9.3
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs about.toml about.hbs ./
COPY src ./src
COPY tests/fixtures/area.osm.pbf ./tests/fixtures/area.osm.pbf
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo auditable build --locked --release ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} \
 && install -D target/release/regol-server /out/regol-server \
 && cargo about generate --locked --fail about.hbs -o /out/THIRD_PARTY_LICENSES.html
# regol writes the GOL with mode 0600; the image runs as nonroot.
RUN /out/regol-server build tests/fixtures/area.osm.pbf /out/fixture.gol \
 && chmod 0644 /out/fixture.gol \
 && mkdir /out/data

FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
LABEL org.opencontainers.image.title="regol-server" \
      org.opencontainers.image.description="Overpass-compatible HTTP server over regol GOL snapshots. The bundled fixture data in /usr/share/regol is © OpenStreetMap contributors, ODbL 1.0 (see /usr/share/regol/NOTICE)." \
      org.opencontainers.image.source="https://github.com/OpenMapX/regol-server" \
      org.opencontainers.image.licenses="Apache-2.0"
COPY --from=builder /out/regol-server /regol-server
COPY --from=builder /out/fixture.gol /usr/share/regol/fixture.gol
# The fixture GOL is OpenStreetMap data under the ODbL; its notice travels with it.
COPY tests/fixtures/NOTICE /usr/share/regol/NOTICE
COPY corpus/expectations.json /usr/share/regol/corpus-expectations.json
COPY --from=builder /out/THIRD_PARTY_LICENSES.html /usr/share/doc/regol-server/THIRD_PARTY_LICENSES.html
# A named volume at the data directory inherits this owner.
COPY --from=builder --chown=65532:65532 /out/data /var/lib/regol
USER nonroot
EXPOSE 8080
ENTRYPOINT ["/regol-server"]
CMD ["serve"]

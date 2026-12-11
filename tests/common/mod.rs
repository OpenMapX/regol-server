#![allow(dead_code)]

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use http_body_util::BodyExt;
use regol::{Library, source::MappedFile};
use regol_server::library::Served;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// The committed fixture extract.
pub fn fixture_pbf() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/area.osm.pbf")
}

/// The fixture GOL, built once from the committed PBF into Cargo's target
/// directory. A file lock serialises test binaries that start together.
pub fn fixture_path() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture(&fixture_pbf()))
}

pub fn edges_pbf() -> PathBuf {
    fixture_pbf().with_file_name("edges.osm.pbf")
}

pub fn edges_path() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture(&edges_pbf()))
}

pub fn fixture_key(bytes: &[u8], fingerprint: &str) -> String {
    let digest = Sha256::new()
        .chain_update(Sha256::digest(bytes))
        .chain_update(fingerprint)
        .finalize();
    format!("fixture-{digest:x}.gol")
}

fn build_fixture(pbf: &Path) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(dir).unwrap();
    let lock = File::create(dir.join("fixture.lock")).unwrap();
    lock.lock().unwrap();
    let path = dir.join(fixture_key(
        &std::fs::read(pbf).unwrap(),
        &regol_server::builder::fingerprint(),
    ));
    if !path.exists() {
        regol::build::build_pbf(pbf, &path).unwrap();
    }
    path
}

pub fn fixture() -> Library<MappedFile> {
    fixture_with(regol::Limits::default())
}

pub fn fixture_with(limits: regol::Limits) -> Library<MappedFile> {
    // SAFETY: the fixture is written once, atomically, and never modified.
    Library::with_limits(unsafe { MappedFile::open(fixture_path()).unwrap() }, limits).unwrap()
}

pub const TIMESTAMP: &str = "2026-12-11T00:00:00Z";

pub fn served(library: Library<MappedFile>) -> Served {
    Served {
        library,
        gol: "fixture.gol".into(),
        timestamp_osm_base: TIMESTAMP.into(),
        timestamp_from_mtime: false,
    }
}

/// A request to the router, answered in memory.
pub async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = body.collect().await.unwrap().to_bytes().to_vec();
    (parts.status, parts.headers, body)
}

pub fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

pub fn get_query(ql: &str) -> Request<Body> {
    let query = serde_urlencoded::to_string([("data", ql)]).unwrap();
    get(&format!("/api/interpreter?{query}"))
}

pub fn post_form(ql: &str) -> Request<Body> {
    Request::post("/api/interpreter")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(
            serde_urlencoded::to_string([("data", ql)]).unwrap(),
        ))
        .unwrap()
}

pub fn post_raw(ql: &str) -> Request<Body> {
    Request::post("/api/interpreter")
        .body(Body::from(ql.to_owned()))
        .unwrap()
}

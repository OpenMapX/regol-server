#![allow(dead_code)]

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use regol::{Library, source::MappedFile};

/// The committed fixture extract.
pub fn fixture_pbf() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/area.osm.pbf")
}

/// The fixture GOL, built once from the committed PBF into Cargo's target
/// directory. A file lock serialises test binaries that start together.
pub fn fixture_path() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(dir).unwrap();
        let lock = File::create(dir.join("fixture.lock")).unwrap();
        lock.lock().unwrap();
        let pbf = fixture_pbf();
        let size = std::fs::metadata(&pbf).unwrap().len();
        let path = dir.join(format!(
            "fixture-{}-{size}.gol",
            regol_server::REGOL_VERSION
        ));
        if !path.exists() {
            // regol publishes the output atomically.
            regol::build::build_pbf(&pbf, &path).unwrap();
        }
        path
    })
}

pub fn fixture() -> Library<MappedFile> {
    // SAFETY: the fixture is written once, atomically, and never modified.
    Library::new(unsafe { MappedFile::open(fixture_path()).unwrap() }).unwrap()
}

//! The GOL in service.

use std::sync::Arc;

use arc_swap::ArcSwapOption;
use regol::{Library, source::MappedFile};

/// A memory-mapped GOL.
pub type Gol = Library<MappedFile>;

/// A GOL in service, with what responses report about it.
pub struct Served {
    pub library: Gol,
    /// The GOL's file name in the data directory.
    pub gol: String,
    /// The source PBF's replication timestamp, as Overpass's `timestamp_osm_base`.
    pub timestamp_osm_base: String,
}

/// The GOL that new queries use. A query keeps the `Arc` it started with, and
/// with it the mapping, until it finishes, even after a swap unlinks the file.
#[derive(Default)]
pub struct LibraryHandle(ArcSwapOption<Served>);

impl LibraryHandle {
    pub fn current(&self) -> Option<Arc<Served>> {
        self.0.load_full()
    }

    /// Put a GOL in service and return the one it replaces.
    pub fn swap(&self, served: Served) -> Option<Arc<Served>> {
        self.0.swap(Some(Arc::new(served)))
    }
}

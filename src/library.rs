//! The GOL lifecycle: the GOL in service, its recorded state, the source poll,
//! builds and the swap.

use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use arc_swap::ArcSwapOption;
use regol::{Library, source::MappedFile};
use serde::{Deserialize, Serialize};

use crate::{
    builder::{self, Env},
    config::Config,
};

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

/// Map a GOL that this server wrote and never modifies.
pub fn open_gol(path: &Path) -> Result<Gol, String> {
    // SAFETY: GOLs in the data directory are published once by an atomic
    // rename and are only ever unlinked, never modified or truncated.
    let source = unsafe { MappedFile::open(path) }
        .map_err(|e| format!("cannot map {}: {e}", path.display()))?;
    Library::new(source).map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// The identity of the source PBF. A relink gives a new inode.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceId {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    /// Read during a build; empty while polling.
    #[serde(default)]
    pub replication_timestamp: String,
}

impl SourceId {
    pub fn read(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ns: meta
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec()),
            replication_timestamp: String::new(),
        })
    }

    pub fn same_file(&self, other: &Self) -> bool {
        (self.dev, self.ino, self.size, self.mtime_ns)
            == (other.dev, other.ino, other.size, other.mtime_ns)
    }
}

/// What `state.json` records about the GOL in service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub gol: String,
    pub source: SourceId,
    pub fingerprint: String,
    pub built_at: String,
}

pub const STATE_FILE: &str = "state.json";

impl State {
    pub fn load(dir: &Path) -> io::Result<Option<Self>> {
        match fs::read(dir.join(STATE_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write through a temporary file, fsync it, rename it, then fsync the directory.
    pub fn store(&self, dir: &Path) -> io::Result<()> {
        let temporary = dir.join(format!("{STATE_FILE}.tmp"));
        let mut file = File::create(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(self).map_err(io::Error::other)?)?;
        file.sync_all()?;
        fs::rename(&temporary, dir.join(STATE_FILE))?;
        File::open(dir)?.sync_all()
    }
}

/// The build state shown by `/api/status`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BuildState {
    #[default]
    Idle,
    Building,
    Failed(String),
}

/// Shared between the lifecycle and the status route.
#[derive(Default)]
pub struct Progress(Mutex<BuildState>);

impl Progress {
    pub fn get(&self) -> BuildState {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, state: BuildState) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
}

/// What one poll did.
#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    /// The GOL in service matches the source and the fingerprint.
    Unchanged,
    /// The source file is missing, for example during a relink. Nothing changes.
    SourceMissing,
    /// A changed source was seen once; it must be the same at the next poll.
    Pending,
    /// A new GOL is in service.
    Built,
    /// The build failed; the previous GOL, if any, stays in service.
    Failed(String),
    /// Waiting for the next retry after a failure.
    BackingOff,
}

/// Builds the GOL from the source PBF and keeps it current.
pub struct Lifecycle<E: Env> {
    config: Config,
    handle: Arc<LibraryHandle>,
    progress: Arc<Progress>,
    env: E,
    state: Option<State>,
    pending: Option<SourceId>,
    failures: u32,
    retry_at: Option<SystemTime>,
}

impl<E: Env> Lifecycle<E> {
    pub fn new(
        config: Config,
        handle: Arc<LibraryHandle>,
        progress: Arc<Progress>,
        env: E,
    ) -> Self {
        Self {
            config,
            handle,
            progress,
            env,
            state: None,
            pending: None,
            failures: 0,
            retry_at: None,
        }
    }

    /// Start the lifecycle on its own thread: serve the recorded GOL at once,
    /// then poll the source every `REGOL_SOURCE_POLL_SECONDS`.
    pub fn run(
        config: Config,
        handle: Arc<LibraryHandle>,
        progress: Arc<Progress>,
        env: E,
    ) -> io::Result<std::thread::JoinHandle<()>> {
        let interval = std::time::Duration::from_secs(config.source_poll_seconds);
        let mut lifecycle = Self::new(config, handle, progress, env);
        std::thread::Builder::new()
            .name("regol-lifecycle".into())
            .spawn(move || {
                lifecycle.start();
                loop {
                    lifecycle.poll();
                    std::thread::sleep(interval);
                }
            })
    }

    /// Serve the GOL that `state.json` records, if it opens, and remove files
    /// left behind by an interrupted build.
    pub fn start(&mut self) {
        if let Err(e) = fs::create_dir_all(&self.config.data_dir) {
            tracing::error!(dir = %self.config.data_dir.display(), "cannot create the data directory: {e}");
        }
        match State::load(&self.config.data_dir) {
            Ok(Some(state)) => match open_gol(&self.config.data_dir.join(&state.gol)) {
                Ok(library) => {
                    tracing::info!(gol = %state.gol, "serving the recorded GOL");
                    self.handle.swap(Served {
                        library,
                        gol: state.gol.clone(),
                        timestamp_osm_base: state.source.replication_timestamp.clone(),
                    });
                    self.state = Some(state);
                }
                Err(e) => tracing::warn!("ignoring the recorded GOL: {e}"),
            },
            Ok(None) => {}
            Err(e) => tracing::warn!("ignoring {STATE_FILE}: {e}"),
        }
        self.remove_unused_files();
    }

    pub fn poll(&mut self) -> Poll {
        let outcome = self.poll_inner();
        match &outcome {
            Poll::Built => {
                tracing::info!(gol = ?self.state.as_ref().map(|s| &s.gol), "new GOL in service")
            }
            Poll::Failed(message) => {
                tracing::error!(retry_at = ?self.retry_at.map(builder::rfc3339), "GOL build failed: {message}")
            }
            Poll::Pending => {
                tracing::info!("the source changed; rebuilding if it is unchanged at the next poll")
            }
            _ => {}
        }
        outcome
    }

    fn poll_inner(&mut self) -> Poll {
        if self.retry_at.is_some_and(|at| self.env.now() < at) {
            return Poll::BackingOff;
        }
        let source = match SourceId::read(&self.config.osm_source) {
            Ok(source) => source,
            // A relink removes the file before it links the new one: not a change.
            Err(e) => {
                if self.handle.current().is_none() {
                    self.progress.set(BuildState::Failed(format!(
                        "waiting for {}: {e}",
                        self.config.osm_source.display()
                    )));
                }
                return Poll::SourceMissing;
            }
        };
        let serving = self.handle.current().is_some();
        let recorded = self.state.as_ref().filter(|_| serving);
        let source_changed = recorded.is_some_and(|state| !state.source.same_file(&source));
        let stale = recorded.is_none_or(|state| state.fingerprint != builder::fingerprint());
        if !source_changed && !stale {
            self.pending = None;
            return Poll::Unchanged;
        }
        if source_changed
            && !self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.same_file(&source))
        {
            self.pending = Some(source);
            return Poll::Pending;
        }
        self.pending = None;
        self.progress.set(BuildState::Building);
        match self.build(source.clone()) {
            Ok(()) => {
                self.failures = 0;
                self.retry_at = None;
                self.progress.set(BuildState::Idle);
                Poll::Built
            }
            Err(message) => {
                // The retry needs no second stable poll for the same source.
                self.pending = Some(source);
                self.failures += 1;
                self.retry_at = Some(self.env.now() + builder::backoff(self.failures));
                self.progress.set(BuildState::Failed(message.clone()));
                self.remove_unused_files();
                Poll::Failed(message)
            }
        }
    }

    fn build(&mut self, mut source: SourceId) -> Result<(), String> {
        let dir = self.config.data_dir.clone();
        let pbf = self.config.osm_source.clone();
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let required = builder::required_space(source.size);
        let free = self
            .env
            .free_space(&dir)
            .map_err(|e| format!("cannot read free disk space in {}: {e}", dir.display()))?;
        if free < required {
            return Err(format!(
                "not enough disk space in {}: {free} bytes free, {required} needed (2.5 × the PBF)",
                dir.display()
            ));
        }
        source.replication_timestamp = match builder::replication_timestamp(&pbf) {
            Ok(Some(timestamp)) => timestamp,
            Ok(None) => mtime(&source),
            Err(e) => {
                tracing::warn!("cannot read the PBF header, using its mtime: {e}");
                mtime(&source)
            }
        };
        let gol = self.new_gol_name();
        let path = dir.join(&gol);
        let state = State {
            gol: gol.clone(),
            source,
            fingerprint: builder::fingerprint(),
            built_at: builder::rfc3339(self.env.now()),
        };
        let library = self
            .env
            .build(&pbf, &path, self.config.build_memory_mib)
            .and_then(|()| open_gol(&path))
            .and_then(|library| smoke_test(&library).map(|()| library))
            .and_then(|library| {
                state
                    .store(&dir)
                    .map(|()| library)
                    .map_err(|e| format!("cannot write {STATE_FILE}: {e}"))
            })
            .inspect_err(|_| {
                let _ = fs::remove_file(&path);
            })?;
        self.handle.swap(Served {
            library,
            gol,
            timestamp_osm_base: state.source.replication_timestamp.clone(),
        });
        self.state = Some(state);
        self.remove_unused_files();
        Ok(())
    }

    /// `osm-<yyyymmddThhmmssZ>.gol`, unique in the data directory.
    fn new_gol_name(&self) -> String {
        let now = time::OffsetDateTime::from(self.env.now());
        let stamp = format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            now.year(),
            u8::from(now.month()),
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        );
        (0..)
            .map(|n| match n {
                0 => format!("osm-{stamp}.gol"),
                n => format!("osm-{stamp}-{n}.gol"),
            })
            .find(|name| !self.config.data_dir.join(name).exists())
            .expect("an unused name")
    }

    /// Unlink superseded GOLs and the leftovers of interrupted builds. Queries
    /// still holding a superseded GOL keep its mapping until they finish.
    fn remove_unused_files(&self) {
        let current = self.state.as_ref().map(|state| state.gol.as_str());
        let Ok(entries) = fs::read_dir(&self.config.data_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            let result = if name.starts_with(".regol-spill-") {
                fs::remove_dir_all(&path)
            } else if (name.starts_with("osm-")
                && name.ends_with(".gol")
                && Some(&*name) != current)
                || name.starts_with(".tmp")
                || *name == *format!("{STATE_FILE}.tmp")
            {
                fs::remove_file(&path)
            } else {
                continue;
            };
            match result {
                Ok(()) => tracing::info!(file = %name, "removed"),
                Err(e) => tracing::warn!(file = %name, "cannot remove: {e}"),
            }
        }
    }
}

fn mtime(source: &SourceId) -> String {
    let time = SystemTime::UNIX_EPOCH
        + std::time::Duration::from_nanos(u64::try_from(source.mtime_ns).unwrap_or(0));
    builder::rfc3339(time)
}

/// A new GOL must answer a small count query before it goes into service.
fn smoke_test(library: &Gol) -> Result<(), String> {
    let feature = library
        .features()
        .next()
        .ok_or("the GOL has no features")?
        .map_err(|e| format!("cannot read the GOL: {e}"))?;
    let bounds = feature
        .bounds()
        .map_err(|e| format!("cannot read the GOL: {e}"))?;
    let [west, south] = regol_overpass::geometry::coordinates(&bounds.min);
    let [east, north] = regol_overpass::geometry::coordinates(&bounds.max);
    let (lon, lat) = ((west + east) / 2.0, (south + north) / 2.0);
    let half = 0.0005;
    let ql = format!(
        "[out:json];node({},{},{},{});out count;",
        lat - half,
        lon - half,
        lat + half,
        lon + half
    );
    let request = regol_overpass::compile_request(&ql, None)?;
    regol_overpass::execute_groups(library, request, &|| Ok(()))
        .map(|_| ())
        .map_err(|e| format!("the new GOL failed its smoke query: {e}"))
}

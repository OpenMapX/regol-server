//! The GOL lifecycle: the GOL in service, its recorded state, the source poll,
//! builds and the swap.

use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::MetadataExt,
    panic::{self, AssertUnwindSafe},
    path::{Component, Path},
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
    /// The PBF header had no replication timestamp; the file's mtime stands in.
    pub timestamp_from_mtime: bool,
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

    /// Take the GOL out of service.
    pub fn clear(&self) {
        self.0.store(None);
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
    /// The replication timestamp is the file's mtime, for want of one in the PBF header.
    #[serde(default)]
    pub replication_timestamp_from_mtime: bool,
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
            replication_timestamp_from_mtime: false,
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

/// What `state.json` records after a failed build, so that a restart, for
/// example after an OOM kill, waits out the backoff instead of rebuilding at once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backoff {
    /// Consecutive failed builds.
    pub failures: u32,
    /// RFC 3339.
    pub retry_at: String,
    /// The source that failed to build. A different one resets the backoff.
    pub source: SourceId,
    /// The fingerprint of the server that failed. A different one resets the backoff.
    pub fingerprint: String,
    /// The build memory of the failed build, in MiB. A different one, as after
    /// an operator raised it following an OOM kill, resets the backoff.
    #[serde(default)]
    pub build_memory_mib: Option<u64>,
    pub message: String,
}

/// The whole of `state.json`: the GOL in service, if any, at the top level, and
/// the backoff, if a build failed since.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recorded {
    pub serving: Option<State>,
    pub backoff: Option<Backoff>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    gol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<SourceId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    built_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backoff: Option<Backoff>,
}

pub const STATE_FILE: &str = "state.json";

impl Recorded {
    pub fn load(dir: &Path) -> io::Result<Self> {
        let bytes = match fs::read(dir.join(STATE_FILE)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
        let file: RecordedFile =
            serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
        let serving = match (file.gol, file.source, file.fingerprint, file.built_at) {
            (Some(gol), Some(source), Some(fingerprint), Some(built_at)) => Some(State {
                gol,
                source,
                fingerprint,
                built_at,
            }),
            (None, None, None, None) => None,
            _ => return Err(invalid("the GOL in service is recorded in part".into())),
        };
        Ok(Self {
            serving,
            backoff: file.backoff,
        })
    }

    /// Write through a temporary file, fsync it, rename it, then fsync the directory.
    pub fn store(&self, dir: &Path) -> io::Result<()> {
        let serving = self.serving.clone();
        let file = RecordedFile {
            gol: serving.as_ref().map(|state| state.gol.clone()),
            source: serving.as_ref().map(|state| state.source.clone()),
            fingerprint: serving.as_ref().map(|state| state.fingerprint.clone()),
            built_at: serving.map(|state| state.built_at),
            backoff: self.backoff.clone(),
        };
        let temporary = dir.join(format!("{STATE_FILE}.tmp"));
        let mut handle = File::create(&temporary)?;
        handle.write_all(&serde_json::to_vec_pretty(&file).map_err(io::Error::other)?)?;
        handle.sync_all()?;
        fs::rename(&temporary, dir.join(STATE_FILE))?;
        File::open(dir)?.sync_all()
    }
}

impl State {
    pub fn load(dir: &Path) -> io::Result<Option<Self>> {
        Recorded::load(dir).map(|recorded| recorded.serving)
    }

    /// Record this GOL as in service, with no backoff.
    pub fn store(&self, dir: &Path) -> io::Result<()> {
        Recorded {
            serving: Some(self.clone()),
            backoff: None,
        }
        .store(dir)
    }
}

/// A name in the data directory, not a path that leaves it.
fn is_file_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(first)), None) if first == name
    )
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
    /// The source of the last failed build.
    failed: Option<SourceId>,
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
            failed: None,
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
    /// left behind by an interrupted build. A panic, for example on a corrupt
    /// recorded GOL, is logged and leaves no GOL in service, so that the next
    /// poll builds one instead of the process restarting into the same panic.
    pub fn start(&mut self) {
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| self.start_inner())) {
            tracing::error!(
                "starting the GOL lifecycle panicked: {}; continuing without the recorded GOL",
                panic_message(&*payload)
            );
            self.handle.clear();
            self.state = None;
            self.pending = None;
            self.failures = 0;
            self.retry_at = None;
            self.failed = None;
            self.progress.set(BuildState::Idle);
        }
    }

    fn start_inner(&mut self) {
        if let Err(e) = fs::create_dir_all(&self.config.data_dir) {
            tracing::error!(dir = %self.config.data_dir.display(), "cannot create the data directory: {e}");
        }
        let recorded = Recorded::load(&self.config.data_dir).unwrap_or_else(|e| {
            tracing::warn!("ignoring {STATE_FILE}: {e}");
            Recorded::default()
        });
        match recorded.serving {
            Some(state) if !is_file_name(&state.gol) => {
                tracing::warn!(gol = %state.gol, "ignoring the recorded GOL: not a file name");
            }
            Some(state) => match open_gol(&self.config.data_dir.join(&state.gol)) {
                Ok(library) => {
                    tracing::info!(gol = %state.gol, "serving the recorded GOL");
                    self.handle.swap(served(library, &state));
                    self.state = Some(state);
                }
                Err(e) => tracing::warn!("ignoring the recorded GOL: {e}"),
            },
            None => {}
        }
        if let Some(backoff) = recorded.backoff {
            self.resume_backoff(backoff);
        }
        self.remove_unused_files();
    }

    /// Wait out a backoff recorded before a restart, unless the server changed.
    fn resume_backoff(&mut self, backoff: Backoff) {
        if backoff.fingerprint != builder::fingerprint() {
            tracing::info!("ignoring the recorded build backoff of a different server version");
            return;
        }
        if backoff.build_memory_mib != Some(self.config.build_memory_mib) {
            tracing::info!(
                recorded = ?backoff.build_memory_mib,
                now = self.config.build_memory_mib,
                "ignoring the recorded build backoff: the build memory changed"
            );
            return;
        }
        let retry_at = match builder::parse_rfc3339(&backoff.retry_at) {
            Ok(retry_at) => retry_at,
            Err(e) => {
                tracing::warn!("ignoring the recorded build backoff: {e}");
                return;
            }
        };
        tracing::info!(
            failures = backoff.failures,
            retry_at = %backoff.retry_at,
            "resuming the build backoff: {}",
            backoff.message
        );
        self.failures = backoff.failures;
        self.retry_at = Some(retry_at);
        // The retry of the same source needs no second stable poll.
        self.pending = Some(backoff.source.clone());
        self.failed = Some(backoff.source);
        self.progress.set(BuildState::Failed(backoff.message));
    }

    /// One poll. A panic counts as a failed build, so that the lifecycle
    /// thread lives on and backs off.
    pub fn poll(&mut self) -> Poll {
        let outcome = match panic::catch_unwind(AssertUnwindSafe(|| self.poll_inner())) {
            Ok(outcome) => outcome,
            Err(payload) => {
                let source = SourceId::read(&self.config.osm_source).ok();
                self.fail(
                    source,
                    format!("the build panicked: {}", panic_message(&*payload)),
                )
            }
        };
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
        let source = SourceId::read(&self.config.osm_source);
        // A corrected source need not wait out the backoff of a broken one.
        if let Ok(current) = &source
            && self
                .failed
                .as_ref()
                .is_some_and(|failed| !failed.same_file(current))
        {
            tracing::info!("the source changed after a failed build; resetting the backoff");
            self.failures = 0;
            self.retry_at = None;
            self.failed = None;
            // The failure is history. If the source is back to the served one,
            // nothing else would clear the status or the recorded backoff.
            if self.handle.current().is_some() {
                self.progress.set(BuildState::Idle);
            }
            let recorded = Recorded {
                serving: self.state.clone(),
                backoff: None,
            };
            if let Err(e) = recorded.store(&self.config.data_dir) {
                tracing::warn!("cannot clear the build backoff in {STATE_FILE}: {e}");
            }
        }
        if self.retry_at.is_some_and(|at| self.env.now() < at) {
            return Poll::BackingOff;
        }
        let source = match source {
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
                self.failed = None;
                self.progress.set(BuildState::Idle);
                Poll::Built
            }
            Err(message) => self.fail(Some(source), message),
        }
    }

    /// Record a failed build: back off, report it, and persist the backoff.
    fn fail(&mut self, source: Option<SourceId>, message: String) -> Poll {
        self.failures = self.failures.saturating_add(1);
        let retry_at = self.env.now() + builder::backoff(self.failures);
        self.retry_at = Some(retry_at);
        // The retry needs no second stable poll for the same source.
        self.pending.clone_from(&source);
        self.failed.clone_from(&source);
        self.progress.set(BuildState::Failed(message.clone()));
        self.remove_unused_files();
        if let Some(source) = source {
            let recorded = Recorded {
                serving: self.state.clone(),
                backoff: Some(Backoff {
                    failures: self.failures,
                    retry_at: builder::rfc3339(retry_at),
                    source,
                    fingerprint: builder::fingerprint(),
                    build_memory_mib: Some(self.config.build_memory_mib),
                    message: message.clone(),
                }),
            };
            if let Err(e) = recorded.store(&self.config.data_dir) {
                tracing::warn!("cannot record the build backoff in {STATE_FILE}: {e}");
            }
        }
        Poll::Failed(message)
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
        let header = builder::replication_timestamp(&pbf).unwrap_or_else(|e| {
            tracing::warn!("cannot read the PBF header, using its mtime: {e}");
            None
        });
        source.replication_timestamp_from_mtime = header.is_none();
        source.replication_timestamp = header.unwrap_or_else(|| mtime(&source));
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
        self.handle.swap(served(library, &state));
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

fn served(library: Gol, state: &State) -> Served {
    Served {
        library,
        gol: state.gol.clone(),
        timestamp_osm_base: state.source.replication_timestamp.clone(),
        timestamp_from_mtime: state.source.replication_timestamp_from_mtime,
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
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

//! The GOL lifecycle: the GOL in service, its recorded state, the source poll,
//! builds and the swap.

use std::{
    fs::{self, File},
    io::{self, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    panic::{self, AssertUnwindSafe},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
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

fn regular_file(path: &Path) -> io::Result<File> {
    use rustix::fs::OFlags;
    // Do not block opening a FIFO before the descriptor can be checked.
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

pub fn open_gol(path: &Path) -> Result<Gol, String> {
    let file = regular_file(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    map_gol(&file)
}

fn map_gol(file: &File) -> Result<Gol, String> {
    // SAFETY: the operator gives us exclusive ownership of the data directory.
    // Published GOLs are immutable for the lifetime of every reader.
    let source = unsafe { MappedFile::from_immutable_file(file) }
        .map_err(|e| format!("cannot map GOL: {e}"))?;
    Library::new(source).map_err(|e| format!("cannot open GOL: {e}"))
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
        Ok(Self::from_metadata(&fs::symlink_metadata(path)?))
    }

    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ns: meta
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec()),
            replication_timestamp: String::new(),
            replication_timestamp_from_mtime: false,
        }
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
const PREVIOUS: &str = "state.previous.json";

impl Recorded {
    pub fn load(dir: &Path) -> io::Result<Self> {
        match Self::read(&dir.join(STATE_FILE)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            result => result,
        }
    }

    fn read(path: &Path) -> io::Result<Self> {
        let handle = regular_file(path)?;
        let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
        let file: RecordedFile = serde_json::from_reader(io::BufReader::new(handle))
            .map_err(|e| invalid(e.to_string()))?;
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
        self.write(dir, STATE_FILE)
    }

    fn write(&self, dir: &Path, name: &str) -> io::Result<()> {
        let serving = self.serving.clone();
        let file = RecordedFile {
            gol: serving.as_ref().map(|state| state.gol.clone()),
            source: serving.as_ref().map(|state| state.source.clone()),
            fingerprint: serving.as_ref().map(|state| state.fingerprint.clone()),
            built_at: serving.map(|state| state.built_at),
            backoff: self.backoff.clone(),
        };
        let mut temporary = tempfile::Builder::new()
            .prefix(".regol-state-")
            .tempfile_in(dir)?;
        temporary.write_all(&serde_json::to_vec_pretty(&file).map_err(io::Error::other)?)?;
        temporary.as_file().sync_all()?;
        temporary.persist(dir.join(name)).map_err(|e| e.error)?;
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

/// Only the exact timestamp names allocated by new_gol_name can be retired.
fn owned_gol(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix("osm-")
        .and_then(|s| s.strip_suffix(".gol"))
    else {
        return false;
    };
    let stamp = match stem.split_once('-') {
        Some((stamp, suffix))
            if suffix
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == suffix) =>
        {
            stamp
        }
        Some(_) => return false,
        None => stem,
    };
    stamp.len() == 16
        && stamp.bytes().enumerate().all(|(i, b)| match i {
            8 => b == b'T',
            15 => b == b'Z',
            _ => b.is_ascii_digit(),
        })
}

fn open_recorded(dir: &Path, state: &State) -> Result<Gol, String> {
    if !owned_gol(&state.gol) {
        return Err(format!("invalid snapshot name {:?}", state.gol));
    }
    open_gol(&dir.join(&state.gol))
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
    lock: File,
    stopping: Arc<AtomicBool>,
    recovery_error: Option<String>,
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
    ) -> io::Result<Self> {
        use rustix::fs::OFlags;
        fs::create_dir_all(&config.data_dir)?;
        let lock = File::options()
            .read(true)
            .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
            .open(&config.data_dir)?;
        lock.try_lock().map_err(|e| {
            io::Error::other(format!("cannot lock {}: {e}", config.data_dir.display()))
        })?;
        Ok(Self {
            config,
            lock,
            stopping: Arc::new(AtomicBool::new(false)),
            recovery_error: None,
            handle,
            progress,
            env,
            state: None,
            pending: None,
            failures: 0,
            retry_at: None,
            failed: None,
        })
    }

    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stopping.clone()
    }

    pub fn run(mut self) {
        let interval = Duration::from_secs(self.config.source_poll_seconds);
        self.start();
        while !self.stopping.load(Ordering::Acquire) {
            self.poll();
            if !self.stopping.load(Ordering::Acquire) {
                std::thread::park_timeout(interval);
            }
        }
    }

    /// Never infer ownership or freshness from directory entries. A damaged
    /// record without a usable fallback needs operator recovery.
    pub fn start(&mut self) {
        let result =
            panic::catch_unwind(AssertUnwindSafe(|| self.start_inner())).unwrap_or_else(|p| {
                Err(format!(
                    "snapshot recovery panicked: {}",
                    panic_message(&*p)
                ))
            });
        if let Err(message) = result {
            tracing::error!("{message}");
            self.progress.set(BuildState::Failed(message.clone()));
            self.recovery_error = Some(message);
        }
    }

    fn start_inner(&mut self) -> Result<(), String> {
        let dir = &self.config.data_dir;
        let primary = Recorded::load(dir);
        let backoff = primary.as_ref().ok().and_then(|r| r.backoff.clone());
        let current = primary.map_err(|e| e.to_string()).and_then(|r| {
            r.serving
                .map(|state| open_recorded(dir, &state).map(|gol| (state, gol)))
                .transpose()
        });
        let chosen = match current {
            Ok(Some(pair)) => Some(pair),
            result => {
                let reason = result.err();
                match Recorded::read(&dir.join(PREVIOUS)) {
                    Ok(previous) => {
                        let state = previous.serving.ok_or("empty recovery record")?;
                        let gol = open_recorded(dir, &state)?;
                        tracing::warn!(?reason, "recovering from {PREVIOUS}");
                        Some((state, gol))
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound && reason.is_none() => None,
                    Err(e) => {
                        return Err(format!(
                            "cannot recover {STATE_FILE} ({reason:?}) or {PREVIOUS} ({e})"
                        ));
                    }
                }
            }
        };
        if let Some((state, library)) = chosen {
            tracing::info!(gol = %state.gol, "serving the recorded GOL");
            self.handle.swap(served(library, &state));
            self.state = Some(state);
        }
        if let Some(backoff) = backoff {
            self.resume_backoff(backoff);
        }
        Ok(())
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
        if let Some(message) = &self.recovery_error {
            return Poll::Failed(message.clone());
        }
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
        if let Some(source) = source {
            let recorded = self.attempt(source, self.failures, retry_at, message.clone());
            if let Err(e) = recorded.store(&self.config.data_dir) {
                tracing::warn!("cannot record the build backoff in {STATE_FILE}: {e}");
            }
        }
        Poll::Failed(message)
    }

    fn attempt(
        &self,
        source: SourceId,
        failures: u32,
        retry_at: SystemTime,
        message: String,
    ) -> Recorded {
        Recorded {
            serving: self.state.clone(),
            backoff: Some(Backoff {
                failures,
                retry_at: builder::rfc3339(retry_at),
                source,
                fingerprint: builder::fingerprint(),
                build_memory_mib: Some(self.config.build_memory_mib),
                message,
            }),
        }
    }

    fn check_running(&self) -> Result<(), String> {
        if self.stopping.load(Ordering::Acquire) {
            return Err("build interrupted by shutdown".into());
        }
        Ok(())
    }

    fn build(&mut self, mut source: SourceId) -> Result<(), String> {
        let dir = self.config.data_dir.clone();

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
        let mut pbf =
            regular_file(&self.config.osm_source).map_err(|e| format!("cannot open PBF: {e}"))?;
        let identity = SourceId::from_metadata(&pbf.metadata().map_err(|e| e.to_string())?);
        if !identity.same_file(&source) {
            return Err("PBF changed between poll and open".into());
        }
        let header = builder::replication_timestamp(&mut pbf).unwrap_or_else(|e| {
            tracing::warn!("cannot read the PBF header, using its mtime: {e}");
            None
        });
        source.replication_timestamp_from_mtime = header.is_none();
        source.replication_timestamp = header.unwrap_or_else(|| mtime(&source));
        pbf.rewind().map_err(|e| e.to_string())?;
        let gol = self.new_gol_name().map_err(|e| e.to_string())?;
        let state = State {
            gol,
            source,
            fingerprint: builder::fingerprint(),
            built_at: builder::rfc3339(self.env.now()),
        };
        // A whole-cgroup kill can preclude failure handling. Persist an
        // interrupted attempt before the child can start, or refuse to spawn.
        let failures = self.failures.saturating_add(1);
        self.attempt(
            state.source.clone(),
            failures,
            self.env.now() + builder::backoff(failures),
            "previous build interrupted".into(),
        )
        .store(&dir)
        .map_err(|e| format!("cannot record build attempt: {e}"))?;
        // regol creates its spill directory and temporary output beside the
        // destination. Own only this attempt, never sweep by filename.
        let mut staging = tempfile::Builder::new()
            .prefix(".regol-build-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&dir)
            .map_err(|e| format!("cannot create build directory: {e}"))?;
        let job = builder::Build {
            pbf,
            staging: &mut staging,
            lock: &self.lock,
            memory_limit_mib: self.config.build_memory_mib,
            timeout: Duration::from_secs(self.config.build_timeout_seconds),
            stopping: &self.stopping,
        };
        let path = job.out();
        self.check_running()?;
        self.env.build(job)?;
        self.check_running()?;
        let file = regular_file(&path).map_err(|e| e.to_string())?;
        let library = map_gol(&file)?;
        smoke_test(&library)?;

        // Retain a whole prior generation. On first build make a second,
        // independent manifest for the sole known-good snapshot.
        if let Some(current) = &self.state {
            // A live mapping can outlast the file. Do not rotate away a
            // recoverable backup unless its successor can itself be reopened.
            open_recorded(&dir, current)?;
        }
        let previous = self.state.as_ref().unwrap_or(&state);
        let retired = Recorded::read(&dir.join(PREVIOUS))
            .ok()
            .and_then(|r| r.serving)
            .filter(|old| old.gol != previous.gol && old.gol != state.gol)
            .filter(|old| open_recorded(&dir, old).is_ok());
        self.check_running()?;
        self.env
            .sync_gol(&file)
            .map_err(|e| format!("cannot sync new GOL: {e}"))?;
        // Point of no return: the final stop check includes shutdown during
        // sync. Once it passes, shutdown joins us through the entire commit.
        self.check_running()?;
        self.commit_publication(&path, library, state, retired)
    }

    fn commit_publication(
        &mut self,
        path: &Path,
        library: Gol,
        state: State,
        retired: Option<State>,
    ) -> Result<(), String> {
        let dir = &self.config.data_dir;
        let previous = self.state.as_ref().unwrap_or(&state);
        // Never overwrite an existing generation. From this point a failed
        // manifest update can be ambiguous, so preserve the published link.
        fs::hard_link(path, dir.join(&state.gol))
            .and_then(|_| self.lock.sync_all())
            .map_err(|e| format!("cannot publish new GOL: {e}"))?;
        Recorded {
            serving: Some(previous.clone()),
            backoff: None,
        }
        .write(dir, PREVIOUS)
        .map_err(|e| format!("cannot write {PREVIOUS}: {e}"))?;
        state
            .store(dir)
            .map_err(|e| format!("cannot write {STATE_FILE}: {e}"))?;
        self.handle.swap(served(library, &state));
        self.state = Some(state);
        if let Some(old) = retired
            && let Err(e) = fs::remove_file(dir.join(&old.gol))
        {
            tracing::warn!(gol = %old.gol, "cannot retire old generation: {e}");
        }
        Ok(())
    }

    /// `osm-<yyyymmddThhmmssZ>.gol`, unique in the data directory.
    fn new_gol_name(&self) -> io::Result<String> {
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
        for n in 0u64.. {
            let name = match n {
                0 => format!("osm-{stamp}.gol"),
                n => format!("osm-{stamp}-{n}.gol"),
            };
            match fs::symlink_metadata(self.config.data_dir.join(&name)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(name),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }
        Err(io::Error::other("no available snapshot name"))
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
    // This fork exposes feature bounds, not snapshot bounds. Require a
    // second, spatially indexed read of the same object even in a sparse box.
    let reread = library
        .feature_set()
        .in_bounds(bounds)
        .get(feature.id())
        .map_err(|e| format!("cannot look up the smoke feature: {e}"))?;
    if reread.is_none() {
        return Err(format!("missing smoke feature {}", feature.id()));
    }
    let [west, south] = regol_overpass::geometry::coordinates(&bounds.min);
    let [east, north] = regol_overpass::geometry::coordinates(&bounds.max);
    let (lon, lat) = ((west + east) / 2.0, (south + north) / 2.0);
    let half = 0.0005;
    let ql = format!(
        "[out:json];node({},{},{},{});out count;",
        (lat - half).max(-90.),
        (lon - half).max(-180.),
        (lat + half).min(90.),
        (lon + half).min(180.)
    );
    let request = regol_overpass::compile_request(&ql, None)?;
    regol_overpass::execute_groups(library, request, &|| Ok(()))
        .map(|_| ())
        .map_err(|e| format!("the new GOL failed its smoke query: {e}"))
}
